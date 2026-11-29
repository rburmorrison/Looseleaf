use std::path::Path;

pub use looseleaf_apparmor_helper::{
    AppArmorAbi, AppArmorManagedState, AppArmorValidationError, MAX_APPARMOR_APP_ID_LEN,
    parse_proc_status_uids, validate_apparmor_executable_path,
};

use crate::core::heuristics::{
    DiscoveredExecutableKind, RawExecutableCandidate, is_helper_binary_name, path_display_name,
};
use crate::core::types::AppId;

/// Typed specification used to render a per-application `AppArmor` profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppArmorProfileSpec {
    /// Validated Looseleaf application identifier.
    pub app_id: AppId,
    /// Invoking user's numeric UID used to namespace the profile.
    pub owner_uid: u32,
    /// Canonical absolute path to the target binary on disk.
    pub target_executable_abs_path: String,
    /// Host `AppArmor` ABI version to target.
    pub abi: AppArmorAbi,
}

/// Resolved executable target inside `apps/<app-id>/` for an `AppArmor` profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppArmorTargetResolution {
    /// Target binary relative to `apps/<app-id>/` that can be covered by a static profile.
    Executable {
        /// Relative path from `apps/<app-id>/` (e.g. `payload/antigravity`).
        relpath: String,
    },
    /// Single-file FUSE `AppImage` executes from `/tmp/.mount_*` and must be unpacked first.
    RequiresUnpackedAppImage,
}

/// Returns the per-user filename inside `/etc/apparmor.d/` owned by `(owner_uid, app_id)`.
#[must_use]
pub fn profile_file_name(app_id: &AppId, owner_uid: u32) -> String {
    looseleaf_apparmor_helper::profile_file_name(app_id.as_str(), owner_uid)
}

/// Returns the `AppArmor` profile name declared inside the profile file for `(owner_uid, app_id)`.
#[must_use]
pub fn profile_name(app_id: &AppId, owner_uid: u32) -> String {
    looseleaf_apparmor_helper::profile_name(app_id.as_str(), owner_uid)
}

/// Returns the mandatory first-line ownership comment for a Looseleaf-managed profile.
#[must_use]
pub fn ownership_header(app_id: &AppId, owner_uid: u32) -> String {
    looseleaf_apparmor_helper::ownership_header(app_id.as_str(), owner_uid)
}

/// Reports whether `contents` begins with the exact Looseleaf ownership header for `(owner_uid, app_id)`.
#[must_use]
pub fn has_looseleaf_ownership_header(contents: &str, app_id: &AppId, owner_uid: u32) -> bool {
    looseleaf_apparmor_helper::has_looseleaf_ownership_header(contents, app_id.as_str(), owner_uid)
}

/// Renders the exact verbatim `AppArmor` profile text for `spec`.
///
/// # Errors
///
/// Returns [`AppArmorValidationError`] if `spec.app_id` exceeds [`MAX_APPARMOR_APP_ID_LEN`] or
/// `spec.target_executable_abs_path` fails validation.
pub fn render_apparmor_profile(
    spec: &AppArmorProfileSpec,
) -> Result<String, AppArmorValidationError> {
    looseleaf_apparmor_helper::render_apparmor_profile(
        spec.app_id.as_str(),
        spec.owner_uid,
        &spec.target_executable_abs_path,
        spec.abi,
    )
}

/// Extracts the quoted target executable path from a Looseleaf-owned profile file.
#[must_use]
pub fn parse_profile_target_path(contents: &str, app_id: &AppId, owner_uid: u32) -> Option<String> {
    looseleaf_apparmor_helper::parse_profile_target_path(contents, app_id.as_str(), owner_uid)
}

/// Resolves which relative executable inside `apps/<app-id>/` should be covered by `AppArmor`.
///
/// Single-file `AppImage` packages mount into ephemeral `/tmp/.mount_*` directories at runtime,
/// so they cannot be targeted safely without unpacking first. When a script launcher wraps a
/// Chromium/Electron directory containing `chrome-sandbox`, this prefers the sibling ELF binary
/// so `execve` retains the `userns` exemption.
#[must_use]
pub fn resolve_apparmor_target_relpath(
    is_single_file_appimage: bool,
    selected_exec_relpath: &str,
    selected_exec_is_script: bool,
    chrome_sandbox_relpath: Option<&str>,
    sandbox_sibling_elf_relpath: Option<&str>,
) -> AppArmorTargetResolution {
    if is_single_file_appimage {
        return AppArmorTargetResolution::RequiresUnpackedAppImage;
    }

    if selected_exec_is_script
        && chrome_sandbox_relpath.is_some()
        && let Some(sibling) = sandbox_sibling_elf_relpath
    {
        return AppArmorTargetResolution::Executable {
            relpath: sibling.to_owned(),
        };
    }

    AppArmorTargetResolution::Executable {
        relpath: selected_exec_relpath.to_owned(),
    }
}

/// Finds a non-helper ELF binary residing in the same directory as `chrome-sandbox`.
#[must_use]
pub fn find_sandbox_sibling_elf(
    executables: &[RawExecutableCandidate],
    chrome_sandbox_relpath: &str,
) -> Option<String> {
    let sandbox_dir = Path::new(chrome_sandbox_relpath)
        .parent()
        .map(|parent| parent.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    let mut matches: Vec<&str> = executables
        .iter()
        .filter(|candidate| candidate.kind == DiscoveredExecutableKind::ElfBinary)
        .filter(|candidate| {
            let candidate_dir = Path::new(&candidate.relative_path)
                .parent()
                .map(|parent| parent.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            candidate_dir == sandbox_dir
        })
        .filter(|candidate| {
            let file_name = path_display_name(Path::new(&candidate.relative_path));
            let lower = file_name.to_ascii_lowercase();
            let is_so = Path::new(&lower)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("so"));
            !is_helper_binary_name(&file_name) && !is_so && !lower.contains(".so.")
        })
        .map(|candidate| candidate.relative_path.as_str())
        .collect();

    matches.sort_unstable();
    matches.first().map(|path| (*path).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_exact_v5_and_v4_profiles() {
        let app_id = AppId::parse("antigravity").expect("Valid app id");

        let v5 =
            render_apparmor_profile(&AppArmorProfileSpec {
                app_id: app_id.clone(),
                owner_uid: 1000,
                target_executable_abs_path:
                    "/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity"
                        .to_owned(),
                abi: AppArmorAbi::V5_0,
            })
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

        let v4 = render_apparmor_profile(&AppArmorProfileSpec {
            app_id,
            owner_uid: 1000,
            target_executable_abs_path: "/home/alice/apps/demo/payload/demo".to_owned(),
            abi: AppArmorAbi::V4_0,
        })
        .expect("V4 profile should render");

        assert!(v4.contains("abi <abi/4.0>,"));
        assert!(!v4.contains("@{exec_path} mr,"));
        assert!(v4.contains("  userns,\n}"));
    }

    #[test]
    fn rejects_injection_glob_and_invalid_paths() {
        let app_id = AppId::parse("demo").expect("Valid app id");

        for bad in [
            "",
            "/",
            "/home/user/dir/",
            "/home/user//bin",
            "/home/user/../bin",
            "/home/user/./bin",
            "relative/path/bin",
            "/home/user/app\"evil",
            "/home/user/app'evil",
            "/home/user/app\\evil",
            "/home/user/app\nevil",
            "/home/user/app\revil",
            "/home/user/app\0evil",
            "/home/user/app\u{2028}evil",
            "/home/user/app\u{202E}evil",
            "/home/user/app#comment",
            "/home/user/app,comma",
            "/home/user/app;semi",
            "/home/user/@{HOME}/bin",
            "/home/user/*/bin",
            "/home/user/?/bin",
            "/home/user/[a]/bin",
            "/home/user/{a,b}/bin",
        ] {
            let err = render_apparmor_profile(&AppArmorProfileSpec {
                app_id: app_id.clone(),
                owner_uid: 1000,
                target_executable_abs_path: bad.to_owned(),
                abi: AppArmorAbi::V5_0,
            })
            .expect_err("Dangerous path must be rejected");
            assert!(
                matches!(
                    err,
                    AppArmorValidationError::EmptyPath
                        | AppArmorValidationError::NotAbsolutePath
                        | AppArmorValidationError::ForbiddenCharacter { .. }
                ),
                "Unexpected error for {bad:?}: {err:?}"
            );
        }

        let long_id = AppId::parse(&"a".repeat(MAX_APPARMOR_APP_ID_LEN + 1))
            .expect("Slug parsing allows long strings");
        assert_eq!(
            render_apparmor_profile(&AppArmorProfileSpec {
                app_id: long_id,
                owner_uid: 1000,
                target_executable_abs_path: "/home/user/bin/app".to_owned(),
                abi: AppArmorAbi::V5_0,
            }),
            Err(AppArmorValidationError::AppIdTooLong)
        );
    }

    #[test]
    fn checks_ownership_header_and_parses_target_path() {
        let app_id = AppId::parse("antigravity").expect("Valid app id");
        let other_id = AppId::parse("obsidian").expect("Valid app id");
        let target = "/home/alice/.local/share/looseleaf/apps/antigravity/payload/antigravity";

        let profile = render_apparmor_profile(&AppArmorProfileSpec {
            app_id: app_id.clone(),
            owner_uid: 1000,
            target_executable_abs_path: target.to_owned(),
            abi: AppArmorAbi::V5_0,
        })
        .expect("Render profile");

        assert!(has_looseleaf_ownership_header(&profile, &app_id, 1000));
        assert!(!has_looseleaf_ownership_header(&profile, &other_id, 1000));
        assert!(!has_looseleaf_ownership_header(&profile, &app_id, 1001));
        assert_eq!(
            parse_profile_target_path(&profile, &app_id, 1000).as_deref(),
            Some(target)
        );
        assert_eq!(parse_profile_target_path(&profile, &other_id, 1000), None);
        assert!(!has_looseleaf_ownership_header(
            "# User profile\n# Managed by Looseleaf (uid: 1000, app_id: antigravity)\n",
            &app_id,
            1000
        ));
    }

    #[test]
    fn resolves_targets_for_appimage_scripts_and_direct_binaries() {
        assert_eq!(
            resolve_apparmor_target_relpath(
                true,
                "Antigravity.AppImage",
                false,
                Some("chrome-sandbox"),
                Some("antigravity"),
            ),
            AppArmorTargetResolution::RequiresUnpackedAppImage
        );

        assert_eq!(
            resolve_apparmor_target_relpath(
                false,
                "payload/AppRun",
                true,
                Some("payload/chrome-sandbox"),
                Some("payload/obsidian"),
            ),
            AppArmorTargetResolution::Executable {
                relpath: "payload/obsidian".to_owned(),
            }
        );

        assert_eq!(
            resolve_apparmor_target_relpath(
                false,
                "payload/antigravity",
                false,
                Some("payload/chrome-sandbox"),
                Some("payload/antigravity"),
            ),
            AppArmorTargetResolution::Executable {
                relpath: "payload/antigravity".to_owned(),
            }
        );
    }

    #[test]
    fn finds_sandbox_sibling_elf_and_parses_proc_status_uid() {
        let candidates = vec![
            RawExecutableCandidate {
                relative_path: "chrome-sandbox".to_owned(),
                kind: DiscoveredExecutableKind::ElfBinary,
                is_executable_bit_set: true,
                depth: 0,
            },
            RawExecutableCandidate {
                relative_path: "chrome_crashpad_handler".to_owned(),
                kind: DiscoveredExecutableKind::ElfBinary,
                is_executable_bit_set: true,
                depth: 0,
            },
            RawExecutableCandidate {
                relative_path: "antigravity".to_owned(),
                kind: DiscoveredExecutableKind::ElfBinary,
                is_executable_bit_set: true,
                depth: 0,
            },
        ];

        assert_eq!(
            find_sandbox_sibling_elf(&candidates, "chrome-sandbox").as_deref(),
            Some("antigravity")
        );

        let status = "Name:\tlooseleaf\nUmask:\t0022\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\n";
        assert_eq!(parse_proc_status_uids(status), Some((1000, 0)));
        assert_eq!(parse_proc_status_uids("Uid:\t0\t0\t0\t0\n"), Some((0, 0)));
        assert_eq!(parse_proc_status_uids("Name:\ttest\n"), None);
        assert!(validate_apparmor_executable_path("/home/alice/apps/demo/bin\u{200B}ary").is_err());
        assert!(validate_apparmor_executable_path("/home/alice/apps/demo/\u{FEFF}bin").is_err());
    }
}
