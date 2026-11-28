use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path};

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
    let Ok(meta) = fs::symlink_metadata(&target_path) else {
        return CliTargetState::Available;
    };

    if meta.file_type().is_symlink() {
        let Ok(link_dest) = fs::read_link(&target_path) else {
            return CliTargetState::OccupiedByForeign {
                description: "unreadable symlink".to_owned(),
            };
        };

        let resolved_dest = if link_dest.is_absolute() {
            link_dest
        } else {
            paths.cli_bin_dir.join(link_dest)
        };

        if let Some(owner_id) = extract_owner_from_apps_path(&paths.apps_dir, &resolved_dest) {
            return CliTargetState::OwnedByApp { app_id: owner_id };
        }

        if let (Ok(canon_apps), Ok(canon_dest)) = (
            fs::canonicalize(&paths.apps_dir),
            fs::canonicalize(&resolved_dest),
        ) && let Some(owner_id) = extract_owner_from_apps_path(&canon_apps, &canon_dest)
        {
            return CliTargetState::OwnedByApp { app_id: owner_id };
        }

        return CliTargetState::OccupiedByForeign {
            description: "symlink to another location".to_owned(),
        };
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
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755))?;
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
    let owner = first.to_string_lossy().into_owned();
    (!owner.is_empty()).then_some(owner)
}

fn cli_conflict_error(command: &str, description: &str) -> LooseleafError {
    LooseleafError::Message(format!(
        "cannot expose “{command}” in ~/.local/bin because a {description} already exists there"
    ))
}
