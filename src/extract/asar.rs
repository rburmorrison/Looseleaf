use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;

use crate::LooseleafError;
use crate::core::heuristics::{ICON_PRUNED_DIRS, RawIconCandidate, is_dir_name_pruned};
use crate::core::image_probe::IconFormat;
use crate::core::types::ElectronPackageMetadata;
use crate::extract::{CancelToken, cache_icon_candidate};

const ASAR_PICKLE_HEADER_SIZE_PREFIX: u32 = 4;
const MAX_ASAR_HEADER_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;
const MAX_ICON_ENTRY_BYTES: u64 = 10 * 1024 * 1024;
const MAX_ASAR_DEPTH: usize = 4;

/// Metadata and extracted icon candidates discovered inside an Electron `app.asar`.
#[derive(Debug, Clone, Default)]
pub struct AsarInspection {
    /// Parsed `package.json` metadata if present at the ASAR root.
    pub package_metadata: Option<ElectronPackageMetadata>,
    /// Candidate icons extracted into the staging icon cache directory.
    pub icons: Vec<RawIconCandidate>,
}

struct AsarArchive {
    reader: BufReader<File>,
    data_base: u64,
    file_len: u64,
}

impl AsarArchive {
    fn open(asar_path: &Path) -> Result<(Self, Value), LooseleafError> {
        let file = File::open(asar_path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);

        let mut header_prefix = [0_u8; 16];
        reader
            .read_exact(&mut header_prefix)
            .map_err(|err| LooseleafError::Message(format!("Truncated ASAR header: {err}")))?;

        let prefix_len = read_le_u32(&header_prefix[0..4])?;
        let header_pickle_size = u64::from(read_le_u32(&header_prefix[4..8])?);
        let json_len = u64::from(read_le_u32(&header_prefix[12..16])?);

        if prefix_len != ASAR_PICKLE_HEADER_SIZE_PREFIX
            || json_len == 0
            || json_len > MAX_ASAR_HEADER_BYTES
            || header_pickle_size < 8_u64.saturating_add(json_len)
        {
            return Err(LooseleafError::Message(format!(
                "Unsupported ASAR header layout (json={json_len}, pickle={header_pickle_size})"
            )));
        }

        let data_base = 8_u64.saturating_add(header_pickle_size);
        if data_base > file_len || 16_u64.saturating_add(json_len) > file_len {
            return Err(LooseleafError::Message(
                "ASAR header extends beyond end of file".to_owned(),
            ));
        }

        let json_len_usize = usize::try_from(json_len)
            .map_err(|_| LooseleafError::Message("ASAR JSON size overflow".to_owned()))?;
        let mut json_buf = vec![0_u8; json_len_usize];
        reader.read_exact(&mut json_buf)?;

        let root_value: Value = serde_json::from_slice(&json_buf)
            .map_err(|err| LooseleafError::Message(format!("Invalid ASAR JSON index: {err}")))?;

        Ok((
            Self {
                reader,
                data_base,
                file_len,
            },
            root_value,
        ))
    }

    fn read_entry_bytes(&mut self, entry: &Value, max_size: u64) -> Option<Vec<u8>> {
        if entry
            .get("unpacked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return None;
        }

        let size = entry.get("size").and_then(Value::as_u64)?;
        if size == 0 || size > max_size {
            return None;
        }

        let rel_offset = match entry.get("offset")? {
            Value::String(s) => s.parse::<u64>().ok()?,
            Value::Number(n) => n.as_u64()?,
            _ => return None,
        };

        let abs_offset = self.data_base.checked_add(rel_offset)?;
        if abs_offset.checked_add(size)? > self.file_len {
            return None;
        }

        self.reader.seek(SeekFrom::Start(abs_offset)).ok()?;
        let mut buf = vec![0_u8; usize::try_from(size).ok()?];
        self.reader.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn read_package_json(
        &mut self,
        root_files: &serde_json::Map<String, Value>,
    ) -> Option<ElectronPackageMetadata> {
        let entry = root_files.get("package.json")?;
        let bytes = self.read_entry_bytes(entry, MAX_PACKAGE_JSON_BYTES)?;
        let json: Value = serde_json::from_slice(&bytes).ok()?;

        Some(ElectronPackageMetadata {
            name: json_non_empty_str(&json, "name"),
            product_name: json_non_empty_str(&json, "productName"),
            description: json_non_empty_str(&json, "description"),
        })
    }

    fn collect_icons(
        &mut self,
        files_map: &serde_json::Map<String, Value>,
        prefix: &str,
        depth: usize,
        icon_out_dir: &Path,
        cancel: &CancelToken,
        out: &mut Vec<RawIconCandidate>,
    ) -> Result<(), LooseleafError> {
        if depth > MAX_ASAR_DEPTH {
            return Ok(());
        }

        for (name, value) in files_map {
            if cancel.is_cancelled() {
                return Err(LooseleafError::Cancelled);
            }

            if let Some(child_files) = value.get("files").and_then(Value::as_object) {
                if is_dir_name_pruned(name, ICON_PRUNED_DIRS) {
                    continue;
                }
                let next_prefix = join_virtual_path(prefix, name);
                self.collect_icons(
                    child_files,
                    &next_prefix,
                    depth + 1,
                    icon_out_dir,
                    cancel,
                    out,
                )?;
                continue;
            }

            let Some(format) = IconFormat::from_path(Path::new(name)) else {
                continue;
            };
            let Some(bytes) = self.read_entry_bytes(value, MAX_ICON_ENTRY_BYTES) else {
                continue;
            };

            let virtual_relpath = format!("resources/app.asar/{}", join_virtual_path(prefix, name));
            if let Some(candidate) =
                cache_icon_candidate(icon_out_dir, virtual_relpath, format, &bytes, false, true)?
            {
                out.push(candidate);
            }
        }

        Ok(())
    }
}

/// Passively parses an Electron `.asar` archive without executing any JavaScript or binaries.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the ASAR header is malformed, exceeds safety limits,
/// or reading fails.
pub fn inspect_asar(
    asar_path: &Path,
    icon_out_dir: &Path,
    cancel: &CancelToken,
) -> Result<AsarInspection, LooseleafError> {
    let (mut archive, root_value) = AsarArchive::open(asar_path)?;
    let Some(root_files) = root_value.get("files").and_then(Value::as_object).cloned() else {
        return Err(LooseleafError::Message(
            "ASAR index missing root files object".to_owned(),
        ));
    };

    let package_metadata = archive.read_package_json(&root_files);
    let mut icons = Vec::new();
    archive.collect_icons(&root_files, "", 0, icon_out_dir, cancel, &mut icons)?;

    Ok(AsarInspection {
        package_metadata,
        icons,
    })
}

fn read_le_u32(slice: &[u8]) -> Result<u32, LooseleafError> {
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| LooseleafError::Message("Invalid ASAR header integer".to_owned()))?;
    Ok(u32::from_le_bytes(arr))
}

fn json_non_empty_str(json: &Value, key: &str) -> Option<String> {
    json.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn join_virtual_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}
