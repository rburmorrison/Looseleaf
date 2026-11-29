use std::collections::HashSet;

use crate::core::heuristics::{default_cli_slug, derive_cli_slug};
use crate::core::types::{AppId, AppManifest};

/// Signals extracted from an inspected package used to match an existing installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateMatchQuery {
    /// Derived slug of the inspected application's display name.
    pub derived_slug: String,
    /// Optional embedded `.desktop` file stem without `.desktop`.
    pub desktop_id_stem: Option<String>,
    /// Optional `StartupWMClass` from `.desktop` or `package.json`.
    pub startup_wm_class: Option<String>,
}

/// Finds an existing [`AppManifest`] matching an inspected package by `.desktop` ID,
/// `StartupWMClass`, or normalized `app_id` slug.
#[must_use]
pub fn find_existing_app_match<'a>(
    query: &UpdateMatchQuery,
    installed: &'a [AppManifest],
) -> Option<&'a AppManifest> {
    if let Some(desktop_id) = query.desktop_id_stem.as_deref()
        && let Some(matched) = installed.iter().find(|manifest| {
            manifest.app_id.eq_ignore_ascii_case(desktop_id)
                || manifest
                    .desktop
                    .desktop_file_name
                    .strip_prefix("looseleaf-")
                    .and_then(|rest| rest.strip_suffix(".desktop"))
                    .is_some_and(|id| id.eq_ignore_ascii_case(desktop_id))
        })
    {
        return Some(matched);
    }

    if let Some(wm_class) = query
        .startup_wm_class
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && let Some(matched) = installed.iter().find(|manifest| {
            manifest
                .desktop
                .startup_wm_class
                .as_deref()
                .is_some_and(|existing| existing.eq_ignore_ascii_case(wm_class))
        })
    {
        return Some(matched);
    }

    if !query.derived_slug.is_empty()
        && let Some(matched) = installed.iter().find(|manifest| {
            manifest.app_id == query.derived_slug
                || derive_cli_slug(&manifest.name) == query.derived_slug
        })
    {
        return Some(matched);
    }

    None
}

/// Allocates a unique [`AppId`] from `base_slug`, appending `-2`, `-3`, etc. on collision.
#[must_use]
pub fn allocate_unique_app_id<S: std::hash::BuildHasher>(
    base_slug: &str,
    existing_ids: &HashSet<String, S>,
) -> AppId {
    let root = default_cli_slug(base_slug);

    if !existing_ids.contains(&root)
        && let Ok(valid) = AppId::parse(&root)
    {
        return valid;
    }

    let mut suffix = 2_u32;
    loop {
        let candidate = format!("{root}-{suffix}");
        if !existing_ids.contains(&candidate)
            && let Ok(valid) = AppId::parse(&candidate)
        {
            return valid;
        }
        suffix = suffix.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::core::types::{DesktopConfig, LaunchConfig, ManifestPackageKind};

    use super::*;

    fn sample_manifest(app_id: &str, name: &str, wm_class: Option<&str>) -> AppManifest {
        AppManifest {
            schema_version: 1,
            app_id: app_id.to_owned(),
            name: name.to_owned(),
            package_kind: ManifestPackageKind::Directory,
            installed_at: "2026-11-28T00:00:00Z".to_owned(),
            updated_at: "2026-11-28T00:00:00Z".to_owned(),
            source_origin_name: "sample.tar.gz".to_owned(),
            size_bytes: 1024,
            launch: LaunchConfig {
                executable_relpath: "payload/app".to_owned(),
                working_dir_relpath: "payload".to_owned(),
                arguments: Vec::new(),
                terminal: false,
                env: BTreeMap::new(),
            },
            desktop: DesktopConfig {
                desktop_file_name: format!("looseleaf-{app_id}.desktop"),
                icon_file_name: None,
                comment: None,
                categories: Vec::new(),
                startup_wm_class: wm_class.map(str::to_owned),
                mime_types: Vec::new(),
                cli_symlink_name: None,
            },
            apparmor: None,
        }
    }

    #[test]
    fn matches_existing_apps_and_allocates_suffixed_ids() {
        let installed = vec![
            sample_manifest("antigravity", "Antigravity", Some("Antigravity")),
            sample_manifest("antigravity-2", "Antigravity Beta", None),
        ];

        let query = UpdateMatchQuery {
            derived_slug: "different-name".to_owned(),
            desktop_id_stem: None,
            startup_wm_class: Some("antigravity".to_owned()),
        };
        let matched = find_existing_app_match(&query, &installed)
            .expect("StartupWMClass should match existing installation");
        assert_eq!(matched.app_id, "antigravity");

        let existing: HashSet<String> = installed.iter().map(|m| m.app_id.clone()).collect();
        let next = allocate_unique_app_id("Antigravity", &existing);
        assert_eq!(next.as_str(), "antigravity-3");
    }
}
