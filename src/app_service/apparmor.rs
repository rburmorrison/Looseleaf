use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use walkdir::WalkDir;

use crate::LooseleafError;
use crate::core::apparmor::{
    AppArmorAbi, AppArmorManagedState, AppArmorProfileSpec, AppArmorTargetResolution,
    profile_file_name, render_apparmor_profile, resolve_apparmor_target_relpath,
};
use crate::core::elf::{ElfClassification, parse_elf_header};
use crate::core::heuristics::{EXECUTABLE_PRUNED_DIRS, is_dir_name_pruned, is_helper_binary_name};
use crate::core::safety::{PathSafetyError, sanitize_archive_relpath};
use crate::core::types::{AppArmorConfig, AppId, AppManifest, ManifestPackageKind};
use crate::extract::read_elf_program_headers;
use crate::extract::scanner::file_starts_with_shebang;
use crate::platform::apparmor::{
    SYSTEM_APPARMOR_DIR, current_effective_uid, detect_host_apparmor_support,
    inspect_installed_profile_state, install_profile_via_pkexec, remove_profile_via_pkexec,
};
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::write_manifest_atomic;

const MAX_SANDBOX_SCAN_DEPTH: usize = 5;

/// Live `AppArmor` inspection summary for an already-installed Looseleaf application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledAppAppArmorSummary {
    /// Host `AppArmor` ABI if `apparmor_restrict_unprivileged_userns = 1` and tooling is present.
    pub host_abi: Option<AppArmorAbi>,
    /// Live on-disk state of `/etc/apparmor.d/looseleaf-<app-id>`.
    pub state: AppArmorManagedState,
    /// Whether `chrome-sandbox` was found inside the installed payload directory.
    pub detected_chromium_sandbox: bool,
    /// Exact destination path (`/etc/apparmor.d/looseleaf-<app-id>`).
    pub profile_path: PathBuf,
    /// Resolved executable target inside `apps/<app-id>/`.
    pub target_resolution: AppArmorTargetResolution,
    /// Exact verbatim profile contents, or an explanation when unavailable.
    pub preview_text: Result<String, String>,
}

/// Inspects the installed payload and live `/etc/apparmor.d` status for `manifest`.
#[must_use]
pub fn inspect_installed_app_apparmor(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> InstalledAppAppArmorSummary {
    let host_abi = detect_host_apparmor_support();
    let owner_uid = current_effective_uid();
    let Ok(app_id) = AppId::parse(&manifest.app_id) else {
        return InstalledAppAppArmorSummary {
            host_abi,
            state: AppArmorManagedState::UnownedConflict,
            detected_chromium_sandbox: false,
            profile_path: PathBuf::from(SYSTEM_APPARMOR_DIR)
                .join(format!("looseleaf-u{owner_uid}-{}", manifest.app_id)),
            target_resolution: AppArmorTargetResolution::Executable {
                relpath: manifest.launch.executable_relpath.clone(),
            },
            preview_text: Err("Invalid Looseleaf application ID.".to_owned()),
        };
    };

    let app_dir = paths.apps_dir.join(app_id.as_str());
    let profile_path =
        PathBuf::from(SYSTEM_APPARMOR_DIR).join(profile_file_name(&app_id, owner_uid));
    let is_single_file_appimage = manifest.package_kind == ManifestPackageKind::AppImage;

    let exec_is_script = resolve_contained_app_path(&app_dir, &manifest.launch.executable_relpath)
        .is_ok_and(|path| file_starts_with_shebang(&path));
    let chrome_sandbox_rel = find_installed_chrome_sandbox_relpath(&app_dir);
    let sibling_elf_rel = chrome_sandbox_rel
        .as_deref()
        .and_then(|rel| find_installed_sibling_elf(&app_dir, rel));

    let target_resolution = resolve_apparmor_target_relpath(
        is_single_file_appimage,
        &manifest.launch.executable_relpath,
        exec_is_script,
        chrome_sandbox_rel.as_deref(),
        sibling_elf_rel.as_deref(),
    );

    let canonical_target = match &target_resolution {
        AppArmorTargetResolution::Executable { relpath } => {
            resolve_contained_app_path(&app_dir, relpath).ok()
        }
        AppArmorTargetResolution::RequiresUnpackedAppImage => None,
    };

    let state = canonical_target.as_deref().map_or_else(
        || inspect_installed_profile_state(&app_id, owner_uid, Path::new("/nonexistent")),
        |target| inspect_installed_profile_state(&app_id, owner_uid, target),
    );

    let preview_text = match (host_abi, &target_resolution, canonical_target) {
        (None, _, _) => Err(
            "AppArmor user namespace restrictions are not active on this host.".to_owned(),
        ),
        (Some(_), AppArmorTargetResolution::RequiresUnpackedAppImage, _) => Err(
            "Single-file AppImages mount into ephemeral /tmp/.mount_* paths. Update and enable Install Unpacked to use a per-app AppArmor profile."
                .to_owned(),
        ),
        (Some(abi), AppArmorTargetResolution::Executable { .. }, Some(target)) => {
            render_apparmor_profile(&AppArmorProfileSpec {
                app_id,
                owner_uid,
                target_executable_abs_path: target.to_string_lossy().into_owned(),
                abi,
            })
            .map_err(|err| err.to_string())
        }
        (Some(_), AppArmorTargetResolution::Executable { .. }, None) => Err(
            "Target executable could not be resolved inside the application directory.".to_owned(),
        ),
    };

    InstalledAppAppArmorSummary {
        host_abi,
        state,
        detected_chromium_sandbox: chrome_sandbox_rel.is_some(),
        profile_path,
        target_resolution,
        preview_text,
    }
}

/// Installs or updates the `AppArmor` profile for an already-installed application via `pkexec`
/// and persists the updated `looseleaf.toml` manifest.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if authentication is dismissed, or [`LooseleafError`]
/// if the host does not support `AppArmor` profiles, the app is a single-file `AppImage`, or
/// elevation/writing fails.
pub fn apply_apparmor_profile_for_installed_app(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Result<AppManifest, LooseleafError> {
    let app_id = AppId::parse(&manifest.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let summary = inspect_installed_app_apparmor(paths, manifest);
    if summary.host_abi.is_none() {
        return Err(LooseleafError::Message(
            "Host does not require or support Looseleaf AppArmor profiles.".to_owned(),
        ));
    }

    let AppArmorTargetResolution::Executable { relpath } = summary.target_resolution else {
        return Err(LooseleafError::Message(
            "Single-file AppImages cannot use a static AppArmor profile. Reinstall with Install Unpacked enabled."
                .to_owned(),
        ));
    };

    let app_dir = paths.apps_dir.join(app_id.as_str());
    let target_abs = resolve_contained_app_path(&app_dir, &relpath)?;
    if !target_abs.is_file() {
        return Err(LooseleafError::Message(format!(
            "Target executable “{}” does not exist.",
            target_abs.display()
        )));
    }
    install_profile_via_pkexec(&app_id, &target_abs)?;

    let owner_uid = current_effective_uid();
    let mut updated = manifest.clone();
    updated.apparmor = Some(AppArmorConfig {
        profile_file_name: profile_file_name(&app_id, owner_uid),
        target_executable_relpath: relpath,
    });
    write_manifest_atomic(&app_dir, &updated)?;
    Ok(updated)
}

/// Removes the Looseleaf-managed `AppArmor` profile for an installed application via `pkexec`
/// and clears `apparmor` metadata from `looseleaf.toml`.
///
/// # Errors
///
/// Returns [`LooseleafError::Cancelled`] if authentication is dismissed, or [`LooseleafError`]
/// if removal or manifest update fails.
pub fn remove_apparmor_profile_for_installed_app(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Result<AppManifest, LooseleafError> {
    let app_id = AppId::parse(&manifest.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    remove_profile_via_pkexec(&app_id)?;

    let app_dir = paths.apps_dir.join(app_id.as_str());
    let mut updated = manifest.clone();
    updated.apparmor = None;
    write_manifest_atomic(&app_dir, &updated)?;
    Ok(updated)
}

/// Launches an installed Looseleaf application directly as a detached child process.
///
/// # Errors
///
/// Returns [`LooseleafError`] if the configured executable is missing, escapes the application
/// directory, or fails to spawn.
pub fn launch_installed_app(
    paths: &LooseleafPaths,
    manifest: &AppManifest,
) -> Result<(), LooseleafError> {
    let app_id = AppId::parse(&manifest.app_id)
        .map_err(|err| LooseleafError::Message(format!("Invalid application ID: {err}")))?;
    let app_dir = paths.apps_dir.join(app_id.as_str());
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

    let mut command = Command::new(&exec_abs);
    if working_dir.is_dir() {
        command.current_dir(working_dir);
    }
    command
        .args(&manifest.launch.arguments)
        .envs(&manifest.launch.env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    command.spawn().map_err(|err| {
        LooseleafError::Message(format!("Could not launch {}: {err}", manifest.name))
    })?;

    Ok(())
}

/// Validates `relpath` and ensures its canonical path remains inside `app_dir`.
pub(crate) fn resolve_contained_app_path(
    app_dir: &Path,
    relpath: &str,
) -> Result<PathBuf, LooseleafError> {
    let safe_rel = sanitize_archive_relpath(Path::new(relpath))?;
    let canon_app_dir = fs::canonicalize(app_dir)?;
    let canon_target = fs::canonicalize(app_dir.join(safe_rel))?;
    if !canon_target.starts_with(&canon_app_dir) {
        return Err(PathSafetyError::SymlinkEscapesRoot.into());
    }
    Ok(canon_target)
}

fn find_installed_chrome_sandbox_relpath(app_dir: &Path) -> Option<String> {
    let payload_dir = app_dir.join("payload");
    if !payload_dir.is_dir() {
        return None;
    }
    let canon_app_dir = fs::canonicalize(app_dir).ok()?;

    let walker = WalkDir::new(&payload_dir)
        .min_depth(1)
        .max_depth(MAX_SANDBOX_SCAN_DEPTH)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry.file_type().is_dir()
                || !is_dir_name_pruned(&entry.file_name().to_string_lossy(), EXECUTABLE_PRUNED_DIRS)
        });

    let mut matches = Vec::new();
    for entry in walker.flatten() {
        if !entry.file_type().is_file() || entry.file_name() != "chrome-sandbox" {
            continue;
        }
        let Ok(canon_entry) = fs::canonicalize(entry.path()) else {
            continue;
        };
        if !canon_entry.starts_with(&canon_app_dir) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(app_dir) {
            matches.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }

    matches.sort_unstable();
    matches.into_iter().next()
}

fn find_installed_sibling_elf(app_dir: &Path, chrome_sandbox_rel: &str) -> Option<String> {
    let canon_app_dir = fs::canonicalize(app_dir).ok()?;
    let sandbox_abs = resolve_contained_app_path(app_dir, chrome_sandbox_rel).ok()?;
    let sibling_dir = sandbox_abs.parent()?;
    let entries = fs::read_dir(sibling_dir).ok()?;

    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file()))
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            let lower = name.to_ascii_lowercase();
            let is_so = Path::new(&lower)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("so"));
            !is_helper_binary_name(name) && !is_so && !lower.contains(".so.")
        })
        .collect();
    candidates.sort();

    for path in candidates {
        let Ok(canon_path) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_path.starts_with(&canon_app_dir) {
            continue;
        }
        let Ok(mut file) = File::open(&canon_path) else {
            continue;
        };
        let mut prefix = [0_u8; 64];
        let Ok(read_bytes) = file.read(&mut prefix) else {
            continue;
        };
        let Some(info) = parse_elf_header(&prefix[..read_bytes]) else {
            continue;
        };
        if let Ok(summary) = read_elf_program_headers(&mut file, &info)
            && matches!(
                summary.classification,
                ElfClassification::StaticExecutable | ElfClassification::PieExecutable
            )
            && let Ok(rel) = canon_path.strip_prefix(&canon_app_dir)
        {
            return Some(rel.to_string_lossy().replace('\\', "/"));
        }
    }

    None
}
