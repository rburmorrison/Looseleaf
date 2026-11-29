use std::sync::Once;

use gtk4::{gio, glib};

/// `FreeDesktop` and D-Bus application identifier.
pub const APP_ID: &str = "io.github.rburmorrison.Looseleaf";

/// Resource URI path for the main window composite template.
pub const WINDOW_TEMPLATE_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/ui/window.ui";

/// Resource URI path for the install dialog composite template.
pub const INSTALL_DIALOG_TEMPLATE_RESOURCE_PATH: &str =
    "/io/github/rburmorrison/Looseleaf/ui/install_dialog.ui";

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
}
