use goblin::container::{Container, Ctx, Endian};
use goblin::elf::{Elf, ProgramHeader, header, program_header};

const SQUASHFS_MAGIC: [u8; 4] = *b"hsqs";
const SQUASHFS_SUPERBLOCK_SIZE: usize = 96;

/// Classification of an ELF binary for executable discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfClassification {
    /// Non-PIE static or dynamic executable (`ET_EXEC`).
    StaticExecutable,
    /// Position-independent executable (`ET_DYN` with a `PT_INTERP` segment).
    PieExecutable,
    /// Shared library (`ET_DYN` without `PT_INTERP`).
    SharedLibrary,
    /// Relocatable object, core dump, or unrecognized ELF type.
    Other,
}

/// Embedded `AppImage` identification signature in ELF `e_ident[8..11]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppImageMagic {
    /// Type 2 `AppImage` (`AI\x02`).
    Type2,
    /// Legacy Type 1 `AppImage` (`AI\x01`).
    Type1,
    /// Standard ELF binary without `AppImage` magic.
    None,
}

/// Parsed ELF32 or ELF64 file header metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfHeaderInfo {
    /// Raw ELF object type (`e_type`).
    pub elf_type: u16,
    /// Whether this binary uses 64-bit ELF layout (`ELFCLASS64`).
    pub is_64_bit: bool,
    /// Whether fields use little-endian byte order (`ELFDATA2LSB`).
    pub little_endian: bool,
    /// Offset of the program header table in bytes.
    pub e_phoff: u64,
    /// Size of each program header entry in bytes.
    pub e_phentsize: u16,
    /// Number of program header entries.
    pub e_phnum: u16,
    /// Offset of the section header table in bytes.
    pub e_shoff: u64,
    /// Size of each section header entry in bytes.
    pub e_shentsize: u16,
    /// Number of section header entries.
    pub e_shnum: u16,
    /// `AppImage` magic signature if present in `e_ident`.
    pub appimage_magic: AppImageMagic,
}

/// Summary extracted from scanning ELF program headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfProgramHeaderSummary {
    /// Binary classification (`StaticExecutable`, `PieExecutable`, `SharedLibrary`, `Other`).
    pub classification: ElfClassification,
    /// Highest `(p_offset + p_filesz)` across program headers in bytes.
    pub max_segment_end_bytes: u64,
}

/// Parses an ELF32 or ELF64 header via `goblin` from leading binary bytes.
#[must_use]
pub fn parse_elf_header(bytes: &[u8]) -> Option<ElfHeaderInfo> {
    let hdr = Elf::parse_header(bytes).ok()?;
    let container = hdr.container().ok()?;
    let endian = hdr.endianness().ok()?;

    let appimage_magic = match &hdr.e_ident[8..11] {
        b"AI\x02" => AppImageMagic::Type2,
        b"AI\x01" => AppImageMagic::Type1,
        _ => AppImageMagic::None,
    };

    Some(ElfHeaderInfo {
        elf_type: hdr.e_type,
        is_64_bit: matches!(container, Container::Big),
        little_endian: endian.is_little(),
        e_phoff: hdr.e_phoff,
        e_phentsize: hdr.e_phentsize,
        e_phnum: hdr.e_phnum,
        e_shoff: hdr.e_shoff,
        e_shentsize: hdr.e_shentsize,
        e_shnum: hdr.e_shnum,
        appimage_magic,
    })
}

/// Classifies an ELF binary and computes its highest segment end offset from program headers.
#[must_use]
pub fn classify_from_program_headers(
    info: &ElfHeaderInfo,
    phdr_bytes: &[u8],
) -> ElfProgramHeaderSummary {
    let ctx = Ctx::new(
        if info.is_64_bit {
            Container::Big
        } else {
            Container::Little
        },
        if info.little_endian {
            Endian::Little
        } else {
            Endian::Big
        },
    );
    let min_entry_size = ProgramHeader::size(ctx);
    let entry_size = usize::from(info.e_phentsize);
    let mut has_interp = false;
    let mut max_segment_end_bytes = 0_u64;

    if entry_size >= min_entry_size {
        for chunk in phdr_bytes
            .chunks_exact(entry_size)
            .take(usize::from(info.e_phnum))
        {
            if let Ok(parsed) = ProgramHeader::parse(chunk, 0, 1, ctx)
                && let Some(ph) = parsed.first()
            {
                if ph.p_type == program_header::PT_INTERP {
                    has_interp = true;
                }
                max_segment_end_bytes =
                    max_segment_end_bytes.max(ph.p_offset.saturating_add(ph.p_filesz));
            }
        }
    }

    let classification = match info.elf_type {
        header::ET_EXEC => ElfClassification::StaticExecutable,
        header::ET_DYN if has_interp => ElfClassification::PieExecutable,
        header::ET_DYN => ElfClassification::SharedLibrary,
        _ => ElfClassification::Other,
    };

    ElfProgramHeaderSummary {
        classification,
        max_segment_end_bytes,
    }
}

/// Computes the byte offset immediately following the ELF image sections and segments.
#[must_use]
pub fn compute_elf_end_offset(info: &ElfHeaderInfo, max_segment_end_bytes: u64) -> u64 {
    let sh_end = if info.e_shoff > 0 {
        info.e_shoff
            .saturating_add(u64::from(info.e_shentsize).saturating_mul(u64::from(info.e_shnum)))
    } else {
        0
    };

    let min_header = if info.is_64_bit { 64_u64 } else { 52_u64 };
    sh_end.max(max_segment_end_bytes).max(min_header)
}

/// Validates a 96-byte `SquashFS` v4 superblock header against the remaining file length.
#[must_use]
pub fn is_valid_squashfs_v4_superblock(header: &[u8], remaining_file_bytes: u64) -> bool {
    let (Some(major_bytes), Some(minor_bytes), Some(used_bytes)) =
        (header.get(28..30), header.get(30..32), header.get(40..48))
    else {
        return false;
    };
    if header.len() < SQUASHFS_SUPERBLOCK_SIZE || header[..4] != SQUASHFS_MAGIC {
        return false;
    }

    let Ok(major_arr) = <[u8; 2]>::try_from(major_bytes) else {
        return false;
    };
    let Ok(minor_arr) = <[u8; 2]>::try_from(minor_bytes) else {
        return false;
    };
    let Ok(used_arr) = <[u8; 8]>::try_from(used_bytes) else {
        return false;
    };

    u16::from_le_bytes(major_arr) == 4
        && u16::from_le_bytes(minor_arr) == 0
        && u64::from_le_bytes(used_arr) > SQUASHFS_SUPERBLOCK_SIZE as u64
        && u64::from_le_bytes(used_arr) <= remaining_file_bytes
}

/// Checks whether `prefix` begins with a valid `#!` script shebang line.
#[must_use]
pub fn has_shebang(prefix: &[u8]) -> bool {
    if !prefix.starts_with(b"#!") {
        return false;
    }

    let first_line_bytes = prefix
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')
        .map_or(prefix, |end| &prefix[..end]);

    let Ok(line) = std::str::from_utf8(first_line_bytes) else {
        return false;
    };

    let interpreter = line.trim_start_matches("#!").trim();
    !interpreter.is_empty() && !interpreter.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_elf64(
        elf_type: u16,
        appimage_magic: [u8; 3],
        phnum: u16,
        shoff: u64,
        shnum: u16,
    ) -> Vec<u8> {
        let mut buf = vec![0_u8; 64];
        buf[..4].copy_from_slice(header::ELFMAG);
        buf[4] = header::ELFCLASS64;
        buf[5] = header::ELFDATA2LSB;
        buf[6] = header::EV_CURRENT;
        buf[8..11].copy_from_slice(&appimage_magic);
        buf[16..18].copy_from_slice(&elf_type.to_le_bytes());
        buf[32..40].copy_from_slice(&64_u64.to_le_bytes());
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[54..56].copy_from_slice(&56_u16.to_le_bytes());
        buf[56..58].copy_from_slice(&phnum.to_le_bytes());
        buf[58..60].copy_from_slice(&64_u16.to_le_bytes());
        buf[60..62].copy_from_slice(&shnum.to_le_bytes());
        buf
    }

    #[test]
    fn distinguishes_executables_pie_and_shared_libraries() {
        let exec_hdr = synthetic_elf64(header::ET_EXEC, [0, 0, 0], 0, 0, 0);
        let exec_info = parse_elf_header(&exec_hdr).expect("ELF64 header should parse");
        assert_eq!(
            classify_from_program_headers(&exec_info, &[]).classification,
            ElfClassification::StaticExecutable
        );

        let pie_hdr = synthetic_elf64(header::ET_DYN, *b"AI\x02", 1, 1024, 4);
        let pie_info = parse_elf_header(&pie_hdr).expect("PIE AppImage header should parse");
        assert_eq!(pie_info.appimage_magic, AppImageMagic::Type2);

        let mut phdr = vec![0_u8; 56];
        phdr[0..4].copy_from_slice(&program_header::PT_INTERP.to_le_bytes());
        phdr[8..16].copy_from_slice(&128_u64.to_le_bytes());
        phdr[32..40].copy_from_slice(&28_u64.to_le_bytes());

        let summary = classify_from_program_headers(&pie_info, &phdr);
        assert_eq!(summary.classification, ElfClassification::PieExecutable);
        assert_eq!(summary.max_segment_end_bytes, 156);
        assert_eq!(
            compute_elf_end_offset(&pie_info, summary.max_segment_end_bytes),
            1280
        );

        let mut so_phdr = vec![0_u8; 56];
        so_phdr[0..4].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(
            classify_from_program_headers(&pie_info, &so_phdr).classification,
            ElfClassification::SharedLibrary
        );
    }

    #[test]
    fn validates_squashfs_v4_superblock_and_rejects_stray_magic() {
        let mut stray = vec![0_u8; 96];
        stray[..4].copy_from_slice(b"hsqs");
        assert!(!is_valid_squashfs_v4_superblock(&stray, 4096));

        let mut valid = vec![0_u8; 96];
        valid[..4].copy_from_slice(b"hsqs");
        valid[28..30].copy_from_slice(&4_u16.to_le_bytes());
        valid[30..32].copy_from_slice(&0_u16.to_le_bytes());
        valid[40..48].copy_from_slice(&512_u64.to_le_bytes());
        assert!(is_valid_squashfs_v4_superblock(&valid, 512));
        assert!(!is_valid_squashfs_v4_superblock(&valid, 400));
    }

    #[test]
    fn detects_shebangs_and_rejects_plain_text() {
        assert!(has_shebang(b"#!/usr/bin/env bash\necho hi\n"));
        assert!(has_shebang(b"#!/bin/sh\n"));
        assert!(!has_shebang(b"#!   \n"));
        assert!(!has_shebang(b"Just a readme file\n"));
    }
}
