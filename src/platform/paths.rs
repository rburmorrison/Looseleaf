use std::env;
use std::path::{Path, PathBuf};

use crate::LooseleafError;

/// Resolved XDG and user directories managed by Looseleaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LooseleafPaths {
    /// Directory containing per-app subdirectories (`~/.local/share/looseleaf/apps`).
    pub apps_dir: PathBuf,
    /// Directory containing extracted/chosen icons (`~/.local/share/looseleaf/icons`).
    pub icons_dir: PathBuf,
    /// Ephemeral staging directory for extraction and atomic updates (`~/.local/share/looseleaf/staging`).
    pub staging_dir: PathBuf,
    /// `FreeDesktop` desktop entry directory (`~/.local/share/applications`).
    pub applications_dir: PathBuf,
    /// User CLI bin directory (`~/.local/bin`).
    pub cli_bin_dir: PathBuf,
}

impl LooseleafPaths {
    /// Resolves standard XDG Base Directory paths for the current user.
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn from_xdg() -> Result<Self, LooseleafError> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                LooseleafError::Message(
                    "could not determine HOME directory for XDG storage".to_owned(),
                )
            })?;

        let data_home = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));

        Ok(Self::from_roots(&data_home, home.join(".local/bin")))
    }

    /// Builds isolated Looseleaf paths rooted inside `root` for integration tests.
    #[must_use]
    pub fn for_test_root(root: &Path) -> Self {
        Self::from_roots(&root.join("share"), root.join("bin"))
    }

    fn from_roots(data_home: &Path, cli_bin_dir: PathBuf) -> Self {
        let looseleaf_root = data_home.join("looseleaf");

        Self {
            apps_dir: looseleaf_root.join("apps"),
            icons_dir: looseleaf_root.join("icons"),
            staging_dir: looseleaf_root.join("staging"),
            applications_dir: data_home.join("applications"),
            cli_bin_dir,
        }
    }
}
