use std::fmt::Write as _;
use std::sync::Once;

use gtk4::{gio, glib};

/// Human-readable application name.
pub const APP_NAME: &str = "Looseleaf";

/// `FreeDesktop` and D-Bus application identifier.
pub const APP_ID: &str = "io.github.rburmorrison.Looseleaf";

/// Package version from `Cargo.toml`.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Primary developer and maintainer name.
pub const APP_DEVELOPER: &str = "Ryan Burmeister-Morrison";

/// Copyright notice displayed in the About dialog.
pub const APP_COPYRIGHT: &str = "© 2026 Ryan Burmeister-Morrison";

/// Concise application summary displayed in the About dialog.
pub const APP_COMMENTS: &str = "Install and manage AppImages, archives, and loose applications.";

/// Project homepage URL.
pub const APP_WEBSITE: &str = "https://github.com/rburmorrison/Looseleaf";

/// Project issue tracker URL.
pub const APP_ISSUE_URL: &str = "https://github.com/rburmorrison/Looseleaf/issues";

/// Resource URI path for the main window composite template.
pub const WINDOW_TEMPLATE_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/ui/window.ui";

/// Resource URI path for the install dialog composite template.
pub const INSTALL_DIALOG_TEMPLATE_RESOURCE_PATH: &str =
    "/io/github/rburmorrison/Looseleaf/ui/install_dialog.ui";

/// Resource URI path for the preferences dialog composite template.
pub const PREFERENCES_DIALOG_TEMPLATE_RESOURCE_PATH: &str =
    "/io/github/rburmorrison/Looseleaf/ui/preferences_dialog.ui";

/// Resource URI path for the application stylesheet.
pub const STYLE_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/style.css";

/// Resource base path for bundled application icons discovered by `GtkIconTheme`.
pub const ICON_THEME_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/icons";

/// Resource URI path for the scalable full-color application icon.
pub const APP_ICON_RESOURCE_PATH: &str =
    "/io/github/rburmorrison/Looseleaf/icons/scalable/apps/io.github.rburmorrison.Looseleaf.svg";

/// Resource URI path for the monochrome symbolic application icon.
pub const APP_SYMBOLIC_ICON_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/icons/scalable/apps/io.github.rburmorrison.Looseleaf-symbolic.svg";

static RESOURCE_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/looseleaf.gresource"));
static REGISTER_ONCE: Once = Once::new();

/// Registers the compiled `GResource` bundle with `GLib`.
///
/// Repeated calls are safe no-ops after the first registration.
///
/// # Panics
///
/// Panics if the embedded `GResource` bytes generated at build time fail to parse.
pub fn register_resources() {
    REGISTER_ONCE.call_once(|| {
        let bytes = glib::Bytes::from_static(RESOURCE_BYTES);
        let resource = gio::Resource::from_data(&bytes)
            .expect("Embedded Looseleaf GResource bundle must be valid");

        gio::resources_register(&resource);
    });
}

/// Snapshot of runtime versions, resolved paths, and host support for About troubleshooting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugInfoSnapshot {
    /// Looseleaf package version.
    pub app_version: String,
    /// Build profile (`debug` or `release`).
    pub build_profile: String,
    /// Loaded GTK runtime version string.
    pub gtk_version: String,
    /// Loaded Libadwaita runtime version string.
    pub adw_version: String,
    /// Resolved preferences file path (`config.toml`).
    pub config_file: String,
    /// Active Looseleaf data directory (`apps/`, `icons/`, `staging/`).
    pub data_dir: String,
    /// Active installed applications directory.
    pub apps_dir: String,
    /// Active managed icons directory.
    pub icons_dir: String,
    /// Active desktop entries directory.
    pub applications_dir: String,
    /// Active CLI bin directory.
    pub cli_bin_dir: String,
    /// Number of installed Looseleaf-managed applications.
    pub installed_app_count: usize,
    /// Host `AppArmor` userns support status.
    pub apparmor_host_status: String,
    /// Availability of `looseleaf-apparmor-helper`.
    pub apparmor_helper_status: String,
}

/// Formats [`DebugInfoSnapshot`] into a copyable plain-text report for `AdwAboutDialog`.
#[must_use]
pub fn format_debug_info(snapshot: &DebugInfoSnapshot) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{APP_NAME} {} ({})",
        snapshot.app_version, snapshot.build_profile
    );
    let _ = writeln!(out, "Application ID: {APP_ID}");
    let _ = writeln!(out, "GTK: {}", snapshot.gtk_version);
    let _ = writeln!(out, "Libadwaita: {}", snapshot.adw_version);
    let _ = writeln!(out);
    let _ = writeln!(out, "Storage & Configuration:");
    let _ = writeln!(out, "  Config File: {}", snapshot.config_file);
    let _ = writeln!(out, "  Data Folder: {}", snapshot.data_dir);
    let _ = writeln!(out, "  Apps Folder: {}", snapshot.apps_dir);
    let _ = writeln!(out, "  Icons Folder: {}", snapshot.icons_dir);
    let _ = writeln!(out, "  Desktop Entries: {}", snapshot.applications_dir);
    let _ = writeln!(out, "  CLI Bin Folder: {}", snapshot.cli_bin_dir);
    let _ = writeln!(out, "  Installed Apps: {}", snapshot.installed_app_count);
    let _ = writeln!(out);
    let _ = writeln!(out, "AppArmor:");
    let _ = writeln!(
        out,
        "  Host Userns Support: {}",
        snapshot.apparmor_host_status
    );
    let _ = writeln!(out, "  Helper Binary: {}", snapshot.apparmor_helper_status);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_gresource_and_exposes_window_template() {
        register_resources();
        register_resources();

        let data = gio::resources_lookup_data(
            WINDOW_TEMPLATE_RESOURCE_PATH,
            gio::ResourceLookupFlags::NONE,
        )
        .expect("Window template should be present in registered GResource");

        let xml = std::str::from_utf8(data.as_ref())
            .expect("Compiled window template resource should be valid UTF-8");
        assert!(xml.contains("LooseleafWindow"));
        assert!(xml.contains("No Applications Installed"));
        assert!(xml.contains("id=\"header_app_icon\""));
        assert!(
            xml.contains(
                "<property name=\"icon-name\">io.github.rburmorrison.Looseleaf</property>"
            )
        );

        let dialog_data = gio::resources_lookup_data(
            INSTALL_DIALOG_TEMPLATE_RESOURCE_PATH,
            gio::ResourceLookupFlags::NONE,
        )
        .expect("Install dialog template should be present in registered GResource");
        let dialog_xml = std::str::from_utf8(dialog_data.as_ref())
            .expect("Compiled install dialog template resource should be valid UTF-8");
        assert!(dialog_xml.contains("LooseleafInstallDialog"));
        assert!(dialog_xml.contains("<property name=\"use-markup\">false</property>"));

        let prefs_data = gio::resources_lookup_data(
            PREFERENCES_DIALOG_TEMPLATE_RESOURCE_PATH,
            gio::ResourceLookupFlags::NONE,
        )
        .expect("Preferences dialog template should be present in registered GResource");
        let prefs_xml = std::str::from_utf8(prefs_data.as_ref())
            .expect("Compiled preferences dialog template resource should be valid UTF-8");
        assert!(prefs_xml.contains("LooseleafPreferencesDialog"));
        assert!(prefs_xml.contains("<property name=\"use-markup\">false</property>"));

        let style_data =
            gio::resources_lookup_data(STYLE_RESOURCE_PATH, gio::ResourceLookupFlags::NONE)
                .expect("Application stylesheet should be present in registered GResource");
        let style_css = std::str::from_utf8(style_data.as_ref())
            .expect("Application stylesheet should be valid UTF-8");
        assert!(style_css.contains(".drop-overlay-card"));

        let icon_data =
            gio::resources_lookup_data(APP_ICON_RESOURCE_PATH, gio::ResourceLookupFlags::NONE)
                .expect("Scalable application icon should be present in registered GResource");
        let icon_svg = std::str::from_utf8(icon_data.as_ref())
            .expect("Scalable application icon should be valid UTF-8");
        assert!(icon_svg.contains("<svg"));

        let symbolic_icon_data = gio::resources_lookup_data(
            APP_SYMBOLIC_ICON_RESOURCE_PATH,
            gio::ResourceLookupFlags::NONE,
        )
        .expect("Symbolic application icon should be present in registered GResource");
        let symbolic_icon_svg = std::str::from_utf8(symbolic_icon_data.as_ref())
            .expect("Symbolic application icon should be valid UTF-8");
        assert!(symbolic_icon_svg.contains("<svg"));
    }

    #[test]
    fn formats_debug_info_report() {
        let report = format_debug_info(&DebugInfoSnapshot {
            app_version: "0.1.0".to_owned(),
            build_profile: "debug".to_owned(),
            gtk_version: "4.16.0".to_owned(),
            adw_version: "1.7.0".to_owned(),
            config_file: "~/.config/looseleaf/config.toml".to_owned(),
            data_dir: "~/.local/share/looseleaf".to_owned(),
            apps_dir: "~/.local/share/looseleaf/apps".to_owned(),
            icons_dir: "~/.local/share/looseleaf/icons".to_owned(),
            applications_dir: "~/.local/share/applications".to_owned(),
            cli_bin_dir: "~/.local/bin".to_owned(),
            installed_app_count: 3,
            apparmor_host_status: "ABI 4.0".to_owned(),
            apparmor_helper_status: "System helper installed".to_owned(),
        });

        assert!(report.contains("Looseleaf 0.1.0 (debug)"));
        assert!(report.contains("GTK: 4.16.0"));
        assert!(report.contains("Libadwaita: 1.7.0"));
        assert!(report.contains("Installed Apps: 3"));
        assert!(report.contains("Helper Binary: System helper installed"));
    }
}
