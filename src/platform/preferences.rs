use std::fs;
use std::io;
use std::path::Path;

use tempfile::Builder;

use crate::LooseleafError;
use crate::core::preferences::UserPreferences;
use crate::platform::fs_ops::write_file_atomic;
use crate::platform::paths::LooseleafPaths;

const MAX_CONFIG_FILE_BYTES: u64 = 256 * 1024;

/// Loads user preferences from `$XDG_CONFIG_HOME/looseleaf/config.toml`.
///
/// Returns [`UserPreferences::default()`] when the config file does not exist yet.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the config path cannot be resolved, the file is a symlink or
/// unreadable, or TOML parsing fails.
pub fn load_preferences() -> Result<UserPreferences, LooseleafError> {
    let config_path = LooseleafPaths::config_file_path()?;
    load_preferences_from_path(&config_path)
}

/// Loads user preferences from `path`, returning defaults when `path` does not exist.
///
/// # Errors
///
/// Returns [`LooseleafError`] if `path` is a symlink or non-regular file, exceeds size limits,
/// cannot be read, or contains invalid TOML.
pub fn load_preferences_from_path(path: &Path) -> Result<UserPreferences, LooseleafError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(UserPreferences::default()),
        Err(err) => return Err(LooseleafError::Io(err)),
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(LooseleafError::Message(format!(
            "Preferences file {} must be a regular file.",
            path.display()
        )));
    }
    if meta.len() > MAX_CONFIG_FILE_BYTES {
        return Err(LooseleafError::Message(format!(
            "Preferences file {} exceeds maximum supported size.",
            path.display()
        )));
    }

    let contents = fs::read_to_string(path)?;
    toml::from_str(&contents)
        .map_err(|err| LooseleafError::Message(format!("Failed to parse preferences: {err}")))
}

/// Loads preferences from disk, falling back to defaults with a warning message on error.
#[must_use]
pub fn load_preferences_or_default() -> (UserPreferences, Option<String>) {
    match load_preferences() {
        Ok(prefs) => (prefs, None),
        Err(err) => (
            UserPreferences::default(),
            Some(format!(
                "Loaded default preferences because config could not be read: {err}"
            )),
        ),
    }
}

/// Persists `prefs` atomically to `$XDG_CONFIG_HOME/looseleaf/config.toml`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if serialization, directory creation, or atomic write fails.
pub fn save_preferences(prefs: &UserPreferences) -> Result<(), LooseleafError> {
    let config_path = LooseleafPaths::config_file_path()?;
    save_preferences_to_path(&config_path, prefs)
}

/// Persists `prefs` atomically to `path`, creating parent directories if needed.
///
/// # Errors
///
/// Returns [`LooseleafError`] if serialization, directory creation, or atomic write fails.
pub fn save_preferences_to_path(
    path: &Path,
    prefs: &UserPreferences,
) -> Result<(), LooseleafError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let serialized = toml::to_string_pretty(prefs).map_err(|err| {
        LooseleafError::Message(format!("Failed to serialize preferences: {err}"))
    })?;
    write_file_atomic(path, serialized)
}

/// Verifies that `path` is an existing, writable directory by creating and removing a probe file.
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] if `path` does not exist, is not a directory, or is not
/// writable by the current user.
pub fn verify_directory_writable(path: &Path) -> Result<(), LooseleafError> {
    if !path.is_dir() {
        return Err(LooseleafError::Message(format!(
            "Selected path {} is not an existing folder.",
            path.display()
        )));
    }

    Builder::new()
        .prefix(".looseleaf-write-check-")
        .tempfile_in(path)
        .map_err(|err| {
            LooseleafError::Message(format!(
                "Selected folder {} is not writable: {err}",
                path.display()
            ))
        })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use tempfile::TempDir;

    use crate::core::preferences::{
        AppImageInstallMode, ArchiveSourceHandling, ColorSchemePreference, InstallDefaults,
        PackageSourceHandling, StoragePreferences,
    };

    use super::*;

    #[test]
    fn missing_config_returns_defaults_and_round_trips_saved_file() {
        let temp = TempDir::new().expect("Create temp");
        let config_path = temp.path().join("looseleaf/config.toml");

        let loaded_missing =
            load_preferences_from_path(&config_path).expect("Missing config returns default");
        assert_eq!(loaded_missing, UserPreferences::default());

        let custom = UserPreferences {
            schema_version: 1,
            color_scheme: ColorSchemePreference::Dark,
            install_defaults: InstallDefaults {
                package_source_handling: PackageSourceHandling::CopyKeepOriginal,
                archive_source_handling: ArchiveSourceHandling::TrashOriginal,
                appimage_mode: AppImageInstallMode::Unpacked,
                expose_in_path: false,
            },
            storage: StoragePreferences {
                data_dir: Some(PathBuf::from("/var/tmp/looseleaf-data")),
                cli_bin_dir: Some(PathBuf::from("/var/tmp/looseleaf-bin")),
            },
        };

        save_preferences_to_path(&config_path, &custom).expect("Save preferences");
        let reloaded = load_preferences_from_path(&config_path).expect("Reload preferences");
        assert_eq!(reloaded, custom);
    }

    #[test]
    fn rejects_symlink_config_file() {
        let temp = TempDir::new().expect("Create temp");
        let target = temp.path().join("real.toml");
        fs::write(&target, "").expect("Write target");
        let link = temp.path().join("config.toml");
        symlink(&target, &link).expect("Create symlink");

        load_preferences_from_path(&link).expect_err("Symlink config must be rejected");
    }

    #[test]
    fn verifies_directory_writability() {
        let temp = TempDir::new().expect("Create temp");
        verify_directory_writable(temp.path()).expect("Temp dir should be writable");

        let file_path = temp.path().join("not-a-dir");
        fs::write(&file_path, b"hi").expect("Write regular file");
        verify_directory_writable(&file_path).expect_err("Regular file is not a writable dir");

        let ro_dir = temp.path().join("readonly");
        fs::create_dir(&ro_dir).expect("Create readonly dir");
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("Set 0555");
        let ro_result = verify_directory_writable(&ro_dir);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).expect("Restore 0755");
        // Skip assertion when running as root (UID 0 bypasses DAC mode bits).
        if crate::platform::apparmor::current_effective_uid() != 0 {
            ro_result.expect_err("Read-only dir should be rejected for non-root users");
        }
    }
}
