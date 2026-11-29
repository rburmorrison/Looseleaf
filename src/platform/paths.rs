use std::env;
use std::path::{Path, PathBuf};

use crate::LooseleafError;
use crate::core::preferences::UserPreferences;
use crate::core::types::AppId;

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
    /// Returns the invoking user's `HOME` directory when set and non-empty.
    #[must_use]
    pub fn home_dir() -> Option<PathBuf> {
        env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// Resolves the user configuration file path (`$XDG_CONFIG_HOME/looseleaf/config.toml`).
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn config_file_path() -> Result<PathBuf, LooseleafError> {
        let home = require_home_dir()?;
        let config_home = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        Ok(resolve_config_file_path(&home, config_home.as_deref()))
    }

    /// Returns the default Looseleaf data directory (`$XDG_DATA_HOME/looseleaf`).
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn default_data_dir() -> Result<PathBuf, LooseleafError> {
        let home = require_home_dir()?;
        let data_home = resolve_data_home(&home, xdg_data_home_env().as_deref());
        Ok(data_home.join("looseleaf"))
    }

    /// Returns the default CLI bin directory (`$HOME/.local/bin`).
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn default_cli_bin_dir() -> Result<PathBuf, LooseleafError> {
        Ok(require_home_dir()?.join(".local/bin"))
    }

    /// Resolves standard XDG Base Directory paths for the current user.
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn from_xdg() -> Result<Self, LooseleafError> {
        let home = require_home_dir()?;
        let data_home = resolve_data_home(&home, xdg_data_home_env().as_deref());
        Ok(Self::from_roots(&data_home, home.join(".local/bin")))
    }

    /// Resolves XDG paths with optional custom `data_dir` and `cli_bin_dir` overrides from `prefs`.
    ///
    /// # Errors
    ///
    /// Returns [`LooseleafError::Message`] if `HOME` is unset or empty.
    pub fn from_xdg_with_preferences(prefs: &UserPreferences) -> Result<Self, LooseleafError> {
        let home = require_home_dir()?;
        let data_home = resolve_data_home(&home, xdg_data_home_env().as_deref());
        Ok(Self::from_env_and_preferences(&home, &data_home, prefs))
    }

    /// Builds isolated Looseleaf paths rooted inside `root` for integration tests.
    #[must_use]
    pub fn for_test_root(root: &Path) -> Self {
        Self::from_roots(&root.join("share"), root.join("bin"))
    }

    /// Returns the Looseleaf data root directory containing `apps/`, `icons/`, and `staging/`.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.apps_dir.parent().unwrap_or(&self.apps_dir)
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

    fn from_env_and_preferences(home: &Path, data_home: &Path, prefs: &UserPreferences) -> Self {
        let looseleaf_root = prefs
            .storage
            .data_dir
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned()
            .unwrap_or_else(|| data_home.join("looseleaf"));
        let cli_bin_dir = prefs
            .storage
            .cli_bin_dir
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned()
            .unwrap_or_else(|| home.join(".local/bin"));

        Self {
            apps_dir: looseleaf_root.join("apps"),
            icons_dir: looseleaf_root.join("icons"),
            staging_dir: looseleaf_root.join("staging"),
            applications_dir: data_home.join("applications"),
            cli_bin_dir,
        }
    }

    pub(crate) fn app_dir(&self, app_id: &AppId) -> PathBuf {
        self.apps_dir.join(app_id.as_str())
    }

    pub(crate) fn desktop_file_name(app_id: &AppId) -> String {
        format!("looseleaf-{app_id}.desktop")
    }

    pub(crate) fn desktop_entry_path(&self, app_id: &AppId) -> PathBuf {
        self.applications_dir.join(Self::desktop_file_name(app_id))
    }
}

fn require_home_dir() -> Result<PathBuf, LooseleafError> {
    LooseleafPaths::home_dir().ok_or_else(|| {
        LooseleafError::Message("could not determine HOME directory for XDG storage".to_owned())
    })
}

fn xdg_data_home_env() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn resolve_data_home(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    xdg_data_home
        .filter(|path| path.is_absolute())
        .map_or_else(|| home.join(".local/share"), Path::to_path_buf)
}

fn resolve_config_file_path(home: &Path, xdg_config_home: Option<&Path>) -> PathBuf {
    let config_home = xdg_config_home
        .filter(|path| path.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_path_buf);
    config_home.join("looseleaf/config.toml")
}

#[cfg(test)]
mod tests {
    use crate::core::preferences::StoragePreferences;

    use super::*;

    #[test]
    fn resolves_custom_data_and_cli_dirs_while_keeping_applications_dir_in_xdg_data_home() {
        let home = Path::new("/home/alice");
        let data_home = Path::new("/home/alice/.local/share");
        let prefs = UserPreferences {
            storage: StoragePreferences {
                data_dir: Some(PathBuf::from("/mnt/fast/looseleaf")),
                cli_bin_dir: Some(PathBuf::from("/home/alice/bin")),
            },
            ..UserPreferences::default()
        };

        let paths = LooseleafPaths::from_env_and_preferences(home, data_home, &prefs);
        assert_eq!(paths.data_dir(), Path::new("/mnt/fast/looseleaf"));
        assert_eq!(paths.apps_dir, PathBuf::from("/mnt/fast/looseleaf/apps"));
        assert_eq!(paths.icons_dir, PathBuf::from("/mnt/fast/looseleaf/icons"));
        assert_eq!(
            paths.staging_dir,
            PathBuf::from("/mnt/fast/looseleaf/staging")
        );
        assert_eq!(
            paths.applications_dir,
            PathBuf::from("/home/alice/.local/share/applications")
        );
        assert_eq!(paths.cli_bin_dir, PathBuf::from("/home/alice/bin"));
    }

    #[test]
    fn ignores_relative_storage_overrides_and_resolves_config_path() {
        let home = Path::new("/home/alice");
        let data_home = Path::new("/home/alice/.local/share");
        let prefs = UserPreferences {
            storage: StoragePreferences {
                data_dir: Some(PathBuf::from("relative/data")),
                cli_bin_dir: None,
            },
            ..UserPreferences::default()
        };

        let paths = LooseleafPaths::from_env_and_preferences(home, data_home, &prefs);
        assert_eq!(
            paths.data_dir(),
            Path::new("/home/alice/.local/share/looseleaf")
        );
        assert_eq!(paths.cli_bin_dir, PathBuf::from("/home/alice/.local/bin"));

        assert_eq!(
            resolve_config_file_path(home, None),
            PathBuf::from("/home/alice/.config/looseleaf/config.toml")
        );
        assert_eq!(
            resolve_config_file_path(home, Some(Path::new("/etc/xdg/alice"))),
            PathBuf::from("/etc/xdg/alice/looseleaf/config.toml")
        );
    }
}
