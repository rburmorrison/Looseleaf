use std::collections::BTreeMap;
use std::path::Path;

use crate::core::types::{AppId, EmbeddedDesktopMetadata};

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
    let percent_escaped = arg.replace('%', "%%");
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
    if !spec.env.is_empty() {
        exec_parts.push("env".to_owned());
        for (key, value) in &spec.env {
            let clean_key = strip_control_chars(key);
            let clean_val = strip_control_chars(value);
            exec_parts.push(escape_exec_arg(&format!("{clean_key}={clean_val}")));
        }
    }

    let clean_exec = strip_control_chars(&spec.executable_abs_path);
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

    push_semicolon_field(&mut lines, "MimeType", &spec.mime_types);
    lines.push(format!("X-Looseleaf-Id={}", spec.app_id));
    lines.push(String::new());
    lines.join("\n")
}

fn push_semicolon_field(lines: &mut Vec<String>, key: &str, items: &[String]) {
    let joined: Vec<String> = items
        .iter()
        .map(|item| escape_desktop_string(item.trim()))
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
        .filter(|&ch| ch != '\n' && ch != '\r' && ch != '\0')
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
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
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
}
