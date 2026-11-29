use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use gtk4::{gio, prelude::*};
use tempfile::{Builder, NamedTempFile};
use walkdir::WalkDir;

use crate::LooseleafError;
use crate::core::safety::validate_symlink_target;
use crate::extract::{CancelToken, copy_with_cancel, verify_all_symlinks_contained};

/// Atomically writes `contents` to `final_path` via a sibling `NamedTempFile`.
///
/// # Errors
///
/// Returns [`LooseleafError::Io`] if creating, writing, or persisting the temp file fails.
pub fn write_file_atomic(
    final_path: &Path,
    contents: impl AsRef<[u8]>,
) -> Result<(), LooseleafError> {
    write_file_atomic_with_mode(final_path, contents, 0o600)
}

pub(crate) fn write_file_atomic_with_mode(
    final_path: &Path,
    contents: impl AsRef<[u8]>,
    mode: u32,
) -> Result<(), LooseleafError> {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.as_file_mut().write_all(contents.as_ref())?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    tmp.persist(final_path)
        .map_err(|err| LooseleafError::Io(err.error))?;
    Ok(())
}

pub(crate) fn canonicalize_existing_prefix(raw_path: &Path) -> Option<PathBuf> {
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

/// Moves `src` to `dst` using `rename`, falling back to staged recursive copy + source removal
/// across filesystems (`EXDEV`).
///
/// # Errors
///
/// Returns [`LooseleafError`] if moving or copying fails or is cancelled.
pub fn move_path_or_copy_fallback(
    src: &Path,
    dst: &Path,
    cancel: &CancelToken,
) -> Result<(), LooseleafError> {
    if cancel.is_cancelled() {
        return Err(LooseleafError::Cancelled);
    }

    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_error(&err) => {
            let parent = dst.parent().unwrap_or_else(|| Path::new("."));
            let tmp_dir = Builder::new()
                .prefix(".looseleaf-move-")
                .tempdir_in(parent)?;
            let tmp_dst = tmp_dir.path().join("payload");

            copy_recursive(src, &tmp_dst, cancel)?;
            fs::rename(&tmp_dst, dst)?;

            if let Err(remove_err) = remove_any_path(src) {
                let _ = remove_any_path(dst);
                return Err(remove_err);
            }

            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Recursively copies a file or directory tree from `src` to `dst`, validating that every
/// internal symlink (including dangling symlinks) remains inside `src`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if cancelled, a symlink escapes root, or reading/writing fails.
pub fn copy_recursive(src: &Path, dst: &Path, cancel: &CancelToken) -> Result<(), LooseleafError> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_single_file(
            src,
            dst,
            (meta.permissions().mode() & 0o755) | 0o600,
            cancel,
        )?;
        return Ok(());
    }

    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source path is neither a regular file nor a directory",
        )
        .into());
    }

    let canonical_root = fs::canonicalize(src)?;
    fs::create_dir_all(dst)?;
    let mut deferred_dir_modes = vec![(
        dst.to_path_buf(),
        (meta.permissions().mode() & 0o755) | 0o700,
    )];

    for entry_res in WalkDir::new(src).min_depth(1).follow_links(false) {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        let entry = entry_res.map_err(io::Error::from)?;
        let entry_src = entry.path();
        let entry_rel = entry_src.strip_prefix(src).map_err(io::Error::other)?;
        let entry_dst = dst.join(entry_rel);
        let entry_meta = fs::symlink_metadata(entry_src)?;

        if entry_meta.file_type().is_symlink() {
            let target = fs::read_link(entry_src)?;
            validate_symlink_target(entry_rel, &target)?;
            if let Ok(resolved) = fs::canonicalize(entry_src)
                && !resolved.starts_with(&canonical_root)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "symlink {} points outside source folder",
                        entry_src.display()
                    ),
                )
                .into());
            }
            symlink(target, &entry_dst)?;
        } else if entry_meta.is_dir() {
            fs::create_dir_all(&entry_dst)?;
            deferred_dir_modes.push((entry_dst, (entry_meta.permissions().mode() & 0o755) | 0o700));
        } else if entry_meta.is_file() {
            copy_single_file(
                entry_src,
                &entry_dst,
                (entry_meta.permissions().mode() & 0o755) | 0o600,
                cancel,
            )?;
        }
    }

    for (dir_path, mode) in deferred_dir_modes.into_iter().rev() {
        fs::set_permissions(dir_path, fs::Permissions::from_mode(mode))?;
    }

    verify_all_symlinks_contained(dst)?;

    Ok(())
}

/// Computes total byte size of a file or directory without following symlinks.
#[must_use]
pub fn compute_dir_size_bytes(path: &Path) -> u64 {
    WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .fold(0_u64, |acc, meta| acc.saturating_add(meta.len()))
}

/// Ensures safe executable permission bits (`0o755`) on `path`, stripping special and write bits.
///
/// # Errors
///
/// Returns [`LooseleafError`] if reading or updating file permissions fails.
pub fn ensure_executable_mode(path: &Path) -> Result<(), LooseleafError> {
    let _meta = fs::metadata(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Strips world/group-writable (`0o022`) and special (`0o7000`) permission bits across `root`.
///
/// # Errors
///
/// Returns [`LooseleafError::Io`] if traversing or updating permissions fails.
pub fn sanitize_tree_permissions(root: &Path) -> Result<(), LooseleafError> {
    let mut deferred_dirs = Vec::new();

    for entry_res in WalkDir::new(root).follow_links(false) {
        let entry = entry_res.map_err(io::Error::from)?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            continue;
        }

        let current_mode = meta.permissions().mode();
        if meta.is_dir() {
            let clean_mode = (current_mode & 0o755) | 0o700;
            if (current_mode & 0o7777) != clean_mode {
                deferred_dirs.push((entry.path().to_path_buf(), clean_mode));
            }
        } else if meta.is_file() {
            let clean_mode = (current_mode & 0o755) | 0o600;
            if (current_mode & 0o7777) != clean_mode {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(clean_mode))?;
            }
        }
    }

    for (dir_path, clean_mode) in deferred_dirs.into_iter().rev() {
        fs::set_permissions(dir_path, fs::Permissions::from_mode(clean_mode))?;
    }

    Ok(())
}

/// Moves a local file or folder to the `FreeDesktop` Trash via `gio::File::trash`.
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] if moving to Trash fails.
pub fn trash_path(path: &Path) -> Result<(), LooseleafError> {
    let file = gio::File::for_path(path);
    file.trash(gio::Cancellable::NONE).map_err(|err| {
        LooseleafError::Message(format!("Could not move {} to Trash: {err}", path.display()))
    })
}

/// Removes a file, symlink, or directory tree at `path`.
///
/// # Errors
///
/// Returns [`LooseleafError::Io`] if removal fails.
pub fn remove_any_path(path: &Path) -> Result<(), LooseleafError> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn copy_single_file(
    src: &Path,
    dst: &Path,
    mode: u32,
    cancel: &CancelToken,
) -> Result<(), LooseleafError> {
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    copy_with_cancel(&mut reader, &mut writer, cancel)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn is_cross_device_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::CrossesDevices || err.raw_os_error() == Some(18)
}
