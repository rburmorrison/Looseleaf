use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use looseleaf_apparmor_helper::{
    SYSTEM_APPARMOR_DIR, SYSTEM_HELPER_BIN_PATH, current_effective_uid,
};

use crate::LooseleafError;
use crate::core::apparmor::{AppArmorAbi, AppArmorManagedState};
use crate::core::types::AppId;

const HELPER_BIN_NAME: &str = "looseleaf-apparmor-helper";
const PKEXEC_BIN: &str = "/usr/bin/pkexec";
const USERNS_SYSCTL_PATH: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";
const POLKIT_DISMISSED_EXIT_CODE: i32 = 126;
const POLKIT_NOT_AUTHORIZED_EXIT_CODE: i32 = 127;

/// Detects whether the host restricts unprivileged user namespaces via `AppArmor` and supports
/// per-app profiles managed via `pkexec` + `apparmor_parser`.
#[must_use]
pub fn detect_host_apparmor_support() -> Option<AppArmorAbi> {
    let sysctl = fs::read_to_string(USERNS_SYSCTL_PATH).ok()?;
    if sysctl.trim() != "1" {
        return None;
    }

    let apparmor_dir = Path::new(SYSTEM_APPARMOR_DIR);
    if !apparmor_dir.is_dir() || !Path::new(PKEXEC_BIN).is_file() {
        return None;
    }

    looseleaf_apparmor_helper::find_root_owned_apparmor_parser()?;
    looseleaf_apparmor_helper::detect_abi_in_dir(apparmor_dir)
}

/// Inspects the live on-disk `AppArmor` profile state for `(owner_uid, app_id)` against
/// `expected_target_abs_path`.
#[must_use]
pub fn inspect_installed_profile_state(
    app_id: &AppId,
    owner_uid: u32,
    expected_target_abs_path: &Path,
) -> AppArmorManagedState {
    looseleaf_apparmor_helper::inspect_installed_profile_state_in_dir(
        Path::new(SYSTEM_APPARMOR_DIR),
        app_id.as_str(),
        owner_uid,
        expected_target_abs_path,
    )
}

/// Invokes `pkexec` on the standalone helper binary to write and load
/// `/etc/apparmor.d/looseleaf-u<uid>-<app-id>`.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if the Polkit authentication prompt is dismissed,
/// or [`LooseleafError`] if the helper binary is missing/invalid or elevation/loading fails.
pub fn install_profile_via_pkexec(
    app_id: &AppId,
    target_executable_abs_path: &Path,
) -> Result<(), LooseleafError> {
    run_pkexec_helper(
        "install",
        &[
            OsStr::new("install"),
            OsStr::new("--app-id"),
            OsStr::new(app_id.as_str()),
            OsStr::new("--executable"),
            target_executable_abs_path.as_os_str(),
        ],
    )
}

/// Invokes `pkexec` on the standalone helper binary to unload and remove
/// `/etc/apparmor.d/looseleaf-u<uid>-<app-id>`.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if the Polkit authentication prompt is dismissed,
/// or [`LooseleafError`] if the helper binary is missing/invalid or removal fails.
pub fn remove_profile_via_pkexec(app_id: &AppId) -> Result<(), LooseleafError> {
    run_pkexec_helper(
        "remove",
        &[
            OsStr::new("remove"),
            OsStr::new("--app-id"),
            OsStr::new(app_id.as_str()),
        ],
    )
}

fn run_pkexec_helper(action: &str, args: &[&OsStr]) -> Result<(), LooseleafError> {
    let helper_bin = resolve_helper_binary_path()?;
    let output = Command::new(PKEXEC_BIN)
        .arg(&helper_bin)
        .args(args)
        .output()?;

    interpret_pkexec_output(&output, action)
}

/// Returns a concise status string describing the `looseleaf-apparmor-helper` binary availability.
#[must_use]
pub fn apparmor_helper_status() -> &'static str {
    if looseleaf_apparmor_helper::verify_root_owned_executable(Path::new(SYSTEM_HELPER_BIN_PATH))
        .is_ok()
    {
        return "System helper installed";
    }

    if cfg!(debug_assertions) && resolve_helper_binary_path().is_ok() {
        return "Debug helper available";
    }

    "Not installed"
}

fn resolve_helper_binary_path() -> Result<PathBuf, LooseleafError> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| fs::canonicalize(exe).ok())
        .and_then(|exe| exe.parent().map(|dir| dir.join(HELPER_BIN_NAME)));

    resolve_helper_binary_in(
        Path::new(SYSTEM_HELPER_BIN_PATH),
        sibling.as_deref(),
        current_effective_uid(),
        cfg!(debug_assertions),
    )
}

fn resolve_helper_binary_in(
    system_path: &Path,
    debug_sibling: Option<&Path>,
    caller_uid: u32,
    allow_debug_sibling: bool,
) -> Result<PathBuf, LooseleafError> {
    let system_err = match looseleaf_apparmor_helper::verify_root_owned_executable(system_path) {
        Ok(resolved) => return Ok(resolved),
        Err(err) => err,
    };

    if allow_debug_sibling
        && let Some(sibling_path) = debug_sibling
        && let Ok(meta) = fs::symlink_metadata(sibling_path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
        && (meta.uid() == caller_uid || meta.uid() == 0)
        && (meta.mode() & 0o111) != 0
        && (meta.mode() & 0o002) == 0
        && let Ok(resolved) = fs::canonicalize(sibling_path)
    {
        return Ok(resolved);
    }

    if allow_debug_sibling {
        Err(LooseleafError::Message(format!(
            "AppArmor helper not found at {SYSTEM_HELPER_BIN_PATH} ({system_err}) and no valid debug helper binary was found next to the executable (run cargo build --workspace)."
        )))
    } else {
        Err(LooseleafError::Message(format!(
            "Root-owned AppArmor helper {SYSTEM_HELPER_BIN_PATH} is required in release builds: {system_err}"
        )))
    }
}

fn interpret_pkexec_output(
    output: &std::process::Output,
    action: &str,
) -> Result<(), LooseleafError> {
    if output.status.success() {
        return Ok(());
    }

    if matches!(
        output.status.code(),
        Some(POLKIT_DISMISSED_EXIT_CODE | POLKIT_NOT_AUTHORIZED_EXIT_CODE)
    ) {
        return Err(LooseleafError::Cancelled);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let detail = if stderr.is_empty() {
        format!("exit status {}", output.status)
    } else {
        stderr
    };
    Err(LooseleafError::Message(format!(
        "Failed to {action} AppArmor profile: {detail}"
    )))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn resolves_helper_binary_strictly_by_build_mode_and_permissions() {
        let temp = TempDir::new().expect("Create temp");
        let missing_system = temp.path().join("missing-system-helper");
        let sibling = temp.path().join("looseleaf-apparmor-helper");
        fs::write(&sibling, b"#!/bin/sh\n").expect("Write debug sibling");
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).expect("chmod sibling");
        let uid = fs::metadata(&sibling).expect("Stat sibling").uid();

        // Release builds must refuse debug sibling fallback.
        resolve_helper_binary_in(&missing_system, Some(&sibling), uid, false)
            .expect_err("Release mode must require system root-owned helper");

        // Debug builds accept valid caller-owned executable sibling.
        let resolved = resolve_helper_binary_in(&missing_system, Some(&sibling), uid, true)
            .expect("Debug mode accepts safe caller-owned sibling");
        assert_eq!(
            resolved,
            fs::canonicalize(&sibling).expect("Canonical sibling")
        );

        // World-writable sibling is rejected even in debug mode.
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o777))
            .expect("chmod sibling 777");
        resolve_helper_binary_in(&missing_system, Some(&sibling), uid, true)
            .expect_err("World-writable sibling must be rejected");
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).expect("restore chmod");

        // Symlinked sibling is rejected.
        let symlinked = temp.path().join("symlink-helper");
        symlink(&sibling, &symlinked).expect("Create symlink");
        resolve_helper_binary_in(&missing_system, Some(&symlinked), uid, true)
            .expect_err("Symlinked helper must be rejected");
    }
}
