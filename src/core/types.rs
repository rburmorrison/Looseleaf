use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Current `looseleaf.toml` manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Validated lowercase application identifier slug (`[a-z0-9-]`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AppId(String);

/// Error returned when constructing an [`AppId`] from an invalid string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid Looseleaf app_id “{value}”")]
pub struct InvalidAppIdError {
    /// Original invalid candidate string.
    pub value: String,
}

impl AppId {
    /// Validates and constructs an [`AppId`] containing `[a-z0-9-]` without leading/trailing `-`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidAppIdError`] if `raw` is empty, starts or ends with `-`, or contains
    /// characters outside lowercase ASCII letters, digits, and hyphens.
    pub fn parse(raw: &str) -> Result<Self, InvalidAppIdError> {
        if raw.is_empty()
            || raw.starts_with('-')
            || raw.ends_with('-')
            || !raw
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            return Err(InvalidAppIdError {
                value: raw.to_owned(),
            });
        }

        Ok(Self(raw.to_owned()))
    }

    /// Returns the underlying validated slug string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AppId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Package installation form persisted in `looseleaf.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestPackageKind {
    /// Single `.AppImage` binary inside `apps/<app-id>/`.
    #[serde(rename = "appimage")]
    AppImage,
    /// Extracted `SquashFS` payload inside `apps/<app-id>/payload/`.
    #[serde(rename = "appimage_unpacked")]
    AppImageUnpacked,
    /// Loose directory or extracted archive inside `apps/<app-id>/payload/`.
    Directory,
    /// Standalone executable or script inside `apps/<app-id>/payload/`.
    Binary,
}

/// Source-of-truth per-application manifest stored at `apps/<app-id>/looseleaf.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    /// Manifest format version (`1`).
    pub schema_version: u32,
    /// Unique Looseleaf identifier slug.
    pub app_id: String,
    /// Human-readable display name.
    pub name: String,
    /// Storage layout variant for the installed payload.
    pub package_kind: ManifestPackageKind,
    /// RFC 3339 UTC timestamp when first installed.
    pub installed_at: String,
    /// RFC 3339 UTC timestamp of the most recent install or update.
    pub updated_at: String,
    /// Filename or folder name of the original source package.
    pub source_origin_name: String,
    /// Total installed payload size in bytes.
    pub size_bytes: u64,
    /// Executable launch configuration.
    pub launch: LaunchConfig,
    /// Desktop entry, icon, and CLI exposure configuration.
    pub desktop: DesktopConfig,
    /// Optional managed `AppArmor` profile metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apparmor: Option<AppArmorConfig>,
}

/// Managed `AppArmor` profile metadata persisted in `looseleaf.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppArmorConfig {
    /// Filename inside `/etc/apparmor.d/` (always `looseleaf-<app-id>`).
    pub profile_file_name: String,
    /// Target executable path relative to `apps/<app-id>/` covered by the profile.
    pub target_executable_relpath: String,
}

/// Launch configuration section in `looseleaf.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchConfig {
    /// Executable path relative to `apps/<app-id>/`.
    pub executable_relpath: String,
    /// Working directory relative to `apps/<app-id>/`.
    pub working_dir_relpath: String,
    /// Extra command-line arguments appended when launching.
    #[serde(default)]
    pub arguments: Vec<String>,
    /// Whether the application runs in a terminal emulator.
    #[serde(default)]
    pub terminal: bool,
    /// Deterministic map of environment variables exported at launch.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Desktop integration section in `looseleaf.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopConfig {
    /// Filename inside `$XDG_DATA_HOME/applications/`.
    pub desktop_file_name: String,
    /// Managed icon filename inside `icons/`, if not using generic fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_file_name: Option<String>,
    /// Optional desktop entry `Comment` string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// `FreeDesktop` categories list.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Optional `StartupWMClass` string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_wm_class: Option<String>,
    /// Optional `MimeType` list.
    #[serde(default)]
    pub mime_types: Vec<String>,
    /// Optional command name exposed in `~/.local/bin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_symlink_name: Option<String>,
}

/// Ownership state of a candidate command path in `~/.local/bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliTargetState {
    /// Target path does not exist and is free to claim.
    Available,
    /// Target is a symlink or marked wrapper owned by a Looseleaf-managed app.
    OwnedByApp {
        /// Identifier of the Looseleaf application owning this entry.
        app_id: String,
    },
    /// Target belongs to another program or user file and must not be overwritten.
    OccupiedByForeign {
        /// Human-readable description of the existing entry.
        description: String,
    },
}

/// Parsed `[Desktop Entry]` fields harvested from a source package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedDesktopMetadata {
    /// Relative path inside the inspected package.
    pub source_relpath: String,
    /// Filename stem without `.desktop` extension.
    pub desktop_id_stem: String,
    /// Parsed `Name` value, if present.
    pub name: Option<String>,
    /// Parsed `Comment` value, if present.
    pub comment: Option<String>,
    /// Basename of the `Exec` target command, if parsed.
    pub exec_basename: Option<String>,
    /// Parsed `Icon` name or relative path, if present.
    pub icon: Option<String>,
    /// Parsed semicolon-separated `Categories`.
    pub categories: Vec<String>,
    /// Parsed `StartupWMClass`, if present.
    pub startup_wm_class: Option<String>,
    /// Parsed semicolon-separated `MimeType` list.
    pub mime_types: Vec<String>,
    /// Parsed `Terminal` flag.
    pub terminal: bool,
    /// Parsed `NoDisplay` flag.
    pub no_display: bool,
}

/// Metadata extracted passively from an Electron bundle's `package.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ElectronPackageMetadata {
    /// Unformatted package `name` field (often matches `WMClass`).
    pub name: Option<String>,
    /// Human-readable `productName` field.
    pub product_name: Option<String>,
    /// Package `description` field.
    pub description: Option<String>,
}
