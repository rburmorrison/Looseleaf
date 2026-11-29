use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::image_probe::{IconDimensions, IconFormat, format_icon_badge};
use crate::core::types::{ElectronPackageMetadata, EmbeddedDesktopMetadata};

/// Filename extensions recognized as compressed archives.
pub const ARCHIVE_SUFFIXES: &[&str] = &[
    ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.bz2", ".tbz2", ".zip",
];

/// Directory names pruned during bounded executable discovery.
pub const EXECUTABLE_PRUNED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "__pycache__",
    "locales",
    "resources",
    "docs",
    "icons",
];

/// Directory names pruned during icon and metadata discovery.
pub const ICON_PRUNED_DIRS: &[&str] = &["node_modules", ".git", "__pycache__", "locales"];

const HELPER_BINARY_NAMES: &[&str] = &[
    "chrome-sandbox",
    "chrome_crashpad_handler",
    "crashpad_handler",
    "nacl_helper",
    "xdg-open",
    "uninstall",
    "uninstaller",
    "updater",
    "rg",
    "ripgrep",
];

const NOISY_ICON_TOKENS: &[&str] = &[
    "tray", "template", "favicon", "badge", "spinner", "splash", "banner", "symbolic",
];

/// Kind of executable discovered during package scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredExecutableKind {
    /// Native ELF executable (`ET_EXEC` or PIE `ET_DYN`).
    ElfBinary,
    /// Script beginning with a `#!` shebang.
    Script,
}

/// Raw executable candidate collected by package scanners prior to ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExecutableCandidate {
    /// Path relative to the package payload root (forward-slash separated).
    pub relative_path: String,
    /// Discovered binary or script kind.
    pub kind: DiscoveredExecutableKind,
    /// Whether the Unix executable bit (`0o111`) was set on disk or in the archive.
    pub is_executable_bit_set: bool,
    /// Directory nesting depth relative to payload root (`0` for root files).
    pub depth: usize,
}

/// Ranked executable candidate ready for UI presentation and selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedExecutable {
    /// Path relative to the package payload root.
    pub relative_path: String,
    /// Discovered binary or script kind.
    pub kind: DiscoveredExecutableKind,
    /// Computed heuristic score.
    pub score: i32,
}

/// Raw icon asset discovered on disk, inside `SquashFS`, or inside `app.asar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawIconCandidate {
    /// Local filesystem path where the image bytes can be read/copied from.
    pub source_path: PathBuf,
    /// Logical path inside the inspected package for scoring and display.
    pub virtual_relpath: String,
    /// Detected image format.
    pub format: IconFormat,
    /// Probed image dimensions if available.
    pub dimensions: Option<IconDimensions>,
    /// BLAKE3 digest of the raw file bytes for content deduplication.
    pub content_hash: [u8; 32],
    /// Whether this icon came from `.DirIcon`.
    pub is_dir_icon: bool,
    /// Whether this icon was extracted from Electron `app.asar`.
    pub from_asar: bool,
}

/// Ranked, deduplicated icon candidate ready for the Install Dialog icon strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedIcon {
    /// Local filesystem path where the image bytes reside.
    pub source_path: PathBuf,
    /// Short badge label (e.g., `SVG`, `512px`, `ICO`).
    pub badge: String,
    /// Heuristic ranking score.
    pub score: i32,
}

/// Cross-cutting package signals used by executable, icon, and name heuristics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageHints {
    /// Cleaned source filename/directory stem.
    pub source_stem: String,
    /// Name of an unwrapped single top-level directory inside an archive, if any.
    pub unwrapped_dir_name: Option<String>,
    /// Lowercase normalized app slug.
    pub derived_slug: String,
    /// Basename of `Exec=` from the selected embedded `.desktop` file, if any.
    pub desktop_exec_basename: Option<String>,
    /// `Icon=` value from the selected embedded `.desktop` file, if any.
    pub desktop_icon_name: Option<String>,
    /// Electron `package.json` `name` field, if any.
    pub electron_name: Option<String>,
    /// Electron `package.json` `productName` field, if any.
    pub electron_product_name: Option<String>,
}

/// Metadata synthesized from embedded `.desktop` files, `package.json`, and filename heuristics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedPackageMetadata {
    /// Suggested human-readable display name.
    pub name: String,
    /// Suggested desktop entry `Comment`.
    pub comment: String,
    /// Suggested semicolon-separated `Categories`.
    pub categories: String,
    /// Suggested `StartupWMClass`.
    pub startup_wm_class: String,
    /// Suggested `MimeType` list.
    pub mime_types: Vec<String>,
    /// Suggested `Terminal` setting.
    pub run_in_terminal: bool,
    /// Basename of the `.desktop` entry (without `.desktop`), if present.
    pub desktop_id_stem: Option<String>,
}

struct BestIconEntry {
    icon: RankedIcon,
    depth: usize,
}

fn non_empty_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}

/// Returns a displayable filename or full path fallback for `path`.
#[must_use]
pub fn path_display_name(path: &Path) -> String {
    non_empty_file_name(path).unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Derives a clean application display name from a package filename or directory name.
#[must_use]
pub fn derive_display_name(file_name: &str) -> String {
    let trimmed = file_name.trim();
    if trimmed.is_empty() {
        return "Application".to_owned();
    }

    let without_suffix = strip_packaging_suffix(trimmed);
    let raw_tokens: Vec<&str> = without_suffix
        .split(['-', '_', ' '])
        .filter(|token| !token.is_empty())
        .collect();

    let mut tokens = Vec::with_capacity(raw_tokens.len());
    let mut index = 0;
    while index < raw_tokens.len() {
        let token = raw_tokens[index];
        if index > 0
            && token.eq_ignore_ascii_case("x86")
            && raw_tokens.get(index + 1) == Some(&"64")
        {
            index += 2;
            continue;
        }
        if index > 0 && is_platform_or_arch_token(token) {
            index += 1;
            continue;
        }
        tokens.push(token);
        index += 1;
    }

    while tokens.len() > 1 && is_version_token(tokens[tokens.len() - 1]) {
        tokens.pop();
    }

    if tokens.is_empty() {
        return without_suffix.to_owned();
    }

    let words: Vec<String> = tokens
        .into_iter()
        .flat_map(|token| {
            if is_version_token(token) {
                vec![token.to_owned()]
            } else {
                token
                    .split('.')
                    .filter(|part| !part.is_empty())
                    .map(capitalize_word)
                    .collect()
            }
        })
        .collect();

    if words.is_empty() {
        "Application".to_owned()
    } else {
        words.join(" ")
    }
}

/// Derives a lowercase filesystem/CLI slug (`[a-z0-9-]`) from an application name.
#[must_use]
pub fn derive_cli_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_was_dash = true;

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    slug
}

/// Derives a non-empty CLI/application slug, falling back to `"app"` when `name` has no ASCII
/// alphanumeric characters.
#[must_use]
pub fn default_cli_slug(name: &str) -> String {
    let slug = derive_cli_slug(name);
    if slug.is_empty() {
        "app".to_owned()
    } else {
        slug
    }
}

/// Reports whether a single directory name matches any entry in `pruned_dirs` (case-insensitive).
#[must_use]
pub fn is_dir_name_pruned(dir_name: &str, pruned_dirs: &[&str]) -> bool {
    pruned_dirs
        .iter()
        .any(|pruned| dir_name.eq_ignore_ascii_case(pruned))
}

/// Reports whether any directory segment in `rel_prefix` belongs to `pruned_dirs`.
#[must_use]
pub fn is_path_pruned(rel_prefix: &str, pruned_dirs: &[&str]) -> bool {
    rel_prefix
        .split('/')
        .filter(|part| !part.is_empty())
        .any(|part| is_dir_name_pruned(part, pruned_dirs))
}

/// Selects the highest-priority embedded `.desktop` entry (preferring non-`NoDisplay`, shallow paths).
#[must_use]
pub fn select_best_desktop_entry(
    entries: &[EmbeddedDesktopMetadata],
) -> Option<&EmbeddedDesktopMetadata> {
    entries.iter().min_by_key(|entry| {
        let hidden_rank = u8::from(entry.no_display);
        let depth = entry.source_relpath.matches('/').count();
        let location_rank = if depth == 0 {
            0_u8
        } else if entry.source_relpath.starts_with("share/applications/") {
            1_u8
        } else if entry.source_relpath.starts_with("usr/share/applications/") {
            2_u8
        } else {
            3_u8
        };

        (hidden_rank, location_rank, depth, &entry.source_relpath)
    })
}

/// Synthesizes package display metadata from `.desktop`, Electron `package.json`, and filename hints.
#[must_use]
pub fn derive_package_metadata(
    best_desktop: Option<&EmbeddedDesktopMetadata>,
    electron: Option<&ElectronPackageMetadata>,
    source_display_name: &str,
    unwrapped_dir_name: Option<&str>,
) -> DerivedPackageMetadata {
    let fallback_name_source = unwrapped_dir_name.unwrap_or(source_display_name);
    let cleaned_file_name = derive_display_name(fallback_name_source);

    let name = non_empty_trimmed(best_desktop.and_then(|d| d.name.as_deref()))
        .or_else(|| non_empty_trimmed(electron.and_then(|pkg| pkg.product_name.as_deref())))
        .or_else(|| {
            electron
                .and_then(|pkg| pkg.name.as_deref())
                .map(derive_display_name)
                .filter(|value| !value.is_empty() && value != "Application")
        })
        .unwrap_or(cleaned_file_name);

    let comment = non_empty_trimmed(best_desktop.and_then(|d| d.comment.as_deref()))
        .or_else(|| non_empty_trimmed(electron.and_then(|pkg| pkg.description.as_deref())))
        .unwrap_or_default();

    let startup_wm_class =
        non_empty_trimmed(best_desktop.and_then(|d| d.startup_wm_class.as_deref()))
            .or_else(|| non_empty_trimmed(electron.and_then(|pkg| pkg.name.as_deref())))
            .unwrap_or_default();

    DerivedPackageMetadata {
        name,
        comment,
        categories: best_desktop
            .map(|d| d.categories.join(";"))
            .unwrap_or_default(),
        startup_wm_class,
        mime_types: best_desktop
            .map(|d| d.mime_types.clone())
            .unwrap_or_default(),
        run_in_terminal: best_desktop.is_some_and(|d| d.terminal),
        desktop_id_stem: best_desktop
            .map(|d| d.desktop_id_stem.clone())
            .filter(|stem| !stem.is_empty()),
    }
}

/// Scores and ranks discovered executable candidates in descending likelihood order.
#[must_use]
pub fn rank_executable_candidates(
    candidates: &[RawExecutableCandidate],
    hints: &PackageHints,
) -> Vec<RankedExecutable> {
    let name_targets = normalized_name_targets(hints);
    let mut ranked: Vec<RankedExecutable> = candidates
        .iter()
        .filter_map(|candidate| score_executable_candidate(candidate, hints, &name_targets))
        .collect();

    ranked.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| {
                left.relative_path
                    .matches('/')
                    .count()
                    .cmp(&right.relative_path.matches('/').count())
            })
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });

    ranked
}

fn score_executable_candidate(
    candidate: &RawExecutableCandidate,
    hints: &PackageHints,
    name_targets: &HashSet<String>,
) -> Option<RankedExecutable> {
    let file_name = path_display_name(Path::new(&candidate.relative_path));
    let lower_name = file_name.to_ascii_lowercase();
    let lower_path = candidate.relative_path.to_ascii_lowercase();

    let matches_desktop_exec = hints
        .desktop_exec_basename
        .as_deref()
        .is_some_and(|exec| exec.eq_ignore_ascii_case(&file_name));

    let is_in_lib_dir = lower_path.starts_with("lib/")
        || lower_path.starts_with("lib64/")
        || lower_path.starts_with("usr/lib/")
        || lower_path.starts_with("usr/lib64/");
    if (is_shared_library_name(&file_name) || is_in_lib_dir) && !matches_desktop_exec {
        return None;
    }

    let mut score = 0_i32;

    if matches_desktop_exec {
        score += 140;
    }
    if file_name == "AppRun" {
        score += 120;
    }

    let candidate_slug = derive_cli_slug(
        Path::new(&file_name)
            .file_stem()
            .map_or(file_name.as_str(), |s| s.to_str().unwrap_or(&file_name)),
    );
    if !candidate_slug.is_empty() && name_targets.contains(&candidate_slug) {
        score += 100;
    } else if !candidate_slug.is_empty()
        && name_targets
            .iter()
            .any(|target| target.starts_with(&candidate_slug) || candidate_slug.starts_with(target))
    {
        score += 40;
    }

    if candidate.depth == 0 {
        score += 45;
    } else if candidate.depth == 1 && lower_path.starts_with("bin/") {
        score += 35;
    } else if lower_path.starts_with("usr/bin/") {
        score += 25;
    } else if candidate.depth == 1 {
        score += 10;
    } else {
        let depth_i32 = i32::try_from(candidate.depth).unwrap_or(10);
        score -= depth_i32.saturating_mul(15);
    }

    if candidate.is_executable_bit_set {
        score += 25;
    }

    score += match candidate.kind {
        DiscoveredExecutableKind::ElfBinary => 15,
        DiscoveredExecutableKind::Script => 5,
    };

    if is_known_helper_binary(&lower_name) && !matches_desktop_exec {
        score -= 160;
    }

    Some(RankedExecutable {
        relative_path: candidate.relative_path.clone(),
        kind: candidate.kind,
        score,
    })
}

/// Deduplicates icons by BLAKE3 hash and ranks up to the top 6 candidates.
#[must_use]
pub fn rank_icon_candidates(
    candidates: &[RawIconCandidate],
    hints: &PackageHints,
) -> Vec<RankedIcon> {
    const MAX_ICON_CANDIDATES: usize = 6;

    let name_targets = normalized_name_targets(hints);
    let mut best_by_hash: HashMap<[u8; 32], BestIconEntry> = HashMap::new();

    for candidate in candidates {
        let score = score_icon_candidate(candidate, hints, &name_targets);
        let depth = candidate.virtual_relpath.matches('/').count();
        let entry = BestIconEntry {
            icon: RankedIcon {
                source_path: candidate.source_path.clone(),
                badge: format_icon_badge(candidate.format, candidate.dimensions),
                score,
            },
            depth,
        };

        match best_by_hash.get(&candidate.content_hash) {
            Some(existing)
                if existing.icon.score > entry.icon.score
                    || (existing.icon.score == entry.icon.score && existing.depth <= depth) => {}
            _ => {
                best_by_hash.insert(candidate.content_hash, entry);
            }
        }
    }

    let mut ranked: Vec<RankedIcon> = best_by_hash.into_values().map(|entry| entry.icon).collect();

    ranked.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.source_path.cmp(&right.source_path))
    });

    if ranked.iter().any(|icon| icon.score >= 0) {
        ranked.retain(|icon| icon.score >= -10);
    }

    ranked.truncate(MAX_ICON_CANDIDATES);
    ranked
}

fn score_icon_candidate(
    candidate: &RawIconCandidate,
    hints: &PackageHints,
    name_targets: &HashSet<String>,
) -> i32 {
    let mut score = if candidate.is_dir_icon { 130 } else { 0 };

    let file_stem = Path::new(&candidate.virtual_relpath)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower_stem = file_stem.to_ascii_lowercase();
    let lower_path = candidate.virtual_relpath.to_ascii_lowercase();

    if let Some(desktop_icon) = hints.desktop_icon_name.as_deref() {
        let icon_stem = Path::new(desktop_icon)
            .file_stem()
            .map_or(desktop_icon, |s| s.to_str().unwrap_or(desktop_icon));
        if lower_stem == icon_stem.to_ascii_lowercase() {
            score += 120;
        }
    }

    score += match candidate.format {
        IconFormat::Svg => {
            90 + if lower_path.contains("hicolor/scalable/apps") {
                25
            } else {
                0
            }
        }
        IconFormat::Png => match candidate.dimensions {
            Some(dims) if !dims.is_near_square() => -70,
            Some(dims) => match dims.min_side_px() {
                512.. => 90,
                256.. => 85,
                128.. => 70,
                48.. => 45,
                32.. => 15,
                _ => -90,
            },
            None => 10,
        },
        IconFormat::Ico => {
            if candidate
                .dimensions
                .is_some_and(|dims| dims.min_side_px() >= 48)
            {
                50
            } else {
                35
            }
        }
    };

    let stem_slug = derive_cli_slug(&file_stem);
    if (!stem_slug.is_empty() && name_targets.contains(&stem_slug))
        || matches!(lower_stem.as_str(), "icon" | "app" | "logo" | "appicon")
    {
        score += 25;
    }

    if NOISY_ICON_TOKENS
        .iter()
        .any(|token| lower_path.contains(token))
    {
        score -= 100;
    }

    if lower_path.contains("hicolor/") || lower_path.contains("/icons/") || candidate.from_asar {
        score += 15;
    }

    let depth_penalty =
        i32::try_from(candidate.virtual_relpath.matches('/').count().min(6)).unwrap_or(6);
    score - depth_penalty.saturating_mul(3)
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalized_name_targets(hints: &PackageHints) -> HashSet<String> {
    let mut targets = HashSet::new();
    for raw in [
        Some(hints.derived_slug.as_str()),
        Some(hints.source_stem.as_str()),
        hints.unwrapped_dir_name.as_deref(),
        hints.electron_name.as_deref(),
        hints.electron_product_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let cleaned = derive_cli_slug(&derive_display_name(raw));
        if !cleaned.is_empty() {
            targets.insert(cleaned);
        }
        let raw_slug = derive_cli_slug(raw);
        if !raw_slug.is_empty() {
            targets.insert(raw_slug);
        }
    }
    targets
}

/// Reports whether `file_name` looks like a `.so` shared library or versioned `.so.*` object.
#[must_use]
pub fn is_shared_library_name(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("so"))
        || lower.contains(".so.")
}

/// Reports whether `file_name` is a plausible application binary (neither helper nor `.so`).
#[must_use]
pub fn is_candidate_app_binary(file_name: &str) -> bool {
    !is_helper_binary_name(file_name) && !is_shared_library_name(file_name)
}

/// Reports whether `file_name` matches a known runtime helper/sidecar binary name.
#[must_use]
pub fn is_helper_binary_name(file_name: &str) -> bool {
    is_known_helper_binary(&file_name.to_ascii_lowercase())
}

fn is_known_helper_binary(lower_name: &str) -> bool {
    let stem = lower_name.split('.').next().unwrap_or(lower_name);
    HELPER_BINARY_NAMES.iter().any(|helper| {
        if lower_name == *helper || stem == *helper {
            return true;
        }
        // Only match compound names delimited by '-', '_', or '.' (avoids e.g. "rgb-control" matching "rg").
        lower_name
            .strip_prefix(helper)
            .is_some_and(|rest| rest.starts_with(['-', '_', '.']))
    })
}

fn strip_packaging_suffix(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".appimage") && name.len() > ".appimage".len() {
        return &name[..name.len() - ".appimage".len()];
    }

    for suffix in ARCHIVE_SUFFIXES {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return &name[..name.len() - suffix.len()];
        }
    }

    name
}

fn is_platform_or_arch_token(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "x86_64"
            | "x86-64"
            | "x64"
            | "amd64"
            | "aarch64"
            | "arm64"
            | "i386"
            | "i686"
            | "linux"
            | "gnu"
            | "musl"
            | "portable"
            | "appimage"
    )
}

fn is_version_token(token: &str) -> bool {
    let stripped = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);

    if stripped.is_empty() {
        return false;
    }

    let mut has_digit = false;
    let mut has_dot = false;
    for ch in stripped.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch == '.' {
            has_dot = true;
        } else {
            return false;
        }
    }

    has_digit && (has_dot || token.starts_with('v') || token.starts_with('V'))
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };

    if first.is_lowercase() {
        let mut out = String::with_capacity(word.len());
        out.extend(first.to_uppercase());
        out.push_str(chars.as_str());
        out
    } else {
        word.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_candidate(relative_path: &str) -> RawExecutableCandidate {
        RawExecutableCandidate {
            relative_path: relative_path.to_owned(),
            kind: DiscoveredExecutableKind::ElfBinary,
            is_executable_bit_set: true,
            depth: relative_path.matches('/').count(),
        }
    }

    fn icon_candidate(
        path: &str,
        virtual_relpath: &str,
        side_px: u32,
        hash_byte: u8,
    ) -> RawIconCandidate {
        RawIconCandidate {
            source_path: PathBuf::from(path),
            virtual_relpath: virtual_relpath.to_owned(),
            format: IconFormat::Png,
            dimensions: Some(IconDimensions {
                width_px: side_px,
                height_px: side_px,
            }),
            content_hash: [hash_byte; 32],
            is_dir_icon: false,
            from_asar: true,
        }
    }

    #[test]
    fn ranks_electron_main_executable_above_chrome_helpers() {
        let hints = PackageHints {
            source_stem: "Antigravity".to_owned(),
            unwrapped_dir_name: Some("Antigravity-x64".to_owned()),
            derived_slug: "antigravity".to_owned(),
            desktop_exec_basename: None,
            desktop_icon_name: None,
            electron_name: Some("antigravity".to_owned()),
            electron_product_name: Some("Antigravity".to_owned()),
        };

        let candidates = vec![
            exec_candidate("chrome-sandbox"),
            exec_candidate("chrome_crashpad_handler"),
            exec_candidate("libffmpeg.so"),
            exec_candidate("antigravity"),
        ];

        let ranked = rank_executable_candidates(&candidates, &hints);
        assert_eq!(ranked[0].relative_path, "antigravity");
        assert!(
            ranked
                .iter()
                .all(|item| item.relative_path != "libffmpeg.so")
        );
    }

    #[test]
    fn does_not_penalize_apps_starting_with_rg_as_ripgrep_helper() {
        assert!(is_known_helper_binary("rg"));
        assert!(is_known_helper_binary("ripgrep"));
        assert!(is_known_helper_binary("uninstall.sh"));
        assert!(!is_known_helper_binary("rgb-control"));
        assert!(!is_known_helper_binary("rgui"));
    }

    #[test]
    fn ranks_high_res_icon_above_tray_templates_and_deduplicates_by_hash() {
        let hints = PackageHints {
            derived_slug: "antigravity".to_owned(),
            electron_name: Some("antigravity".to_owned()),
            ..PackageHints::default()
        };

        let candidates = vec![
            icon_candidate(
                "/tmp/trayTemplate.png",
                "resources/app.asar/trayTemplate.png",
                22,
                1,
            ),
            icon_candidate(
                "/tmp/trayTemplate@2x.png",
                "resources/app.asar/trayTemplate@2x.png",
                44,
                2,
            ),
            icon_candidate("/tmp/icon.png", "resources/app.asar/icon.png", 512, 3),
            icon_candidate("/tmp/icon-dup.png", "assets/icon-dup.png", 512, 3),
        ];

        let ranked = rank_icon_candidates(&candidates, &hints);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].source_path, PathBuf::from("/tmp/icon.png"));
        assert_eq!(ranked[0].badge, "512px");
    }
}
