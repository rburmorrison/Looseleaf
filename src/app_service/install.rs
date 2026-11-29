use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use jiff::{Timestamp, Unit};

use crate::LooseleafError;
use crate::app_service::apparmor::resolve_contained_app_path;
use crate::core::apparmor::{AppArmorManagedState, profile_file_name};
use crate::core::desktop_entry::{DesktopEntrySpec, render_desktop_entry};
use crate::core::heuristics::{derive_cli_slug, path_display_name};
use crate::core::image_probe::IconFormat;
use crate::core::safety::sanitize_archive_relpath;
use crate::core::types::{
    AppArmorConfig, AppId, AppManifest, DesktopConfig, LaunchConfig, MANIFEST_SCHEMA_VERSION,
    ManifestPackageKind,
};
use crate::core::update_match::allocate_unique_app_id;
use crate::extract::appimage::unpack_type2_appimage;
use crate::extract::{CancelToken, verify_all_symlinks_contained};
use crate::platform::apparmor::{
    current_effective_uid, inspect_installed_profile_state, install_profile_via_pkexec,
};
use crate::platform::cli::{
    ensure_cli_target_available, install_cli_exposure, remove_cli_exposure_if_owned,
};
use crate::platform::desktop::{
    install_icon_file, list_app_icon_paths, refresh_desktop_database_best_effort, remove_app_icons,
    resolve_managed_icon_path, write_desktop_entry_atomic,
};
use crate::platform::fs_ops::{
    compute_dir_size_bytes, copy_recursive, ensure_executable_mode, move_path_or_copy_fallback,
    remove_any_path, sanitize_tree_permissions, trash_path,
};
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::{load_all_manifests, write_manifest_atomic};
use crate::ui::install_model::{
    IconSource, InstallPackageKind, InstallRequest, InstallTargetMode, SourceFileAction,
};

/// Progress update emitted while committing an installation or update.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallProgress {
    /// Human-readable status text shown in the Installing view.
    pub message: String,
    /// Optional deterministic progress fraction (`0.0..=1.0`).
    pub fraction: Option<f64>,
}

/// Summary returned after an installation or in-place update commits successfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// Final Looseleaf application identifier slug.
    pub app_id: String,
    /// Final application display name.
    pub app_name: String,
    /// Whether an existing application was updated in place.
    pub was_update: bool,
    /// Optional non-fatal post-install warning (e.g. if moving archive to Trash failed).
    pub warning: Option<String>,
}

struct StagedPayload {
    manifest_kind: ManifestPackageKind,
    executable_relpath: String,
    working_dir_relpath: String,
    moved_directory_source: Option<PathBuf>,
    remove_source_after_commit: bool,
}

struct ResolvedTarget {
    app_id: AppId,
    was_update: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CommitPhase {
    Preparing,
    MetadataUpdated,
    ExistingBackedUp,
    FinalPlaced,
    Committed,
}

struct CommitTransaction<'a> {
    paths: &'a LooseleafPaths,
    app_id: &'a AppId,
    staging_dir: &'a Path,
    commit_dir: PathBuf,
    final_app_dir: PathBuf,
    backup_app_dir: PathBuf,
    backup_meta_dir: PathBuf,
    moved_directory_source: Option<PathBuf>,
    phase: CommitPhase,
    backed_up_icons: Vec<PathBuf>,
    backed_up_desktop: Option<(String, PathBuf)>,
    new_cli_command: Option<String>,
    removed_prev_cli: Option<String>,
    previous_manifest: Option<&'a AppManifest>,
}

impl<'a> CommitTransaction<'a> {
    fn new(
        paths: &'a LooseleafPaths,
        app_id: &'a AppId,
        staging_dir: &'a Path,
        previous_manifest: Option<&'a AppManifest>,
    ) -> Self {
        Self {
            paths,
            app_id,
            staging_dir,
            commit_dir: staging_dir.join("commit"),
            final_app_dir: paths.app_dir(app_id),
            backup_app_dir: staging_dir.join("backup_app"),
            backup_meta_dir: staging_dir.join("backup_meta"),
            moved_directory_source: None,
            phase: CommitPhase::Preparing,
            backed_up_icons: Vec::new(),
            backed_up_desktop: None,
            new_cli_command: None,
            removed_prev_cli: None,
            previous_manifest,
        }
    }

    fn backup_external_metadata(&mut self) -> Result<(), LooseleafError> {
        fs::create_dir_all(&self.backup_meta_dir)?;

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
        self.phase = CommitPhase::Committed;
        let _ = remove_any_path(self.staging_dir);
    }
}

impl Drop for CommitTransaction<'_> {
    fn drop(&mut self) {
        if self.phase == CommitPhase::Committed {
            return;
        }

        if let Some(orig_source) = &self.moved_directory_source
            && !orig_source.exists()
        {
            let staged_payload = if self.phase == CommitPhase::FinalPlaced {
                self.final_app_dir.join("payload")
            } else {
                self.commit_dir.join("payload")
            };
            if staged_payload.exists() {
                let _ = fs::rename(staged_payload, orig_source);
            }
        }

        if self.phase == CommitPhase::FinalPlaced {
            let _ = remove_any_path(&self.final_app_dir);
        }
        if self.phase >= CommitPhase::ExistingBackedUp
            && self.backup_app_dir.exists()
            && !self.final_app_dir.exists()
        {
            let _ = fs::rename(&self.backup_app_dir, &self.final_app_dir);
        }

        if self.phase >= CommitPhase::MetadataUpdated {
            remove_app_icons(self.paths, self.app_id);
            if self.previous_manifest.is_some() {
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
            } else {
                let _ = fs::remove_file(self.paths.desktop_entry_path(self.app_id));
            }
        }

        if let Some(cmd) = &self.new_cli_command {
            let _ = remove_cli_exposure_if_owned(self.paths, self.app_id, cmd);
        }
        if let Some(prev_cmd) = &self.removed_prev_cli
            && let Some(prev) = self.previous_manifest
        {
            let prev_exec = self.final_app_dir.join(&prev.launch.executable_relpath);
            let _ =
                install_cli_exposure(self.paths, self.app_id, prev_cmd, &prev_exec, &prev.launch);
        }

        let _ = remove_any_path(self.staging_dir);
    }
}

/// Commits an [`InstallRequest`] using the pre-staged directory from inspection,
/// performing atomic directory swaps and rolling back on failure.
///
/// # Errors
///
/// Returns [`LooseleafError`] if validation fails, the CLI target conflicts, extraction/copy
/// fails or is cancelled, or an atomic commit step fails.
pub fn execute_install(
    paths: &LooseleafPaths,
    request: &InstallRequest,
    staging_dir: &Path,
    existing_manifest: Option<&AppManifest>,
    cancel: &CancelToken,
    on_progress: &dyn Fn(InstallProgress),
) -> Result<InstallOutcome, LooseleafError> {
    if cancel.is_cancelled() {
        let _ = remove_any_path(staging_dir);
        return Err(LooseleafError::Cancelled);
    }

    let target = resolve_target_app_id(paths, request)?;
    let app_id = target.app_id;
    let was_update = target.was_update;
    let update_manifest = was_update
        .then_some(existing_manifest)
        .flatten()
        .filter(|manifest| manifest.app_id == app_id.as_str());

    let mut tx = CommitTransaction::new(paths, &app_id, staging_dir, update_manifest);

    if let Some(command_name) = &request.cli_symlink_name {
        ensure_cli_target_available(paths, Some(app_id.as_str()), command_name)?;
    }

    on_progress(InstallProgress {
        message: "Preparing application payload…".to_owned(),
        fraction: Some(0.1),
    });

    // Snapshot icon before staging moves any directory payload.
    let staged_icon_path =
        snapshot_icon_source(paths, &request.selected_icon, staging_dir, update_manifest)?;

    if tx.commit_dir.exists() {
        remove_any_path(&tx.commit_dir)?;
    }
    fs::create_dir_all(&tx.commit_dir)?;

    let staged =
        stage_payload_into_commit(request, staging_dir, &tx.commit_dir, cancel, on_progress)?;
    tx.moved_directory_source
        .clone_from(&staged.moved_directory_source);

    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    on_progress(InstallProgress {
        message: "Finalizing installation…".to_owned(),
        fraction: Some(0.85),
    });

    if update_manifest.is_some() {
        tx.backup_external_metadata()?;
    }

    tx.phase = CommitPhase::MetadataUpdated;
    let icon_file_name =
        install_or_clear_icon(paths, &app_id, staged_icon_path.as_deref(), update_manifest)?;
    let mut manifest = write_staged_manifest_and_build_launch(
        &tx.commit_dir,
        &app_id,
        request,
        &staged,
        icon_file_name.as_deref(),
        update_manifest,
    )?;

    fs::create_dir_all(&paths.apps_dir)?;
    if was_update && tx.final_app_dir.exists() {
        fs::rename(&tx.final_app_dir, &tx.backup_app_dir)?;
        tx.phase = CommitPhase::ExistingBackedUp;
    } else if tx.final_app_dir.exists() {
        return Err(LooseleafError::Message(format!(
            "Target directory already exists for app “{app_id}”"
        )));
    }

    tx.phase = CommitPhase::FinalPlaced;
    if let Err(err) = move_path_or_copy_fallback(&tx.commit_dir, &tx.final_app_dir, cancel) {
        if !tx.final_app_dir.exists() {
            tx.phase = if tx.backup_app_dir.exists() {
                CommitPhase::ExistingBackedUp
            } else {
                CommitPhase::MetadataUpdated
            };
        }
        return Err(err);
    }

    commit_desktop_and_cli(&mut tx, &manifest)?;

    let warning = finalize_post_commit_steps(
        paths,
        &app_id,
        request,
        staged.remove_source_after_commit,
        tx,
        &mut manifest,
        on_progress,
    );

    on_progress(InstallProgress {
        message: "Done".to_owned(),
        fraction: Some(1.0),
    });

    Ok(InstallOutcome {
        app_id: app_id.as_str().to_owned(),
        app_name: request.app_name.clone(),
        was_update,
        warning,
    })
}

fn finalize_post_commit_steps(
    paths: &LooseleafPaths,
    app_id: &AppId,
    request: &InstallRequest,
    remove_source_after_commit: bool,
    tx: CommitTransaction<'_>,
    manifest: &mut AppManifest,
    on_progress: &dyn Fn(InstallProgress),
) -> Option<String> {
    on_progress(InstallProgress {
        message: "Refreshing desktop launcher…".to_owned(),
        fraction: Some(0.95),
    });
    refresh_desktop_database_best_effort(paths);

    let mut warnings = Vec::new();
    if let Some(source_warn) = apply_post_install_source_action(request, remove_source_after_commit)
    {
        warnings.push(source_warn);
    }
    tx.finish();

    if request.install_apparmor_profile {
        on_progress(InstallProgress {
            message: "Waiting for administrator authentication for AppArmor profile…".to_owned(),
            fraction: Some(0.97),
        });
        if let Some(apparmor_warn) = apply_opt_in_apparmor_profile(paths, app_id, request, manifest)
        {
            warnings.push(apparmor_warn);
        }
    }

    (!warnings.is_empty()).then(|| warnings.join(" "))
}

fn resolve_target_app_id(
    paths: &LooseleafPaths,
    request: &InstallRequest,
) -> Result<ResolvedTarget, LooseleafError> {
    match &request.target_mode {
        InstallTargetMode::UpdateExisting(matched) => {
            let parsed = AppId::parse(&matched.app_id).map_err(|err| {
                LooseleafError::Message(format!("Invalid target application ID: {err}"))
            })?;
            Ok(ResolvedTarget {
                app_id: parsed,
                was_update: true,
            })
        }
        InstallTargetMode::NewInstall => {
            let existing_ids: HashSet<String> = load_all_manifests(paths)
                .into_iter()
                .map(|manifest| manifest.app_id)
                .collect();
            let base_slug = derive_cli_slug(&request.app_name);
            Ok(ResolvedTarget {
                app_id: allocate_unique_app_id(&base_slug, &existing_ids),
                was_update: false,
            })
        }
    }
}

pub(crate) fn snapshot_icon_source(
    paths: &LooseleafPaths,
    selected_icon: &IconSource,
    staging_dir: &Path,
    existing_manifest: Option<&AppManifest>,
) -> Result<Option<PathBuf>, LooseleafError> {
    let IconSource::File(path) = selected_icon else {
        return Ok(None);
    };

    if let Some(manifest) = existing_manifest
        && let Some(existing_name) = &manifest.desktop.icon_file_name
        && let Some(managed_path) = resolve_managed_icon_path(paths, existing_name)
        && fs::canonicalize(path).ok().as_ref() == Some(&managed_path)
    {
        return Ok(Some(managed_path));
    }

    let meta = fs::metadata(path)?;
    if !meta.is_file() || meta.len() > 10 * 1024 * 1024 {
        return Err(LooseleafError::Message(
            "Selected icon file must be a regular file of at most 10 MiB.".to_owned(),
        ));
    }

    let bytes = fs::read(path)?;
    let ext = IconFormat::from_path(path)
        .or_else(|| IconFormat::sniff_from_bytes(&bytes))
        .map_or("png", IconFormat::extension);
    let snapshot_path = staging_dir.join(format!("selected-icon.{ext}"));
    fs::write(&snapshot_path, bytes)?;
    Ok(Some(snapshot_path))
}

fn stage_payload_into_commit(
    request: &InstallRequest,
    staging_dir: &Path,
    commit_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(InstallProgress),
) -> Result<StagedPayload, LooseleafError> {
    match request.package_kind {
        InstallPackageKind::Archive => {
            let staged_payload = staging_dir.join("payload");
            if !staged_payload.is_dir() {
                return Err(LooseleafError::Message(
                    "Extracted archive staging directory is missing".to_owned(),
                ));
            }
            let commit_payload = commit_dir.join("payload");
            fs::rename(&staged_payload, &commit_payload)?;

            let exec_rel = resolve_payload_executable(
                &commit_payload,
                &staged_payload,
                request.executable_override.as_deref(),
            )?;
            ensure_executable_mode(&commit_payload.join(&exec_rel))?;

            Ok(StagedPayload {
                manifest_kind: ManifestPackageKind::Directory,
                executable_relpath: format!("payload/{exec_rel}"),
                working_dir_relpath: "payload".to_owned(),
                moved_directory_source: None,
                remove_source_after_commit: false,
            })
        }
        InstallPackageKind::Directory => {
            let commit_payload = commit_dir.join("payload");
            let mut moved_directory_source = None;
            let mut remove_source_after_commit = false;

            if request.source_action == SourceFileAction::MoveToManaged {
                on_progress(InstallProgress {
                    message: "Moving application directory…".to_owned(),
                    fraction: Some(0.4),
                });
                let is_symlink_dir = fs::symlink_metadata(&request.source_path)?
                    .file_type()
                    .is_symlink();
                if !is_symlink_dir {
                    verify_all_symlinks_contained(&request.source_path)?;
                }
                if !is_symlink_dir && fs::rename(&request.source_path, &commit_payload).is_ok() {
                    sanitize_tree_permissions(&commit_payload)?;
                    moved_directory_source = Some(request.source_path.clone());
                } else {
                    copy_recursive(&request.source_path, &commit_payload, cancel)?;
                    remove_source_after_commit = true;
                }
            } else {
                on_progress(InstallProgress {
                    message: "Copying application directory…".to_owned(),
                    fraction: Some(0.4),
                });
                copy_recursive(&request.source_path, &commit_payload, cancel)?;
            }

            let exec_rel = resolve_payload_executable(
                &commit_payload,
                &request.source_path,
                request.executable_override.as_deref(),
            )?;
            ensure_executable_mode(&commit_payload.join(&exec_rel))?;

            Ok(StagedPayload {
                manifest_kind: ManifestPackageKind::Directory,
                executable_relpath: format!("payload/{exec_rel}"),
                working_dir_relpath: "payload".to_owned(),
                moved_directory_source,
                remove_source_after_commit,
            })
        }
        InstallPackageKind::AppImage if request.install_unpacked => {
            let commit_payload = commit_dir.join("payload");
            unpack_type2_appimage(
                &request.source_path,
                &commit_payload,
                cancel,
                &|msg, frac| {
                    on_progress(InstallProgress {
                        message: msg.to_owned(),
                        fraction: frac,
                    });
                },
            )?;
            ensure_executable_mode(&commit_payload.join("AppRun"))?;

            Ok(StagedPayload {
                manifest_kind: ManifestPackageKind::AppImageUnpacked,
                executable_relpath: "payload/AppRun".to_owned(),
                working_dir_relpath: "payload".to_owned(),
                moved_directory_source: None,
                remove_source_after_commit: request.source_action
                    == SourceFileAction::MoveToManaged,
            })
        }
        InstallPackageKind::AppImage => {
            stage_single_file_payload(request, commit_dir, cancel, on_progress, true)
        }
        InstallPackageKind::StandaloneBinary => {
            stage_single_file_payload(request, commit_dir, cancel, on_progress, false)
        }
    }
}

fn stage_single_file_payload(
    request: &InstallRequest,
    commit_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(InstallProgress),
    is_appimage: bool,
) -> Result<StagedPayload, LooseleafError> {
    on_progress(InstallProgress {
        message: if is_appimage {
            "Copying AppImage…"
        } else {
            "Copying executable…"
        }
        .to_owned(),
        fraction: Some(0.5),
    });

    let fallback_name = if is_appimage {
        format!("{}.AppImage", derive_cli_slug(&request.app_name))
    } else {
        derive_cli_slug(&request.app_name)
    };
    let file_name = request
        .source_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty() && name != "looseleaf.toml" && name != "payload")
        .unwrap_or(fallback_name);

    let (dest_dir, working_dir_relpath, executable_relpath, manifest_kind) = if is_appimage {
        (
            commit_dir.to_path_buf(),
            ".".to_owned(),
            file_name.clone(),
            ManifestPackageKind::AppImage,
        )
    } else {
        let payload_dir = commit_dir.join("payload");
        fs::create_dir_all(&payload_dir)?;
        (
            payload_dir,
            "payload".to_owned(),
            format!("payload/{file_name}"),
            ManifestPackageKind::Binary,
        )
    };

    let dest_file = dest_dir.join(&file_name);
    copy_recursive(&request.source_path, &dest_file, cancel)?;
    ensure_executable_mode(&dest_file)?;

    Ok(StagedPayload {
        manifest_kind,
        executable_relpath,
        working_dir_relpath,
        moved_directory_source: None,
        remove_source_after_commit: request.source_action == SourceFileAction::MoveToManaged,
    })
}

pub(crate) fn resolve_payload_executable(
    commit_payload: &Path,
    original_browse_root: &Path,
    executable_override: Option<&str>,
) -> Result<String, LooseleafError> {
    let raw = executable_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            LooseleafError::Message(
                "Please choose an executable inside the application folder before installing."
                    .to_owned(),
            )
        })?;

    let raw_path = Path::new(raw);
    let relative = if raw_path.is_absolute() {
        raw_path
            .strip_prefix(original_browse_root)
            .or_else(|_| raw_path.strip_prefix(commit_payload))
            .map_err(|_| {
                LooseleafError::Message(
                    "Selected executable must reside inside the application payload directory."
                        .to_owned(),
                )
            })?
    } else {
        raw_path
    };

    let safe_rel = sanitize_archive_relpath(relative)?;
    let target = commit_payload.join(&safe_rel);
    if !target.exists() || target.is_dir() {
        return Err(LooseleafError::Message(format!(
            "Selected executable “{}” does not exist in the package.",
            safe_rel.display()
        )));
    }

    let canon_root = fs::canonicalize(commit_payload)?;
    let canon_exec = fs::canonicalize(&target)?;
    if !canon_exec.starts_with(&canon_root) {
        return Err(LooseleafError::Message(
            "Selected executable resolves outside the application directory.".to_owned(),
        ));
    }

    Ok(safe_rel.to_string_lossy().into_owned())
}

pub(crate) fn install_or_clear_icon(
    paths: &LooseleafPaths,
    app_id: &AppId,
    staged_icon_path: Option<&Path>,
    update_manifest: Option<&AppManifest>,
) -> Result<Option<String>, LooseleafError> {
    let Some(icon_path) = staged_icon_path else {
        if update_manifest.is_some() {
            remove_app_icons(paths, app_id);
        }
        return Ok(None);
    };

    if let Some(kept_name) = update_manifest
        .and_then(|m| m.desktop.icon_file_name.as_deref())
        .filter(|name| {
            resolve_managed_icon_path(paths, name).is_some_and(|managed| managed == icon_path)
        })
    {
        return Ok(Some(kept_name.to_owned()));
    }

    Ok(Some(install_icon_file(paths, app_id, icon_path)?))
}

fn write_staged_manifest_and_build_launch(
    commit_dir: &Path,
    app_id: &AppId,
    request: &InstallRequest,
    staged: &StagedPayload,
    icon_file_name: Option<&str>,
    update_manifest: Option<&AppManifest>,
) -> Result<AppManifest, LooseleafError> {
    let now_timestamp = current_utc_timestamp();
    let installed_at =
        update_manifest.map_or_else(|| now_timestamp.clone(), |m| m.installed_at.clone());
    let mut env_map = BTreeMap::new();
    for entry in &request.environment_variables {
        env_map.insert(entry.key.clone(), entry.value.clone());
    }

    let launch_config = LaunchConfig {
        executable_relpath: staged.executable_relpath.clone(),
        working_dir_relpath: staged.working_dir_relpath.clone(),
        arguments: request.launch_arguments.clone(),
        terminal: request.run_in_terminal,
        env: env_map,
    };

    let comment_opt = {
        let trimmed = request.comment.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };

    let manifest = AppManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        app_id: app_id.as_str().to_owned(),
        name: request.app_name.clone(),
        package_kind: staged.manifest_kind,
        installed_at,
        updated_at: now_timestamp,
        source_origin_name: path_display_name(&request.source_path),
        size_bytes: compute_dir_size_bytes(commit_dir),
        launch: launch_config,
        desktop: DesktopConfig {
            desktop_file_name: LooseleafPaths::desktop_file_name(app_id),
            icon_file_name: icon_file_name.map(str::to_owned),
            comment: comment_opt,
            categories: request.categories.clone(),
            startup_wm_class: request.startup_wm_class.clone(),
            mime_types: request.mime_types.clone(),
            cli_symlink_name: request.cli_symlink_name.clone(),
        },
        apparmor: update_manifest.and_then(|m| m.apparmor.clone()),
    };

    write_manifest_atomic(commit_dir, &manifest)?;
    Ok(manifest)
}

fn apply_opt_in_apparmor_profile(
    paths: &LooseleafPaths,
    app_id: &AppId,
    request: &InstallRequest,
    manifest: &mut AppManifest,
) -> Option<String> {
    if request.package_kind == InstallPackageKind::AppImage && !request.install_unpacked {
        return Some(
            "AppArmor profile skipped: single-file AppImages must use Install Unpacked.".to_owned(),
        );
    }

    let target_relpath = request
        .apparmor_target_relpath
        .as_deref()
        .unwrap_or(&manifest.launch.executable_relpath)
        .to_owned();
    let app_dir = paths.app_dir(app_id);
    let canonical_target = match resolve_contained_app_path(&app_dir, &target_relpath) {
        Ok(path) if path.is_file() => path,
        Ok(path) => {
            return Some(format!(
                "AppArmor profile skipped: target “{}” is not a regular file.",
                path.display()
            ));
        }
        Err(err) => return Some(format!("AppArmor profile could not be installed: {err}")),
    };

    let owner_uid = current_effective_uid();
    if matches!(
        inspect_installed_profile_state(app_id, owner_uid, &canonical_target),
        AppArmorManagedState::InstalledCurrent
    ) {
        let expected_cfg = AppArmorConfig {
            profile_file_name: profile_file_name(app_id, owner_uid),
            target_executable_relpath: target_relpath,
        };
        if manifest.apparmor.as_ref() != Some(&expected_cfg) {
            manifest.apparmor = Some(expected_cfg);
            let _ = write_manifest_atomic(&app_dir, manifest);
        }
        return None;
    }

    match install_profile_via_pkexec(app_id, &canonical_target) {
        Ok(()) => {
            manifest.apparmor = Some(AppArmorConfig {
                profile_file_name: profile_file_name(app_id, owner_uid),
                target_executable_relpath: target_relpath,
            });
            if let Err(err) = write_manifest_atomic(&app_dir, manifest) {
                return Some(format!(
                    "AppArmor profile installed, but could not update manifest: {err}"
                ));
            }
            None
        }
        Err(LooseleafError::Cancelled) => Some(
            "AppArmor profile skipped because authentication was cancelled. You can add it later from App Details."
                .to_owned(),
        ),
        Err(err) => Some(format!("AppArmor profile could not be installed: {err}")),
    }
}

pub(crate) fn write_desktop_entry_for_manifest(
    paths: &LooseleafPaths,
    app_id: &AppId,
    final_app_dir: &Path,
    manifest: &AppManifest,
) -> Result<(), LooseleafError> {
    let exec_abs = final_app_dir.join(&manifest.launch.executable_relpath);
    let working_dir_abs = if manifest.launch.working_dir_relpath == "." {
        final_app_dir.to_path_buf()
    } else {
        final_app_dir.join(&manifest.launch.working_dir_relpath)
    };
    let icon_value = manifest.desktop.icon_file_name.as_deref().map_or_else(
        || "application-x-executable".to_owned(),
        |file| paths.icons_dir.join(file).to_string_lossy().into_owned(),
    );

    let desktop_spec = DesktopEntrySpec {
        app_id: app_id.clone(),
        name: manifest.name.clone(),
        comment: manifest.desktop.comment.clone().unwrap_or_default(),
        executable_abs_path: exec_abs.to_string_lossy().into_owned(),
        working_dir_abs_path: working_dir_abs.to_string_lossy().into_owned(),
        arguments: manifest.launch.arguments.clone(),
        env: manifest.launch.env.clone(),
        icon_value,
        terminal: manifest.launch.terminal,
        categories: manifest.desktop.categories.clone(),
        startup_wm_class: manifest.desktop.startup_wm_class.clone(),
        mime_types: manifest.desktop.mime_types.clone(),
    };

    let desktop_file_name = LooseleafPaths::desktop_file_name(app_id);
    write_desktop_entry_atomic(
        paths,
        &desktop_file_name,
        &render_desktop_entry(&desktop_spec),
    )?;
    Ok(())
}

fn commit_desktop_and_cli(
    tx: &mut CommitTransaction<'_>,
    manifest: &AppManifest,
) -> Result<(), LooseleafError> {
    write_desktop_entry_for_manifest(tx.paths, tx.app_id, &tx.final_app_dir, manifest)?;

    let exec_abs = tx.final_app_dir.join(&manifest.launch.executable_relpath);
    if let Some(prev_cmd) = tx
        .previous_manifest
        .and_then(|m| m.desktop.cli_symlink_name.as_deref())
        && manifest.desktop.cli_symlink_name.as_deref() != Some(prev_cmd)
    {
        remove_cli_exposure_if_owned(tx.paths, tx.app_id, prev_cmd)?;
        tx.removed_prev_cli = Some(prev_cmd.to_owned());
    }

    if let Some(cmd) = &manifest.desktop.cli_symlink_name {
        let had_same_cmd = tx
            .previous_manifest
            .and_then(|m| m.desktop.cli_symlink_name.as_deref())
            == Some(cmd.as_str());
        install_cli_exposure(tx.paths, tx.app_id, cmd, &exec_abs, &manifest.launch)?;
        if !had_same_cmd {
            tx.new_cli_command = Some(cmd.clone());
        }
    }

    Ok(())
}

fn apply_post_install_source_action(
    request: &InstallRequest,
    remove_source_after_commit: bool,
) -> Option<String> {
    if remove_source_after_commit && let Err(err) = remove_any_path(&request.source_path) {
        return Some(format!(
            "Installed, but could not remove original source: {err}"
        ));
    }

    if request.package_kind == InstallPackageKind::Archive
        && request.source_action == SourceFileAction::TrashOriginal
        && let Err(err) = trash_path(&request.source_path)
    {
        return Some(format!("Installed, but {err}"));
    }

    None
}

pub(crate) fn current_utc_timestamp() -> String {
    let now = Timestamp::now();
    now.round(Unit::Second)
        .map_or_else(|_| now.to_string(), |rounded| rounded.to_string())
}
