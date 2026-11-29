use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::LooseleafError;
use crate::core::image_probe::IconFormat;
use crate::core::safety::sanitize_archive_relpath;
use crate::core::types::AppId;
use crate::platform::fs_ops::write_file_atomic;
use crate::platform::paths::LooseleafPaths;

const MAX_ICON_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Copies `source_icon` atomically into `paths.icons_dir/<app_id>.<ext>` and cleans stale extensions.
///
/// # Errors
///
/// Returns [`LooseleafError`] if reading `source_icon` or writing the managed icon fails.
pub fn install_icon_file(
    paths: &LooseleafPaths,
    app_id: &AppId,
    source_icon: &Path,
) -> Result<String, LooseleafError> {
    fs::create_dir_all(&paths.icons_dir)?;

    let meta = fs::metadata(source_icon)?;
    if !meta.is_file() || meta.len() > MAX_ICON_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "icon file must be a regular file within size limits",
        )
        .into());
    }

    let bytes = fs::read(source_icon)?;
    let ext = IconFormat::from_path(source_icon)
        .or_else(|| IconFormat::sniff_from_bytes(&bytes))
        .map_or("png", IconFormat::extension);

    let file_name = format!("{app_id}.{ext}");
    write_file_atomic(&paths.icons_dir.join(&file_name), &bytes)?;
    remove_other_app_icons(paths, app_id, Some(&file_name));
    Ok(file_name)
}

/// Resolves a manifest `icon_file_name` only when it stays strictly inside `paths.icons_dir`.
#[must_use]
pub fn resolve_managed_icon_path(paths: &LooseleafPaths, icon_file_name: &str) -> Option<PathBuf> {
    let safe_rel = sanitize_archive_relpath(Path::new(icon_file_name)).ok()?;
    if safe_rel.components().count() != 1 {
        return None;
    }

    let candidate = paths.icons_dir.join(safe_rel);
    let lstat = fs::symlink_metadata(&candidate).ok()?;
    if lstat.file_type().is_symlink() || !lstat.is_file() {
        return None;
    }

    let canon_icons_dir = fs::canonicalize(&paths.icons_dir).ok()?;
    let canon_icon = fs::canonicalize(&candidate).ok()?;
    (canon_icon.starts_with(&canon_icons_dir) && canon_icon.is_file()).then_some(canon_icon)
}

/// Returns all managed icon file paths currently belonging to `app_id`.
#[must_use]
pub fn list_app_icon_paths(paths: &LooseleafPaths, app_id: &AppId) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(&paths.icons_dir) else {
        return Vec::new();
    };
    let prefix = format!("{app_id}.");

    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect()
}

/// Removes any managed icon files belonging to `app_id`.
pub fn remove_app_icons(paths: &LooseleafPaths, app_id: &AppId) {
    remove_other_app_icons(paths, app_id, None);
}

/// Atomically writes a `.desktop` file into `paths.applications_dir`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if directory creation or atomic file write fails.
pub fn write_desktop_entry_atomic(
    paths: &LooseleafPaths,
    desktop_file_name: &str,
    contents: &str,
) -> Result<PathBuf, LooseleafError> {
    fs::create_dir_all(&paths.applications_dir)?;
    let final_path = paths.applications_dir.join(desktop_file_name);
    write_file_atomic(&final_path, contents)?;
    Ok(final_path)
}

/// Runs `update-desktop-database` on `paths.applications_dir` on a best-effort basis.
pub fn refresh_desktop_database_best_effort(paths: &LooseleafPaths) {
    let _ = Command::new("update-desktop-database")
        .arg(&paths.applications_dir)
        .output();
}

fn remove_other_app_icons(paths: &LooseleafPaths, app_id: &AppId, keep_file_name: Option<&str>) {
    for path in list_app_icon_paths(paths, app_id) {
        let matches_keep =
            keep_file_name.is_some_and(|keep| path.file_name().is_some_and(|name| name == keep));
        if !matches_keep {
            let _ = fs::remove_file(path);
        }
    }
}
