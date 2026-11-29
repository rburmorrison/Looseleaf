use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use liblzma::read::XzDecoder;
use tar::{Archive, EntryType};
use zip::ZipArchive;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::LooseleafError;
use crate::core::safety::{PathSafetyError, sanitize_archive_relpath};
use crate::extract::{
    CancelToken, ExtractionBudget, copy_with_cancel_and_budget, create_validated_symlink,
    ensure_no_symlink_ancestors, prepare_output_path, verify_all_symlinks_contained,
};

/// Supported compressed archive formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// Gzip-compressed tarball (`.tar.gz`, `.tgz`).
    TarGz,
    /// XZ-compressed tarball (`.tar.xz`, `.txz`).
    TarXz,
    /// Zstandard-compressed tarball (`.tar.zst`, `.tzst`).
    TarZst,
    /// Bzip2-compressed tarball (`.tar.bz2`, `.tbz2`).
    TarBz2,
    /// ZIP archive (`.zip`).
    Zip,
}

impl ArchiveFormat {
    /// Classifies an archive path by its filename extension (case-insensitive).
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        let ext = Path::new(&name)
            .extension()
            .and_then(std::ffi::OsStr::to_str);

        if name.ends_with(".tar.gz") || ext == Some("tgz") {
            Some(Self::TarGz)
        } else if name.ends_with(".tar.xz") || ext == Some("txz") {
            Some(Self::TarXz)
        } else if name.ends_with(".tar.zst") || ext == Some("tzst") {
            Some(Self::TarZst)
        } else if name.ends_with(".tar.bz2") || ext == Some("tbz2") {
            Some(Self::TarBz2)
        } else if ext == Some("zip") {
            Some(Self::Zip)
        } else {
            None
        }
    }
}

/// Result of extracting and unwrapping an archive into a staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedArchive {
    /// Directory holding the unwrapped application root (`staging_dir/payload`).
    pub payload_dir: PathBuf,
    /// Original single top-level directory name if one was unwrapped.
    pub unwrapped_dir_name: Option<String>,
}

struct DeferredSymlink {
    relpath: PathBuf,
    target: PathBuf,
}

/// Safely extracts an archive into `staging_dir/payload`, unwrapping a single wrapper folder.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the format is unsupported, an entry escapes the staging root,
/// extraction is cancelled, or an I/O/decompression error occurs.
pub fn extract_archive_to_staging(
    archive_path: &Path,
    staging_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
) -> Result<StagedArchive, LooseleafError> {
    let mut budget = ExtractionBudget::default();
    extract_archive_to_staging_with_budget(
        archive_path,
        staging_dir,
        cancel,
        on_progress,
        &mut budget,
    )
}

pub(crate) fn extract_archive_to_staging_with_budget(
    archive_path: &Path,
    staging_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
    budget: &mut ExtractionBudget,
) -> Result<StagedArchive, LooseleafError> {
    let format = ArchiveFormat::from_path(archive_path).ok_or_else(|| {
        LooseleafError::Message(format!(
            "Unsupported archive format: {}",
            archive_path.display()
        ))
    })?;

    let raw_dir = staging_dir.join("raw");
    fs::create_dir_all(&raw_dir)?;

    if format == ArchiveFormat::Zip {
        extract_zip_file(archive_path, &raw_dir, cancel, on_progress, budget)?;
    } else {
        let file = BufReader::new(File::open(archive_path)?);
        match format {
            ArchiveFormat::TarGz => {
                extract_tar_stream(GzDecoder::new(file), &raw_dir, cancel, on_progress, budget)?;
            }
            ArchiveFormat::TarXz => {
                extract_tar_stream(XzDecoder::new(file), &raw_dir, cancel, on_progress, budget)?;
            }
            ArchiveFormat::TarZst => {
                extract_tar_stream(
                    ZstdDecoder::new(file)?,
                    &raw_dir,
                    cancel,
                    on_progress,
                    budget,
                )?;
            }
            ArchiveFormat::TarBz2 => {
                extract_tar_stream(BzDecoder::new(file), &raw_dir, cancel, on_progress, budget)?;
            }
            ArchiveFormat::Zip => unreachable!(),
        }
    }

    let staged = unwrap_staging_payload(&raw_dir, &staging_dir.join("payload"))?;
    verify_all_symlinks_contained(&staged.payload_dir)?;
    Ok(staged)
}

fn extract_tar_stream<R: Read>(
    reader: R,
    raw_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
    budget: &mut ExtractionBudget,
) -> Result<(), LooseleafError> {
    let mut archive = Archive::new(reader);
    let mut entries = archive
        .entries()
        .map_err(|err| LooseleafError::Message(format!("Failed to read tar archive: {err}")))?;

    let mut count = 0_usize;
    let mut deferred_dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut deferred_symlinks: Vec<DeferredSymlink> = Vec::new();
    let mut deferred_hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();

    for entry_result in &mut entries {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        let mut entry = entry_result
            .map_err(|err| LooseleafError::Message(format!("Corrupt tar entry: {err}")))?;
        let raw_path = entry
            .path()
            .map_err(|err| LooseleafError::Message(format!("Invalid tar path: {err}")))?;

        if raw_path.as_os_str() == "." || raw_path.as_os_str() == "./" {
            continue;
        }

        budget.record_entry()?;
        let relpath = sanitize_archive_relpath(&raw_path)?;
        let entry_type = entry.header().entry_type();
        let raw_mode = entry.header().mode().unwrap_or(0o644);

        count += 1;
        if count.is_multiple_of(64) {
            on_progress(&format!("Extracting files ({count})…"));
        }

        match entry_type {
            EntryType::Directory => {
                ensure_no_symlink_ancestors(raw_dir, &relpath)?;
                let target_path = raw_dir.join(&relpath);
                fs::create_dir_all(&target_path)?;
                deferred_dir_modes.push((target_path, (raw_mode & 0o755) | 0o700));
            }
            EntryType::Regular | EntryType::Continuous => {
                let target_path = prepare_output_path(raw_dir, &relpath)?;
                let mut out_file = File::create(&target_path)?;
                copy_with_cancel_and_budget(&mut entry, &mut out_file, cancel, budget)?;
                fs::set_permissions(
                    &target_path,
                    fs::Permissions::from_mode((raw_mode & 0o755) | 0o600),
                )?;
            }
            EntryType::Symlink => {
                let target = entry
                    .link_name()
                    .map_err(|err| LooseleafError::Message(format!("Invalid symlink: {err}")))?
                    .ok_or_else(|| {
                        LooseleafError::Message("Symlink entry missing target".to_owned())
                    })?
                    .into_owned();
                deferred_symlinks.push(DeferredSymlink { relpath, target });
            }
            EntryType::Link => {
                let link_target = entry
                    .link_name()
                    .map_err(|err| LooseleafError::Message(format!("Invalid hardlink: {err}")))?
                    .ok_or_else(|| {
                        LooseleafError::Message("Hardlink entry missing target".to_owned())
                    })?;
                let safe_target = sanitize_archive_relpath(&link_target)?;
                deferred_hardlinks.push((relpath, safe_target));
            }
            _ => {}
        }
    }

    finalize_tar_links(
        raw_dir,
        deferred_hardlinks,
        deferred_symlinks,
        deferred_dir_modes,
    )
}

fn finalize_tar_links(
    raw_dir: &Path,
    deferred_hardlinks: Vec<(PathBuf, PathBuf)>,
    deferred_symlinks: Vec<DeferredSymlink>,
    deferred_dir_modes: Vec<(PathBuf, u32)>,
) -> Result<(), LooseleafError> {
    for (relpath, safe_target) in deferred_hardlinks {
        ensure_no_symlink_ancestors(raw_dir, &safe_target)?;
        let resolved_target = raw_dir.join(&safe_target);
        let meta = fs::symlink_metadata(&resolved_target).map_err(|_| {
            LooseleafError::Message(format!(
                "Hardlink target {} does not exist",
                safe_target.display()
            ))
        })?;
        if !meta.file_type().is_file() {
            return Err(PathSafetyError::SymlinkEscapesRoot.into());
        }
        let target_path = prepare_output_path(raw_dir, &relpath)?;
        fs::hard_link(resolved_target, target_path)?;
    }

    for link in deferred_symlinks {
        create_validated_symlink(raw_dir, &link.relpath, &link.target)?;
    }

    for (dir_path, mode) in deferred_dir_modes.into_iter().rev() {
        let _ = fs::set_permissions(dir_path, fs::Permissions::from_mode(mode));
    }

    Ok(())
}

fn extract_zip_file(
    archive_path: &Path,
    raw_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str),
    budget: &mut ExtractionBudget,
) -> Result<(), LooseleafError> {
    let file = BufReader::new(File::open(archive_path)?);
    let mut archive = ZipArchive::new(file)
        .map_err(|err| LooseleafError::Message(format!("Failed to read ZIP archive: {err}")))?;

    let total = archive.len();
    let mut deferred_symlinks: Vec<DeferredSymlink> = Vec::new();

    for index in 0..total {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        if index > 0 && index.is_multiple_of(64) {
            on_progress(&format!("Extracting files ({index}/{total})…"));
        }

        let mut entry = archive
            .by_index(index)
            .map_err(|err| LooseleafError::Message(format!("Corrupt ZIP entry: {err}")))?;
        let raw_name = entry
            .name()
            .map_err(|err| LooseleafError::Message(format!("Invalid ZIP entry name: {err}")))?
            .into_owned();

        if raw_name.is_empty() || raw_name == "." || raw_name == "./" {
            continue;
        }

        budget.record_entry()?;
        let relpath = sanitize_archive_relpath(Path::new(&raw_name))?;

        if entry.is_dir() {
            ensure_no_symlink_ancestors(raw_dir, &relpath)?;
            let target_path = raw_dir.join(&relpath);
            fs::create_dir_all(&target_path)?;
            if let Some(mode) = entry.unix_mode() {
                fs::set_permissions(
                    &target_path,
                    fs::Permissions::from_mode((mode & 0o755) | 0o700),
                )?;
            }
            continue;
        }

        if entry.is_symlink() {
            let mut target_buf = String::new();
            entry
                .by_ref()
                .take(16 * 1024)
                .read_to_string(&mut target_buf)
                .map_err(|err| LooseleafError::Message(format!("Invalid ZIP symlink: {err}")))?;
            deferred_symlinks.push(DeferredSymlink {
                relpath,
                target: PathBuf::from(target_buf),
            });
            continue;
        }

        let target_path = prepare_output_path(raw_dir, &relpath)?;
        let mut out_file = File::create(&target_path)?;
        copy_with_cancel_and_budget(&mut entry, &mut out_file, cancel, budget)?;

        let mode = entry.unix_mode().unwrap_or(0o644);
        fs::set_permissions(
            &target_path,
            fs::Permissions::from_mode((mode & 0o755) | 0o600),
        )?;
    }

    for link in deferred_symlinks {
        create_validated_symlink(raw_dir, &link.relpath, &link.target)?;
    }

    Ok(())
}

fn unwrap_staging_payload(
    raw_dir: &Path,
    payload_dir: &Path,
) -> Result<StagedArchive, LooseleafError> {
    let mut visible_entries = Vec::new();
    for entry in fs::read_dir(raw_dir)? {
        let entry = entry?;
        if entry.file_name() != "__MACOSX" {
            visible_entries.push(entry);
        }
    }

    if visible_entries.len() == 1 {
        let only_entry = &visible_entries[0];
        let meta = fs::symlink_metadata(only_entry.path())?;
        let wrapper_name = only_entry.file_name().to_string_lossy().into_owned();
        let is_fhs_root_dir = matches!(
            wrapper_name.to_ascii_lowercase().as_str(),
            "bin" | "usr" | "lib" | "lib64" | "share" | "etc" | "opt"
        );
        if meta.file_type().is_dir() && !is_fhs_root_dir {
            fs::rename(only_entry.path(), payload_dir)?;
            let _ = fs::remove_dir_all(raw_dir);
            return Ok(StagedArchive {
                payload_dir: payload_dir.to_path_buf(),
                unwrapped_dir_name: Some(wrapper_name),
            });
        }
    }

    fs::rename(raw_dir, payload_dir)?;
    Ok(StagedArchive {
        payload_dir: payload_dir.to_path_buf(),
        unwrapped_dir_name: None,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    use super::*;

    #[test]
    fn rejects_archives_exceeding_byte_or_entry_extraction_budget() {
        let temp = TempDir::new().expect("Create temp");

        // 1. tar.gz exceeding byte budget
        let big_tar = temp.path().join("big.tar.gz");
        {
            let file = File::create(&big_tar).expect("Create tar");
            let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
            let payload = vec![b'A'; 2048];
            let mut hdr = tar::Header::new_gnu();
            hdr.set_mode(0o644);
            hdr.set_size(payload.len() as u64);
            hdr.set_cksum();
            tar.append_data(&mut hdr, "pkg/big.bin", Cursor::new(&payload))
                .expect("Append tar entry");
            tar.into_inner().expect("tar").finish().expect("gzip");
        }
        let mut byte_budget = ExtractionBudget::with_limits(1024, 100);
        extract_archive_to_staging_with_budget(
            &big_tar,
            &temp.path().join("stage-big"),
            &CancelToken::new(),
            &|_| {},
            &mut byte_budget,
        )
        .expect_err("Oversized extraction must fail");

        // 2. ZIP exceeding entry count budget
        let many_zip = temp.path().join("many.zip");
        {
            let mut zip = zip::ZipWriter::new(File::create(&many_zip).expect("Create zip"));
            let opts = SimpleFileOptions::default().unix_permissions(0o644);
            for idx in 0..8 {
                zip.start_file(format!("pkg/f{idx}.txt"), opts)
                    .expect("Start file");
                zip.write_all(b"hi").expect("Write");
            }
            zip.finish().expect("Finish zip");
        }
        let mut entry_budget = ExtractionBudget::with_limits(1024 * 1024, 5);
        extract_archive_to_staging_with_budget(
            &many_zip,
            &temp.path().join("stage-many"),
            &CancelToken::new(),
            &|_| {},
            &mut entry_budget,
        )
        .expect_err("Too many entries must fail");
    }
}
