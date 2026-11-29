use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::LooseleafError;
use crate::app_service::apparmor::resolve_contained_app_path;
use crate::core::types::{AppId, AppManifest};
use crate::platform::paths::LooseleafPaths;

const EARLY_EXIT_WATCH_WINDOW: Duration = Duration::from_secs(3);
const EARLY_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_CAPTURED_OUTPUT_BYTES: usize = 32 * 1024;

/// Result of launching an installed application and observing its initial startup window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// Process stayed alive past the startup window or exited cleanly with status 0.
    Running,
    /// Process exited abnormally or terminated from a signal shortly after launch.
    FailedEarly(LaunchFailureReport),
}

/// Diagnostic details captured when a launched application fails during startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFailureReport {
    /// Human-readable application name from the manifest.
    pub app_name: String,
    /// Canonical path to the launched executable.
    pub executable_path: PathBuf,
    /// Process exit code when terminated normally with a non-zero status.
    pub exit_code: Option<i32>,
    /// Signal number when terminated by a Unix signal.
    pub signal: Option<i32>,
    /// Sanitized combined `stdout` and `stderr` captured prior to exit.
    pub output: String,
    /// Whether the captured output exceeded the maximum buffer and was truncated.
    pub output_truncated: bool,
}

impl LaunchFailureReport {
    /// Returns a concise Title Case subtitle for the launch failure dialog header.
    #[must_use]
    pub fn status_subtitle(&self) -> String {
        if let Some(code) = self.exit_code {
            return format!("{} · Exit Code {code}", self.app_name);
        }

        if let Some(sig) = self.signal {
            return signal_name(sig).map_or_else(
                || format!("{} · Signal {sig}", self.app_name),
                |name| format!("{} · Signal {sig} ({name})", self.app_name),
            );
        }

        format!("{} · Exited Early", self.app_name)
    }

    /// Returns a natural-language sentence summarizing how the application stopped.
    #[must_use]
    pub fn summary_sentence(&self) -> String {
        if let Some(code) = self.exit_code {
            return format!(
                "{} exited with code {code} right after starting.",
                self.app_name
            );
        }

        if let Some(sig) = self.signal {
            return signal_name(sig).map_or_else(
                || {
                    format!(
                        "{} stopped due to signal {sig} right after starting.",
                        self.app_name
                    )
                },
                |name| {
                    format!(
                        "{} stopped due to signal {sig} ({name}) right after starting.",
                        self.app_name
                    )
                },
            );
        }

        format!(
            "{} exited unexpectedly right after starting.",
            self.app_name
        )
    }
}

/// Launches an installed Looseleaf application and observes it briefly for early startup failure.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the application ID is invalid, the configured executable is
/// missing or escapes the application directory, or spawning the process fails.
pub fn launch_installed_app(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Result<LaunchOutcome, LooseleafError> {
    launch_installed_app_with_watch_window(
        paths,
        manifest,
        EARLY_EXIT_WATCH_WINDOW,
        MAX_CAPTURED_OUTPUT_BYTES,
    )
}

fn launch_installed_app_with_watch_window(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
    watch_window: Duration,
    max_captured_bytes: usize,
) -> Result<LaunchOutcome, LooseleafError> {
    let app_id = AppId::parse(&manifest.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let app_dir = paths.app_dir(&app_id);
    let exec_abs = resolve_contained_app_path(&app_dir, &manifest.launch.executable_relpath)?;
    if !exec_abs.is_file() {
        return Err(LooseleafError::Message(format!(
            "Executable “{}” was not found.",
            exec_abs.display()
        )));
    }

    let working_dir = if manifest.launch.working_dir_relpath == "." {
        fs::canonicalize(&app_dir)?
    } else {
        resolve_contained_app_path(&app_dir, &manifest.launch.working_dir_relpath)?
    };

    // Use an unlinked temp file rather than pipes so long-running GUI apps never hit SIGPIPE or
    // fill a pipe buffer; cloning one File shares the file offset so stdout/stderr interleave.
    let (capture_file, stdout_stdio, stderr_stdio) = prepare_capture_stdio();

    let mut command = Command::new(&exec_abs);
    if working_dir.is_dir() {
        command.current_dir(working_dir);
    }
    command
        .args(&manifest.launch.arguments)
        .envs(&manifest.launch.env)
        .stdin(Stdio::null())
        .stdout(stdout_stdio)
        .stderr(stderr_stdio);

    let mut child = command.spawn().map_err(|err| {
        LooseleafError::Message(format!("Could not launch {}: {err}", manifest.name))
    })?;

    let deadline = Instant::now() + watch_window;
    let mut capture_handle = capture_file;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(LaunchOutcome::Running);
                }

                let (output, output_truncated) = capture_handle.as_mut().map_or_else(
                    || (String::new(), false),
                    |file| read_captured_output(file, max_captured_bytes),
                );

                return Ok(LaunchOutcome::FailedEarly(LaunchFailureReport {
                    app_name: manifest.name.clone(),
                    executable_path: exec_abs,
                    exit_code: status.code(),
                    signal: status.signal(),
                    output,
                    output_truncated,
                }));
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(LaunchOutcome::Running);
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(EARLY_EXIT_POLL_INTERVAL.min(remaining));
            }
            Err(_) => return Ok(LaunchOutcome::Running),
        }
    }
}

fn prepare_capture_stdio() -> (Option<File>, Stdio, Stdio) {
    let Ok(file) = tempfile::tempfile() else {
        return (None, Stdio::null(), Stdio::null());
    };
    let Ok(stdout_file) = file.try_clone() else {
        return (None, Stdio::null(), Stdio::null());
    };
    let Ok(stderr_file) = file.try_clone() else {
        return (None, Stdio::null(), Stdio::null());
    };

    (
        Some(file),
        Stdio::from(stdout_file),
        Stdio::from(stderr_file),
    )
}

fn read_captured_output(file: &mut File, max_bytes: usize) -> (String, bool) {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (String::new(), false);
    }

    let read_limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    if file.take(read_limit).read_to_end(&mut buf).is_err() {
        return (String::new(), false);
    }

    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }

    (sanitize_captured_output(&buf), truncated)
}

fn sanitize_captured_output(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    let normalized = lossy
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "");
    normalized.trim_end().to_owned()
}

const fn signal_name(signal: i32) -> Option<&'static str> {
    match signal {
        4 => Some("SIGILL"),
        5 => Some("SIGTRAP"),
        6 => Some("SIGABRT"),
        7 => Some("SIGBUS"),
        8 => Some("SIGFPE"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::core::types::{DesktopConfig, LaunchConfig, ManifestPackageKind};

    fn test_paths_and_manifest(
        root: &Path,
        app_id: &str,
        exec_rel: &str,
    ) -> (LooseleafPaths, AppManifest) {
        let paths = LooseleafPaths::for_test_root(root);
        let manifest = AppManifest {
            schema_version: 1,
            app_id: app_id.to_owned(),
            name: "Sample App".to_owned(),
            package_kind: ManifestPackageKind::AppImage,
            installed_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
            source_origin_name: "SampleApp.AppImage".to_owned(),
            size_bytes: 1024,
            launch: LaunchConfig {
                executable_relpath: exec_rel.to_owned(),
                working_dir_relpath: ".".to_owned(),
                arguments: Vec::new(),
                terminal: false,
                env: BTreeMap::new(),
            },
            desktop: DesktopConfig {
                desktop_file_name: format!("looseleaf-{app_id}.desktop"),
                icon_file_name: None,
                comment: None,
                categories: Vec::new(),
                startup_wm_class: None,
                mime_types: Vec::new(),
                cli_symlink_name: None,
            },
            apparmor: None,
        };
        (paths, manifest)
    }

    fn write_script(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("Create script parent dir");
        }
        fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("Write script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    }

    #[test]
    fn reports_early_nonzero_exit_with_stderr_output() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "sample-app");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        write_script(
            &app_dir.join("sample-app"),
            "printf 'dlopen(): error loading libfuse.so.2\\n' >&2\nexit 127",
        );

        let outcome = launch_installed_app_with_watch_window(
            &paths,
            &manifest,
            Duration::from_secs(2),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect("Launch should return outcome");

        let LaunchOutcome::FailedEarly(report) = outcome else {
            panic!("Expected FailedEarly outcome");
        };
        assert_eq!(report.app_name, "Sample App");
        assert_eq!(report.exit_code, Some(127));
        assert_eq!(report.signal, None);
        assert!(!report.output_truncated);
        assert_eq!(report.output, "dlopen(): error loading libfuse.so.2");
        assert_eq!(report.status_subtitle(), "Sample App · Exit Code 127");
        assert_eq!(
            report.summary_sentence(),
            "Sample App exited with code 127 right after starting."
        );
    }

    #[test]
    fn reports_early_signal_termination() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "sample-app");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        write_script(&app_dir.join("sample-app"), "kill -ABRT $$");

        let outcome = launch_installed_app_with_watch_window(
            &paths,
            &manifest,
            Duration::from_secs(2),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect("Launch should return outcome");

        let LaunchOutcome::FailedEarly(report) = outcome else {
            panic!("Expected FailedEarly outcome");
        };
        assert_eq!(report.exit_code, None);
        assert_eq!(report.signal, Some(6));
        assert!(report.status_subtitle().contains("SIGABRT"));
        assert!(report.summary_sentence().contains("SIGABRT"));
    }

    #[test]
    fn treats_clean_immediate_exit_as_running() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "sample-app");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        write_script(&app_dir.join("sample-app"), "exit 0");

        let outcome = launch_installed_app_with_watch_window(
            &paths,
            &manifest,
            Duration::from_secs(1),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect("Launch should return outcome");

        assert_eq!(outcome, LaunchOutcome::Running);
    }

    #[test]
    fn treats_process_running_past_watch_window_as_running() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "sample-app");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        write_script(&app_dir.join("sample-app"), "sleep 0.4");

        let start = Instant::now();
        let outcome = launch_installed_app_with_watch_window(
            &paths,
            &manifest,
            Duration::from_millis(100),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect("Launch should return outcome");

        assert_eq!(outcome, LaunchOutcome::Running);
        assert!(start.elapsed() < Duration::from_millis(350));
    }

    #[test]
    fn truncates_and_sanitizes_large_output() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "sample-app");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        write_script(
            &app_dir.join("sample-app"),
            "i=0; while [ \"$i\" -lt 30 ]; do printf 'line-%02d\\r\\n' \"$i\"; i=$((i+1)); done; exit 1",
        );

        let outcome =
            launch_installed_app_with_watch_window(&paths, &manifest, Duration::from_secs(2), 128)
                .expect("Launch should return outcome");

        let LaunchOutcome::FailedEarly(report) = outcome else {
            panic!("Expected FailedEarly outcome");
        };
        assert!(report.output_truncated);
        assert!(report.output.len() <= 128);
        assert!(!report.output.contains('\r'));

        assert_eq!(
            sanitize_captured_output(b"hello\r\nworld\0!\n\n  "),
            "hello\nworld!"
        );
    }

    #[test]
    fn rejects_missing_executable_and_escaping_symlink() {
        let temp = TempDir::new().expect("Create temp");
        let (paths, manifest) = test_paths_and_manifest(temp.path(), "sample-app", "missing-bin");
        let app_dir = paths.app_dir(&AppId::parse("sample-app").expect("Valid id"));
        fs::create_dir_all(&app_dir).expect("Create app dir");

        let missing_err = launch_installed_app_with_watch_window(
            &paths,
            &manifest,
            Duration::from_millis(50),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect_err("Missing executable must fail");
        assert!(matches!(
            missing_err,
            LooseleafError::Io(err) if err.kind() == std::io::ErrorKind::NotFound
        ));

        let outside = temp.path().join("outside-bin");
        write_script(&outside, "exit 0");
        let (_, mut escape_manifest) = test_paths_and_manifest(temp.path(), "sample-app", "escape");
        escape_manifest.launch.executable_relpath = "escape".to_owned();
        symlink(&outside, app_dir.join("escape")).expect("Create escaping symlink");

        let escape_err = launch_installed_app_with_watch_window(
            &paths,
            &escape_manifest,
            Duration::from_millis(50),
            MAX_CAPTURED_OUTPUT_BYTES,
        )
        .expect_err("Escaping symlink must fail");
        assert!(matches!(escape_err, LooseleafError::UnsafePath(_)));
    }
}
