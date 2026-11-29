use adw::prelude::*;
use libadwaita as adw;

use crate::app_info::{
    APP_COMMENTS, APP_COPYRIGHT, APP_DEVELOPER, APP_ID, APP_ISSUE_URL, APP_NAME, APP_VERSION,
    APP_WEBSITE, DebugInfoSnapshot, format_debug_info,
};
use crate::core::preferences::format_display_path;
use crate::platform::apparmor::{apparmor_helper_status, detect_host_apparmor_support};
use crate::platform::paths::LooseleafPaths;

/// Presents the Libadwaita About dialog over `parent`.
pub fn present_about_dialog(
    parent: &impl IsA<gtk4::Widget>,
    paths: Option<&LooseleafPaths>,
    installed_app_count: usize,
) {
    let debug_info = build_debug_info(paths, installed_app_count);

    let dialog = adw::AboutDialog::builder()
        .application_name(APP_NAME)
        .application_icon(APP_ID)
        .version(APP_VERSION)
        .developer_name(APP_DEVELOPER)
        .copyright(APP_COPYRIGHT)
        .comments(APP_COMMENTS)
        .website(APP_WEBSITE)
        .issue_url(APP_ISSUE_URL)
        .license_type(gtk4::License::Gpl30)
        .debug_info(debug_info)
        .debug_info_filename("looseleaf-debug-info.txt")
        .build();

    dialog.present(Some(parent));
}

fn build_debug_info(paths: Option<&LooseleafPaths>, installed_app_count: usize) -> String {
    let home_dir = LooseleafPaths::home_dir();
    let format_opt = |path: &std::path::Path| format_display_path(path, home_dir.as_deref());

    let config_file = LooseleafPaths::config_file_path()
        .map_or_else(|_| "Unavailable".to_owned(), |path| format_opt(&path));

    let (data_dir, apps_dir, icons_dir, applications_dir, cli_bin_dir) = paths.map_or_else(
        || {
            let unavailable = "Unavailable".to_owned();
            (
                unavailable.clone(),
                unavailable.clone(),
                unavailable.clone(),
                unavailable.clone(),
                unavailable,
            )
        },
        |resolved| {
            (
                format_opt(resolved.data_dir()),
                format_opt(&resolved.apps_dir),
                format_opt(&resolved.icons_dir),
                format_opt(&resolved.applications_dir),
                format_opt(&resolved.cli_bin_dir),
            )
        },
    );

    let apparmor_host_status = detect_host_apparmor_support().map_or_else(
        || "Not active or unsupported".to_owned(),
        |abi| abi.directive_token().to_owned(),
    );

    let snapshot = DebugInfoSnapshot {
        app_version: APP_VERSION.to_owned(),
        build_profile: if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        },
        gtk_version: format!(
            "{}.{}.{}",
            gtk4::major_version(),
            gtk4::minor_version(),
            gtk4::micro_version()
        ),
        adw_version: format!(
            "{}.{}.{}",
            adw::major_version(),
            adw::minor_version(),
            adw::micro_version()
        ),
        config_file,
        data_dir,
        apps_dir,
        icons_dir,
        applications_dir,
        cli_bin_dir,
        installed_app_count,
        apparmor_host_status,
        apparmor_helper_status: apparmor_helper_status().to_owned(),
    };

    format_debug_info(&snapshot)
}
