use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Current `config.toml` preferences schema version.
pub const PREFERENCES_SCHEMA_VERSION: u32 = 1;

const fn default_schema_version() -> u32 {
    PREFERENCES_SCHEMA_VERSION
}

const fn default_true() -> bool {
    true
}

/// Application color scheme preference mapped to `AdwStyleManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorSchemePreference {
    /// Follow the desktop environment's light or dark preference.
    #[default]
    FollowSystem,
    /// Force the light appearance.
    Light,
    /// Force the dark appearance.
    Dark,
}

/// Default source handling for `AppImage`, directory, and standalone binary installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageSourceHandling {
    /// Move the original file or folder into Looseleaf's managed folder.
    #[default]
    #[serde(rename = "move")]
    MoveToManaged,
    /// Copy into managed storage and leave the original untouched.
    #[serde(rename = "copy")]
    CopyKeepOriginal,
}

/// Default source handling for archive installs (`.tar.*`, `.zip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveSourceHandling {
    /// Leave the original archive file in place.
    #[default]
    #[serde(rename = "keep")]
    KeepOriginal,
    /// Move the original archive file to Trash after installation.
    #[serde(rename = "trash")]
    TrashOriginal,
}

/// Default installation form for Type 2 `AppImage` packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppImageInstallMode {
    /// Keep the single `.AppImage` executable file.
    #[default]
    SingleFile,
    /// Extract the `SquashFS` payload into `payload/` to avoid FUSE requirements.
    Unpacked,
}

/// Pre-selected installation defaults applied when inspecting a new package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallDefaults {
    /// Default source action for `AppImage`, directory, and standalone binary inputs.
    pub package_source_handling: PackageSourceHandling,
    /// Default source action for compressed archive inputs.
    pub archive_source_handling: ArchiveSourceHandling,
    /// Default payload mode for Type 2 `AppImage` inputs.
    pub appimage_mode: AppImageInstallMode,
    /// Whether "Expose in PATH" is enabled by default on new installs.
    #[serde(default = "default_true")]
    pub expose_in_path: bool,
}

impl Default for InstallDefaults {
    fn default() -> Self {
        Self {
            package_source_handling: PackageSourceHandling::default(),
            archive_source_handling: ArchiveSourceHandling::default(),
            appimage_mode: AppImageInstallMode::default(),
            expose_in_path: true,
        }
    }
}

/// Optional custom storage directory overrides (`None` uses XDG defaults).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StoragePreferences {
    /// Custom Looseleaf data directory containing `apps/`, `icons/`, and `staging/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    /// Custom CLI bin directory where command symlinks and wrappers are created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_bin_dir: Option<PathBuf>,
}

/// User preferences persisted at `$XDG_CONFIG_HOME/looseleaf/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPreferences {
    /// Preferences format version (`1`).
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Application color scheme setting.
    pub color_scheme: ColorSchemePreference,
    /// Pre-selected install options.
    pub install_defaults: InstallDefaults,
    /// Custom storage locations.
    pub storage: StoragePreferences,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            schema_version: PREFERENCES_SCHEMA_VERSION,
            color_scheme: ColorSchemePreference::default(),
            install_defaults: InstallDefaults::default(),
            storage: StoragePreferences::default(),
        }
    }
}

/// Identifies which configurable storage directory is being validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDirectoryKind {
    /// Looseleaf data folder containing `apps/`, `icons/`, and `staging/`.
    DataDir,
    /// User CLI bin folder containing exposed command symlinks and wrappers.
    CliBinDir,
}

/// Validation failure returned when choosing a custom storage folder.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DirectoryValidationError {
    /// Selected path is relative rather than absolute.
    #[error("Folder path must be absolute.")]
    NotAbsolute,
    /// Selected path points directly to `/`.
    #[error("Filesystem root cannot be used as a Looseleaf folder.")]
    FilesystemRoot,
    /// Selected path contains `..` traversal components.
    #[error("Folder path cannot contain parent directory references.")]
    ContainsParentTraversal,
    /// Selected path is `$HOME` itself, which cannot safely hold `apps/`, `icons/`, and `staging/` directly.
    #[error("Choose a subfolder rather than your home folder directly.")]
    IsHomeDirectory,
}

/// Validates and normalizes a user-chosen storage directory path.
///
/// # Errors
///
/// Returns [`DirectoryValidationError`] if `candidate` is relative, contains `..`, points to `/`,
/// or equals `home_dir` when validating [`StorageDirectoryKind::DataDir`].
pub fn validate_custom_directory(
    candidate: &Path,
    home_dir: Option<&Path>,
    kind: StorageDirectoryKind,
) -> Result<PathBuf, DirectoryValidationError> {
    if !candidate.is_absolute() {
        return Err(DirectoryValidationError::NotAbsolute);
    }

    let normalized = normalize_absolute_path(candidate)?;
    if normalized == Path::new("/") {
        return Err(DirectoryValidationError::FilesystemRoot);
    }

    if kind == StorageDirectoryKind::DataDir
        && let Some(home) = home_dir
        && home.is_absolute()
        && let Ok(normalized_home) = normalize_absolute_path(home)
        && normalized == normalized_home
    {
        return Err(DirectoryValidationError::IsHomeDirectory);
    }

    Ok(normalized)
}

fn normalize_absolute_path(path: &Path) -> Result<PathBuf, DirectoryValidationError> {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(DirectoryValidationError::ContainsParentTraversal),
            Component::Prefix(_) => return Err(DirectoryValidationError::NotAbsolute),
        }
    }

    Ok(normalized)
}

/// Formats `path` for UI display, substituting `~` when inside `home_dir`.
#[must_use]
pub fn format_display_path(path: &Path, home_dir: Option<&Path>) -> String {
    if let Some(home) = home_dir {
        if path == home {
            return "~".to_owned();
        }
        if let Ok(rel) = path.strip_prefix(home) {
            return format!("~/{}", rel.display());
        }
    }

    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_toml_and_fills_partial_defaults() {
        let empty: UserPreferences = toml::from_str("").expect("Deserialize empty config");
        assert_eq!(empty, UserPreferences::default());
        assert_eq!(empty.schema_version, PREFERENCES_SCHEMA_VERSION);
        assert!(empty.install_defaults.expose_in_path);

        let partial: UserPreferences = toml::from_str(
            r#"
color_scheme = "dark"

[install_defaults]
package_source_handling = "copy"
"#,
        )
        .expect("Deserialize partial config");
        assert_eq!(partial.color_scheme, ColorSchemePreference::Dark);
        assert_eq!(
            partial.install_defaults.package_source_handling,
            PackageSourceHandling::CopyKeepOriginal
        );
        assert_eq!(
            partial.install_defaults.archive_source_handling,
            ArchiveSourceHandling::KeepOriginal
        );
        assert!(partial.install_defaults.expose_in_path);
        assert_eq!(partial.storage, StoragePreferences::default());

        let custom = UserPreferences {
            schema_version: 1,
            color_scheme: ColorSchemePreference::Light,
            install_defaults: InstallDefaults {
                package_source_handling: PackageSourceHandling::CopyKeepOriginal,
                archive_source_handling: ArchiveSourceHandling::TrashOriginal,
                appimage_mode: AppImageInstallMode::Unpacked,
                expose_in_path: false,
            },
            storage: StoragePreferences {
                data_dir: Some(PathBuf::from("/var/home/alice/LooseleafApps")),
                cli_bin_dir: Some(PathBuf::from("/var/home/alice/bin")),
            },
        };
        let serialized = toml::to_string_pretty(&custom).expect("Serialize custom preferences");
        let reparsed: UserPreferences =
            toml::from_str(&serialized).expect("Reparse serialized preferences");
        assert_eq!(reparsed, custom);
    }

    #[test]
    fn validates_custom_directories_and_normalizes_paths() {
        let home = Path::new("/home/alice");

        assert_eq!(
            validate_custom_directory(
                Path::new("relative/dir"),
                Some(home),
                StorageDirectoryKind::DataDir
            ),
            Err(DirectoryValidationError::NotAbsolute)
        );
        assert_eq!(
            validate_custom_directory(Path::new("/"), Some(home), StorageDirectoryKind::DataDir),
            Err(DirectoryValidationError::FilesystemRoot)
        );
        assert_eq!(
            validate_custom_directory(
                Path::new("/home/alice/../bob"),
                Some(home),
                StorageDirectoryKind::CliBinDir
            ),
            Err(DirectoryValidationError::ContainsParentTraversal)
        );
        assert_eq!(
            validate_custom_directory(home, Some(home), StorageDirectoryKind::DataDir),
            Err(DirectoryValidationError::IsHomeDirectory)
        );
        assert_eq!(
            validate_custom_directory(home, Some(home), StorageDirectoryKind::CliBinDir),
            Ok(PathBuf::from("/home/alice"))
        );

        assert_eq!(
            validate_custom_directory(
                Path::new("/home/alice/./Apps/"),
                Some(home),
                StorageDirectoryKind::DataDir
            ),
            Ok(PathBuf::from("/home/alice/Apps"))
        );
    }

    #[test]
    fn formats_display_paths_with_tilde_shorthand() {
        let home = Path::new("/home/alice");
        assert_eq!(format_display_path(home, Some(home)), "~");
        assert_eq!(
            format_display_path(Path::new("/home/alice/.local/bin"), Some(home)),
            "~/.local/bin"
        );
        assert_eq!(
            format_display_path(Path::new("/opt/looseleaf/bin"), Some(home)),
            "/opt/looseleaf/bin"
        );
        assert_eq!(
            format_display_path(Path::new("/home/alice/.local/bin"), None),
            "/home/alice/.local/bin"
        );
    }
}
