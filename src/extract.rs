pub mod appimage;
pub mod archive;
pub mod asar;
pub mod scanner;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use walkdir::WalkDir;

use crate::LooseleafError;
use crate::core::elf::{ElfHeaderInfo, ElfProgramHeaderSummary, classify_from_program_headers};
use crate::core::heuristics::RawIconCandidate;
use crate::core::image_probe::{IconFormat, is_valid_svg, probe_raster_dimensions};
use crate::core::safety::{PathSafetyError, sanitize_archive_relpath, validate_symlink_target};
use crate::extract::asar::{AsarInspection, inspect_asar_with_budget};

pub(crate) const MAX_CACHED_ICONS_PER_INSPECTION: usize = 128;
pub(crate) const MAX_CACHED_ICON_BYTES_PER_INSPECTION: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_EXTRACTED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub(crate) const MAX_EXTRACTED_ENTRIES: usize = 250_000;

/// Safety budget capping cumulative unpacked bytes and entry count during extraction.
#[derive(Debug, Clone)]
pub(crate) struct ExtractionBudget {
    extracted_bytes: u64,
    extracted_entries: usize,
    max_bytes: u64,
    max_entries: usize,
}

impl Default for ExtractionBudget {
    fn default() -> Self {
        Self::with_limits(MAX_EXTRACTED_BYTES, MAX_EXTRACTED_ENTRIES)
    }
}

impl ExtractionBudget {
    pub(crate) const fn with_limits(max_bytes: u64, max_entries: usize) -> Self {
        Self {
            extracted_bytes: 0,
            extracted_entries: 0,
            max_bytes,
            max_entries,
        }
    }

    pub(crate) fn record_entry(&mut self) -> Result<(), LooseleafError> {
        if self.extracted_entries >= self.max_entries {
            return Err(LooseleafError::Message(format!(
                "Package exceeds the maximum supported limit of {} entries.",
                self.max_entries
            )));
        }
        self.extracted_entries += 1;
        Ok(())
    }

    pub(crate) fn record_bytes(&mut self, delta: u64) -> Result<(), LooseleafError> {
        let next = self.extracted_bytes.checked_add(delta).ok_or_else(|| {
            LooseleafError::Message("Package extracted size overflowed safety limits.".to_owned())
        })?;
        if next > self.max_bytes {
            return Err(LooseleafError::Message(
                "Package exceeds the maximum supported unpacked size limit.".to_owned(),
            ));
        }
        self.extracted_bytes = next;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct IconCacheBudget {
    cached_count: usize,
    cached_bytes: u64,
}

impl IconCacheBudget {
    pub(crate) const fn is_exhausted(&self) -> bool {
        self.cached_count >= MAX_CACHED_ICONS_PER_INSPECTION
            || self.cached_bytes >= MAX_CACHED_ICON_BYTES_PER_INSPECTION
    }

    pub(crate) const fn can_fit(&self, byte_len: u64) -> bool {
        !self.is_exhausted()
            && self.cached_bytes.saturating_add(byte_len) <= MAX_CACHED_ICON_BYTES_PER_INSPECTION
    }
}

/// Cooperative cancellation token shared between the UI dialog and background workers.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// Creates a new uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals cancellation to any worker polling this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Reports whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Copies bytes from `src` to `dst` in 64 KiB chunks while checking `cancel` and retrying
/// interrupted reads.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if cancelled or [`LooseleafError::Io`] on read/write error.
pub fn copy_with_cancel(
    src: &mut dyn Read,
    dst: &mut dyn Write,
    cancel: &CancelToken,
) -> Result<(), LooseleafError> {
    let mut unlimited = ExtractionBudget::with_limits(u64::MAX, usize::MAX);
    copy_with_cancel_and_budget(src, dst, cancel, &mut unlimited)
}

pub(crate) fn copy_with_cancel_and_budget(
    src: &mut dyn Read,
    dst: &mut dyn Write,
    cancel: &CancelToken,
    budget: &mut ExtractionBudget,
) -> Result<(), LooseleafError> {
    let mut buffer = vec![0_u8; 64 * 1024].into_boxed_slice();
    loop {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        match src.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(bytes_read) => {
                budget.record_bytes(u64::try_from(bytes_read).unwrap_or(u64::MAX))?;
                dst.write_all(&buffer[..bytes_read])?;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(LooseleafError::Io(err)),
        }
    }
}

pub(crate) fn cache_icon_candidate(
    icon_out_dir: &Path,
    virtual_relpath: String,
    format: IconFormat,
    bytes: &[u8],
    is_dir_icon: bool,
    from_asar: bool,
    budget: &mut IconCacheBudget,
) -> Result<Option<RawIconCandidate>, LooseleafError> {
    if budget.is_exhausted() {
        return Ok(None);
    }

    let bytes_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let dimensions = match format {
        IconFormat::Png | IconFormat::Ico => {
            let Some(dims) = probe_raster_dimensions(bytes) else {
                return Ok(None);
            };
            Some(dims)
        }
        IconFormat::Svg => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Ok(None);
            };
            if !is_valid_svg(text) {
                return Ok(None);
            }
            None
        }
    };

    fs::create_dir_all(icon_out_dir)?;
    let digest = blake3::hash(bytes);
    let cached_path = icon_out_dir.join(format!("{}.{}", digest.to_hex(), format.extension()));
    if !cached_path.exists() {
        if !budget.can_fit(bytes_len) {
            return Ok(None);
        }
        fs::write(&cached_path, bytes)?;
        budget.cached_bytes = budget.cached_bytes.saturating_add(bytes_len);
    }

    budget.cached_count += 1;
    Ok(Some(RawIconCandidate {
        source_path: cached_path,
        virtual_relpath,
        format,
        dimensions,
        content_hash: *digest.as_bytes(),
        is_dir_icon,
        from_asar,
    }))
}

pub(crate) fn read_elf_program_headers(
    file: &mut File,
    info: &ElfHeaderInfo,
) -> Result<ElfProgramHeaderSummary, LooseleafError> {
    let phdr_total = usize::from(info.e_phentsize).saturating_mul(usize::from(info.e_phnum));
    if info.e_phoff == 0 || phdr_total == 0 || phdr_total > 1024 * 1024 {
        return Ok(classify_from_program_headers(info, &[]));
    }

    file.seek(SeekFrom::Start(info.e_phoff))?;
    let mut phdr_buf = vec![0_u8; phdr_total];
    file.read_exact(&mut phdr_buf)?;
    Ok(classify_from_program_headers(info, &phdr_buf))
}

pub(crate) fn ensure_no_symlink_ancestors(
    root: &Path,
    relpath: &Path,
) -> Result<(), LooseleafError> {
    let mut current = root.to_path_buf();
    let Some(parent) = relpath.parent() else {
        return Ok(());
    };

    for component in parent.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        current.push(part);
        if let Ok(meta) = fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            return Err(PathSafetyError::SymlinkEscapesRoot.into());
        }
    }

    Ok(())
}

pub(crate) fn prepare_output_path(root: &Path, relpath: &Path) -> Result<PathBuf, LooseleafError> {
    ensure_no_symlink_ancestors(root, relpath)?;
    let target_path = root.join(relpath);

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&target_path) {
        if meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("cannot overwrite directory {}", target_path.display()),
            )
            .into());
        }
        fs::remove_file(&target_path)?;
    }

    Ok(target_path)
}

pub(crate) fn create_validated_symlink(
    root: &Path,
    relpath: &Path,
    link_target: &Path,
) -> Result<(), LooseleafError> {
    validate_symlink_target(relpath, link_target)?;
    let target_path = prepare_output_path(root, relpath)?;
    symlink(link_target, target_path)?;
    Ok(())
}

/// Verifies every symlink inside `root` resolves strictly within `root` even across chained
/// or dangling symlinks.
pub(crate) fn verify_all_symlinks_contained(root: &Path) -> Result<(), LooseleafError> {
    let canonical_root = fs::canonicalize(root)?;

    for entry_res in WalkDir::new(root).min_depth(1).follow_links(false) {
        let entry = entry_res.map_err(io::Error::from)?;
        if !entry.file_type().is_symlink() {
            continue;
        }

        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| PathSafetyError::SymlinkEscapesRoot)?;
        let safe_rel = sanitize_archive_relpath(rel)?;
        let link_target = fs::read_link(entry.path())?;
        validate_symlink_target(&safe_rel, &link_target)?;

        if let Ok(resolved) = fs::canonicalize(entry.path())
            && !resolved.starts_with(&canonical_root)
        {
            return Err(PathSafetyError::SymlinkEscapesRoot.into());
        }

        verify_symlink_chain_inside_root(root, &safe_rel, &link_target)?;
    }

    Ok(())
}

fn verify_symlink_chain_inside_root(
    root: &Path,
    start_rel: &Path,
    initial_target: &Path,
) -> Result<(), LooseleafError> {
    const MAX_SYMLINK_EXPANSIONS: usize = 40;

    let mut active_links = HashSet::new();
    active_links.insert(start_rel.to_path_buf());
    let mut remaining_expansions = MAX_SYMLINK_EXPANSIONS;

    let mut stack: Vec<PathBuf> = start_rel
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|component| match component {
                    Component::Normal(part) => Some(PathBuf::from(part)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    resolve_target_components_in_root(
        root,
        &mut stack,
        initial_target,
        &mut active_links,
        &mut remaining_expansions,
    )
}

fn resolve_target_components_in_root(
    root: &Path,
    stack: &mut Vec<PathBuf>,
    target: &Path,
    active_links: &mut HashSet<PathBuf>,
    remaining_expansions: &mut usize,
) -> Result<(), LooseleafError> {
    if target.as_os_str().is_empty() {
        return Err(PathSafetyError::EmptyPath.into());
    }
    if target.is_absolute() {
        return Err(PathSafetyError::AbsolutePath.into());
    }

    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                if part.as_encoded_bytes().contains(&0) {
                    return Err(PathSafetyError::InvalidComponent.into());
                }
                stack.push(PathBuf::from(part));

                let rel: PathBuf = stack.iter().collect();
                let disk_path = root.join(&rel);
                if let Ok(meta) = fs::symlink_metadata(&disk_path)
                    && meta.file_type().is_symlink()
                {
                    if *remaining_expansions == 0 || !active_links.insert(rel.clone()) {
                        return Err(PathSafetyError::SymlinkEscapesRoot.into());
                    }
                    *remaining_expansions -= 1;
                    let nested_target = fs::read_link(&disk_path)?;
                    stack.pop();
                    let nested_result = resolve_target_components_in_root(
                        root,
                        stack,
                        &nested_target,
                        active_links,
                        remaining_expansions,
                    );
                    active_links.remove(&rel);
                    nested_result?;
                }
            }
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(PathSafetyError::SymlinkEscapesRoot.into());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(PathSafetyError::AbsolutePath.into());
            }
        }
    }

    Ok(())
}

pub(crate) fn inspect_asar_if_present(
    asar_path: &Path,
    icon_out_dir: &Path,
    cancel: &CancelToken,
    budget: &mut IconCacheBudget,
) -> Result<Option<AsarInspection>, LooseleafError> {
    match inspect_asar_with_budget(asar_path, icon_out_dir, cancel, budget) {
        Ok(asar_info) => Ok(Some(asar_info)),
        Err(LooseleafError::Cancelled) => Err(LooseleafError::Cancelled),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn allows_shared_directory_symlinks_and_rejects_cycles_or_escapes() {
        // Shared FHS-style compat symlink crossed twice in one resolution chain must pass.
        let valid_dir = TempDir::new().expect("Create temp");
        let root = valid_dir.path();
        fs::create_dir_all(root.join("usr/lib")).expect("Create usr/lib");
        fs::create_dir_all(root.join("usr/bin")).expect("Create usr/bin");
        fs::write(root.join("usr/lib/bar"), b"target").expect("Write bar");
        symlink("lib", root.join("usr/lib64")).expect("Create lib64 -> lib");
        symlink("../lib64/bar", root.join("usr/lib/foo")).expect("Create foo -> ../lib64/bar");
        symlink("../lib64/foo", root.join("usr/bin/tool")).expect("Create tool -> ../lib64/foo");
        verify_all_symlinks_contained(root)
            .expect("Shared FHS compat symlink chain inside root must pass");

        // Symlink cycle must still fail.
        let cycle_dir = TempDir::new().expect("Create cycle temp");
        symlink("b", cycle_dir.path().join("a")).expect("Write a -> b");
        symlink("a", cycle_dir.path().join("b")).expect("Write b -> a");
        verify_all_symlinks_contained(cycle_dir.path()).expect_err("Symlink cycle must fail");

        // Chained dangling escape via pivot symlink must fail.
        let escape_dir = TempDir::new().expect("Create escape temp");
        fs::create_dir_all(escape_dir.path().join("a/b/c")).expect("Create nested dirs");
        symlink("../../..", escape_dir.path().join("a/b/c/pivot")).expect("Create pivot");
        symlink(
            "a/b/c/pivot/../../outside-target",
            escape_dir.path().join("escape"),
        )
        .expect("Create chained escape");
        verify_all_symlinks_contained(escape_dir.path())
            .expect_err("Chained dangling escape must fail");
    }
}
