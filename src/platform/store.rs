use std::fs;
use std::path::{Path, PathBuf};

use tempfile::Builder;

use crate::LooseleafError;
use crate::core::types::{AppId, AppManifest};
use crate::platform::fs_ops::{remove_any_path, write_file_atomic};
use crate::platform::paths::LooseleafPaths;

/// Filename of the per-application manifest stored inside `apps/<app-id>/`.
pub const MANIFEST_FILE_NAME: &str = "looseleaf.toml";
const MAX_MANIFEST_FILE_BYTES: u64 = 1024 * 1024;

/// Loads all valid `looseleaf.toml` manifests under `paths.apps_dir`.
#[must_use]
pub fn load_all_manifests(paths: &LooseleafPaths) -> Vec<AppManifest> {
    let Ok(entries) = fs::read_dir(&paths.apps_dir) else {
        return Vec::new();
    };

    let mut manifests = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.file_type() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }

        let manifest_path = entry.path().join(MANIFEST_FILE_NAME);
        let Ok(manifest_meta) = fs::symlink_metadata(&manifest_path) else {
            continue;
        };
        if manifest_meta.file_type().is_symlink()
            || !manifest_meta.is_file()
            || manifest_meta.len() > MAX_MANIFEST_FILE_BYTES
        {
            continue;
        }

        let Ok(contents) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        if let Ok(manifest) = toml::from_str::<AppManifest>(&contents)
            && AppId::parse(&manifest.app_id).is_ok()
            && entry.file_name().to_string_lossy() == manifest.app_id
        {
            manifests.push(manifest);
        }
    }

    manifests.sort_by(|left, right| left.app_id.cmp(&right.app_id));
    manifests
}

/// Atomically writes `manifest` to `<app_dir>/looseleaf.toml`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if TOML serialization or atomic write/rename fails.
pub fn write_manifest_atomic(app_dir: &Path, manifest: &AppManifest) -> Result<(), LooseleafError> {
    let serialized = toml::to_string_pretty(manifest)
        .map_err(|err| LooseleafError::Message(format!("Failed to serialize manifest: {err}")))?;
    write_file_atomic(&app_dir.join(MANIFEST_FILE_NAME), serialized)
}

/// Allocates a unique ephemeral directory under `paths.staging_dir`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if creating the staging directory fails.
pub fn create_staging_dir(paths: &LooseleafPaths) -> Result<PathBuf, LooseleafError> {
    fs::create_dir_all(&paths.staging_dir)?;
    Ok(Builder::new()
        .prefix("run-")
        .tempdir_in(&paths.staging_dir)?
        .keep())
}

/// Best-effort cleanup of leftover staging directories from interrupted runs.
pub fn sweep_stale_staging(paths: &LooseleafPaths) {
    let Ok(entries) = fs::read_dir(&paths.staging_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let _ = remove_any_path(&entry.path());
    }
}
