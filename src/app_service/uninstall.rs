use std::fs;
use std::io;
use std::path::PathBuf;

use crate::LooseleafError;
use crate::app_service::apparmor::inspect_installed_app_apparmor;
use crate::core::apparmor::AppArmorManagedState;
use crate::core::types::{AppId, AppManifest, CliTargetState};
use crate::platform::apparmor::remove_profile_via_pkexec;
use crate::platform::cli::{inspect_cli_target, remove_cli_exposure_if_owned};
use crate::platform::desktop::{
    list_app_icon_paths, refresh_desktop_database_best_effort, remove_app_icons,
};
use crate::platform::fs_ops::remove_any_path;
use crate::platform::paths::LooseleafPaths;

/// Category of a Looseleaf-owned artifact scheduled for removal during uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UninstallArtifactKind {
    /// Managed application directory (`apps/<app-id>`).
    ApplicationDirectory,
    /// Generated `FreeDesktop` launcher (`applications/looseleaf-<app-id>.desktop`).
    DesktopEntry,
    /// Managed icon file (`icons/<app-id>.*`).
    ManagedIcon,
    /// Looseleaf-owned CLI symlink or wrapper (`~/.local/bin/<cmd>`).
    CliCommand,
    /// Looseleaf-owned system `AppArmor` profile (`/etc/apparmor.d/looseleaf-u<uid>-<app-id>`).
    AppArmorProfile,
}

impl UninstallArtifactKind {
    /// Returns a concise Title Case label describing this artifact kind for UI lists.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ApplicationDirectory => "Application Folder",
            Self::DesktopEntry => "Desktop Entry",
            Self::ManagedIcon => "Managed Icon",
            Self::CliCommand => "CLI Command",
            Self::AppArmorProfile => "AppArmor Profile",
        }
    }
}

/// Single owned path scheduled for permanent deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallArtifact {
    /// Classification of the owned item.
    pub kind: UninstallArtifactKind,
    /// Full path on disk that will be removed.
    pub path: PathBuf,
}

/// Verified list of Looseleaf-owned items to remove for an application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallPlan {
    /// Looseleaf application identifier slug.
    pub app_id: AppId,
    /// Human-readable display name shown in confirmation dialogs and toasts.
    pub app_name: String,
    /// Ordered list of owned artifacts that currently exist on disk.
    pub artifacts: Vec<UninstallArtifact>,
    /// Owned CLI command name in `paths.cli_bin_dir`, if verified to belong to this app.
    pub cli_command_name: Option<String>,
    /// Whether a Looseleaf-owned system `AppArmor` profile must be removed via `pkexec`.
    pub requires_apparmor_removal: bool,
}

/// Inspects Looseleaf-owned disk and system state for `manifest` and returns a verified
/// [`UninstallPlan`].
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] if `manifest.app_id` is not a valid Looseleaf app ID.
pub fn build_uninstall_plan(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Result<UninstallPlan, LooseleafError> {
    let app_id = AppId::parse(&manifest.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let mut artifacts = Vec::new();

    let app_dir = paths.app_dir(&app_id);
    if fs::symlink_metadata(&app_dir).is_ok() {
        artifacts.push(UninstallArtifact {
            kind: UninstallArtifactKind::ApplicationDirectory,
            path: app_dir,
        });
    }

    let desktop_path = paths.desktop_entry_path(&app_id);
    if fs::symlink_metadata(&desktop_path).is_ok() {
        artifacts.push(UninstallArtifact {
            kind: UninstallArtifactKind::DesktopEntry,
            path: desktop_path,
        });
    }

    let mut icon_paths = list_app_icon_paths(paths, &app_id);
    icon_paths.sort();
    for icon_path in icon_paths {
        artifacts.push(UninstallArtifact {
            kind: UninstallArtifactKind::ManagedIcon,
            path: icon_path,
        });
    }

    let cli_command_name = manifest
        .desktop
        .cli_symlink_name
        .as_deref()
        .map(str::trim)
        .filter(|cmd| !cmd.is_empty())
        .filter(|cmd| {
            matches!(
                inspect_cli_target(paths, cmd),
                CliTargetState::OwnedByApp { app_id: owner } if owner == app_id.as_str()
            )
        })
        .map(str::to_owned);
    if let Some(cmd) = &cli_command_name {
        artifacts.push(UninstallArtifact {
            kind: UninstallArtifactKind::CliCommand,
            path: paths.cli_bin_dir.join(cmd),
        });
    }

    let apparmor_summary = inspect_installed_app_apparmor(paths, manifest);
    let requires_apparmor_removal = matches!(
        apparmor_summary.state,
        AppArmorManagedState::InstalledCurrent | AppArmorManagedState::InstalledStale { .. }
    );
    if requires_apparmor_removal {
        artifacts.push(UninstallArtifact {
            kind: UninstallArtifactKind::AppArmorProfile,
            path: apparmor_summary.profile_path,
        });
    }

    Ok(UninstallPlan {
        app_id,
        app_name: manifest.name.clone(),
        artifacts,
        cli_command_name,
        requires_apparmor_removal,
    })
}

/// Permanently removes all Looseleaf-owned artifacts listed in `plan`.
///
/// Any Looseleaf-owned `AppArmor` profile is unloaded and deleted via `pkexec` first. If that
/// step is cancelled or fails, user-space files are left untouched.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if `AppArmor` removal authentication is dismissed,
/// or [`LooseleafError`] if removing any owned artifact fails.
pub fn execute_uninstall(
    paths: &LooseleafPaths,
    plan: &UninstallPlan,
) -> Result<(), LooseleafError> {
    execute_uninstall_with_apparmor_remover(paths, plan, remove_profile_via_pkexec)
}

fn execute_uninstall_with_apparmor_remover(
    paths: &LooseleafPaths,
    plan: &UninstallPlan,
    remove_apparmor: impl FnOnce(&AppId) -> Result<(), LooseleafError>,
) -> Result<(), LooseleafError> {
    if plan.requires_apparmor_removal {
        remove_apparmor(&plan.app_id)?;
    }

    // Remove the CLI entry before deleting app_dir so symlink target containment checks succeed.
    if let Some(cmd) = &plan.cli_command_name {
        remove_cli_exposure_if_owned(paths, &plan.app_id, cmd)?;
    }

    let desktop_path = paths.desktop_entry_path(&plan.app_id);
    if fs::symlink_metadata(&desktop_path).is_ok()
        && let Err(err) = fs::remove_file(&desktop_path)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err.into());
    }

    remove_app_icons(paths, &plan.app_id);

    // Delete the managed app directory last so looseleaf.toml survives if an earlier step fails.
    let app_dir = paths.app_dir(&plan.app_id);
    remove_any_path(&app_dir)?;

    refresh_desktop_database_best_effort(paths);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;
    use crate::core::types::{DesktopConfig, LaunchConfig, ManifestPackageKind};
    use crate::platform::cli::install_cli_exposure;
    use crate::platform::desktop::{install_icon_file, write_desktop_entry_atomic};
    use crate::platform::store::write_manifest_atomic;

    fn sample_installed_app(paths: &LooseleafPaths, cli_cmd: Option<&str>) -> AppManifest {
        let app_id = AppId::parse("demo-app").expect("Valid app id");
        let app_dir = paths.app_dir(&app_id);
        let payload_dir = app_dir.join("payload");
        fs::create_dir_all(&payload_dir).expect("Create payload");
        let exec_path = payload_dir.join("demo-bin");
        fs::write(&exec_path, b"#!/bin/sh\necho demo\n").expect("Write exec");

        let icon_src = paths.staging_dir.join("demo.png");
        fs::create_dir_all(&paths.staging_dir).expect("Create staging");
        fs::write(&icon_src, b"\x89PNG\r\n\x1a\n").expect("Write icon");
        let icon_name = install_icon_file(paths, &app_id, &icon_src).expect("Install icon");

        write_desktop_entry_atomic(
            paths,
            &LooseleafPaths::desktop_file_name(&app_id),
            "[Desktop Entry]\nName=Demo App\n",
        )
        .expect("Write desktop");

        let launch = LaunchConfig {
            executable_relpath: "payload/demo-bin".to_owned(),
            working_dir_relpath: "payload".to_owned(),
            arguments: Vec::new(),
            terminal: false,
            env: BTreeMap::new(),
        };

        if let Some(cmd) = cli_cmd {
            install_cli_exposure(paths, &app_id, cmd, &exec_path, &launch).expect("Install CLI");
        }

        let manifest = AppManifest {
            schema_version: 1,
            app_id: app_id.as_str().to_owned(),
            name: "Demo App".to_owned(),
            package_kind: ManifestPackageKind::Directory,
            installed_at: "2026-11-28T00:00:00Z".to_owned(),
            updated_at: "2026-11-28T00:00:00Z".to_owned(),
            source_origin_name: "demo.tar.gz".to_owned(),
            size_bytes: 128,
            launch,
            desktop: DesktopConfig {
                desktop_file_name: LooseleafPaths::desktop_file_name(&app_id),
                icon_file_name: Some(icon_name),
                comment: None,
                categories: Vec::new(),
                startup_wm_class: None,
                mime_types: Vec::new(),
                cli_symlink_name: cli_cmd.map(str::to_owned),
            },
            apparmor: None,
        };
        write_manifest_atomic(&app_dir, &manifest).expect("Write manifest");
        manifest
    }

    #[test]
    fn apparmor_cancel_or_error_aborts_before_deleting_user_files() {
        let temp = TempDir::new().expect("Create temp");
        let paths = LooseleafPaths::for_test_root(temp.path());
        let manifest = sample_installed_app(&paths, Some("demo-app"));
        let mut plan = build_uninstall_plan(&paths, &manifest).expect("Build plan");
        plan.requires_apparmor_removal = true;

        let cancel_err = execute_uninstall_with_apparmor_remover(&paths, &plan, |_| {
            Err(LooseleafError::Cancelled)
        })
        .expect_err("Cancelled AppArmor removal must abort uninstall");
        assert!(matches!(cancel_err, LooseleafError::Cancelled));

        let app_id = AppId::parse("demo-app").expect("Valid app id");
        assert!(paths.app_dir(&app_id).is_dir());
        assert!(paths.desktop_entry_path(&app_id).is_file());
        assert_eq!(list_app_icon_paths(&paths, &app_id).len(), 1);
        assert!(
            paths
                .cli_bin_dir
                .join("demo-app")
                .symlink_metadata()
                .is_ok()
        );

        let fail_err = execute_uninstall_with_apparmor_remover(&paths, &plan, |_| {
            Err(LooseleafError::Message("pkexec failed".to_owned()))
        })
        .expect_err("Failed AppArmor removal must abort uninstall");
        assert!(fail_err.to_string().contains("pkexec failed"));
        assert!(paths.app_dir(&app_id).is_dir());
        assert!(paths.desktop_entry_path(&app_id).is_file());
    }

    #[test]
    fn apparmor_success_proceeds_to_delete_all_owned_artifacts() {
        let temp = TempDir::new().expect("Create temp");
        let paths = LooseleafPaths::for_test_root(temp.path());
        let manifest = sample_installed_app(&paths, Some("demo-app"));
        let mut plan = build_uninstall_plan(&paths, &manifest).expect("Build plan");
        plan.requires_apparmor_removal = true;

        let mut remover_called = false;
        execute_uninstall_with_apparmor_remover(&paths, &plan, |_| {
            remover_called = true;
            Ok(())
        })
        .expect("Uninstall should succeed when AppArmor removal succeeds");
        assert!(remover_called);

        let app_id = AppId::parse("demo-app").expect("Valid app id");
        assert!(!paths.app_dir(&app_id).exists());
        assert!(!paths.desktop_entry_path(&app_id).exists());
        assert_eq!(list_app_icon_paths(&paths, &app_id), Vec::<PathBuf>::new());
        assert!(
            paths
                .cli_bin_dir
                .join("demo-app")
                .symlink_metadata()
                .is_err()
        );
    }

    #[test]
    fn foreign_cli_entry_is_excluded_from_plan_and_preserved() {
        let temp = TempDir::new().expect("Create temp");
        let paths = LooseleafPaths::for_test_root(temp.path());
        let manifest = sample_installed_app(&paths, None);

        fs::create_dir_all(&paths.cli_bin_dir).expect("Create bin dir");
        let foreign_cli = paths.cli_bin_dir.join("foreign-cmd");
        fs::write(&foreign_cli, b"#!/bin/sh\necho user script\n").expect("Write foreign file");

        let foreign_target = temp.path().join("outside-bin");
        fs::write(&foreign_target, b"outside").expect("Write outside");
        let foreign_link = paths.cli_bin_dir.join("foreign-link");
        symlink(&foreign_target, &foreign_link).expect("Write foreign symlink");

        let mut manifest_with_file = manifest.clone();
        manifest_with_file.desktop.cli_symlink_name = Some("foreign-cmd".to_owned());
        let plan_file = build_uninstall_plan(&paths, &manifest_with_file).expect("Build plan");
        assert_eq!(plan_file.cli_command_name, None);
        assert!(
            !plan_file
                .artifacts
                .iter()
                .any(|item| item.kind == UninstallArtifactKind::CliCommand)
        );

        let mut manifest_with_link = manifest;
        manifest_with_link.desktop.cli_symlink_name = Some("foreign-link".to_owned());
        let plan_link = build_uninstall_plan(&paths, &manifest_with_link).expect("Build plan");
        assert_eq!(plan_link.cli_command_name, None);

        execute_uninstall(&paths, &plan_file).expect("Execute uninstall");
        assert!(foreign_cli.is_file());
        assert!(foreign_link.symlink_metadata().is_ok());
    }
}
