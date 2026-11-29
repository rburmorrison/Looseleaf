use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use tempfile::{Builder, NamedTempFile};

use crate::LooseleafError;
use crate::core::cli_wrapper::{is_valid_cli_command, parse_wrapper_owner, render_cli_wrapper};
use crate::core::types::{AppId, CliTargetState, LaunchConfig};
use crate::platform::paths::LooseleafPaths;

/// Inspects `paths.cli_bin_dir/<command_name>` to determine availability and Looseleaf ownership.
#[must_use]
pub fn inspect_cli_target(paths: &LooseleafPaths, command_name: &str) -> CliTargetState {
    if !is_valid_cli_command(command_name) {
        return CliTargetState::OccupiedByForeign {
            description: "invalid command name".to_owned(),
        };
    }

    let target_path = paths.cli_bin_dir.join(command_name);
    let meta = match fs::symlink_metadata(&target_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return CliTargetState::Available,
        Err(_) => {
            return CliTargetState::OccupiedByForeign {
                description: "unreadable entry".to_owned(),
            };
        }
    };

    if meta.file_type().is_symlink() {
        return inspect_cli_symlink(paths, &target_path);
    }

    if meta.is_file() {
        if let Ok(mut file) = fs::File::open(&target_path) {
            let mut buf = [0_u8; 4096];
            if let Ok(bytes_read) = file.read(&mut buf)
                && let Ok(text) = std::str::from_utf8(&buf[..bytes_read])
                && let Some(owner_id) = parse_wrapper_owner(text)
            {
                return CliTargetState::OwnedByApp { app_id: owner_id };
            }
        }

        return CliTargetState::OccupiedByForeign {
            description: "existing file".to_owned(),
        };
    }

    CliTargetState::OccupiedByForeign {
        description: "existing entry".to_owned(),
    }
}

fn inspect_cli_symlink(paths: &LooseleafPaths, target_path: &Path) -> CliTargetState {
    let Ok(link_dest) = fs::read_link(target_path) else {
        return CliTargetState::OccupiedByForeign {
            description: "unreadable symlink".to_owned(),
        };
    };

    let resolved_dest = if link_dest.is_absolute() {
        link_dest
    } else {
        paths.cli_bin_dir.join(link_dest)
    };

    match fs::canonicalize(&resolved_dest) {
        Ok(canon_dest) => {
            if let Ok(canon_apps) = fs::canonicalize(&paths.apps_dir)
                && let Some(owner_id) = extract_owner_from_apps_path(&canon_apps, &canon_dest)
            {
                return CliTargetState::OwnedByApp { app_id: owner_id };
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let (Some(norm_apps), Some(norm_dest)) = (
                resolve_with_existing_prefix(&paths.apps_dir),
                resolve_with_existing_prefix(&resolved_dest),
            ) && let Some(owner_id) = extract_owner_from_apps_path(&norm_apps, &norm_dest)
            {
                return CliTargetState::OwnedByApp { app_id: owner_id };
            }
        }
        Err(_) => {}
    }

    CliTargetState::OccupiedByForeign {
        description: "symlink to another location".to_owned(),
    }
}

/// Verifies that `command_name` is valid and either available or already owned by `owner_app_id`.
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] if `command_name` is invalid or occupied by another app
/// or foreign entry.
pub fn ensure_cli_target_available(
    paths: &LooseleafPaths,
    owner_app_id: Option<&str>,
    command_name: &str,
) -> Result<(), LooseleafError> {
    if !is_valid_cli_command(command_name) {
        return Err(cli_conflict_error(command_name, "invalid command name"));
    }

    match inspect_cli_target(paths, command_name) {
        CliTargetState::Available => Ok(()),
        CliTargetState::OwnedByApp { app_id: owner } if owner_app_id == Some(owner.as_str()) => {
            Ok(())
        }
        CliTargetState::OwnedByApp { app_id: owner } => Err(cli_conflict_error(
            command_name,
            &format!("Looseleaf app “{owner}”"),
        )),
        CliTargetState::OccupiedByForeign { description } => {
            Err(cli_conflict_error(command_name, &description))
        }
    }
}

/// Exposes `executable_abs` as `paths.cli_bin_dir/<command_name>` via symlink or marked wrapper.
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] if the target is occupied by a foreign entry,
/// or [`LooseleafError::Io`] on filesystem write failure.
pub fn install_cli_exposure(
    paths: &LooseleafPaths,
    app_id: &AppId,
    command_name: &str,
    executable_abs: &Path,
    launch: &LaunchConfig,
) -> Result<(), LooseleafError> {
    ensure_cli_target_available(paths, Some(app_id.as_str()), command_name)?;

    fs::create_dir_all(&paths.cli_bin_dir)?;
    let final_path = paths.cli_bin_dir.join(command_name);

    if launch.arguments.is_empty() && launch.env.is_empty() {
        let tmp_dir = Builder::new()
            .prefix(".looseleaf-cli-")
            .tempdir_in(&paths.cli_bin_dir)?;
        let tmp_link = tmp_dir.path().join("link");
        symlink(executable_abs, &tmp_link)?;
        fs::rename(&tmp_link, final_path)?;
    } else {
        let script = render_cli_wrapper(app_id, executable_abs, &launch.arguments, &launch.env);
        let mut tmp = NamedTempFile::new_in(&paths.cli_bin_dir)?;
        tmp.as_file_mut().write_all(script.as_bytes())?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        tmp.persist(&final_path)
            .map_err(|err| LooseleafError::Io(err.error))?;
    }

    Ok(())
}

/// Removes `paths.cli_bin_dir/<command_name>` only if it is verified to belong to `app_id`.
///
/// # Errors
///
/// Returns [`LooseleafError::Io`] if unlinking the owned entry fails.
pub fn remove_cli_exposure_if_owned(
    paths: &LooseleafPaths,
    app_id: &AppId,
    command_name: &str,
) -> Result<(), LooseleafError> {
    if !is_valid_cli_command(command_name) {
        return Ok(());
    }

    if let CliTargetState::OwnedByApp { app_id: owner } = inspect_cli_target(paths, command_name)
        && owner == app_id.as_str()
    {
        let target_path = paths.cli_bin_dir.join(command_name);
        if target_path.symlink_metadata().is_ok() {
            fs::remove_file(target_path)?;
        }
    }

    Ok(())
}

fn extract_owner_from_apps_path(apps_dir: &Path, candidate: &Path) -> Option<String> {
    let rel = candidate.strip_prefix(apps_dir).ok()?;
    let mut components = rel.components();
    let Some(Component::Normal(first)) = components.next() else {
        return None;
    };
    if components.any(|part| !matches!(part, Component::Normal(_) | Component::CurDir)) {
        return None;
    }

    let owner = first.to_string_lossy().into_owned();
    AppId::parse(&owner).ok()?;
    Some(owner)
}

fn resolve_with_existing_prefix(raw_path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in raw_path.components() {
        match component {
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) => return None,
        }
    }

    let mut suffix = Vec::new();
    let mut cursor = normalized.as_path();
    loop {
        if let Ok(mut resolved) = fs::canonicalize(cursor) {
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        let Some(name) = cursor.file_name() else {
            return Some(normalized);
        };
        suffix.push(name.to_os_string());
        cursor = cursor.parent()?;
    }
}

fn cli_conflict_error(command: &str, description: &str) -> LooseleafError {
    LooseleafError::Message(format!(
        "cannot expose “{command}” in ~/.local/bin because a {description} already exists there"
    ))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn rejects_traversal_cli_symlinks_escaping_apps_dir() {
        let temp = TempDir::new().expect("Create temp");
        let root = temp.path();
        let paths = LooseleafPaths {
            apps_dir: root.join("data/apps"),
            staging_dir: root.join("data/staging"),
            icons_dir: root.join("data/icons"),
            applications_dir: root.join("share/applications"),
            cli_bin_dir: root.join("bin"),
        };
        fs::create_dir_all(paths.apps_dir.join("demo/payload")).expect("Create apps dir");
        fs::create_dir_all(&paths.cli_bin_dir).expect("Create bin dir");
        fs::create_dir_all(root.join("outside")).expect("Create outside dir");
        let outside_bin = root.join("outside/sh");
        fs::write(&outside_bin, b"#!/bin/sh\n").expect("Write outside bin");

        // 1. Live symlink using lexical `apps/demo/..` traversal to an existing outside file.
        let live_escape = paths.apps_dir.join("demo/../../../outside/sh");
        symlink(&live_escape, paths.cli_bin_dir.join("evil-live")).expect("Create live escape");
        assert!(matches!(
            inspect_cli_target(&paths, "evil-live"),
            CliTargetState::OccupiedByForeign { .. }
        ));

        // 2. Dangling symlink using lexical `apps/demo/..` traversal to a missing outside path.
        let dangling_escape = paths.apps_dir.join("demo/../../../outside/missing");
        symlink(&dangling_escape, paths.cli_bin_dir.join("evil-dangling"))
            .expect("Create dangling escape");
        assert!(matches!(
            inspect_cli_target(&paths, "evil-dangling"),
            CliTargetState::OccupiedByForeign { .. }
        ));

        // 3. Valid live and dangling owned symlinks still resolve to OwnedByApp.
        let valid_bin = paths.apps_dir.join("demo/payload/demo");
        fs::write(&valid_bin, b"elf").expect("Write valid bin");
        symlink(&valid_bin, paths.cli_bin_dir.join("demo-live")).expect("Create valid live");
        assert_eq!(
            inspect_cli_target(&paths, "demo-live"),
            CliTargetState::OwnedByApp {
                app_id: "demo".to_owned(),
            }
        );

        let valid_dangling = paths.apps_dir.join("demo/payload/missing");
        symlink(&valid_dangling, paths.cli_bin_dir.join("demo-dangling"))
            .expect("Create valid dangling");
        assert_eq!(
            inspect_cli_target(&paths, "demo-dangling"),
            CliTargetState::OwnedByApp {
                app_id: "demo".to_owned(),
            }
        );
    }
}
