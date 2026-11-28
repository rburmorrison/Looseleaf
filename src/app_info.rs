use std::sync::Once;

use gtk4::{gio, glib};

/// `FreeDesktop` and D-Bus application identifier.
pub const APP_ID: &str = "io.github.rburmorrison.Looseleaf";

/// Human-readable application display name.
pub const APP_NAME: &str = "Looseleaf";

/// `GResource` path prefix matching the application identifier.
pub const RESOURCE_PREFIX: &str = "/io/github/rburmorrison/Looseleaf";

/// Resource URI path for the main window composite template.
pub const WINDOW_TEMPLATE_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/ui/window.ui";

/// Resource URI path for the install dialog composite template.
pub const INSTALL_DIALOG_TEMPLATE_RESOURCE_PATH: &str =
    "/io/github/rburmorrison/Looseleaf/ui/install_dialog.ui";

/// Resource URI path for the application stylesheet.
pub const STYLE_RESOURCE_PATH: &str = "/io/github/rburmorrison/Looseleaf/style.css";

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

        let dialog_data = gio::resources_lookup_data(
            INSTALL_DIALOG_TEMPLATE_RESOURCE_PATH,
            gio::ResourceLookupFlags::NONE,
        )
        .expect("Install dialog template should be present in registered GResource");
        let dialog_xml = std::str::from_utf8(dialog_data.as_ref())
            .expect("Compiled install dialog template resource should be valid UTF-8");
        assert!(dialog_xml.contains("LooseleafInstallDialog"));

        let style_data =
            gio::resources_lookup_data(STYLE_RESOURCE_PATH, gio::ResourceLookupFlags::NONE)
                .expect("Application stylesheet should be present in registered GResource");
        let style_css = std::str::from_utf8(style_data.as_ref())
            .expect("Application stylesheet should be valid UTF-8");
        assert!(style_css.contains(".drop-overlay-card"));
    }
}
