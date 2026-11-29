use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::core::safety::is_valid_env_key;
use crate::core::types::{AppId, EmbeddedDesktopMetadata};

const MAX_MIME_TOKEN_LEN: usize = 127;
const RESTRICTED_AUTO_MIME_TYPES: &[&str] = &[
    "x-scheme-handler/http",
    "x-scheme-handler/https",
    "x-scheme-handler/file",
    "x-scheme-handler/mailto",
    "x-scheme-handler/ssh",
    "x-scheme-handler/sftp",
    "x-scheme-handler/ftp",
    "x-scheme-handler/ftps",
    "x-scheme-handler/tel",
    "x-scheme-handler/sms",
    "x-scheme-handler/javascript",
    "x-scheme-handler/data",
    "x-scheme-handler/about",
    "x-scheme-handler/chrome",
    "x-scheme-handler/apt",
    "x-scheme-handler/snap",
    "x-scheme-handler/flatpak",
    "inode/directory",
    "application/x-executable",
    "application/x-shellscript",
    "application/x-desktop",
];

/// Split result from sanitizing and filtering embedded `MimeType=` entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilteredMimeTypes {
    /// Valid, safe MIME types and custom URI schemes accepted by default.
    pub accepted: Vec<String>,
    /// Valid high-risk generic system handlers blocked from automatic registration.
    pub blocked: Vec<String>,
}

/// Validates a `type/subtype` `FreeDesktop` MIME token or scheme handler.
#[must_use]
pub fn is_valid_mime_type(mime: &str) -> bool {
    let Some((media_type, subtype)) = mime.split_once('/') else {
        return false;
    };
    if subtype.contains('/') {
        return false;
    }

    is_valid_mime_token(media_type) && is_valid_mime_token(subtype)
}

/// Reports whether `mime` is a high-risk generic handler blocked from automatic harvesting.
#[must_use]
pub fn is_restricted_auto_mime_type(mime: &str) -> bool {
    RESTRICTED_AUTO_MIME_TYPES
        .iter()
        .any(|restricted| mime.eq_ignore_ascii_case(restricted))
}

/// Filters harvested `MimeType=` entries into safe defaults and blocked generic system handlers.
#[must_use]
pub fn filter_discovered_mime_types(raw: &[String]) -> FilteredMimeTypes {
    let mut seen = HashSet::new();
    let mut out = FilteredMimeTypes::default();

    for candidate in raw {
        let trimmed = strip_control_chars(candidate.trim());
        if !is_valid_mime_type(&trimmed) {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !seen.insert(lower) {
            continue;
        }

        if is_restricted_auto_mime_type(&trimmed) {
            out.blocked.push(trimmed);
        } else {
            out.accepted.push(trimmed);
        }
    }

    out
}

fn is_valid_mime_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_MIME_TOKEN_LEN
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'+' | b'_'))
}

/// Complete metadata used to render a `FreeDesktop` `.desktop` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntrySpec {
    /// Looseleaf application identifier (`X-Looseleaf-Id`).
    pub app_id: AppId,
    /// Human-readable application name (`Name=`).
    pub name: String,
    /// Short description (`Comment=`).
    pub comment: String,
    /// Absolute path to the executable (`TryExec=` and command in `Exec=`).
    pub executable_abs_path: String,
    /// Absolute path to the working directory (`Path=`).
    pub working_dir_abs_path: String,
    /// Command-line launch arguments appended to `Exec=`.
    pub arguments: Vec<String>,
    /// Environment variables passed via `env` in `Exec=`.
    pub env: BTreeMap<String, String>,
    /// Icon path or themed icon fallback (`Icon=`).
    pub icon_value: String,
    /// Whether to run in a terminal (`Terminal=`).
    pub terminal: bool,
    /// `FreeDesktop` categories (`Categories=`).
    pub categories: Vec<String>,
    /// Optional `StartupWMClass=`.
    pub startup_wm_class: Option<String>,
    /// Optional `MimeType=` entries.
    pub mime_types: Vec<String>,
}

/// Parses `[Desktop Entry]` metadata from a `.desktop` file inside a package.
#[must_use]
pub fn parse_desktop_entry(
    source_relpath: &str,
    contents: &str,
) -> Option<EmbeddedDesktopMetadata> {
    let mut in_desktop_entry = false;
    let mut entry_type: Option<String> = None;
    let mut name: Option<String> = None;
    let mut comment: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    let mut icon: Option<String> = None;
    let mut categories = Vec::new();
    let mut startup_wm_class: Option<String> = None;
    let mut mime_types = Vec::new();
    let mut terminal = false;
    let mut no_display = false;

    let non_empty = |val: &str| (!val.is_empty()).then(|| val.to_owned());

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }

        if !in_desktop_entry {
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        match key {
            "Type" => entry_type = Some(value.to_owned()),
            "Name" => name = non_empty(value),
            "Comment" => comment = non_empty(value),
            "Exec" => exec_raw = non_empty(value),
            "Icon" => icon = non_empty(value),
            "Categories" => categories = split_semicolon_list(value),
            "StartupWMClass" => startup_wm_class = non_empty(value),
            "MimeType" => mime_types = split_semicolon_list(value),
            "Terminal" => terminal = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if let Some(kind) = &entry_type
        && kind != "Application"
    {
        return None;
    }

    let exec_basename = exec_raw.as_deref().and_then(extract_exec_basename);
    let desktop_id_stem = Path::new(source_relpath)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();

    Some(EmbeddedDesktopMetadata {
        source_relpath: source_relpath.to_owned(),
        desktop_id_stem,
        name,
        comment,
        exec_basename,
        icon,
        categories,
        startup_wm_class,
        mime_types,
        terminal,
        no_display,
    })
}

/// Escapes a single argument for a `.desktop` `Exec=` line, including `FreeDesktop`
/// `string`-level backslash escaping (`\\`, `\"`, `` \\` ``, `\$`).
#[must_use]
pub fn escape_exec_arg(arg: &str) -> String {
    let cleaned = strip_control_chars(arg);
    let percent_escaped = cleaned.replace('%', "%%");
    let needs_quotes = percent_escaped.is_empty()
        || percent_escaped.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '\\'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '$'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                        | '`'
                )
        });

    if !needs_quotes {
        return percent_escaped;
    }

    let mut out = String::with_capacity(percent_escaped.len() + 4);
    out.push('"');
    for ch in percent_escaped.chars() {
        match ch {
            // Desktop-entry string unescaping consumes one backslash before Exec unquoting runs.
            '\\' => out.push_str(r"\\\\"),
            '"' => out.push_str(r#"\\""#),
            '`' => out.push_str(r"\\`"),
            '$' => out.push_str(r"\\$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Serializes a [`DesktopEntrySpec`] into a valid `FreeDesktop` `.desktop` file string.
#[must_use]
pub fn render_desktop_entry(spec: &DesktopEntrySpec) -> String {
    let mut exec_parts = Vec::new();
    let valid_env: Vec<(String, String)> = spec
        .env
        .iter()
        .filter_map(|(key, value)| {
            let clean_key = strip_control_chars(key.trim());
            is_valid_env_key(&clean_key).then(|| (clean_key, strip_control_chars(value)))
        })
        .collect();

    let clean_exec = strip_control_chars(&spec.executable_abs_path);
    if !valid_env.is_empty() {
        exec_parts.push("env".to_owned());
        for (clean_key, clean_val) in &valid_env {
            exec_parts.push(escape_exec_arg(&format!("{clean_key}={clean_val}")));
        }
        if clean_exec.contains('=') || clean_exec.starts_with('-') {
            exec_parts.push("/bin/sh".to_owned());
            exec_parts.push("-c".to_owned());
            exec_parts.push(escape_exec_arg("exec \"$@\""));
            exec_parts.push("_".to_owned());
        }
    }

    exec_parts.push(escape_exec_arg(&clean_exec));
    for arg in &spec.arguments {
        exec_parts.push(escape_exec_arg(&strip_control_chars(arg)));
    }

    let comment = if spec.comment.trim().is_empty() {
        "Managed by Looseleaf".to_owned()
    } else {
        escape_desktop_string(spec.comment.trim())
    };

    let mut lines = vec![
        "[Desktop Entry]".to_owned(),
        "Type=Application".to_owned(),
        "Version=1.5".to_owned(),
        format!("Name={}", escape_desktop_string(spec.name.trim())),
        format!("Comment={comment}"),
        format!("Exec={}", exec_parts.join(" ")),
        format!("TryExec={}", escape_desktop_string(&clean_exec)),
        format!(
            "Path={}",
            escape_desktop_string(&strip_control_chars(&spec.working_dir_abs_path))
        ),
        format!("Icon={}", escape_desktop_string(&spec.icon_value)),
        format!("Terminal={}", spec.terminal),
    ];

    push_semicolon_field(&mut lines, "Categories", &spec.categories);

    if let Some(wm_class) = &spec.startup_wm_class {
        let cleaned = escape_desktop_string(wm_class.trim());
        if !cleaned.is_empty() {
            lines.push(format!("StartupWMClass={cleaned}"));
        }
    }

    let valid_mime_types: Vec<String> = spec
        .mime_types
        .iter()
        .map(|item| strip_control_chars(item.trim()))
        .filter(|item| is_valid_mime_type(item))
        .collect();
    push_semicolon_field(&mut lines, "MimeType", &valid_mime_types);
    lines.push(format!("X-Looseleaf-Id={}", spec.app_id));
    lines.push(String::new());
    lines.join("\n")
}

fn push_semicolon_field(lines: &mut Vec<String>, key: &str, items: &[String]) {
    let joined: Vec<String> = items
        .iter()
        .map(|item| escape_desktop_string(item.trim()).replace(';', r"\;"))
        .filter(|item| !item.is_empty())
        .collect();
    if !joined.is_empty() {
        lines.push(format!("{key}={};", joined.join(";")));
    }
}

fn split_semicolon_list(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn strip_control_chars(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| !ch.is_control() && !matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}'))
        .collect()
}

fn escape_desktop_string(input: &str) -> String {
    strip_control_chars(input).replace('\\', r"\\")
}

fn extract_exec_basename(exec_value: &str) -> Option<String> {
    let tokens = split_exec_tokens(exec_value);
    let mut index = 0;
    let mut saw_env = false;

    while index < tokens.len() {
        let token = &tokens[index];
        let basename = Path::new(token)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();

        if index == 0 && basename == "env" {
            saw_env = true;
            index += 1;
            continue;
        }

        if saw_env && matches!(token.as_str(), "-u" | "-C" | "-S" | "--unset") {
            index += 2;
            continue;
        }

        if saw_env && token.starts_with('-') {
            index += 1;
            continue;
        }

        if is_env_assignment(token) || token.starts_with('%') {
            index += 1;
            continue;
        }

        return (!basename.is_empty()).then_some(basename);
    }

    None
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    is_valid_env_key(key)
}

fn split_exec_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_entry_and_skips_env_wrapper_and_flags() {
        let raw = r#"
[Desktop Entry]
Type=Application
Name=Antigravity
Comment=Agentic IDE
Exec=env -u WAYLAND_DISPLAY ELECTRON_ENABLE_WAYLAND=1 "/opt/Antigravity/antigravity" --no-sandbox %U
Icon=antigravity
Categories=Development;IDE;
StartupWMClass=antigravity
Terminal=false
"#;

        let parsed = parse_desktop_entry("usr/share/applications/antigravity.desktop", raw)
            .expect("Valid application desktop entry should parse");
        assert_eq!(parsed.name.as_deref(), Some("Antigravity"));
        assert_eq!(parsed.comment.as_deref(), Some("Agentic IDE"));
        assert_eq!(parsed.exec_basename.as_deref(), Some("antigravity"));
        assert_eq!(parsed.icon.as_deref(), Some("antigravity"));
        assert_eq!(parsed.categories, vec!["Development", "IDE"]);
        assert_eq!(parsed.startup_wm_class.as_deref(), Some("antigravity"));
        assert!(!parsed.terminal);
        assert!(!parsed.no_display);
    }

    #[test]
    fn renders_desktop_entry_with_spec_double_escaping_and_env() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "bar baz".to_owned());

        let spec = DesktopEntrySpec {
            app_id: AppId::parse("my-app").expect("Valid app id"),
            name: "My App".to_owned(),
            comment: "Test comment".to_owned(),
            executable_abs_path: "/home/user/.local/share/looseleaf/apps/my-app/payload/my app"
                .to_owned(),
            working_dir_abs_path: "/home/user/.local/share/looseleaf/apps/my-app/payload"
                .to_owned(),
            arguments: vec![
                "--flag=$HOME".to_owned(),
                r"C:\path".to_owned(),
                "100%".to_owned(),
            ],
            env,
            icon_value: "/home/user/.local/share/looseleaf/icons/my-app.png".to_owned(),
            terminal: false,
            categories: vec!["Development".to_owned(), "IDE".to_owned()],
            startup_wm_class: Some("my-app".to_owned()),
            mime_types: Vec::new(),
        };

        let rendered = render_desktop_entry(&spec);
        assert!(rendered.contains(
            r#"Exec=env "FOO=bar baz" "/home/user/.local/share/looseleaf/apps/my-app/payload/my app" "--flag=\\$HOME" "C:\\\\path" 100%%"#
        ));
        assert!(
            rendered
                .contains("TryExec=/home/user/.local/share/looseleaf/apps/my-app/payload/my app\n")
        );
        assert!(rendered.contains("Categories=Development;IDE;\n"));
        assert!(rendered.contains("StartupWMClass=my-app\n"));
        assert!(rendered.contains("X-Looseleaf-Id=my-app\n"));
    }

    #[test]
    fn sanitizes_control_chars_semicolons_and_equals_exec_with_env() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "bar".to_owned());
        env.insert("-S".to_owned(), "evil".to_owned());

        let spec = DesktopEntrySpec {
            app_id: AppId::parse("equals-app").expect("Valid app id"),
            name: "App\x1b[31mName\u{2028}".to_owned(),
            comment: "Desc\twith\u{2029}sep".to_owned(),
            executable_abs_path: "/home/user/apps/equals-app/payload/app=v2".to_owned(),
            working_dir_abs_path: "/home/user/apps/equals-app/payload".to_owned(),
            arguments: vec!["--flag=ok\x1b".to_owned()],
            env,
            icon_value: "app".to_owned(),
            terminal: false,
            categories: vec!["Utility;Extra".to_owned()],
            startup_wm_class: None,
            mime_types: Vec::new(),
        };

        let rendered = render_desktop_entry(&spec);
        assert!(rendered.contains("Name=App[31mName\n"));
        assert!(rendered.contains("Comment=Descwithsep\n"));
        assert!(rendered.contains(r"Categories=Utility\;Extra;"));
        assert!(!rendered.contains("-S="));
        assert!(
            rendered.contains("Exec=env FOO=bar /bin/sh -c "),
            "Exec line with '=' path must avoid env operand ambiguity: {rendered}"
        );
        assert!(!escape_exec_arg("a\x1bb\t\u{2028}").contains(['\x1b', '\t', '\u{2028}']));
    }

    #[test]
    fn validates_and_filters_discovered_mime_types() {
        assert!(is_valid_mime_type("text/markdown"));
        assert!(is_valid_mime_type("x-scheme-handler/obsidian"));
        assert!(!is_valid_mime_type("text"));
        assert!(!is_valid_mime_type("a/b/c"));
        assert!(!is_valid_mime_type("text/plain;evil"));

        let filtered = filter_discovered_mime_types(&[
            "x-scheme-handler/https".to_owned(),
            "INODE/DIRECTORY".to_owned(),
            "x-scheme-handler/obsidian".to_owned(),
            "text/markdown".to_owned(),
            "TEXT/MARKDOWN".to_owned(),
            "bad mime".to_owned(),
        ]);
        assert_eq!(
            filtered.accepted,
            vec!["x-scheme-handler/obsidian", "text/markdown"]
        );
        assert_eq!(
            filtered.blocked,
            vec!["x-scheme-handler/https", "INODE/DIRECTORY"]
        );
    }
}
