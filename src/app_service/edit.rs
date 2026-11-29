use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::LooseleafError;
use crate::app_service::apparmor::{inspect_installed_app_apparmor, resolve_contained_app_path};
use crate::app_service::inspect::{
    StagingCleanupGuard, build_executable_candidates, build_icon_candidates,
};
use crate::app_service::install::{
    current_utc_timestamp, install_or_clear_icon, resolve_payload_executable, snapshot_icon_source,
    write_desktop_entry_for_manifest,
};
use crate::core::apparmor::AppArmorManagedState;
use crate::core::desktop_entry::is_valid_mime_type;
use crate::core::heuristics::{
    PackageHints, default_cli_slug, derive_cli_slug, derive_display_name, select_best_desktop_entry,
};
use crate::core::preferences::format_display_path;
use crate::core::safety::sanitize_archive_relpath;
use crate::core::types::{AppId, AppManifest, ManifestPackageKind};
use crate::extract::CancelToken;
use crate::extract::appimage::{DetectedAppImageKind, detect_appimage_kind, inspect_appimage};
use crate::extract::scanner::{file_starts_with_shebang, scan_directory_tree};
use crate::platform::cli::{
    ensure_cli_target_available, install_cli_exposure, remove_cli_exposure_if_owned,
};
use crate::platform::desktop::{
    list_app_icon_paths, refresh_desktop_database_best_effort, remove_app_icons,
    resolve_managed_icon_path,
};
use crate::platform::fs_ops::{ensure_executable_mode, remove_any_path};
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::{
    MANIFEST_FILE_NAME, create_staging_dir, load_all_manifests, write_manifest_atomic,
};
use crate::ui::install_model::{
    AppImagePayloadMode, EXISTING_ICON_ID, EditAppRequest, EditAppTarget, EditInspectionDraft,
    EnvironmentVariableEntry, ExecutableCandidate, FALLBACK_ICON_ID, IconCandidate, IconSource,
    InstallFormPreset, InstallPackageKind, format_launch_arguments,
};

/// Completed edit inspection result holding the UI draft, staging directory, and manifest snapshot.
#[derive(Debug)]
pub struct StagedEditInspection {
    /// Draft payload used to populate `LooseleafInstallDialog` in edit mode.
    pub draft: EditInspectionDraft,
    /// Ephemeral staging directory holding any cached icon previews extracted during inspection.
    pub staging_dir: PathBuf,
    /// Installed application manifest captured at inspection time.
    pub existing_manifest: AppManifest,
}

/// Summary returned after saving in-place application edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOutcome {
    /// Immutable Looseleaf application identifier slug.
    pub app_id: String,
    /// Final saved display name.
    pub app_name: String,
    /// Optional post-save advisory notice (for example, when an existing `AppArmor` profile became stale).
    pub warning: Option<String>,
}

struct DiscoveredInstalledAssets {
    browse_root: PathBuf,
    executable_candidates: Vec<ExecutableCandidate>,
    selected_executable: Option<String>,
    saved_executable_missing: bool,
    icon_candidates: Vec<IconCandidate>,
    notice_message: Option<String>,
}

struct EditTransaction<'a> {
    paths: &'a LooseleafPaths,
    app_id: &'a AppId,
    app_dir: PathBuf,
    staging_dir: &'a Path,
    backup_meta_dir: PathBuf,
    existing_manifest: &'a AppManifest,
    committed: bool,
    metadata_touched: bool,
    backed_up_manifest: Option<PathBuf>,
    backed_up_icons: Vec<PathBuf>,
    backed_up_desktop: Option<(String, PathBuf)>,
    new_cli_command: Option<String>,
    modified_or_removed_prev_cli: Option<String>,
}

impl<'a> EditTransaction<'a> {
    fn new(
        paths: &'a LooseleafPaths,
        app_id: &'a AppId,
        app_dir: PathBuf,
        staging_dir: &'a Path,
        existing_manifest: &'a AppManifest,
    ) -> Self {
        Self {
            paths,
            app_id,
            app_dir,
            staging_dir,
            backup_meta_dir: staging_dir.join("backup_meta"),
            existing_manifest,
            committed: false,
            metadata_touched: false,
            backed_up_manifest: None,
            backed_up_icons: Vec::new(),
            backed_up_desktop: None,
            new_cli_command: None,
            modified_or_removed_prev_cli: None,
        }
    }

    fn backup_existing_files(&mut self) -> Result<(), LooseleafError> {
        fs::create_dir_all(&self.backup_meta_dir)?;

        let manifest_path = self.app_dir.join(MANIFEST_FILE_NAME);
        if manifest_path.is_file() {
            let backup_manifest = self.backup_meta_dir.join(MANIFEST_FILE_NAME);
            fs::copy(&manifest_path, &backup_manifest)?;
            self.backed_up_manifest = Some(backup_manifest);
        }

        for icon_path in list_app_icon_paths(self.paths, self.app_id) {
            if let Some(name) = icon_path.file_name() {
                let backup_path = self.backup_meta_dir.join(name);
                fs::copy(&icon_path, &backup_path)?;
                self.backed_up_icons.push(backup_path);
            }
        }

        let desktop_name = LooseleafPaths::desktop_file_name(self.app_id);
        let desktop_path = self.paths.applications_dir.join(&desktop_name);
        if desktop_path.is_file() {
            let backup_desktop = self.backup_meta_dir.join(&desktop_name);
            fs::copy(&desktop_path, &backup_desktop)?;
            self.backed_up_desktop = Some((desktop_name, backup_desktop));
        }

        Ok(())
    }

    fn finish(mut self) {
        self.committed = true;
        let _ = remove_any_path(self.staging_dir);
    }
}

impl Drop for EditTransaction<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }

        if self.metadata_touched {
            if let Some(backup_manifest) = &self.backed_up_manifest {
                let _ = fs::copy(backup_manifest, self.app_dir.join(MANIFEST_FILE_NAME));
            }

            remove_app_icons(self.paths, self.app_id);
            for icon_backup in &self.backed_up_icons {
                if let Some(name) = icon_backup.file_name() {
                    let _ = fs::copy(icon_backup, self.paths.icons_dir.join(name));
                }
            }

            if let Some((desktop_name, backup_desktop)) = &self.backed_up_desktop {
                let _ = fs::copy(
                    backup_desktop,
                    self.paths.applications_dir.join(desktop_name),
                );
            }
        }

        if let Some(cmd) = &self.new_cli_command {
            let _ = remove_cli_exposure_if_owned(self.paths, self.app_id, cmd);
        }

        if let Some(prev_cmd) = &self.modified_or_removed_prev_cli {
            let prev_exec = self
                .app_dir
                .join(&self.existing_manifest.launch.executable_relpath);
            let _ = install_cli_exposure(
                self.paths,
                self.app_id,
                prev_cmd,
                &prev_exec,
                &self.existing_manifest.launch,
            );
        }

        let _ = remove_any_path(self.staging_dir);
    }
}

/// Inspects an already-installed Looseleaf application and builds an [`EditInspectionDraft`]
/// pre-populated with its saved settings plus any discovered bundled icons and executables.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `app_id` is invalid or missing, payload inspection fails,
/// or inspection is cancelled.
pub fn inspect_installed_app_for_edit(
    paths: &LooseleafPaths,
    app_id: &str,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedEditInspection, LooseleafError> {
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let parsed_id = AppId::parse(app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let manifest = load_all_manifests(paths)
        .into_iter()
        .find(|item| item.app_id == parsed_id.as_str())
        .ok_or_else(|| {
            LooseleafError::Message(format!(
                "Installed application “{app_id}” is no longer available."
            ))
        })?;

    let app_dir = paths.app_dir(&parsed_id);
    if !app_dir.is_dir() {
        return Err(LooseleafError::Message(format!(
            "Installed folder for “{}” could not be found.",
            manifest.name
        )));
    }

    let staging_dir = create_staging_dir(paths)?;
    let mut cleanup_guard = StagingCleanupGuard::new(staging_dir.clone());
    let icon_cache_dir = staging_dir.join("icons");

    let mut discovered =
        discover_installed_assets(&app_dir, &manifest, &icon_cache_dir, cancel, on_progress)?;
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    let selected_icon_id = if let Some(icon_file_name) = &manifest.desktop.icon_file_name
        && let Some(existing_icon_path) = resolve_managed_icon_path(paths, icon_file_name)
    {
        discovered.icon_candidates.insert(
            0,
            IconCandidate {
                id: EXISTING_ICON_ID.to_owned(),
                source: IconSource::File(existing_icon_path),
                caption: "Current".to_owned(),
            },
        );
        EXISTING_ICON_ID.to_owned()
    } else {
        FALLBACK_ICON_ID.to_owned()
    };

    let initial_preset = build_edit_preset(
        &manifest,
        selected_icon_id,
        discovered.selected_executable,
        discovered.notice_message,
    );

    let draft = EditInspectionDraft {
        target: EditAppTarget {
            app_id: manifest.app_id.clone(),
            package_kind: manifest.package_kind,
        },
        installed_size_bytes: manifest.size_bytes,
        browse_root: discovered.browse_root,
        executable_candidates: discovered.executable_candidates,
        icon_candidates: discovered.icon_candidates,
        initial_preset,
        saved_executable_missing: discovered.saved_executable_missing,
        cli_bin_dir_display: format_display_path(
            &paths.cli_bin_dir,
            LooseleafPaths::home_dir().as_deref(),
        ),
    };

    cleanup_guard.disarm();
    Ok(StagedEditInspection {
        draft,
        staging_dir,
        existing_manifest: manifest,
    })
}

/// Persists an [`EditAppRequest`] atomically across the manifest, managed icon, desktop entry,
/// and `~/.local/bin` command exposure without modifying the installed payload.
///
/// # Errors
///
/// Returns [`LooseleafError`] if validation fails, the CLI target conflicts with another entry,
/// the selected executable or icon is invalid, or an atomic write fails.
pub fn execute_edit(
    paths: &LooseleafPaths,
    request: &EditAppRequest,
    staging_dir: &Path,
    existing_manifest: &AppManifest,
) -> Result<EditOutcome, LooseleafError> {
    let app_id = AppId::parse(&request.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let app_dir = paths.app_dir(&app_id);
    if !app_dir.is_dir() {
        return Err(LooseleafError::Message(format!(
            "Installed folder for “{}” could not be found.",
            existing_manifest.name
        )));
    }

    let mut tx = EditTransaction::new(
        paths,
        &app_id,
        app_dir.clone(),
        staging_dir,
        existing_manifest,
    );

    if let Some(command_name) = &request.cli_symlink_name {
        ensure_cli_target_available(paths, Some(app_id.as_str()), command_name)?;
    }

    let final_executable_relpath = resolve_edited_executable(
        &app_dir,
        existing_manifest,
        request.executable_override.as_deref(),
    )?;

    fs::create_dir_all(staging_dir)?;
    let staged_icon_path = snapshot_icon_source(
        paths,
        &request.selected_icon,
        staging_dir,
        Some(existing_manifest),
    )?;

    let executable_changed =
        final_executable_relpath != existing_manifest.launch.executable_relpath;

    tx.backup_existing_files()?;
    tx.metadata_touched = true;

    let icon_file_name = install_or_clear_icon(
        paths,
        &app_id,
        staged_icon_path.as_deref(),
        Some(existing_manifest),
    )?;

    let updated_manifest = build_updated_manifest(
        existing_manifest,
        request,
        final_executable_relpath,
        icon_file_name,
    );

    write_manifest_atomic(&app_dir, &updated_manifest)?;
    write_desktop_entry_for_manifest(paths, &app_id, &app_dir, &updated_manifest)?;
    commit_edited_cli_exposure(&mut tx, &updated_manifest)?;

    tx.finish();
    refresh_desktop_database_best_effort(paths);

    let warning = check_stale_apparmor_warning(paths, &updated_manifest, executable_changed);

    Ok(EditOutcome {
        app_id: updated_manifest.app_id,
        app_name: updated_manifest.name,
        warning,
    })
}

fn discover_installed_assets(
    app_dir: &Path,
    manifest: &AppManifest,
    icon_cache_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<DiscoveredInstalledAssets, LooseleafError> {
    match manifest.package_kind {
        ManifestPackageKind::Directory | ManifestPackageKind::AppImageUnpacked => {
            let payload_dir = app_dir.join("payload");
            if !payload_dir.is_dir() {
                return Err(LooseleafError::Message(format!(
                    "Installed payload folder for “{}” is missing.",
                    manifest.name
                )));
            }

            on_progress("Scanning installed application…");
            let scan = scan_directory_tree(&payload_dir, icon_cache_dir, cancel)?;
            let best_desktop = select_best_desktop_entry(&scan.desktop_entries);
            let hints = PackageHints {
                source_stem: derive_display_name(&manifest.source_origin_name),
                unwrapped_dir_name: None,
                derived_slug: derive_cli_slug(&manifest.name),
                desktop_exec_basename: best_desktop.and_then(|d| d.exec_basename.clone()),
                desktop_icon_name: best_desktop.and_then(|d| d.icon.clone()),
                electron_name: scan.electron_metadata.as_ref().and_then(|e| e.name.clone()),
                electron_product_name: scan
                    .electron_metadata
                    .as_ref()
                    .and_then(|e| e.product_name.clone()),
            };

            let mut executable_candidates = build_executable_candidates(
                InstallPackageKind::Directory,
                &manifest.source_origin_name,
                &scan.executables,
                None,
                &hints,
            );
            let (selected_executable, saved_executable_missing, notice_message) =
                resolve_saved_payload_executable(
                    app_dir,
                    &manifest.launch.executable_relpath,
                    &mut executable_candidates,
                );
            let (icon_candidates, _) = build_icon_candidates(&scan.icons, &hints);

            Ok(DiscoveredInstalledAssets {
                browse_root: payload_dir,
                executable_candidates,
                selected_executable,
                saved_executable_missing,
                icon_candidates,
                notice_message,
            })
        }
        ManifestPackageKind::AppImage => {
            let mut raw_icons = Vec::new();
            let mut desktop_entries = Vec::new();

            if let Ok(exec_abs) =
                resolve_contained_app_path(app_dir, &manifest.launch.executable_relpath)
                && exec_abs.is_file()
            {
                on_progress("Inspecting AppImage icons…");
                if let Ok(detected @ DetectedAppImageKind::Type2 { .. }) =
                    detect_appimage_kind(&exec_abs)
                    && let Ok(inspected) =
                        inspect_appimage(&exec_abs, detected, icon_cache_dir, cancel)
                {
                    raw_icons = inspected.icons;
                    desktop_entries = inspected.desktop_entries;
                }
            }

            let best_desktop = select_best_desktop_entry(&desktop_entries);
            let hints = PackageHints {
                source_stem: derive_display_name(&manifest.source_origin_name),
                unwrapped_dir_name: None,
                derived_slug: derive_cli_slug(&manifest.name),
                desktop_exec_basename: best_desktop.and_then(|d| d.exec_basename.clone()),
                desktop_icon_name: best_desktop.and_then(|d| d.icon.clone()),
                electron_name: None,
                electron_product_name: None,
            };
            let (icon_candidates, _) = build_icon_candidates(&raw_icons, &hints);

            Ok(DiscoveredInstalledAssets {
                browse_root: app_dir.to_path_buf(),
                executable_candidates: Vec::new(),
                selected_executable: None,
                saved_executable_missing: false,
                icon_candidates,
                notice_message: None,
            })
        }
        ManifestPackageKind::Binary => {
            let icon_candidates = vec![IconCandidate {
                id: FALLBACK_ICON_ID.to_owned(),
                source: IconSource::GenericFallback,
                caption: "Default".to_owned(),
            }];

            Ok(DiscoveredInstalledAssets {
                browse_root: app_dir.join("payload"),
                executable_candidates: Vec::new(),
                selected_executable: None,
                saved_executable_missing: false,
                icon_candidates,
                notice_message: None,
            })
        }
    }
}

fn resolve_saved_payload_executable(
    app_dir: &Path,
    saved_executable_relpath: &str,
    candidates: &mut Vec<ExecutableCandidate>,
) -> (Option<String>, bool, Option<String>) {
    let saved_rel = saved_executable_relpath
        .strip_prefix("payload/")
        .unwrap_or(saved_executable_relpath);
    let safe_saved = sanitize_archive_relpath(Path::new(saved_rel)).ok();
    let contained = resolve_contained_app_path(app_dir, saved_executable_relpath)
        .ok()
        .filter(|path| path.is_file());

    if let (Some(rel), Some(resolved_abs)) = (safe_saved, contained) {
        let rel_str = rel.to_string_lossy().into_owned();
        if !candidates
            .iter()
            .any(|candidate| candidate.relative_path == rel_str)
        {
            candidates.insert(
                0,
                ExecutableCandidate {
                    relative_path: rel_str.clone(),
                    display_label: format!("{rel_str} (Saved)"),
                    is_script: file_starts_with_shebang(&resolved_abs),
                },
            );
        }
        return (Some(rel_str), false, None);
    }

    let fallback = candidates
        .first()
        .map(|candidate| candidate.relative_path.clone());
    let notice = if fallback.is_some() {
        format!(
            "Current executable “{saved_rel}” was not found. Verify the replacement before saving."
        )
    } else {
        format!(
            "Current executable “{saved_rel}” was not found. Choose a valid executable before saving."
        )
    };
    (fallback, true, Some(notice))
}

fn build_edit_preset(
    manifest: &AppManifest,
    selected_icon_id: String,
    selected_executable: Option<String>,
    notice_message: Option<String>,
) -> InstallFormPreset {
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

    InstallFormPreset {
        app_name: manifest.name.clone(),
        comment: manifest.desktop.comment.clone().unwrap_or_default(),
        selected_icon_id,
        selected_executable,
        appimage_mode: AppImagePayloadMode::SingleFile,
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
    }
}

fn resolve_edited_executable(
    app_dir: &Path,
    existing_manifest: &AppManifest,
    executable_override: Option<&str>,
) -> Result<String, LooseleafError> {
    match existing_manifest.package_kind {
        ManifestPackageKind::Directory | ManifestPackageKind::AppImageUnpacked => {
            let payload_dir = app_dir.join("payload");
            let exec_rel =
                resolve_payload_executable(&payload_dir, &payload_dir, executable_override)?;
            ensure_executable_mode(&payload_dir.join(&exec_rel))?;
            Ok(format!("payload/{exec_rel}"))
        }
        ManifestPackageKind::AppImage | ManifestPackageKind::Binary => {
            Ok(existing_manifest.launch.executable_relpath.clone())
        }
    }
}

fn build_updated_manifest(
    existing_manifest: &AppManifest,
    request: &EditAppRequest,
    executable_relpath: String,
    icon_file_name: Option<String>,
) -> AppManifest {
    let mut env_map = BTreeMap::new();
    for entry in &request.environment_variables {
        env_map.insert(entry.key.clone(), entry.value.clone());
    }

    let comment_opt = {
        let trimmed = request.comment.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };

    let mut updated = existing_manifest.clone();
    updated.name.clone_from(&request.app_name);
    updated.updated_at = current_utc_timestamp();
    updated.launch.executable_relpath = executable_relpath;
    updated
        .launch
        .arguments
        .clone_from(&request.launch_arguments);
    updated.launch.terminal = request.run_in_terminal;
    updated.launch.env = env_map;
    updated.desktop.icon_file_name = icon_file_name;
    updated.desktop.comment = comment_opt;
    updated.desktop.categories.clone_from(&request.categories);
    updated
        .desktop
        .startup_wm_class
        .clone_from(&request.startup_wm_class);
    updated.desktop.mime_types.clone_from(&request.mime_types);
    updated
        .desktop
        .cli_symlink_name
        .clone_from(&request.cli_symlink_name);
    updated
}

fn commit_edited_cli_exposure(
    tx: &mut EditTransaction<'_>,
    updated_manifest: &AppManifest,
) -> Result<(), LooseleafError> {
    let prev_cmd = tx
        .existing_manifest
        .desktop
        .cli_symlink_name
        .as_deref()
        .filter(|cmd| !cmd.is_empty());
    let new_cmd = updated_manifest
        .desktop
        .cli_symlink_name
        .as_deref()
        .filter(|cmd| !cmd.is_empty());
    let exec_abs = tx.app_dir.join(&updated_manifest.launch.executable_relpath);

    match (prev_cmd, new_cmd) {
        (None, None) => {}
        (None, Some(cmd)) => {
            install_cli_exposure(
                tx.paths,
                tx.app_id,
                cmd,
                &exec_abs,
                &updated_manifest.launch,
            )?;
            tx.new_cli_command = Some(cmd.to_owned());
        }
        (Some(old), None) => {
            remove_cli_exposure_if_owned(tx.paths, tx.app_id, old)?;
            tx.modified_or_removed_prev_cli = Some(old.to_owned());
        }
        (Some(old), Some(new)) if old == new => {
            install_cli_exposure(
                tx.paths,
                tx.app_id,
                new,
                &exec_abs,
                &updated_manifest.launch,
            )?;
            tx.modified_or_removed_prev_cli = Some(old.to_owned());
        }
        (Some(old), Some(new)) => {
            // Install the renamed command first so failures leave the previous command intact.
            install_cli_exposure(
                tx.paths,
                tx.app_id,
                new,
                &exec_abs,
                &updated_manifest.launch,
            )?;
            tx.new_cli_command = Some(new.to_owned());
            remove_cli_exposure_if_owned(tx.paths, tx.app_id, old)?;
            tx.modified_or_removed_prev_cli = Some(old.to_owned());
        }
    }

    Ok(())
}

fn check_stale_apparmor_warning(
    paths: &LooseleafPaths,
    updated_manifest: &AppManifest,
    executable_changed: bool,
) -> Option<String> {
    if !executable_changed {
        return None;
    }

    let summary = inspect_installed_app_apparmor(paths, updated_manifest);
    stale_apparmor_warning_for_state(&summary.state)
}

pub(crate) fn stale_apparmor_warning_for_state(state: &AppArmorManagedState) -> Option<String> {
    matches!(state, AppArmorManagedState::InstalledStale { .. }).then(|| {
        "Update the AppArmor profile in App Details to match the new executable.".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_apparmor_warning_only_fires_when_profile_is_stale() {
        assert!(stale_apparmor_warning_for_state(&AppArmorManagedState::NotInstalled).is_none());
        assert!(
            stale_apparmor_warning_for_state(&AppArmorManagedState::InstalledCurrent).is_none()
        );
        assert!(stale_apparmor_warning_for_state(&AppArmorManagedState::UnownedConflict).is_none());

        let warning = stale_apparmor_warning_for_state(&AppArmorManagedState::InstalledStale {
            current_target: "/old/path".to_owned(),
        })
        .expect("Stale profile should emit advisory warning");
        assert!(warning.contains("App Details"));
    }
}
