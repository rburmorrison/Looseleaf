use std::fs;
use std::path::{Path, PathBuf};

use crate::LooseleafError;
use crate::core::heuristics::{
    DiscoveredExecutableKind, PackageHints, RawExecutableCandidate, RawIconCandidate,
    default_cli_slug, derive_cli_slug, derive_display_name, derive_package_metadata,
    path_display_name, rank_executable_candidates, rank_icon_candidates, select_best_desktop_entry,
};
use crate::core::safety::sanitize_archive_relpath;
use crate::core::types::{
    AppManifest, ElectronPackageMetadata, EmbeddedDesktopMetadata, ManifestPackageKind,
};
use crate::core::update_match::{UpdateMatchQuery, find_existing_app_match};
use crate::extract::CancelToken;
use crate::extract::appimage::{DetectedAppImageKind, detect_appimage_kind, inspect_appimage};
use crate::extract::archive::{ArchiveFormat, extract_archive_to_staging};
use crate::extract::scanner::{StandaloneFileKind, inspect_standalone_file, scan_directory_tree};
use crate::platform::fs_ops::{compute_dir_size_bytes, remove_any_path};
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::{create_staging_dir, load_all_manifests};
use crate::ui::install_model::{
    AppImagePayloadMode, EXISTING_ICON_ID, EnvironmentVariableEntry, ExecutableCandidate,
    ExistingAppMatch, FALLBACK_ICON_ID, IconCandidate, IconSource, InstallFormPreset,
    InstallInspectionDraft, InstallPackageKind, format_launch_arguments,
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

struct StagingCleanupGuard {
    staging_dir: PathBuf,
    armed: bool,
}

impl StagingCleanupGuard {
    const fn new(staging_dir: PathBuf) -> Self {
        Self {
            staging_dir,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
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
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let metadata = fs::metadata(source_path)?;
    let source_display_name = path_display_name(source_path);
    let staging_dir = create_staging_dir(paths)?;
    let mut cleanup_guard = StagingCleanupGuard::new(staging_dir.clone());

    let discovered = discover_package(source_path, &metadata, &staging_dir, cancel, on_progress)?;
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let best_desktop = select_best_desktop_entry(&discovered.desktop_entries);
    let derived_meta = derive_package_metadata(
        best_desktop,
        discovered.electron_metadata.as_ref(),
        &source_display_name,
        discovered.unwrapped_dir_name.as_deref(),
    );
    let derived_slug = derive_cli_slug(&derived_meta.name);

    let hints = PackageHints {
        source_stem: derive_display_name(&source_display_name),
        unwrapped_dir_name: discovered.unwrapped_dir_name,
        derived_slug: derived_slug.clone(),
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
        &source_display_name,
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

    let mut draft = InstallInspectionDraft {
        source_path: source_path.to_path_buf(),
        source_display_name,
        source_size_bytes: discovered.source_size_bytes,
        package_kind: discovered.package_kind,
        browse_root: discovered.browse_root,
        supports_unpacked_mode: discovered.supports_unpacked_mode,
        comment: derived_meta.comment,
        executable_candidates,
        icon_candidates,
        existing_match: None,
        detected_preset: InstallFormPreset {
            app_name: derived_meta.name.clone(),
            selected_icon_id,
            selected_executable,
            appimage_mode: AppImagePayloadMode::SingleFile,
            launch_arguments_text: String::new(),
            environment_variables: Vec::new(),
            categories_text: derived_meta.categories,
            startup_wm_class: derived_meta.startup_wm_class.clone(),
            run_in_terminal: derived_meta.run_in_terminal,
            cli_symlink_enabled: true,
            cli_symlink_name: default_cli_slug(&derived_meta.name),
            notice_message,
        },
        existing_preset: None,
        mime_types: derived_meta.mime_types,
    };

    let installed_manifests = load_all_manifests(paths);
    let match_query = UpdateMatchQuery {
        derived_slug,
        desktop_id_stem: derived_meta.desktop_id_stem,
        startup_wm_class: (!derived_meta.startup_wm_class.is_empty())
            .then_some(derived_meta.startup_wm_class),
    };
    let existing_manifest = find_existing_app_match(&match_query, &installed_manifests).cloned();
    if let Some(manifest) = &existing_manifest {
        apply_existing_match_to_draft(paths, manifest, &mut draft);
    }

    cleanup_guard.disarm();
    Ok(StagedInspection {
        draft,
        staging_dir,
        existing_manifest,
    })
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
        });
    }

    if ArchiveFormat::from_path(source_path).is_some() {
        on_progress("Extracting archive to staging…");
        let staged = extract_archive_to_staging(source_path, staging_dir, cancel, on_progress)?;

        on_progress("Scanning extracted files and icons…");
        let scan = scan_directory_tree(&staged.payload_dir, &icon_cache_dir, cancel)?;
        let size = compute_dir_size_bytes(&staged.payload_dir);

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
    })
}

fn build_executable_candidates(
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
                    }
                })
                .collect()
        }
        InstallPackageKind::AppImage => vec![ExecutableCandidate {
            relative_path: source_display_name.to_owned(),
            display_label: format!("{source_display_name} (AppImage)"),
        }],
        InstallPackageKind::StandaloneBinary => {
            let badge = match single_file_kind {
                Some(StandaloneFileKind::ShebangScript) => "Script",
                Some(StandaloneFileKind::ElfExecutable) | None => "ELF",
            };
            vec![ExecutableCandidate {
                relative_path: source_display_name.to_owned(),
                display_label: format!("{source_display_name} ({badge})"),
            }]
        }
    }
}

fn build_icon_candidates(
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
    draft: &mut InstallInspectionDraft,
) {
    let mut selected_icon_id = draft.detected_preset.selected_icon_id.clone();
    if let Some(icon_file_name) = &manifest.desktop.icon_file_name {
        let existing_icon_path = paths.icons_dir.join(icon_file_name);
        if existing_icon_path.is_file() {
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
    }

    let mut notice_message = None;
    let selected_executable = if draft.package_kind.shows_executable_selector() {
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
                draft.executable_candidates.push(ExecutableCandidate {
                    relative_path: rel_str.clone(),
                    display_label: format!("{rel_str} (Saved)"),
                });
            }
            Some(rel_str)
        } else {
            notice_message = Some(format!(
                "Previous executable “{saved_rel}” was not found in this release; verify the new target."
            ));
            draft.detected_preset.selected_executable.clone()
        }
    } else {
        draft.detected_preset.selected_executable.clone()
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

    draft.existing_match = Some(ExistingAppMatch {
        app_id: manifest.app_id.clone(),
        display_name: manifest.name.clone(),
    });
    draft.existing_preset = Some(InstallFormPreset {
        app_name: manifest.name.clone(),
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
        run_in_terminal: manifest.launch.terminal,
        cli_symlink_enabled,
        cli_symlink_name,
        notice_message,
    });
}
