use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use backhand::{FilesystemReader, InnerNode, SquashfsFileReader};

use crate::LooseleafError;
use crate::core::desktop_entry::parse_desktop_entry;
use crate::core::elf::{
    AppImageMagic, ElfClassification, classify_from_program_headers, compute_elf_end_offset,
    is_valid_squashfs_v4_superblock, parse_elf_header,
};
use crate::core::heuristics::{RawIconCandidate, is_helper_binary_name};
use crate::core::image_probe::IconFormat;
use crate::core::safety::{PathSafetyError, sanitize_archive_relpath, validate_symlink_target};
use crate::core::types::EmbeddedDesktopMetadata;
use crate::extract::{
    CancelToken, ExtractionBudget, IconCacheBudget, cache_icon_candidate,
    copy_with_cancel_and_budget, create_validated_symlink, ensure_no_symlink_ancestors,
    prepare_output_path, read_elf_program_headers, verify_all_symlinks_contained,
};

const MAX_DESKTOP_FILE_BYTES: usize = 256 * 1024;
const MAX_ICON_FILE_BYTES: usize = 10 * 1024 * 1024;
const SQUASHFS_MAGIC: [u8; 4] = *b"hsqs";

/// Classification of an inspected `AppImage` binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedAppImageKind {
    /// Modern Type 2 ELF + `SquashFS` `AppImage`.
    Type2 {
        /// Byte offset where the embedded `SquashFS` superblock begins.
        squashfs_offset_bytes: u64,
    },
    /// Legacy Type 1 ISO9660 `AppImage`.
    Type1Legacy,
    /// File is not an `AppImage`.
    NotAppImage,
}

/// Passive inspection results extracted from an `AppImage` without executing it.
#[derive(Debug, Clone, Default)]
pub struct AppImageInspection {
    /// Whether this is a legacy Type 1 ISO9660 `AppImage` (cannot be unpacked or scanned).
    pub is_type1_legacy: bool,
    /// Optional user-facing informational notice (e.g., Type 1 fallback note).
    pub notice: Option<String>,
    /// Embedded `.desktop` entries found inside the `SquashFS` root or `usr/share/applications`.
    pub desktop_entries: Vec<EmbeddedDesktopMetadata>,
    /// Discovered icon candidates cached into the staging icons directory.
    pub icons: Vec<RawIconCandidate>,
    /// Relative path to a discovered `chrome-sandbox` helper inside the `SquashFS`, if present.
    pub chrome_sandbox_relpath: Option<String>,
    /// Relative path to a non-helper sibling ELF executable next to `chrome-sandbox`, if present.
    pub sandbox_sibling_elf_relpath: Option<String>,
}

struct SquashfsIconCandidate {
    relpath: PathBuf,
    is_dir_icon: bool,
}

/// Detects whether `path` is a Type 2 `AppImage`, a Type 1 legacy `AppImage`, or neither.
///
/// # Errors
///
/// Returns [`LooseleafError::Io`] if reading `path` fails, or [`LooseleafError::Message`]
/// if a Type 2 signature is present without a valid `SquashFS` superblock.
pub fn detect_appimage_kind(path: &Path) -> Result<DetectedAppImageKind, LooseleafError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();

    let mut header = [0_u8; 64];
    let header_read = file.read(&mut header)?;
    let Some(info) = parse_elf_header(&header[..header_read]) else {
        return Ok(DetectedAppImageKind::NotAppImage);
    };

    if info.appimage_magic == AppImageMagic::Type1 {
        return Ok(DetectedAppImageKind::Type1Legacy);
    }

    let phdr_summary = read_elf_program_headers(&mut file, &info)?;
    let elf_end = compute_elf_end_offset(&info, phdr_summary.max_segment_end_bytes);
    if let Some(squashfs_offset_bytes) = find_squashfs_offset(&mut file, file_len, elf_end)? {
        return Ok(DetectedAppImageKind::Type2 {
            squashfs_offset_bytes,
        });
    }

    if info.appimage_magic == AppImageMagic::Type2 {
        return Err(LooseleafError::Message(
            "AppImage Type 2 signature found, but no valid SquashFS filesystem was located"
                .to_owned(),
        ));
    }

    Ok(DetectedAppImageKind::NotAppImage)
}

/// Passively inspects an `AppImage` whose [`DetectedAppImageKind`] has already been determined.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the `AppImage` cannot be parsed or reading fails.
pub fn inspect_appimage(
    path: &Path,
    detected: DetectedAppImageKind,
    icon_out_dir: &Path,
    cancel: &CancelToken,
) -> Result<AppImageInspection, LooseleafError> {
    let squashfs_offset_bytes = match detected {
        DetectedAppImageKind::Type1Legacy => {
            return Ok(AppImageInspection {
                is_type1_legacy: true,
                notice: Some(
                    "Legacy Type 1 (ISO9660) AppImage detected. Passive metadata extraction and unpacked mode are unavailable."
                        .to_owned(),
                ),
                desktop_entries: Vec::new(),
                icons: Vec::new(),
                chrome_sandbox_relpath: None,
                sandbox_sibling_elf_relpath: None,
            });
        }
        DetectedAppImageKind::NotAppImage => {
            return Err(LooseleafError::Message(
                "Selected file is not a valid AppImage".to_owned(),
            ));
        }
        DetectedAppImageKind::Type2 {
            squashfs_offset_bytes,
        } => squashfs_offset_bytes,
    };

    let filesystem = open_type2_squashfs(path, squashfs_offset_bytes)?;
    let (files_by_relpath, symlinks_by_relpath) = index_squashfs_nodes(&filesystem);
    let (desktop_entries, candidate_icons) =
        collect_squashfs_candidates(&filesystem, &files_by_relpath, &symlinks_by_relpath, cancel)?;
    let icons = cache_appimage_icons(
        &filesystem,
        &files_by_relpath,
        candidate_icons,
        icon_out_dir,
        cancel,
    )?;
    let (chrome_sandbox_relpath, sandbox_sibling_elf_relpath) =
        detect_squashfs_chromium_sandbox(&filesystem, &files_by_relpath, cancel)?;

    Ok(AppImageInspection {
        is_type1_legacy: false,
        notice: None,
        desktop_entries,
        icons,
        chrome_sandbox_relpath,
        sandbox_sibling_elf_relpath,
    })
}

fn detect_squashfs_chromium_sandbox(
    filesystem: &FilesystemReader<'_>,
    files: &HashMap<PathBuf, &SquashfsFileReader>,
    cancel: &CancelToken,
) -> Result<(Option<String>, Option<String>), LooseleafError> {
    const MAX_SANDBOX_SIBLING_PROBES: usize = 256;
    const MAX_ELF_PHDR_READ_BYTES: usize = 128 * 1024;

    let mut sandbox_paths: Vec<&PathBuf> = files
        .keys()
        .filter(|path| path.file_name().and_then(|name| name.to_str()) == Some("chrome-sandbox"))
        .collect();
    sandbox_paths.sort();

    let Some(sandbox_path) = sandbox_paths.first().copied() else {
        return Ok((None, None));
    };
    let sandbox_rel = sandbox_path.to_string_lossy().replace('\\', "/");
    let sandbox_parent = sandbox_path.parent();

    let mut sibling_candidates: Vec<&PathBuf> = files
        .keys()
        .filter(|path| path.parent() == sandbox_parent)
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            let lower = name.to_ascii_lowercase();
            let is_so = Path::new(&lower)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("so"));
            !is_helper_binary_name(name)
                && !is_so
                && !lower.contains(".so.")
                && !matches!(
                    Path::new(&lower).extension().and_then(|e| e.to_str()),
                    Some("pak" | "bin" | "dat" | "json" | "png" | "svg" | "desktop" | "txt")
                )
        })
        .collect();
    sibling_candidates.sort();

    let mut sibling_elf = None;
    for candidate in sibling_candidates
        .into_iter()
        .take(MAX_SANDBOX_SIBLING_PROBES)
    {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        let Some(file_reader) = files.get(candidate) else {
            continue;
        };
        let Ok(header) = read_squashfs_file(filesystem, file_reader, 64) else {
            continue;
        };
        let Some(info) = parse_elf_header(&header) else {
            continue;
        };

        let is_executable = if info.elf_type == 2 {
            true
        } else if info.elf_type == 3 {
            let phdr_total =
                usize::from(info.e_phentsize).saturating_mul(usize::from(info.e_phnum));
            let Some(phdr_start) = usize::try_from(info.e_phoff).ok() else {
                continue;
            };
            let Some(phdr_end) = phdr_start.checked_add(phdr_total) else {
                continue;
            };
            if info.e_phoff == 0 || phdr_total == 0 || phdr_end > MAX_ELF_PHDR_READ_BYTES {
                false
            } else if let Ok(bytes) = read_squashfs_file(filesystem, file_reader, phdr_end)
                && let Some(phdr_slice) = bytes.get(phdr_start..phdr_end)
            {
                matches!(
                    classify_from_program_headers(&info, phdr_slice).classification,
                    ElfClassification::StaticExecutable | ElfClassification::PieExecutable
                )
            } else {
                false
            }
        } else {
            false
        };

        if is_executable {
            sibling_elf = Some(candidate.to_string_lossy().replace('\\', "/"));
            break;
        }
    }

    Ok((Some(sandbox_rel), sibling_elf))
}

/// Unpacks a Type 2 `AppImage` `SquashFS` payload into `dest_payload_dir`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the `AppImage` is not Type 2, extraction is cancelled,
/// a path violates safety bounds, or filesystem writes fail.
pub fn unpack_type2_appimage(
    appimage_path: &Path,
    dest_payload_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str, Option<f64>),
) -> Result<(), LooseleafError> {
    let mut budget = ExtractionBudget::default();
    unpack_type2_appimage_with_budget(
        appimage_path,
        dest_payload_dir,
        cancel,
        on_progress,
        &mut budget,
    )
}

pub(crate) fn unpack_type2_appimage_with_budget(
    appimage_path: &Path,
    dest_payload_dir: &Path,
    cancel: &CancelToken,
    on_progress: &dyn Fn(&str, Option<f64>),
    budget: &mut ExtractionBudget,
) -> Result<(), LooseleafError> {
    let DetectedAppImageKind::Type2 {
        squashfs_offset_bytes,
    } = detect_appimage_kind(appimage_path)?
    else {
        return Err(LooseleafError::Message(
            "Selected file is not a valid unpackable Type 2 AppImage".to_owned(),
        ));
    };

    on_progress("Reading AppImage SquashFS index…", Some(0.05));
    let filesystem = open_type2_squashfs(appimage_path, squashfs_offset_bytes)?;
    fs::create_dir_all(dest_payload_dir)?;
    fs::set_permissions(dest_payload_dir, fs::Permissions::from_mode(0o755))?;

    let total_nodes = filesystem.files().count().max(1);
    let mut processed = 0_usize;
    let mut deferred_dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut deferred_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();

    for node in filesystem.files() {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        processed += 1;
        if processed.is_multiple_of(64) || processed == total_nodes {
            #[expect(
                clippy::cast_precision_loss,
                reason = "Progress bar fraction only needs approximate f64 ratio"
            )]
            let fraction = 0.85_f64.mul_add(processed as f64 / total_nodes as f64, 0.1);
            on_progress("Unpacking AppImage payload…", Some(fraction));
        }

        let stripped = strip_leading_slash(&node.fullpath);
        if stripped.as_os_str().is_empty() {
            continue;
        }
        budget.record_entry()?;
        let relpath = sanitize_archive_relpath(stripped)?;

        match &node.inner {
            InnerNode::Dir(_) => {
                ensure_no_symlink_ancestors(dest_payload_dir, &relpath)?;
                let target_path = dest_payload_dir.join(&relpath);
                fs::create_dir_all(&target_path)?;
                deferred_dir_modes.push((
                    target_path,
                    u32::from(node.header.permissions & 0o755) | 0o700,
                ));
            }
            InnerNode::File(file_reader) => {
                let target_path = prepare_output_path(dest_payload_dir, &relpath)?;
                let mut src = filesystem
                    .file(file_reader)
                    .reader_checked()
                    .map_err(|err| {
                        LooseleafError::Message(format!("SquashFS read error: {err}"))
                    })?;
                let mut dst = File::create(&target_path)?;
                copy_with_cancel_and_budget(&mut src, &mut dst, cancel, budget)?;
                let mode = u32::from(node.header.permissions & 0o755) | 0o600;
                fs::set_permissions(&target_path, fs::Permissions::from_mode(mode))?;
            }
            InnerNode::Symlink(link_node) => {
                deferred_symlinks.push((relpath, link_node.link.clone()));
            }
            InnerNode::CharacterDevice(_)
            | InnerNode::BlockDevice(_)
            | InnerNode::NamedPipe
            | InnerNode::Socket => {}
        }
    }

    for (relpath, link_target) in deferred_symlinks {
        create_validated_symlink(dest_payload_dir, &relpath, &link_target)?;
    }

    for (dir_path, mode) in deferred_dir_modes.into_iter().rev() {
        let _ = fs::set_permissions(dir_path, fs::Permissions::from_mode(mode));
    }

    verify_all_symlinks_contained(dest_payload_dir)?;

    let canon_payload = fs::canonicalize(dest_payload_dir)?;
    let app_run = dest_payload_dir.join("AppRun");
    let app_run_canon = fs::canonicalize(&app_run).map_err(|_| {
        LooseleafError::Message(
            "Unpacked AppImage does not contain a valid AppRun entrypoint".to_owned(),
        )
    })?;
    if !app_run_canon.starts_with(&canon_payload) {
        return Err(PathSafetyError::SymlinkEscapesRoot.into());
    }
    let app_run_meta = fs::metadata(&app_run_canon).map_err(|_| {
        LooseleafError::Message(
            "Unpacked AppImage does not contain a valid AppRun entrypoint".to_owned(),
        )
    })?;
    if !app_run_meta.is_file() {
        return Err(LooseleafError::Message(
            "Unpacked AppImage AppRun entrypoint is not a regular file".to_owned(),
        ));
    }
    fs::set_permissions(&app_run_canon, fs::Permissions::from_mode(0o755))?;

    Ok(())
}

fn open_type2_squashfs<'a>(
    path: &Path,
    offset_bytes: u64,
) -> Result<FilesystemReader<'a>, LooseleafError> {
    let reader = BufReader::new(File::open(path)?);
    FilesystemReader::from_reader_with_offset(reader, offset_bytes)
        .map_err(|err| LooseleafError::Message(format!("Could not read AppImage SquashFS: {err}")))
}

fn index_squashfs_nodes<'a>(
    filesystem: &'a FilesystemReader<'_>,
) -> (
    HashMap<PathBuf, &'a SquashfsFileReader>,
    HashMap<PathBuf, PathBuf>,
) {
    let mut files = HashMap::new();
    let mut symlinks = HashMap::new();

    for node in filesystem.files() {
        let Ok(relpath) = sanitize_archive_relpath(strip_leading_slash(&node.fullpath)) else {
            continue;
        };

        match &node.inner {
            InnerNode::File(file_reader) => {
                files.insert(relpath, file_reader);
            }
            InnerNode::Symlink(link) => {
                symlinks.insert(relpath, link.link.clone());
            }
            _ => {}
        }
    }

    (files, symlinks)
}

fn collect_squashfs_candidates(
    filesystem: &FilesystemReader<'_>,
    files: &HashMap<PathBuf, &SquashfsFileReader>,
    symlinks: &HashMap<PathBuf, PathBuf>,
    cancel: &CancelToken,
) -> Result<(Vec<EmbeddedDesktopMetadata>, Vec<SquashfsIconCandidate>), LooseleafError> {
    let mut desktop_entries = Vec::new();
    let mut icon_candidates = Vec::new();

    let all_paths: Vec<(&PathBuf, bool)> = files
        .keys()
        .map(|p| (p, false))
        .chain(symlinks.keys().map(|p| (p, true)))
        .collect();

    for (relpath, is_symlink) in all_paths {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        let rel_str = relpath.to_string_lossy();
        let depth = relpath.components().count();
        let resolved = if is_symlink {
            let Some(target) = resolve_squashfs_symlink(relpath, files, symlinks) else {
                continue;
            };
            target
        } else {
            relpath.clone()
        };

        if rel_str.ends_with(".desktop")
            && (depth == 1
                || rel_str.starts_with("usr/share/applications/")
                || rel_str.starts_with("share/applications/"))
            && let Some(file_reader) = files.get(&resolved)
            && file_reader.file_len() <= MAX_DESKTOP_FILE_BYTES
            && let Ok(bytes) = read_squashfs_file(filesystem, file_reader, MAX_DESKTOP_FILE_BYTES)
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(parsed) = parse_desktop_entry(&rel_str, text)
        {
            desktop_entries.push(parsed);
        }

        if is_dir_icon_path(relpath) {
            icon_candidates.push(SquashfsIconCandidate {
                relpath: resolved,
                is_dir_icon: true,
            });
        } else if IconFormat::from_path(relpath).is_some()
            && (depth == 1
                || rel_str.starts_with("usr/share/icons/")
                || rel_str.starts_with("share/icons/")
                || rel_str.starts_with("usr/share/pixmaps/"))
        {
            icon_candidates.push(SquashfsIconCandidate {
                relpath: resolved,
                is_dir_icon: false,
            });
        }
    }

    Ok((desktop_entries, icon_candidates))
}

fn cache_appimage_icons(
    filesystem: &FilesystemReader<'_>,
    files: &HashMap<PathBuf, &SquashfsFileReader>,
    candidates: Vec<SquashfsIconCandidate>,
    icon_out_dir: &Path,
    cancel: &CancelToken,
) -> Result<Vec<RawIconCandidate>, LooseleafError> {
    let mut icons = Vec::new();
    let mut budget = IconCacheBudget::default();

    for candidate in candidates {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }
        if budget.is_exhausted() {
            break;
        }

        let Some(file_reader) = files.get(&candidate.relpath) else {
            continue;
        };
        let file_len_u64 = u64::try_from(file_reader.file_len()).unwrap_or(u64::MAX);
        if file_reader.file_len() == 0
            || file_reader.file_len() > MAX_ICON_FILE_BYTES
            || !budget.can_fit(file_len_u64)
        {
            continue;
        }

        let Ok(bytes) = read_squashfs_file(filesystem, file_reader, MAX_ICON_FILE_BYTES) else {
            continue;
        };

        let Some(format) = IconFormat::from_path(&candidate.relpath)
            .or_else(|| IconFormat::sniff_from_bytes(&bytes))
        else {
            continue;
        };

        if let Some(cached) = cache_icon_candidate(
            icon_out_dir,
            candidate.relpath.to_string_lossy().into_owned(),
            format,
            &bytes,
            candidate.is_dir_icon,
            false,
            &mut budget,
        )? {
            icons.push(cached);
        }
    }

    Ok(icons)
}

fn find_squashfs_offset(
    file: &mut File,
    file_len: u64,
    elf_end: u64,
) -> Result<Option<u64>, LooseleafError> {
    if elf_end >= file_len {
        return Ok(None);
    }

    // Search only forward from the ELF image boundary so stray "hsqs" inside ELF data never matches.
    let search_len = usize::try_from((file_len - elf_end).min(256 * 1024)).unwrap_or(256 * 1024);
    if search_len < 96 {
        return Ok(None);
    }

    file.seek(SeekFrom::Start(elf_end))?;
    let mut window = vec![0_u8; search_len];
    file.read_exact(&mut window)?;

    for (offset, chunk) in window.windows(4).enumerate() {
        if chunk != SQUASHFS_MAGIC {
            continue;
        }

        let abs_offset = elf_end + offset as u64;
        let remaining = file_len - abs_offset;
        if let Some(sb) = window.get(offset..offset + 96)
            && is_valid_squashfs_v4_superblock(sb, remaining)
        {
            return Ok(Some(abs_offset));
        }
    }

    Ok(None)
}

fn strip_leading_slash(path: &Path) -> &Path {
    path.strip_prefix("/").unwrap_or(path)
}

fn is_dir_icon_path(relpath: &Path) -> bool {
    relpath.file_name().and_then(|name| name.to_str()) == Some(".DirIcon")
        && relpath.components().count() == 1
}

fn resolve_squashfs_symlink(
    start_relpath: &Path,
    files: &HashMap<PathBuf, &SquashfsFileReader>,
    symlinks: &HashMap<PathBuf, PathBuf>,
) -> Option<PathBuf> {
    let mut current = start_relpath.to_path_buf();
    let mut visited = HashSet::new();

    for _ in 0..8 {
        if !visited.insert(current.clone()) {
            return None;
        }
        if files.contains_key(&current) {
            return Some(current);
        }
        let target = symlinks.get(&current)?;
        current = validate_symlink_target(&current, target).ok()?;
    }

    None
}

fn read_squashfs_file(
    filesystem: &FilesystemReader<'_>,
    file_reader: &SquashfsFileReader,
    max_bytes: usize,
) -> Result<Vec<u8>, LooseleafError> {
    let mut reader = filesystem
        .file(file_reader)
        .reader_checked()
        .map_err(|err| LooseleafError::Message(format!("SquashFS read error: {err}")))?;
    let mut out = Vec::with_capacity(file_reader.file_len().min(max_bytes));
    reader
        .by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use backhand::{FilesystemWriter, NodeHeader};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn rejects_appimage_unpack_exceeding_byte_or_entry_budget() {
        let temp = TempDir::new().expect("Create temp");
        let ai_path = temp.path().join("Bomby.AppImage");

        let mut elf_stub = vec![0_u8; 64];
        elf_stub[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
        elf_stub[4] = 2;
        elf_stub[5] = 1;
        elf_stub[6] = 1;
        elf_stub[8..11].copy_from_slice(b"AI\x02");
        elf_stub[16..18].copy_from_slice(&2_u16.to_le_bytes());
        elf_stub[18..20].copy_from_slice(&0x3E_u16.to_le_bytes());
        elf_stub[20..24].copy_from_slice(&1_u32.to_le_bytes());
        elf_stub[52..54].copy_from_slice(&64_u16.to_le_bytes());

        let mut writer = FilesystemWriter::default();
        writer
            .push_file(
                Cursor::new(vec![b'X'; 2048]),
                "AppRun",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push AppRun");
        for idx in 0..6 {
            writer
                .push_file(
                    Cursor::new(b"hi".to_vec()),
                    format!("f{idx}"),
                    NodeHeader::new(0o644, 0, 0, 0),
                )
                .expect("Push file");
        }
        let mut sqfs = Cursor::new(Vec::new());
        writer.write(&mut sqfs).expect("Write SquashFS");

        let mut file = File::create(&ai_path).expect("Create AppImage");
        file.write_all(&elf_stub).expect("Write stub");
        file.write_all(sqfs.get_ref()).expect("Write SquashFS");

        let mut byte_budget = ExtractionBudget::with_limits(512, 100);
        unpack_type2_appimage_with_budget(
            &ai_path,
            &temp.path().join("out-bytes"),
            &CancelToken::new(),
            &|_, _| {},
            &mut byte_budget,
        )
        .expect_err("Byte limit must reject unpack");

        let mut entry_budget = ExtractionBudget::with_limits(1024 * 1024, 3);
        unpack_type2_appimage_with_budget(
            &ai_path,
            &temp.path().join("out-entries"),
            &CancelToken::new(),
            &|_, _| {},
            &mut entry_budget,
        )
        .expect_err("Entry limit must reject unpack");
    }
}
