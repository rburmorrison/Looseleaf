use std::collections::BTreeMap;
use std::path::Path;

use crate::core::safety::is_valid_env_key;
use crate::core::types::AppId;

/// Ownership marker comment written on line 2 of Looseleaf-managed CLI wrapper scripts.
pub const LOOSELEAF_WRAPPER_MARKER_PREFIX: &str = "# Managed by Looseleaf: ";

/// Checks whether `command` is a safe single-segment CLI symlink filename.
#[must_use]
pub fn is_valid_cli_command(command: &str) -> bool {
    if command.is_empty() || command == "." || command == ".." {
        return false;
    }

    command
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// Renders a POSIX `#!/bin/sh` wrapper script for `~/.local/bin/<cmd>` when launch arguments
/// or environment variables are configured.
#[must_use]
pub fn render_cli_wrapper(
    app_id: &AppId,
    executable_abs: &Path,
    launch_args: &[String],
    env_vars: &BTreeMap<String, String>,
) -> String {
    let mut parts = Vec::new();
    for (key, value) in env_vars {
        let clean_key = key.trim();
        if !is_valid_env_key(clean_key) {
            continue;
        }
        parts.push(format!("{clean_key}={}", shell_single_quote(value)));
    }

    parts.push("exec".to_owned());
    parts.push(shell_single_quote(&executable_abs.to_string_lossy()));
    for arg in launch_args {
        parts.push(shell_single_quote(arg));
    }
    parts.push("\"$@\"".to_owned());

    format!(
        "#!/bin/sh\n{LOOSELEAF_WRAPPER_MARKER_PREFIX}{app_id}\n{}\n",
        parts.join(" ")
    )
}

/// Inspects a candidate CLI wrapper script and returns its owning `app_id` if managed by Looseleaf.
#[must_use]
pub fn parse_wrapper_owner(contents: &str) -> Option<String> {
    let mut lines = contents.lines();
    let shebang = lines.next()?.trim();
    if shebang != "#!/bin/sh" {
        return None;
    }

    let marker_line = lines.next()?.trim();
    let owner = marker_line
        .strip_prefix(LOOSELEAF_WRAPPER_MARKER_PREFIX)?
        .trim();

    (!owner.is_empty()).then(|| owner.to_owned())
}

fn shell_single_quote(value: &str) -> String {
    let clean = value.replace('\0', "");
    shlex::try_quote(&clean).map_or_else(
        |_| format!("'{}'", clean.replace('\'', "'\\''")),
        std::borrow::Cow::into_owned,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_verifies_cli_wrapper_ownership() {
        let app_id = AppId::parse("antigravity").expect("Valid app id");
        let mut env = BTreeMap::new();
        env.insert("ELECTRON_HINT".to_owned(), "auto's value".to_owned());

        let script = render_cli_wrapper(
            &app_id,
            Path::new("/home/user/.local/share/looseleaf/apps/antigravity/payload/antigravity"),
            &["--ozone-platform=wayland".to_owned()],
            &env,
        );

        assert_eq!(parse_wrapper_owner(&script).as_deref(), Some("antigravity"));
        let exec_line = script.lines().nth(2).expect("Wrapper must have exec line");
        let tokens = shlex::split(exec_line).expect("Wrapper exec line must split cleanly");
        assert!(tokens.contains(&"ELECTRON_HINT=auto's value".to_owned()));
        assert!(tokens.contains(&"--ozone-platform=wayland".to_owned()));
        assert_eq!(parse_wrapper_owner("#!/bin/sh\necho foreign\n"), None);
        assert!(is_valid_cli_command("antigravity"));
        assert!(!is_valid_cli_command("../escape"));
        assert!(!is_valid_cli_command(".."));
    }

    #[test]
    fn executes_paths_with_equals_safely_and_filters_invalid_env_keys() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use tempfile::TempDir;

        let temp = TempDir::new().expect("Create temp");
        let target_path = temp.path().join("app=v2");
        std::fs::write(&target_path, "#!/bin/sh\nprintf '%s|%s' \"$FOO\" \"$1\"\n")
            .expect("Write target script");
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod target");

        let app_id = AppId::parse("equals-app").expect("Valid app id");
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "bar=baz".to_owned());
        env.insert("-S".to_owned(), "evil".to_owned());
        env.insert("BAD=KEY".to_owned(), "evil".to_owned());

        let script = render_cli_wrapper(&app_id, &target_path, &[], &env);
        assert!(!script.contains("-S="));
        assert!(!script.contains("BAD=KEY"));

        let wrapper_path = temp.path().join("wrapper.sh");
        std::fs::write(&wrapper_path, &script).expect("Write wrapper");
        std::fs::set_permissions(&wrapper_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wrapper");

        let output = Command::new("/bin/sh")
            .arg(&wrapper_path)
            .arg("sh")
            .output()
            .expect("Run wrapper");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "bar=baz|sh");
    }
}
