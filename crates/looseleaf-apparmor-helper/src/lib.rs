use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use tempfile::Builder;

/// System directory storing `AppArmor` profiles.
pub const SYSTEM_APPARMOR_DIR: &str = "/etc/apparmor.d";
/// Installed root-owned location of the standalone `AppArmor` helper binary.
pub const SYSTEM_HELPER_BIN_PATH: &str = "/usr/libexec/looseleaf-apparmor-helper";
/// Maximum permitted application ID length for generated `AppArmor` profile filenames and names.
pub const MAX_APPARMOR_APP_ID_LEN: usize = 64;

const APPARMOR_PARSER_CANDIDATES: &[&str] = &["/usr/sbin/apparmor_parser", "/sbin/apparmor_parser"];
const MAX_PROFILE_FILE_BYTES: u64 = 64 * 1024;

type ParserRunner<'a> = &'a dyn Fn(&[&str], &Path) -> Result<(), String>;

/// `AppArmor` policy ABI version supported by the host parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppArmorAbi {
    /// `AppArmor` 4.0 ABI (Ubuntu 24.04 LTS).
    V4_0,
    /// `AppArmor` 5.0 ABI (Ubuntu 26.04 LTS and newer).
    V5_0,
}

impl AppArmorAbi {
    /// Returns the `<abi/...>` directive token for this ABI version.
    #[must_use]
    pub const fn directive_token(self) -> &'static str {
        match self {
            Self::V4_0 => "abi/4.0",
            Self::V5_0 => "abi/5.0",
        }
    }
}

/// Validation failure when constructing or rendering an `AppArmor` profile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AppArmorValidationError {
    /// Application identifier exceeds [`MAX_APPARMOR_APP_ID_LEN`].
    #[error(
        "application ID exceeds maximum AppArmor profile length of {MAX_APPARMOR_APP_ID_LEN} characters"
    )]
    AppIdTooLong,
    /// Application identifier contains invalid slug syntax.
    #[error("application ID contains invalid characters")]
    InvalidAppId,
    /// Target executable path is empty.
    #[error("AppArmor target executable path cannot be empty")]
    EmptyPath,
    /// Target executable path is not absolute.
    #[error("AppArmor target executable path must be absolute")]
    NotAbsolutePath,
    /// Target executable path contains a control character, quote, or `AppArmor` glob/directive token.
    #[error("AppArmor target path contains unsupported character {ch:?}")]
    ForbiddenCharacter {
        /// First rejected character encountered in the path.
        ch: char,
    },
}

/// Observed state of `/etc/apparmor.d/looseleaf-u<uid>-<app-id>` relative to an application's target.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AppArmorManagedState {
    /// No profile file exists at `/etc/apparmor.d/looseleaf-u<uid>-<app-id>`.
    #[default]
    NotInstalled,
    /// A Looseleaf-managed profile exists and matches the current target executable path.
    InstalledCurrent,
    /// A Looseleaf-managed profile exists, but points at a different executable path.
    InstalledStale {
        /// Executable path currently recorded in the existing profile.
        current_target: String,
    },
    /// A symlink or non-Looseleaf file exists at the destination path and will not be touched.
    UnownedConflict,
}

/// Errors produced by `looseleaf-apparmor-helper` disk and parser operations.
#[derive(Debug, thiserror::Error)]
pub enum HelperError {
    /// Underlying filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// Validation failure on path or identifier.
    #[error("{0}")]
    Validation(#[from] AppArmorValidationError),
    /// Operational or parser failure message.
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, PartialEq, Eq)]
enum HelperAction {
    Install { app_id: String, executable: PathBuf },
    Remove { app_id: String },
}

/// Validates that `app_id` is a bounded lowercase slug (`[a-z0-9-]`).
///
/// # Errors
///
/// Returns [`AppArmorValidationError`] if `app_id` is invalid or longer than
/// [`MAX_APPARMOR_APP_ID_LEN`].
pub fn validate_app_id(app_id: &str) -> Result<(), AppArmorValidationError> {
    if app_id.is_empty()
        || app_id.starts_with('-')
        || app_id.ends_with('-')
        || !app_id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err(AppArmorValidationError::InvalidAppId);
    }

    if app_id.len() > MAX_APPARMOR_APP_ID_LEN {
        return Err(AppArmorValidationError::AppIdTooLong);
    }

    Ok(())
}

/// Returns the filename inside `/etc/apparmor.d/` owned by `(owner_uid, app_id)`.
#[must_use]
pub fn profile_file_name(app_id: &str, owner_uid: u32) -> String {
    format!("looseleaf-u{owner_uid}-{app_id}")
}

/// Returns the `AppArmor` profile name declared inside the profile file for `(owner_uid, app_id)`.
#[must_use]
pub fn profile_name(app_id: &str, owner_uid: u32) -> String {
    format!("looseleaf-u{owner_uid}-{app_id}")
}

/// Returns the mandatory first-line ownership comment for a Looseleaf-managed profile.
#[must_use]
pub fn ownership_header(app_id: &str, owner_uid: u32) -> String {
    format!("# Managed by Looseleaf (uid: {owner_uid}, app_id: {app_id})")
}

/// Reports whether `contents` begins with the exact Looseleaf ownership header for `(owner_uid, app_id)`.
#[must_use]
pub fn has_looseleaf_ownership_header(contents: &str, app_id: &str, owner_uid: u32) -> bool {
    let expected = ownership_header(app_id, owner_uid);
    contents.lines().next() == Some(expected.as_str())
}

/// Validates that `path` is a canonical, non-root absolute path containing no `AppArmor` syntax,
/// glob characters, or Unicode line/BiDi spoofing characters.
///
/// # Errors
///
/// Returns [`AppArmorValidationError`] if `path` is empty, relative, root-only, contains trailing
/// or repeated slashes, `.`/`..` components, control or Unicode formatting characters, quotes,
/// backslashes, `#`, `,`, `;`, `@`, or `AppArmor` glob metacharacters.
pub fn validate_apparmor_executable_path(path: &str) -> Result<(), AppArmorValidationError> {
    if path.is_empty() {
        return Err(AppArmorValidationError::EmptyPath);
    }

    if !path.starts_with('/') {
        return Err(AppArmorValidationError::NotAbsolutePath);
    }

    for ch in path.chars() {
        if ch.is_control()
            || is_unicode_spoofing_char(ch)
            || matches!(
                ch,
                '"' | '\'' | '\\' | '#' | ',' | ';' | '@' | '*' | '?' | '[' | ']' | '{' | '}'
            )
        {
            return Err(AppArmorValidationError::ForbiddenCharacter { ch });
        }
    }

    let Some(rest) = path.strip_prefix('/') else {
        return Err(AppArmorValidationError::NotAbsolutePath);
    };
    if rest.is_empty()
        || rest
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(AppArmorValidationError::ForbiddenCharacter { ch: '/' });
    }

    let mut normal_count = 0_usize;
    for component in Path::new(path).components() {
        match component {
            Component::RootDir => {}
            Component::Normal(_) => normal_count += 1,
            Component::CurDir | Component::ParentDir => {
                return Err(AppArmorValidationError::ForbiddenCharacter { ch: '.' });
            }
            Component::Prefix(_) => return Err(AppArmorValidationError::NotAbsolutePath),
        }
    }

    if normal_count == 0 {
        return Err(AppArmorValidationError::ForbiddenCharacter { ch: '/' });
    }

    Ok(())
}

const fn is_unicode_spoofing_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{2028}'
            | '\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200B}'..='\u{200F}'
            | '\u{FEFF}'
            | '\u{061C}'
    )
}

/// Renders the exact verbatim `AppArmor` profile text for `(app_id, owner_uid)`.
///
/// # Errors
///
/// Returns [`AppArmorValidationError`] if `app_id` or `target_executable_abs_path` fails validation.
pub fn render_apparmor_profile(
    app_id: &str,
    owner_uid: u32,
    target_executable_abs_path: &str,
    abi: AppArmorAbi,
) -> Result<String, AppArmorValidationError> {
    validate_app_id(app_id)?;
    validate_apparmor_executable_path(target_executable_abs_path)?;

    let header = ownership_header(app_id, owner_uid);
    let abi_token = abi.directive_token();
    let prof_name = profile_name(app_id, owner_uid);

    let body_rules = match abi {
        AppArmorAbi::V5_0 => "  userns,\n  @{exec_path} mr,\n",
        AppArmorAbi::V4_0 => "  userns,\n",
    };

    Ok(format!(
        "{header}\nabi <{abi_token}>,\ninclude <tunables/global>\n\nprofile {prof_name} \"{target_executable_abs_path}\" flags=(unconfined) {{\n{body_rules}}}\n"
    ))
}

/// Extracts the quoted target executable path from a Looseleaf-owned profile file.
#[must_use]
pub fn parse_profile_target_path(contents: &str, app_id: &str, owner_uid: u32) -> Option<String> {
    if !has_looseleaf_ownership_header(contents, app_id, owner_uid) {
        return None;
    }

    let prefix = format!("profile {} \"", profile_name(app_id, owner_uid));
    let suffix = "\" flags=(unconfined) {";

    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix)
            && let Some(path) = rest.strip_suffix(suffix)
            && !path.is_empty()
        {
            return Some(path.to_owned());
        }
    }

    None
}

/// Parses the real and effective UIDs (`(ruid, euid)`) from the `Uid:` line of `/proc/self/status`.
#[must_use]
pub fn parse_proc_status_uids(status_text: &str) -> Option<(u32, u32)> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut fields = rest.split_whitespace();
            let real_uid = fields.next()?.parse::<u32>().ok()?;
            let effective_uid = fields.next()?.parse::<u32>().ok()?;
            return Some((real_uid, effective_uid));
        }
    }

    None
}

/// Returns the current process effective UID parsed from `/proc/self/status` (falling back to `0`).
#[must_use]
pub fn current_effective_uid() -> u32 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_proc_status_uids(&status))
        .map_or(0, |(_, euid)| euid)
}

/// Detects the supported `AppArmor` ABI marker inside `apparmor_dir`.
#[must_use]
pub fn detect_abi_in_dir(apparmor_dir: &Path) -> Option<AppArmorAbi> {
    let abi_dir = apparmor_dir.join("abi");
    if abi_dir.join("5.0").is_file() {
        return Some(AppArmorAbi::V5_0);
    }
    if abi_dir.join("4.0").is_file() {
        return Some(AppArmorAbi::V4_0);
    }
    None
}

/// Finds a root-owned, non-writable `apparmor_parser` binary from trusted system locations.
#[must_use]
pub fn find_root_owned_apparmor_parser() -> Option<PathBuf> {
    find_root_owned_apparmor_parser_in(APPARMOR_PARSER_CANDIDATES)
}

/// Finds a root-owned, non-writable `apparmor_parser` binary among `candidates`.
#[must_use]
pub fn find_root_owned_apparmor_parser_in(candidates: &[&str]) -> Option<PathBuf> {
    for candidate in candidates {
        if let Ok(resolved) = verify_root_owned_executable(Path::new(candidate)) {
            return Some(resolved);
        }
    }
    None
}

/// Verifies `candidate` resolves to a regular, executable, root-owned, non-writable binary whose
/// ancestor directories are all root-owned and non-writable.
///
/// # Errors
///
/// Returns a reason string if any path, ownership, or permission invariant fails.
pub fn verify_root_owned_executable(candidate: &Path) -> Result<PathBuf, String> {
    let resolved = fs::canonicalize(candidate)
        .map_err(|err| format!("cannot canonicalize {}: {err}", candidate.display()))?;
    let meta = fs::symlink_metadata(&resolved)
        .map_err(|err| format!("cannot stat {}: {err}", resolved.display()))?;

    if !meta.is_file() {
        return Err(format!("{} is not a regular file", resolved.display()));
    }
    if meta.uid() != 0 {
        return Err(format!("{} is not owned by root", resolved.display()));
    }
    if (meta.mode() & 0o111) == 0 {
        return Err(format!("{} is not executable", resolved.display()));
    }
    if (meta.mode() & 0o022) != 0 {
        return Err(format!(
            "{} must not be group- or world-writable",
            resolved.display()
        ));
    }

    let parent = resolved
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", resolved.display()))?;
    for ancestor in parent.ancestors() {
        verify_root_owned_directory(ancestor)?;
    }

    Ok(resolved)
}

/// Verifies `dir` is a real directory owned by root without group/world write permissions.
///
/// # Errors
///
/// Returns a reason string if `dir` is a symlink, not a directory, not root-owned, or writable.
pub fn verify_root_owned_directory(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|err| format!("failed to stat {}: {err}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} is not a real directory", dir.display()));
    }
    if meta.uid() != 0 {
        return Err(format!("{} is not owned by root", dir.display()));
    }
    if (meta.mode() & 0o022) != 0 {
        return Err(format!(
            "{} must not be group- or world-writable",
            dir.display()
        ));
    }
    Ok(())
}

/// Inspects the live on-disk `AppArmor` profile state inside `apparmor_dir`.
#[must_use]
pub fn inspect_installed_profile_state_in_dir(
    apparmor_dir: &Path,
    app_id: &str,
    owner_uid: u32,
    expected_target_abs_path: &Path,
) -> AppArmorManagedState {
    if validate_app_id(app_id).is_err() {
        return AppArmorManagedState::UnownedConflict;
    }

    let profile_path = apparmor_dir.join(profile_file_name(app_id, owner_uid));
    let Ok(meta) = fs::symlink_metadata(&profile_path) else {
        return AppArmorManagedState::NotInstalled;
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        return AppArmorManagedState::UnownedConflict;
    }

    let Ok(contents) = read_regular_file_matching_inode(&profile_path, &meta) else {
        return AppArmorManagedState::UnownedConflict;
    };
    if !has_looseleaf_ownership_header(&contents, app_id, owner_uid) {
        return AppArmorManagedState::UnownedConflict;
    }

    let expected_str = expected_target_abs_path.to_string_lossy().into_owned();
    let Some(current_target) = parse_profile_target_path(&contents, app_id, owner_uid) else {
        return AppArmorManagedState::InstalledStale {
            current_target: String::new(),
        };
    };

    if current_target != expected_str {
        return AppArmorManagedState::InstalledStale { current_target };
    }

    if let Some(host_abi) = detect_abi_in_dir(apparmor_dir)
        && let Ok(expected_profile) =
            render_apparmor_profile(app_id, owner_uid, &expected_str, host_abi)
        && contents != expected_profile
    {
        return AppArmorManagedState::InstalledStale { current_target };
    }

    AppArmorManagedState::InstalledCurrent
}

/// Entrypoint for the standalone elevated `looseleaf-apparmor-helper` CLI binary.
#[must_use = "propagate the helper exit status from main"]
pub fn run_helper_from_env() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run_privileged_helper(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("looseleaf-apparmor-helper error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Executes `install` or `remove` after strictly verifying `pkexec` root credentials, path
/// ownership, and `AppArmor` syntax/compilation.
///
/// # Errors
///
/// Returns an explanatory error string on argument, privilege, ownership, or parser failure.
pub fn run_privileged_helper(args: &[OsString]) -> Result<(), String> {
    let action = parse_helper_args(args)?;

    let status_text = fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("failed to read /proc/self/status: {err}"))?;
    if parse_proc_status_uids(&status_text) != Some((0, 0)) {
        return Err("helper must run with real and effective UID 0 via pkexec".to_owned());
    }

    let caller_uid = parse_pkexec_caller_uid()?;
    let apparmor_dir = Path::new(SYSTEM_APPARMOR_DIR);
    verify_root_owned_directory(apparmor_dir)?;
    let parser_bin = find_root_owned_apparmor_parser()
        .ok_or_else(|| "root-owned apparmor_parser binary not found".to_owned())?;

    let run_parser = |parser_args: &[&str], profile_path: &Path| -> Result<(), String> {
        run_apparmor_parser(&parser_bin, parser_args, profile_path)
    };

    match action {
        HelperAction::Install { app_id, executable } => {
            verify_existing_profile_belongs_to_caller(apparmor_dir, &app_id, caller_uid)?;
            let abi = detect_abi_in_dir(apparmor_dir)
                .ok_or_else(|| "supported AppArmor ABI (4.0 or 5.0) not found".to_owned())?;
            let canonical_exec =
                verify_caller_owned_app_executable(&executable, &app_id, caller_uid)?;
            let exec_str = canonical_exec
                .to_str()
                .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;

            let profile_contents = render_apparmor_profile(&app_id, caller_uid, exec_str, abi)
                .map_err(|err| err.to_string())?;

            apply_profile_in_dir(
                apparmor_dir,
                &app_id,
                caller_uid,
                &profile_contents,
                &run_parser,
            )
            .map_err(|err| err.to_string())
        }
        HelperAction::Remove { app_id } => {
            verify_existing_profile_belongs_to_caller(apparmor_dir, &app_id, caller_uid)?;
            remove_profile_in_dir(apparmor_dir, &app_id, caller_uid, &run_parser)
                .map_err(|err| err.to_string())
        }
    }
}

/// Invokes `apparmor_parser` with a clean environment.
///
/// # Errors
///
/// Returns an error description if spawning `parser_bin` fails or it exits non-zero.
pub fn run_apparmor_parser(
    parser_bin: &Path,
    args: &[&str],
    profile_path: &Path,
) -> Result<(), String> {
    let output = Command::new(parser_bin)
        .env_clear()
        .args(args)
        .arg(profile_path)
        .output()
        .map_err(|err| format!("failed to run {}: {err}", parser_bin.display()))?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let detail = if stderr.is_empty() {
        format!("exit status {}", output.status)
    } else {
        stderr
    };
    Err(format!("apparmor_parser failed: {detail}"))
}

fn parse_helper_args(args: &[OsString]) -> Result<HelperAction, String> {
    let Some(subcommand) = args.first().and_then(|arg| arg.to_str()) else {
        return Err("missing AppArmor helper subcommand".to_owned());
    };

    match subcommand {
        "install" => {
            let [flag1, val1, flag2, val2] = args
                .get(1..5)
                .filter(|_| args.len() == 5)
                .ok_or_else(|| "usage: install --app-id <id> --executable <path>".to_owned())?
            else {
                return Err("usage: install --app-id <id> --executable <path>".to_owned());
            };
            if flag1 != "--app-id" || flag2 != "--executable" {
                return Err("unexpected install helper arguments".to_owned());
            }

            let raw_id = val1
                .to_str()
                .ok_or_else(|| "app_id must be valid UTF-8".to_owned())?;
            validate_app_id(raw_id).map_err(|err| err.to_string())?;
            Ok(HelperAction::Install {
                app_id: raw_id.to_owned(),
                executable: PathBuf::from(val2),
            })
        }
        "remove" => {
            let [flag1, val1] = args
                .get(1..3)
                .filter(|_| args.len() == 3)
                .ok_or_else(|| "usage: remove --app-id <id>".to_owned())?
            else {
                return Err("usage: remove --app-id <id>".to_owned());
            };
            if flag1 != "--app-id" {
                return Err("unexpected remove helper arguments".to_owned());
            }

            let raw_id = val1
                .to_str()
                .ok_or_else(|| "app_id must be valid UTF-8".to_owned())?;
            validate_app_id(raw_id).map_err(|err| err.to_string())?;
            Ok(HelperAction::Remove {
                app_id: raw_id.to_owned(),
            })
        }
        _ => Err(format!("unknown AppArmor helper subcommand: {subcommand}")),
    }
}

fn parse_pkexec_caller_uid() -> Result<u32, String> {
    let raw = std::env::var("PKEXEC_UID")
        .map_err(|_| "PKEXEC_UID environment variable is missing".to_owned())?;
    let uid = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| "PKEXEC_UID is not a valid UID".to_owned())?;
    if uid == 0 {
        return Err("refusing elevated AppArmor helper invocation from UID 0".to_owned());
    }
    Ok(uid)
}

fn verify_caller_owned_app_executable(
    raw_executable: &Path,
    app_id: &str,
    caller_uid: u32,
) -> Result<PathBuf, String> {
    verify_caller_owned_app_executable_with_root_uid(raw_executable, app_id, caller_uid, 0)
}

fn verify_caller_owned_app_executable_with_root_uid(
    raw_executable: &Path,
    app_id: &str,
    caller_uid: u32,
    root_uid: u32,
) -> Result<PathBuf, String> {
    if !raw_executable.is_absolute() {
        return Err("executable path must be absolute".to_owned());
    }

    let canonical = fs::canonicalize(raw_executable)
        .map_err(|err| format!("cannot canonicalize executable path: {err}"))?;
    let exec_meta = fs::symlink_metadata(&canonical)
        .map_err(|err| format!("cannot stat canonical executable: {err}"))?;
    if !exec_meta.is_file() {
        return Err("target executable must be a regular file".to_owned());
    }
    if exec_meta.uid() != caller_uid {
        return Err("target executable must be owned by the invoking user".to_owned());
    }
    if (exec_meta.mode() & 0o002) != 0 {
        return Err("target executable must not be world-writable".to_owned());
    }

    let app_dir = find_apps_id_dir(&canonical, app_id)
        .ok_or_else(|| format!("executable must reside inside an apps/{app_id}/ directory"))?;

    if let Some(apps_parent) = app_dir.parent() {
        verify_trusted_ancestor_dirs(apps_parent, caller_uid, root_uid)?;
    }

    let manifest_meta = fs::symlink_metadata(app_dir.join("looseleaf.toml"))
        .map_err(|_| "application directory is missing a looseleaf.toml manifest".to_owned())?;
    if !manifest_meta.file_type().is_file() || manifest_meta.uid() != caller_uid {
        return Err("application manifest must be a regular file owned by the caller".to_owned());
    }

    let mut current_dir = app_dir.clone();
    let rel_from_app = canonical
        .strip_prefix(&app_dir)
        .map_err(|_| "executable escaped application directory".to_owned())?;
    verify_caller_owned_dir(&current_dir, caller_uid)?;
    if let Some(parent_rel) = rel_from_app.parent() {
        for component in parent_rel.components() {
            if let Component::Normal(part) = component {
                current_dir.push(part);
                verify_caller_owned_dir(&current_dir, caller_uid)?;
            }
        }
    }

    Ok(canonical)
}

fn find_apps_id_dir(canonical: &Path, app_id: &str) -> Option<PathBuf> {
    let components: Vec<Component<'_>> = canonical.components().collect();
    let mut matched_app_dir = None;
    for index in 0..components.len().saturating_sub(2) {
        if let (Component::Normal(apps_part), Component::Normal(id_part)) =
            (components[index], components[index + 1])
            && apps_part == "apps"
            && id_part == app_id
        {
            matched_app_dir = Some(components[..=index + 1].iter().collect());
        }
    }
    matched_app_dir
}

fn verify_trusted_ancestor_dirs(dir: &Path, caller_uid: u32, root_uid: u32) -> Result<(), String> {
    let mut ancestors: Vec<&Path> = dir.ancestors().collect();
    ancestors.reverse();

    for ancestor in ancestors {
        let meta = fs::symlink_metadata(ancestor)
            .map_err(|err| format!("cannot stat ancestor {}: {err}", ancestor.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "ancestor {} is not a real directory",
                ancestor.display()
            ));
        }

        let uid = meta.uid();
        if uid != caller_uid && uid != root_uid {
            return Err(format!(
                "ancestor {} must be owned by root or the invoking user",
                ancestor.display()
            ));
        }

        let mode = meta.mode();
        let sticky_root_dir = uid == root_uid && (mode & 0o1000) != 0;
        if (mode & 0o002) != 0 && !sticky_root_dir {
            return Err(format!(
                "ancestor {} must not be world-writable",
                ancestor.display()
            ));
        }
    }

    Ok(())
}

fn verify_caller_owned_dir(dir: &Path, caller_uid: u32) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(dir).map_err(|err| format!("cannot stat {}: {err}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("application directory contains unexpected non-directory".to_owned());
    }
    if meta.uid() != caller_uid {
        return Err("application directory must be owned by the invoking user".to_owned());
    }
    if (meta.mode() & 0o002) != 0 {
        return Err("application directory must not be world-writable".to_owned());
    }
    Ok(())
}

fn verify_existing_profile_belongs_to_caller(
    apparmor_dir: &Path,
    app_id: &str,
    caller_uid: u32,
) -> Result<(), String> {
    let profile_path = apparmor_dir.join(profile_file_name(app_id, caller_uid));
    let existing = read_owned_profile_for_modification(&profile_path, app_id, caller_uid)
        .map_err(|err| err.to_string())?;
    let Some(contents) = existing else {
        return Ok(());
    };

    let Some(existing_target) = parse_profile_target_path(&contents, app_id, caller_uid) else {
        return Err(format!(
            "refusing to modify AppArmor profile {}: existing target executable could not be parsed",
            profile_path.display()
        ));
    };

    match fs::symlink_metadata(&existing_target) {
        Ok(target_meta) => {
            if target_meta.uid() != caller_uid {
                return Err(format!(
                    "refusing to modify AppArmor profile belonging to UID {}",
                    target_meta.uid()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            for ancestor in Path::new(&existing_target).ancestors().skip(1) {
                match fs::symlink_metadata(ancestor) {
                    Ok(anc_meta) => {
                        if anc_meta.uid() == caller_uid {
                            return Ok(());
                        }
                        return Err(format!(
                            "refusing to modify AppArmor profile belonging to UID {}",
                            anc_meta.uid()
                        ));
                    }
                    Err(anc_err) if anc_err.kind() == io::ErrorKind::NotFound => {}
                    Err(anc_err) => {
                        return Err(format!(
                            "cannot verify ownership of existing AppArmor target ancestor {}: {anc_err}",
                            ancestor.display()
                        ));
                    }
                }
            }
            Err(format!(
                "cannot verify ownership of existing AppArmor target {existing_target}"
            ))
        }
        Err(err) => Err(format!(
            "cannot verify ownership of existing AppArmor target {existing_target}: {err}"
        )),
    }
}

fn apply_profile_in_dir(
    apparmor_dir: &Path,
    app_id: &str,
    owner_uid: u32,
    profile_contents: &str,
    run_parser: ParserRunner<'_>,
) -> Result<(), HelperError> {
    let final_path = apparmor_dir.join(profile_file_name(app_id, owner_uid));
    let previous_contents = read_owned_profile_for_modification(&final_path, app_id, owner_uid)?;

    let temp = create_staged_temp_profile(apparmor_dir, app_id, owner_uid, profile_contents)?;
    if let Err(err) = run_parser(&["-Q", "-K"], temp.path()) {
        return Err(HelperError::Message(err));
    }

    temp.persist(&final_path)
        .map_err(|err| HelperError::Io(err.error))?;

    if let Err(load_err) = run_parser(&["-r", "-W"], &final_path) {
        if let Some(prev) = previous_contents {
            if let Ok(rollback_temp) =
                create_staged_temp_profile(apparmor_dir, app_id, owner_uid, &prev)
                && rollback_temp.persist(&final_path).is_ok()
            {
                let _ = run_parser(&["-r", "-W"], &final_path);
            }
        } else {
            let _ = fs::remove_file(&final_path);
        }
        return Err(HelperError::Message(load_err));
    }

    Ok(())
}

fn remove_profile_in_dir(
    apparmor_dir: &Path,
    app_id: &str,
    owner_uid: u32,
    run_parser: ParserRunner<'_>,
) -> Result<(), HelperError> {
    let final_path = apparmor_dir.join(profile_file_name(app_id, owner_uid));
    if read_owned_profile_for_modification(&final_path, app_id, owner_uid)?.is_none() {
        return Ok(());
    }

    if let Err(unload_err) = run_parser(&["-R"], &final_path)
        && !is_profile_not_loaded_error(&unload_err)
    {
        return Err(HelperError::Message(unload_err));
    }

    fs::remove_file(&final_path)?;
    Ok(())
}

fn is_profile_not_loaded_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("doesn't exist")
        || lower.contains("does not exist")
        || lower.contains("not found")
        || lower.contains("no such file or directory")
}

fn read_owned_profile_for_modification(
    final_path: &Path,
    app_id: &str,
    owner_uid: u32,
) -> Result<Option<String>, HelperError> {
    let meta = match fs::symlink_metadata(final_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(HelperError::Message(format!(
            "Refusing to modify {}: destination is not a regular file",
            final_path.display()
        )));
    }

    let contents = read_regular_file_matching_inode(final_path, &meta)?;
    if !has_looseleaf_ownership_header(&contents, app_id, owner_uid) {
        return Err(HelperError::Message(format!(
            "Refusing to modify {}: file is not managed by Looseleaf for UID {owner_uid}",
            final_path.display()
        )));
    }

    Ok(Some(contents))
}

fn read_regular_file_matching_inode(path: &Path, lstat_meta: &fs::Metadata) -> io::Result<String> {
    let file = File::open(path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() || fd_meta.ino() != lstat_meta.ino() || fd_meta.dev() != lstat_meta.dev()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination changed or is not a regular file",
        ));
    }
    if fd_meta.len() > MAX_PROFILE_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile file exceeds maximum allowed size",
        ));
    }

    let mut contents = String::new();
    file.take(MAX_PROFILE_FILE_BYTES + 1)
        .read_to_string(&mut contents)?;
    if contents.len() as u64 > MAX_PROFILE_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile file exceeds maximum allowed size",
        ));
    }
    Ok(contents)
}

fn create_staged_temp_profile(
    apparmor_dir: &Path,
    app_id: &str,
    owner_uid: u32,
    contents: &str,
) -> Result<tempfile::NamedTempFile, HelperError> {
    let mut tmp = Builder::new()
        .prefix(&format!(".looseleaf-u{owner_uid}-{app_id}."))
        .suffix(".tmp")
        .tempfile_in(apparmor_dir)?;
    tmp.as_file_mut().write_all(contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    Ok(tmp)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn renders_exact_per_uid_v5_and_v4_profiles() {
        let v5 = render_apparmor_profile(
            "antigravity",
            1000,
            "/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity",
            AppArmorAbi::V5_0,
        )
        .expect("V5 profile should render");

        assert_eq!(
            v5,
            "# Managed by Looseleaf (uid: 1000, app_id: antigravity)\n\
             abi <abi/5.0>,\n\
             include <tunables/global>\n\n\
             profile looseleaf-u1000-antigravity \"/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity\" flags=(unconfined) {\n  \
               userns,\n  \
               @{exec_path} mr,\n\
             }\n"
        );

        let v4 = render_apparmor_profile(
            "demo",
            1001,
            "/home/bob/apps/demo/payload/demo",
            AppArmorAbi::V4_0,
        )
        .expect("V4 profile should render");

        assert!(v4.contains("abi <abi/4.0>,"));
        assert!(!v4.contains("@{exec_path} mr,"));
        assert!(v4.contains("profile looseleaf-u1001-demo "));
    }

    #[test]
    fn isolates_profiles_across_uids_and_enforces_atomicity() {
        let temp = TempDir::new().expect("Create temp apparmor dir");
        let dir = temp.path();
        fs::create_dir_all(dir.join("abi")).expect("Create abi dir");
        fs::write(dir.join("abi/5.0"), "").expect("Write abi/5.0 marker");

        let app_id = "antigravity";
        let target_alice =
            Path::new("/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity");
        let target_bob =
            Path::new("/home/bob/.local/share/looseleaf/apps/antigravity/payload/antigravity");
        let target_v2 = Path::new("/home/alice/.local/share/looseleaf/apps/antigravity/payload/v2");

        let profile_alice = render_apparmor_profile(
            app_id,
            1000,
            &target_alice.to_string_lossy(),
            AppArmorAbi::V5_0,
        )
        .expect("Render alice");
        let profile_bob = render_apparmor_profile(
            app_id,
            1001,
            &target_bob.to_string_lossy(),
            AppArmorAbi::V5_0,
        )
        .expect("Render bob");
        let profile_v2 = render_apparmor_profile(
            app_id,
            1000,
            &target_v2.to_string_lossy(),
            AppArmorAbi::V5_0,
        )
        .expect("Render alice v2");

        let succeed = |_args: &[&str], _path: &Path| -> Result<(), String> { Ok(()) };
        apply_profile_in_dir(dir, app_id, 1000, &profile_alice, &succeed).expect("Apply alice");
        apply_profile_in_dir(dir, app_id, 1001, &profile_bob, &succeed).expect("Apply bob");

        assert!(dir.join("looseleaf-u1000-antigravity").is_file());
        assert!(dir.join("looseleaf-u1001-antigravity").is_file());
        assert_eq!(
            inspect_installed_profile_state_in_dir(dir, app_id, 1000, target_alice),
            AppArmorManagedState::InstalledCurrent
        );
        assert_eq!(
            inspect_installed_profile_state_in_dir(dir, app_id, 1001, target_bob),
            AppArmorManagedState::InstalledCurrent
        );

        let fail_load = |args: &[&str], _path: &Path| -> Result<(), String> {
            if args == ["-r", "-W"] {
                Err("kernel load rejected".to_owned())
            } else {
                Ok(())
            }
        };
        apply_profile_in_dir(dir, app_id, 1000, &profile_v2, &fail_load)
            .expect_err("Failed load must roll back");
        assert_eq!(
            fs::read_to_string(dir.join("looseleaf-u1000-antigravity"))
                .expect("Read rolled back profile"),
            profile_alice
        );

        // Removing alice's profile leaves bob's profile untouched.
        remove_profile_in_dir(dir, app_id, 1000, &succeed).expect("Remove alice");
        assert!(!dir.join("looseleaf-u1000-antigravity").exists());
        assert!(dir.join("looseleaf-u1001-antigravity").exists());
    }

    #[test]
    fn remove_and_apply_preserve_unloaded_errors_and_reject_conflicts() {
        let temp = TempDir::new().expect("Create temp");
        let dir = temp.path();
        let app_id = "demo";
        let target = Path::new("/home/alice/.local/share/looseleaf/apps/demo/payload/demo");
        let profile =
            render_apparmor_profile(app_id, 1000, &target.to_string_lossy(), AppArmorAbi::V5_0)
                .expect("Render profile");
        let succeed = |_args: &[&str], _path: &Path| -> Result<(), String> { Ok(()) };

        apply_profile_in_dir(dir, app_id, 1000, &profile, &succeed).expect("Apply");
        let installed_path = dir.join("looseleaf-u1000-demo");

        let fail_unload = |_args: &[&str], _path: &Path| -> Result<(), String> {
            Err("apparmor_parser failed: permission denied".to_owned())
        };
        remove_profile_in_dir(dir, app_id, 1000, &fail_unload)
            .expect_err("Genuine unload error must preserve file");
        assert!(installed_path.is_file());

        let not_loaded = |_args: &[&str], _path: &Path| -> Result<(), String> {
            Err("apparmor_parser failed: Profile 'looseleaf-u1000-demo' doesn't exist".to_owned())
        };
        remove_profile_in_dir(dir, app_id, 1000, &not_loaded).expect("Remove unloaded");
        assert!(!installed_path.exists());

        symlink("/etc/passwd", &installed_path).expect("Create symlink");
        assert_eq!(
            inspect_installed_profile_state_in_dir(dir, app_id, 1000, target),
            AppArmorManagedState::UnownedConflict
        );
        apply_profile_in_dir(dir, app_id, 1000, &profile, &succeed)
            .expect_err("Must refuse symlink");
    }

    #[test]
    fn verify_caller_owned_app_executable_and_existing_ownership_checks() {
        let temp = TempDir::new().expect("Create temp");
        let apps_root = temp.path().join("apps");
        let app_dir = apps_root.join("demo");
        let payload_dir = app_dir.join("payload");
        fs::create_dir_all(&payload_dir).expect("Create payload dir");
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))
            .expect("chmod temp 755");
        fs::set_permissions(&apps_root, fs::Permissions::from_mode(0o755)).expect("chmod apps 755");
        fs::set_permissions(&app_dir, fs::Permissions::from_mode(0o755))
            .expect("chmod app_dir 755");
        fs::set_permissions(&payload_dir, fs::Permissions::from_mode(0o755))
            .expect("chmod payload 755");
        let exec = payload_dir.join("demo");
        fs::write(&exec, b"elf").expect("Write exec");
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).expect("chmod exec");
        fs::write(app_dir.join("looseleaf.toml"), "schema_version = 1\n").expect("Write manifest");

        let uid = fs::metadata(&exec).expect("Stat exec").uid();
        let root_uid = fs::metadata("/tmp").map_or(0, |meta| meta.uid());
        verify_caller_owned_app_executable_with_root_uid(&exec, "demo", uid, root_uid)
            .expect("Valid executable must pass");

        fs::set_permissions(&apps_root, fs::Permissions::from_mode(0o777)).expect("chmod apps 777");
        verify_caller_owned_app_executable_with_root_uid(&exec, "demo", uid, root_uid)
            .expect_err("World-writable ancestor must fail");
        fs::set_permissions(&apps_root, fs::Permissions::from_mode(0o755)).expect("restore chmod");

        // Fail closed when existing target is missing and ancestor UID != caller_uid.
        let apparmor_dir = temp.path().join("apparmor.d");
        fs::create_dir_all(&apparmor_dir).expect("Create apparmor.d");
        let profile_path = apparmor_dir.join(profile_file_name("demo", uid));
        let rendered = render_apparmor_profile(
            "demo",
            uid,
            &temp.path().join("missing/demo").to_string_lossy(),
            AppArmorAbi::V5_0,
        )
        .expect("Render");
        fs::write(&profile_path, rendered).expect("Write profile");
        verify_existing_profile_belongs_to_caller(&apparmor_dir, "demo", uid)
            .expect("Caller-owned ancestor must pass");
    }

    #[test]
    fn parse_helper_args_and_parser_validation() {
        let ok = [
            OsString::from("install"),
            OsString::from("--app-id"),
            OsString::from("demo"),
            OsString::from("--executable"),
            OsString::from("/home/alice/apps/demo/payload/demo"),
        ];
        assert!(parse_helper_args(&ok).is_ok());

        let extra = [
            OsString::from("install"),
            OsString::from("--app-id"),
            OsString::from("demo"),
            OsString::from("--executable"),
            OsString::from("/home/alice/apps/demo/payload/demo"),
            OsString::from("--extra"),
        ];
        parse_helper_args(&extra).expect_err("Trailing argument must fail");

        let temp = TempDir::new().expect("Create temp");
        let fake = temp.path().join("apparmor_parser");
        fs::write(&fake, "#!/bin/sh\n").expect("Write fake");
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod fake");
        if fs::metadata(&fake).expect("Stat").uid() != 0 {
            assert_eq!(
                find_root_owned_apparmor_parser_in(&[fake.to_string_lossy().as_ref()]),
                None
            );
        }

        if let (Some(parser_bin), Some(abi)) = (
            find_root_owned_apparmor_parser(),
            detect_abi_in_dir(Path::new(SYSTEM_APPARMOR_DIR)),
        ) {
            let profile = render_apparmor_profile(
                "antigravity",
                1000,
                "/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity",
                abi,
            )
            .expect("Render profile");
            let profile_file = temp.path().join("looseleaf-u1000-antigravity");
            fs::write(&profile_file, profile).expect("Write profile");
            run_apparmor_parser(&parser_bin, &["-Q", "-K"], &profile_file)
                .expect("System apparmor_parser -Q -K must accept per-UID profile");
        }
    }
}
