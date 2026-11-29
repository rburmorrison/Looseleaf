use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use walkdir::WalkDir;

use crate::LooseleafError;
use crate::core::desktop_entry::parse_desktop_entry;
use crate::core::elf::{ElfClassification, has_shebang, parse_elf_header};
use crate::core::heuristics::{
    DiscoveredExecutableKind, EXECUTABLE_PRUNED_DIRS, ICON_PRUNED_DIRS, RawExecutableCandidate,
    RawIconCandidate, is_dir_name_pruned, is_path_pruned,
};
use crate::core::image_probe::IconFormat;
use crate::core::types::{ElectronPackageMetadata, EmbeddedDesktopMetadata};
use crate::extract::{
    CancelToken, IconCacheBudget, cache_icon_candidate, inspect_asar_if_present,
    read_elf_program_headers,
};

const MAX_EXECUTABLE_SCAN_DEPTH: usize = 4;
const MAX_ICON_SCAN_DEPTH: usize = 5;
const MAX_DESKTOP_FILE_BYTES: u64 = 256 * 1024;
const MAX_ICON_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Discovered executables, icons, and metadata from scanning a directory tree.
#[derive(Debug, Clone, Default)]
pub struct DirectoryScanResult {
    /// Unranked candidate executables inside `root`.
    pub executables: Vec<RawExecutableCandidate>,
    /// Unranked candidate icons cached into the staging icons directory.
    pub icons: Vec<RawIconCandidate>,
    /// Embedded `.desktop` entries parsed from `root`.
    pub desktop_entries: Vec<EmbeddedDesktopMetadata>,
    /// Optional Electron `package.json` metadata from `resources/app.asar`.
    pub electron_metadata: Option<ElectronPackageMetadata>,
    /// Relative path to a discovered `chrome-sandbox` helper binary, if present.
    pub chrome_sandbox_relpath: Option<String>,
}

/// Validated kind of a standalone single-file executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandaloneFileKind {
    /// Valid native ELF executable (`ET_EXEC` or PIE `ET_DYN`).
    ElfExecutable,
    /// Valid script starting with `#!`.
    ShebangScript,
}

/// Scans a directory tree up to bounded depth without following symlinks outside `root`.
///
/// # Errors
///
/// Returns [`LooseleafError`] if cancelled or if reading `root` fails.
pub fn scan_directory_tree(
    root: &Path,
    icon_out_dir: &Path,
    cancel: &CancelToken,
) -> Result<DirectoryScanResult, LooseleafError> {
    let canonical_root = fs::canonicalize(root)?;
    let mut result = DirectoryScanResult::default();
    let mut icon_budget = IconCacheBudget::default();

    walk_directory(
        &canonical_root,
        root,
        icon_out_dir,
        cancel,
        &mut icon_budget,
        &mut result,
    )?;

    let asar_path = root.join("resources/app.asar");
    if let Ok(meta) = fs::symlink_metadata(&asar_path)
        && meta.file_type().is_file()
        && let Ok(asar_canonical) = fs::canonicalize(&asar_path)
        && asar_canonical.starts_with(&canonical_root)
        && let Some(asar_info) =
            inspect_asar_if_present(&asar_path, icon_out_dir, cancel, &mut icon_budget)?
    {
        if result.electron_metadata.is_none() {
            result.electron_metadata = asar_info.package_metadata;
        }
        result.icons.extend(asar_info.icons);
    }

    Ok(result)
}

/// Validates whether a standalone file is an ELF executable or `#!` script.
///
/// # Errors
///
/// Returns [`LooseleafError::Message`] for shared libraries or non-executable files,
/// or [`LooseleafError::Io`] on read failure.
pub fn inspect_standalone_file(path: &Path) -> Result<StandaloneFileKind, LooseleafError> {
    let mut file = File::open(path)?;
    let mut prefix = [0_u8; 256];
    let bytes_read = file.read(&mut prefix)?;
    let slice = &prefix[..bytes_read];

    if let Some(info) = parse_elf_header(slice) {
        let summary = read_elf_program_headers(&mut file, &info)?;
        return match summary.classification {
            ElfClassification::StaticExecutable | ElfClassification::PieExecutable => {
                Ok(StandaloneFileKind::ElfExecutable)
            }
            ElfClassification::SharedLibrary => Err(LooseleafError::Message(
                "Shared libraries (.so) cannot be installed as standalone applications.".to_owned(),
            )),
            ElfClassification::Other => Err(LooseleafError::Message(
                "This ELF binary is not a runnable executable.".to_owned(),
            )),
        };
    }

    if has_shebang(slice) {
        return Ok(StandaloneFileKind::ShebangScript);
    }

    Err(LooseleafError::Message(
        "Unsupported file format. Drop an AppImage, archive (.tar.*, .zip), folder, ELF executable, or script."
            .to_owned(),
    ))
}

fn walk_directory(
    canonical_root: &Path,
    root: &Path,
    icon_out_dir: &Path,
    cancel: &CancelToken,
    icon_budget: &mut IconCacheBudget,
    result: &mut DirectoryScanResult,
) -> Result<(), LooseleafError> {
    let walker = WalkDir::new(root)
        .min_depth(1)
        .max_depth(MAX_ICON_SCAN_DEPTH + 1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry.file_type().is_dir()
                || !is_dir_name_pruned(&entry.file_name().to_string_lossy(), ICON_PRUNED_DIRS)
        });

    for entry_res in walker {
        if cancel.is_cancelled() {
            return Err(LooseleafError::Cancelled);
        }

        let Ok(entry) = entry_res else {
            continue;
        };
        if entry.file_type().is_dir() {
            continue;
        }

        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let current_depth = entry.depth().saturating_sub(1);
        let rel_prefix = rel
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let is_exec_pruned = is_path_pruned(&rel_prefix, EXECUTABLE_PRUNED_DIRS);
        let is_icon_pruned = is_path_pruned(&rel_prefix, ICON_PRUNED_DIRS);

        if entry.file_type().is_symlink() {
            let Ok(resolved) = fs::canonicalize(entry.path()) else {
                continue;
            };
            if !resolved.starts_with(canonical_root) {
                continue;
            }
            let Ok(target_meta) = fs::metadata(&resolved) else {
                continue;
            };
            if !target_meta.is_file() {
                continue;
            }

            inspect_regular_entry(
                &resolved,
                &file_name,
                &rel_path,
                current_depth,
                &target_meta,
                is_exec_pruned,
                is_icon_pruned,
                icon_out_dir,
                icon_budget,
                result,
            )?;
            continue;
        }

        if entry.file_type().is_file()
            && let Ok(meta) = entry.metadata()
        {
            inspect_regular_entry(
                entry.path(),
                &file_name,
                &rel_path,
                current_depth,
                &meta,
                is_exec_pruned,
                is_icon_pruned,
                icon_out_dir,
                icon_budget,
                result,
            )?;
        }
    }

    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Directory entry inspection carries path, pruning flags, and output cache state"
)]
fn inspect_regular_entry(
    file_path: &Path,
    file_name: &str,
    rel_path: &str,
    current_depth: usize,
    meta: &fs::Metadata,
    is_exec_pruned: bool,
    is_icon_pruned: bool,
    icon_out_dir: &Path,
    icon_budget: &mut IconCacheBudget,
    result: &mut DirectoryScanResult,
) -> Result<(), LooseleafError> {
    let file_len = meta.len();

    if current_depth <= MAX_EXECUTABLE_SCAN_DEPTH
        && !is_icon_pruned
        && file_name.ends_with(".desktop")
        && file_len <= MAX_DESKTOP_FILE_BYTES
        && let Ok(text) = fs::read_to_string(file_path)
        && let Some(parsed) = parse_desktop_entry(rel_path, &text)
    {
        result.desktop_entries.push(parsed);
    }

    if current_depth <= MAX_EXECUTABLE_SCAN_DEPTH && !is_exec_pruned {
        if file_name == "chrome-sandbox" && result.chrome_sandbox_relpath.is_none() {
            result.chrome_sandbox_relpath = Some(rel_path.to_owned());
        }

        let exec_bit = (meta.permissions().mode() & 0o111) != 0;
        if let Some(kind) = probe_executable_file(file_path, current_depth, exec_bit) {
            result.executables.push(RawExecutableCandidate {
                relative_path: rel_path.to_owned(),
                kind,
                is_executable_bit_set: exec_bit,
                depth: current_depth,
            });
        }
    }

    if current_depth <= MAX_ICON_SCAN_DEPTH && !is_icon_pruned {
        let is_dir_icon = current_depth == 0 && file_name == ".DirIcon";
        if let Some(candidate) = collect_and_cache_icon(
            file_path,
            rel_path,
            file_len,
            is_dir_icon,
            icon_out_dir,
            icon_budget,
        )? {
            result.icons.push(candidate);
        }
    }

    Ok(())
}

fn collect_and_cache_icon(
    entry_path: &Path,
    rel_path: &str,
    file_len: u64,
    is_dir_icon: bool,
    icon_out_dir: &Path,
    icon_budget: &mut IconCacheBudget,
) -> Result<Option<RawIconCandidate>, LooseleafError> {
    if file_len == 0
        || file_len > MAX_ICON_FILE_BYTES
        || icon_budget.is_exhausted()
        || !icon_budget.can_fit(file_len)
    {
        return Ok(None);
    }

    let format_from_ext = IconFormat::from_path(entry_path);
    if format_from_ext.is_none() && !is_dir_icon {
        return Ok(None);
    }

    let Ok(bytes) = fs::read(entry_path) else {
        return Ok(None);
    };
    let Some(format) = format_from_ext.or_else(|| IconFormat::sniff_from_bytes(&bytes)) else {
        return Ok(None);
    };

    cache_icon_candidate(
        icon_out_dir,
        rel_path.to_owned(),
        format,
        &bytes,
        is_dir_icon,
        false,
        icon_budget,
    )
}

fn probe_executable_file(
    path: &Path,
    depth: usize,
    exec_bit: bool,
) -> Option<DiscoveredExecutableKind> {
    let mut file = File::open(path).ok()?;
    let mut prefix = [0_u8; 256];
    let bytes_read = file.read(&mut prefix).ok()?;
    let slice = &prefix[..bytes_read];

    if let Some(info) = parse_elf_header(slice) {
        let summary = read_elf_program_headers(&mut file, &info).ok()?;
        return matches!(
            summary.classification,
            ElfClassification::StaticExecutable | ElfClassification::PieExecutable
        )
        .then_some(DiscoveredExecutableKind::ElfBinary);
    }

    if has_shebang(slice) {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        let plausible_script =
            exec_bit || depth <= 1 || matches!(ext.as_deref(), None | Some("sh" | "bash" | "py"));
        if plausible_script {
            return Some(DiscoveredExecutableKind::Script);
        }
    }

    None
}

/// Reports whether `path` is a regular file starting with a valid `#!` shebang line.
pub(crate) fn file_starts_with_shebang(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }

    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut prefix = [0_u8; 256];
    file.read(&mut prefix)
        .is_ok_and(|count| count > 2 && has_shebang(&prefix[..count]))
}
