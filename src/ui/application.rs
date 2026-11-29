use gtk4::{gdk, gio, glib, prelude::*};
use libadwaita as adw;

use crate::app_info::{APP_ID, ICON_THEME_RESOURCE_PATH, STYLE_RESOURCE_PATH};
use crate::core::preferences::ColorSchemePreference;
use crate::platform::paths::LooseleafPaths;
use crate::platform::preferences::load_preferences_or_default;
use crate::platform::store::sweep_stale_staging;
use crate::ui::LooseleafWindow;

/// Builds and runs the Looseleaf GTK4/Libadwaita application until exit.
#[must_use]
pub fn run_application() -> glib::ExitCode {
    let application = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    register_application_actions(&application);
    application.set_accels_for_action("app.quit", &["<Control>q"]);
    application.set_accels_for_action("app.preferences", &["<Control>comma"]);
    application.connect_startup(|_| {
        register_application_icon_theme();
        gtk4::Window::set_default_icon_name(APP_ID);
        load_application_css();
        let (prefs, _) = load_preferences_or_default();
        apply_color_scheme(prefs.color_scheme);
        if let Ok(paths) = LooseleafPaths::from_xdg_with_preferences(&prefs) {
            sweep_stale_staging(&paths);
        }
    });
    application.connect_activate(present_main_window);
    application.connect_open(open_files_in_window);

    application.run()
}

/// Applies the configured color scheme to Libadwaita's global [`adw::StyleManager`].
pub(super) fn apply_color_scheme(scheme: ColorSchemePreference) {
    let adw_scheme = match scheme {
        ColorSchemePreference::FollowSystem => adw::ColorScheme::Default,
        ColorSchemePreference::Light => adw::ColorScheme::ForceLight,
        ColorSchemePreference::Dark => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(adw_scheme);
}

fn register_application_actions(application: &adw::Application) {
    let quit = gio::ActionEntry::builder("quit")
        .activate(|app: &adw::Application, _, _| {
            app.quit();
        })
        .build();

    let preferences = gio::ActionEntry::builder("preferences")
        .activate(|app: &adw::Application, _, _| {
            let window = ensure_main_window(app);
            window.present();
            window.present_preferences_dialog();
        })
        .build();

    let about = gio::ActionEntry::builder("about")
        .activate(|app: &adw::Application, _, _| {
            let window = ensure_main_window(app);
            window.present();
            window.present_about_dialog();
        })
        .build();

    application.add_action_entries([quit, preferences, about]);
}

fn register_application_icon_theme() {
    if let Some(display) = gdk::Display::default() {
        gtk4::IconTheme::for_display(&display).add_resource_path(ICON_THEME_RESOURCE_PATH);
    }
}

fn load_application_css() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_resource(STYLE_RESOURCE_PATH);

    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn present_main_window(application: &adw::Application) {
    let window = ensure_main_window(application);
    window.present();
}

fn open_files_in_window(application: &adw::Application, files: &[gio::File], _hint: &str) {
    let window = ensure_main_window(application);
    window.present();

    if let Some(path) = files.iter().find_map(gio::File::path) {
        window.open_install_dialog_for_path(path);
    } else if !files.is_empty() {
        window.show_toast("Only local files or folders can be installed.");
    }
}

fn ensure_main_window(application: &adw::Application) -> LooseleafWindow {
    if let Some(existing_window) = application
        .active_window()
        .and_then(|win| win.downcast::<LooseleafWindow>().ok())
    {
        return existing_window;
    }

    LooseleafWindow::new(application)
}
