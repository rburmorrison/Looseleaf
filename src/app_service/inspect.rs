use std::fs;
use std::path::{Path, PathBuf};

use crate::LooseleafError;
use crate::core::apparmor::find_sandbox_sibling_elf;
use crate::core::desktop_entry::{filter_discovered_mime_types, is_valid_mime_type};
use crate::core::heuristics::{
    DiscoveredExecutableKind, PackageHints, RawExecutableCandidate, RawIconCandidate,
    default_cli_slug, derive_cli_slug, derive_display_name, derive_package_metadata,
    path_display_name, rank_executable_candidates, rank_icon_candidates, select_best_desktop_entry,
};
use crate::core::preferences::{InstallDefaults, format_display_path};
use crate::core::safety::sanitize_archive_relpath;
use crate::core::types::{
    AppId, AppManifest, ElectronPackageMetadata, EmbeddedDesktopMetadata, ManifestPackageKind,
};
use crate::core::update_match::{UpdateMatchQuery, find_existing_app_match};
use crate::extract::CancelToken;
use crate::extract::appimage::{DetectedAppImageKind, detect_appimage_kind, inspect_appimage};
use crate::extract::archive::{ArchiveFormat, extract_archive_to_staging};
use crate::extract::scanner::{
    StandaloneFileKind, file_starts_with_shebang, inspect_standalone_file, scan_directory_tree,
};
use crate::platform::apparmor::{
    current_effective_uid, detect_host_apparmor_support, inspect_installed_profile_state,
};
use crate::platform::desktop::resolve_managed_icon_path;
use crate::platform::fs_ops::{
    canonicalize_existing_prefix, compute_dir_size_bytes, remove_any_path,
};
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::{create_staging_dir, load_all_manifests};
use crate::ui::install_model::{
    AppImagePayloadMode, EXISTING_ICON_ID, EnvironmentVariableEntry, ExecutableCandidate,
    ExistingAppArmorDiskProfile, ExistingAppMatch, FALLBACK_ICON_ID, IconCandidate, IconSource,
    InstallFormPreset, InstallInspectionDraft, InstallPackageKind, SourceFileAction,
    UpdateTargetOrigin, format_launch_arguments,
};

/// Completed inspection result holding the UI draft and ephemeral staging directory.
#[derive(Debug)]
pub struct StagedInspection {
    /// Draft payload used to populate `LooseleafInstallDialog`.
    pub draft: InstallInspectionDraft,
    /// Ephemeral staging directory created under `paths.staging_dir`.
    pub staging_dir: PathBuf,
    /// Matched existing manifest when a smart-match candidate was found.
    pub existing_manifest: Option<AppManifest>,
}

pub(crate) struct StagingCleanupGuard {
    staging_dir: PathBuf,
    armed: bool,
}

impl StagingCleanupGuard {
    pub(crate) const fn new(staging_dir: PathBuf) -> Self {
        Self {
            staging_dir,
            armed: true,
        }
    }

    pub(crate) const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_any_path(&self.staging_dir);
        }
    }
}

struct DiscoveredPackage {
    package_kind: InstallPackageKind,
    source_size_bytes: Option<u64>,
    browse_root: PathBuf,
    unwrapped_dir_name: Option<String>,
    raw_executables: Vec<RawExecutableCandidate>,
    raw_icons: Vec<RawIconCandidate>,
    desktop_entries: Vec<EmbeddedDesktopMetadata>,
    electron_metadata: Option<ElectronPackageMetadata>,
    supports_unpacked_mode: bool,
    notice_message: Option<String>,
    single_file_kind: Option<StandaloneFileKind>,
    chrome_sandbox_relpath: Option<String>,
    sandbox_sibling_elf_relpath: Option<String>,
}

/// Passively inspects `source_path` (extracting archives once into staging) and builds an
/// [`InstallInspectionDraft`] with ranked executables, icons, and smart-match metadata.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `source_path` cannot be opened, is unsupported or unsafe,
/// or inspection is cancelled.
pub fn inspect_package(
    paths: &LooseleafPaths,
    source_path: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedInspection, LooseleafError> {
    inspect_package_with_defaults(
        paths,
        source_path,
        &InstallDefaults::default(),
        cancel,
        on_progress,
    )
}

/// Passively inspects `source_path` using `defaults` for initial form selections.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `source_path` cannot be opened, is unsupported or unsafe,
/// or inspection is cancelled.
pub fn inspect_package_with_defaults(
    paths: &LooseleafPaths,
    source_path: &Path,
    defaults: &InstallDefaults,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedInspection, LooseleafError> {
    inspect_package_internal(paths, source_path, None, defaults, cancel, on_progress)
}

/// Passively inspects `source_path` and locks the resulting draft to update `target_app_id`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `target_app_id` is not installed, `source_path` cannot be
/// opened or is unsupported or unsafe, or inspection is cancelled.
pub fn inspect_package_for_update(
    paths: &LooseleafPaths,
    source_path: &Path,
    target_app_id: &str,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedInspection, LooseleafError> {
    inspect_package_for_update_with_defaults(
        paths,
        source_path,
        target_app_id,
        &InstallDefaults::default(),
        cancel,
        on_progress,
    )
}

/// Passively inspects `source_path` using `defaults` and locks the draft to update `target_app_id`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `target_app_id` is not installed, `source_path` cannot be
/// opened or is unsupported or unsafe, or inspection is cancelled.
pub fn inspect_package_for_update_with_defaults(
    paths: &LooseleafPaths,
    source_path: &Path,
    target_app_id: &str,
    defaults: &InstallDefaults,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedInspection, LooseleafError> {
    inspect_package_internal(
        paths,
        source_path,
        Some(target_app_id),
        defaults,
        cancel,
        on_progress,
    )
}

fn inspect_package_internal(
    paths: &LooseleafPaths,
    source_path: &Path,
    explicit_target_app_id: Option<&str>,
    defaults: &InstallDefaults,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedInspection, LooseleafError> {
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let installed_manifests = load_all_manifests(paths);
    let explicit_target = if let Some(target_id) = explicit_target_app_id {
        let found = installed_manifests
            .iter()
            .find(|manifest| manifest.app_id == target_id)
            .cloned()
            .ok_or_else(|| {
                LooseleafError::Message(format!(
                    "Installed application “{target_id}” is no longer available to update."
                ))
            })?;
        Some(found)
    } else {
        None
    };

    let metadata = fs::metadata(source_path)?;
    let source_display_name = path_display_name(source_path);
    let staging_dir = create_staging_dir(paths)?;
    let mut cleanup_guard = StagingCleanupGuard::new(staging_dir.clone());

    let discovered = discover_package(source_path, &metadata, &staging_dir, cancel, on_progress)?;
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let best_desktop = select_best_desktop_entry(&discovered.desktop_entries).cloned();
    let derived_meta = derive_package_metadata(
        best_desktop.as_ref(),
        discovered.electron_metadata.as_ref(),
        &source_display_name,
        discovered.unwrapped_dir_name.as_deref(),
    );
    let derived_slug = derive_cli_slug(&derived_meta.name);

    let mut draft = build_initial_inspection_draft(
        paths,
        source_path,
        &source_display_name,
        discovered,
        best_desktop.as_ref(),
        &derived_meta,
        defaults,
    );

    draft.existing_app_ids = installed_manifests
        .iter()
        .map(|manifest| manifest.app_id.clone())
        .collect();

    let match_query = UpdateMatchQuery {
        derived_slug,
        desktop_id_stem: derived_meta.desktop_id_stem,
        startup_wm_class: (!derived_meta.startup_wm_class.is_empty())
            .then_some(derived_meta.startup_wm_class),
    };
    let detected_match = find_existing_app_match(&match_query, &installed_manifests).cloned();

    let existing_manifest = if let Some(target_manifest) = explicit_target {
        let mismatch_notice = detected_match
            .filter(|other| other.app_id != target_manifest.app_id)
            .map(|other| {
                format!(
                    "This package appears to match “{}” instead of “{}”. Verify it is the right package before updating.",
                    other.name, target_manifest.name
                )
            });
        apply_existing_match_to_draft(
            paths,
            &target_manifest,
            UpdateTargetOrigin::ExplicitUpdate,
            mismatch_notice,
            &mut draft,
        );
        Some(target_manifest)
    } else {
        if let Some(manifest) = &detected_match {
            apply_existing_match_to_draft(
                paths,
                manifest,
                UpdateTargetOrigin::SmartMatch,
                None,
                &mut draft,
            );
        }
        detected_match
    };

    cleanup_guard.disarm();
    Ok(StagedInspection {
        draft,
        staging_dir,
        existing_manifest,
    })
}

fn build_initial_inspection_draft(
    paths: &LooseleafPaths,
    source_path: &Path,
    source_display_name: &str,
    discovered: DiscoveredPackage,
    best_desktop: Option<&EmbeddedDesktopMetadata>,
    derived_meta: &crate::core::heuristics::DerivedPackageMetadata,
    defaults: &InstallDefaults,
) -> InstallInspectionDraft {
    let derived_slug = derive_cli_slug(&derived_meta.name);
    let hints = PackageHints {
        source_stem: derive_display_name(source_display_name),
        unwrapped_dir_name: discovered.unwrapped_dir_name,
        derived_slug,
        desktop_exec_basename: best_desktop.and_then(|d| d.exec_basename.clone()),
        desktop_icon_name: best_desktop.and_then(|d| d.icon.clone()),
        electron_name: discovered
            .electron_metadata
            .as_ref()
            .and_then(|e| e.name.clone()),
        electron_product_name: discovered
            .electron_metadata
            .as_ref()
            .and_then(|e| e.product_name.clone()),
    };

    let executable_candidates = build_executable_candidates(
        discovered.package_kind,
        source_display_name,
        &discovered.raw_executables,
        discovered.single_file_kind,
        &hints,
    );
    let selected_executable = executable_candidates
        .first()
        .map(|candidate| candidate.relative_path.clone());

    let mut notice_message = discovered.notice_message;
    if discovered.package_kind.shows_executable_selector()
        && executable_candidates.is_empty()
        && notice_message.is_none()
    {
        notice_message = Some(
            "No executable was auto-detected. Choose one manually before installing.".to_owned(),
        );
    }

    let (icon_candidates, selected_icon_id) = build_icon_candidates(&discovered.raw_icons, &hints);
    let detected_chromium_sandbox = discovered.chrome_sandbox_relpath.is_some();
    let filtered_mime = filter_discovered_mime_types(&derived_meta.mime_types);
    let default_source_action =
        SourceFileAction::from_install_defaults(discovered.package_kind, defaults);
    let default_appimage_mode = if discovered.supports_unpacked_mode {
        AppImagePayloadMode::from_preference(defaults.appimage_mode)
    } else {
        AppImagePayloadMode::SingleFile
    };
    let cli_bin_dir_display =
        format_display_path(&paths.cli_bin_dir, LooseleafPaths::home_dir().as_deref());

    InstallInspectionDraft {
        source_path: source_path.to_path_buf(),
        source_display_name: source_display_name.to_owned(),
        source_size_bytes: discovered.source_size_bytes,
        package_kind: discovered.package_kind,
        browse_root: discovered.browse_root,
        supports_unpacked_mode: discovered.supports_unpacked_mode,
        executable_candidates,
        icon_candidates,
        existing_match: None,
        detected_preset: InstallFormPreset {
            app_name: derived_meta.name.clone(),
            comment: derived_meta.comment.clone(),
            selected_icon_id,
            selected_executable,
            appimage_mode: default_appimage_mode,
            launch_arguments_text: String::new(),
            environment_variables: Vec::new(),
            categories_text: derived_meta.categories.clone(),
            startup_wm_class: derived_meta.startup_wm_class.clone(),
            mime_types_text: filtered_mime.accepted.join("; "),
            run_in_terminal: derived_meta.run_in_terminal,
            cli_symlink_enabled: defaults.expose_in_path,
            cli_symlink_name: default_cli_slug(&derived_meta.name),
            install_apparmor_profile: false,
            notice_message,
        },
        existing_preset: None,
        blocked_mime_types: filtered_mime.blocked,
        host_apparmor_abi: detect_host_apparmor_support(),
        owner_uid: current_effective_uid(),
        apps_dir: canonicalize_existing_prefix(&paths.apps_dir)
            .unwrap_or_else(|| paths.apps_dir.clone()),
        existing_app_ids: Vec::new(),
        detected_chromium_sandbox,
        chrome_sandbox_relpath: discovered.chrome_sandbox_relpath,
        sandbox_sibling_elf_relpath: discovered.sandbox_sibling_elf_relpath,
        existing_apparmor_profile: None,
        default_source_action,
        cli_bin_dir_display,
    }
}

fn discover_package(
    source_path: &Path,
    metadata: &fs::Metadata,
    staging_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<DiscoveredPackage, LooseleafError> {
    let icon_cache_dir = staging_dir.join("icons");

    if metadata.is_dir() {
        on_progress("Scanning application directory…");
        let scan = scan_directory_tree(source_path, &icon_cache_dir, cancel)?;
        let sandbox_sibling_elf_relpath = scan
            .chrome_sandbox_relpath
            .as_deref()
            .and_then(|rel| find_sandbox_sibling_elf(&scan.executables, rel));
        return Ok(DiscoveredPackage {
            package_kind: InstallPackageKind::Directory,
            source_size_bytes: Some(compute_dir_size_bytes(source_path)),
            browse_root: source_path.to_path_buf(),
            unwrapped_dir_name: None,
            raw_executables: scan.executables,
            raw_icons: scan.icons,
            desktop_entries: scan.desktop_entries,
            electron_metadata: scan.electron_metadata,
            supports_unpacked_mode: false,
            notice_message: None,
            single_file_kind: None,
            chrome_sandbox_relpath: scan.chrome_sandbox_relpath,
            sandbox_sibling_elf_relpath,
        });
    }

    if ArchiveFormat::from_path(source_path).is_some() {
        on_progress("Extracting archive to staging…");
        let staged = extract_archive_to_staging(source_path, staging_dir, cancel, on_progress)?;

        on_progress("Scanning extracted files and icons…");
        let scan = scan_directory_tree(&staged.payload_dir, &icon_cache_dir, cancel)?;
        let size = compute_dir_size_bytes(&staged.payload_dir);
        let sandbox_sibling_elf_relpath = scan
            .chrome_sandbox_relpath
            .as_deref()
            .and_then(|rel| find_sandbox_sibling_elf(&scan.executables, rel));

        return Ok(DiscoveredPackage {
            package_kind: InstallPackageKind::Archive,
            source_size_bytes: (size > 0).then_some(size),
            browse_root: staged.payload_dir,
            unwrapped_dir_name: staged.unwrapped_dir_name,
            raw_executables: scan.executables,
            raw_icons: scan.icons,
            desktop_entries: scan.desktop_entries,
            electron_metadata: scan.electron_metadata,
            supports_unpacked_mode: false,
            notice_message: None,
            single_file_kind: None,
            chrome_sandbox_relpath: scan.chrome_sandbox_relpath,
            sandbox_sibling_elf_relpath,
        });
    }

    let browse_root = source_path
        .parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);

    let appimage_kind = detect_appimage_kind(source_path)?;
    let has_appimage_ext = path_display_name(source_path)
        .to_ascii_lowercase()
        .ends_with(".appimage");

    if appimage_kind != DetectedAppImageKind::NotAppImage || has_appimage_ext {
        on_progress("Inspecting AppImage metadata…");
        let inspected = inspect_appimage(source_path, appimage_kind, &icon_cache_dir, cancel)?;
        return Ok(DiscoveredPackage {
            package_kind: InstallPackageKind::AppImage,
            source_size_bytes: Some(metadata.len()),
            browse_root,
            unwrapped_dir_name: None,
            raw_executables: Vec::new(),
            raw_icons: inspected.icons,
            desktop_entries: inspected.desktop_entries,
            electron_metadata: None,
            supports_unpacked_mode: !inspected.is_type1_legacy,
            notice_message: inspected.notice,
            single_file_kind: None,
            chrome_sandbox_relpath: inspected.chrome_sandbox_relpath,
            sandbox_sibling_elf_relpath: inspected.sandbox_sibling_elf_relpath,
        });
    }

    on_progress("Inspecting executable…");
    let kind = inspect_standalone_file(source_path)?;
    Ok(DiscoveredPackage {
        package_kind: InstallPackageKind::StandaloneBinary,
        source_size_bytes: Some(metadata.len()),
        browse_root,
        unwrapped_dir_name: None,
        raw_executables: Vec::new(),
        raw_icons: Vec::new(),
        desktop_entries: Vec::new(),
        electron_metadata: None,
        supports_unpacked_mode: false,
        notice_message: None,
        single_file_kind: Some(kind),
        chrome_sandbox_relpath: None,
        sandbox_sibling_elf_relpath: None,
    })
}

pub(crate) fn build_executable_candidates(
    package_kind: InstallPackageKind,
    source_display_name: &str,
    raw_executables: &[RawExecutableCandidate],
    single_file_kind: Option<StandaloneFileKind>,
    hints: &PackageHints,
) -> Vec<ExecutableCandidate> {
    match package_kind {
        InstallPackageKind::Directory | InstallPackageKind::Archive => {
            rank_executable_candidates(raw_executables, hints)
                .into_iter()
                .map(|ranked| {
                    let badge = match ranked.kind {
                        DiscoveredExecutableKind::ElfBinary => "ELF",
                        DiscoveredExecutableKind::Script => "Script",
                    };
                    ExecutableCandidate {
                        display_label: format!("{} ({badge})", ranked.relative_path),
                        relative_path: ranked.relative_path,
                        is_script: ranked.kind == DiscoveredExecutableKind::Script,
                    }
                })
                .collect()
        }
        InstallPackageKind::AppImage => vec![ExecutableCandidate {
            relative_path: source_display_name.to_owned(),
            display_label: format!("{source_display_name} (AppImage)"),
            is_script: false,
        }],
        InstallPackageKind::StandaloneBinary => {
            let is_script = single_file_kind == Some(StandaloneFileKind::ShebangScript);
            let badge = if is_script { "Script" } else { "ELF" };
            vec![ExecutableCandidate {
                relative_path: source_display_name.to_owned(),
                display_label: format!("{source_display_name} ({badge})"),
                is_script,
            }]
        }
    }
}

pub(crate) fn build_icon_candidates(
    raw_icons: &[RawIconCandidate],
    hints: &PackageHints,
) -> (Vec<IconCandidate>, String) {
    let mut icon_candidates: Vec<IconCandidate> = rank_icon_candidates(raw_icons, hints)
        .into_iter()
        .enumerate()
        .map(|(index, ranked)| IconCandidate {
            id: format!("discovered-{index}"),
            source: IconSource::File(ranked.source_path),
            caption: ranked.badge,
        })
        .collect();

    let fallback_icon_id = FALLBACK_ICON_ID.to_owned();
    let selected_icon_id = icon_candidates
        .first()
        .map_or_else(|| fallback_icon_id.clone(), |first| first.id.clone());

    icon_candidates.push(IconCandidate {
        id: fallback_icon_id,
        source: IconSource::GenericFallback,
        caption: "Default".to_owned(),
    });

    (icon_candidates, selected_icon_id)
}

fn apply_existing_match_to_draft(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
    origin: UpdateTargetOrigin,
    extra_notice: Option<String>,
    draft: &mut InstallInspectionDraft,
) {
    let mut selected_icon_id = draft.detected_preset.selected_icon_id.clone();
    if let Some(icon_file_name) = &manifest.desktop.icon_file_name
        && let Some(existing_icon_path) = resolve_managed_icon_path(paths, icon_file_name)
    {
        draft.icon_candidates.insert(
            0,
            IconCandidate {
                id: EXISTING_ICON_ID.to_owned(),
                source: IconSource::File(existing_icon_path),
                caption: "Current".to_owned(),
            },
        );
        EXISTING_ICON_ID.clone_into(&mut selected_icon_id);
    }

    let (selected_executable, exec_notice) = resolve_existing_executable(manifest, draft);

    let notice_message = match (extra_notice, exec_notice) {
        (Some(extra), Some(exec)) => Some(format!("{extra} {exec}")),
        (Some(extra), None) => Some(extra),
        (None, Some(exec)) => Some(exec),
        (None, None) => None,
    };

    let appimage_mode = if manifest.package_kind == ManifestPackageKind::AppImageUnpacked
        && draft.supports_unpacked_mode
    {
        AppImagePayloadMode::Unpacked
    } else {
        AppImagePayloadMode::SingleFile
    };

    let environment_variables = manifest
        .launch
        .env
        .iter()
        .map(|(key, value)| EnvironmentVariableEntry {
            key: key.clone(),
            value: value.clone(),
        })
        .collect();

    let (cli_symlink_enabled, cli_symlink_name) = match &manifest.desktop.cli_symlink_name {
        Some(cmd) if !cmd.is_empty() => (true, cmd.clone()),
        _ => (false, default_cli_slug(&manifest.name)),
    };

    let saved_mime_types: Vec<String> = manifest
        .desktop
        .mime_types
        .iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| is_valid_mime_type(item))
        .collect();

    draft.existing_apparmor_profile = inspect_existing_apparmor_profile(paths, manifest);
    draft.existing_match = Some(ExistingAppMatch {
        app_id: manifest.app_id.clone(),
        display_name: manifest.name.clone(),
        origin,
    });
    draft.existing_preset = Some(InstallFormPreset {
        app_name: manifest.name.clone(),
        comment: manifest.desktop.comment.clone().unwrap_or_default(),
        selected_icon_id,
        selected_executable,
        appimage_mode,
        launch_arguments_text: format_launch_arguments(&manifest.launch.arguments),
        environment_variables,
        categories_text: manifest.desktop.categories.join(";"),
        startup_wm_class: manifest
            .desktop
            .startup_wm_class
            .clone()
            .unwrap_or_default(),
        mime_types_text: saved_mime_types.join("; "),
        run_in_terminal: manifest.launch.terminal,
        cli_symlink_enabled,
        cli_symlink_name,
        install_apparmor_profile: false,
        notice_message,
    });
}

fn resolve_existing_executable(
    manifest: &AppManifest,
    draft: &mut InstallInspectionDraft,
) -> (Option<String>, Option<String>) {
    if !draft.package_kind.shows_executable_selector() {
        return (draft.detected_preset.selected_executable.clone(), None);
    }

    let saved_rel = manifest
        .launch
        .executable_relpath
        .strip_prefix("payload/")
        .unwrap_or(&manifest.launch.executable_relpath);
    let safe_saved = sanitize_archive_relpath(Path::new(saved_rel)).ok();

    if let Some(rel) = safe_saved
        && draft.browse_root.join(&rel).is_file()
    {
        let rel_str = rel.to_string_lossy().into_owned();
        if !draft
            .executable_candidates
            .iter()
            .any(|item| item.relative_path == rel_str)
        {
            let is_script = file_starts_with_shebang(&draft.browse_root.join(&rel));
            draft.executable_candidates.push(ExecutableCandidate {
                relative_path: rel_str.clone(),
                display_label: format!("{rel_str} (Saved)"),
                is_script,
            });
        }
        return (Some(rel_str), None);
    }

    let notice = format!(
        "Previous executable “{saved_rel}” was not found in this release. Verify the new target."
    );
    (
        draft.detected_preset.selected_executable.clone(),
        Some(notice),
    )
}

fn inspect_existing_apparmor_profile(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Option<ExistingAppArmorDiskProfile> {
    let app_id = AppId::parse(&manifest.app_id).ok()?;
    let owner_uid = current_effective_uid();
    let app_dir = paths.app_dir(&app_id);
    let expected_rel = manifest
        .apparmor
        .as_ref()
        .map_or(manifest.launch.executable_relpath.as_str(), |cfg| {
            cfg.target_executable_relpath.as_str()
        });
    let safe_rel = sanitize_archive_relpath(Path::new(expected_rel)).ok()?;
    let canon_app_dir = fs::canonicalize(&app_dir).ok()?;
    let expected_abs = fs::canonicalize(app_dir.join(safe_rel))
        .ok()
        .filter(|resolved| resolved.starts_with(&canon_app_dir))
        .unwrap_or_else(|| canon_app_dir.join(expected_rel));

    let disk_state = inspect_installed_profile_state(&app_id, owner_uid, &expected_abs);
    match disk_state {
        crate::core::apparmor::AppArmorManagedState::NotInstalled => None,
        crate::core::apparmor::AppArmorManagedState::InstalledCurrent => {
            Some(ExistingAppArmorDiskProfile::LooseleafOwned {
                target_abs_path: Some(expected_abs.to_string_lossy().into_owned()),
            })
        }
        crate::core::apparmor::AppArmorManagedState::InstalledStale { current_target } => {
            Some(ExistingAppArmorDiskProfile::LooseleafOwned {
                target_abs_path: (!current_target.is_empty()).then_some(current_target),
            })
        }
        crate::core::apparmor::AppArmorManagedState::UnownedConflict => {
            Some(ExistingAppArmorDiskProfile::UnownedConflict)
        }
    }
}
