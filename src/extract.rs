pub mod appimage;
pub mod archive;
pub mod asar;
pub mod scanner;

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::LooseleafError;
use crate::core::elf::{ElfHeaderInfo, ElfProgramHeaderSummary, classify_from_program_headers};
use crate::core::heuristics::RawIconCandidate;
use crate::core::image_probe::{IconFormat, is_valid_svg, probe_raster_dimensions};
use crate::core::safety::{PathSafetyError, validate_symlink_target};
use crate::extract::asar::{AsarInspection, inspect_asar};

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
    let mut buffer = vec![0_u8; 64 * 1024].into_boxed_slice();
    loop {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        match src.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(bytes_read) => dst.write_all(&buffer[..bytes_read])?,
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
) -> Result<Option<RawIconCandidate>, LooseleafError> {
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
        fs::write(&cached_path, bytes)?;
    }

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

pub(crate) fn inspect_asar_if_present(
    asar_path: &Path,
    icon_out_dir: &Path,
    cancel: &CancelToken,
) -> Result<Option<AsarInspection>, LooseleafError> {
    match inspect_asar(asar_path, icon_out_dir, cancel) {
        Ok(asar_info) => Ok(Some(asar_info)),
        Err(LooseleafError::Cancelled) => Err(LooseleafError::Cancelled),
        Err(_) => Ok(None),
    }
}
