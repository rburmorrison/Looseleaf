use gtk4::{gdk, gio, glib, prelude::*};
use libadwaita as adw;

use crate::app_info::{APP_ID, ICON_THEME_RESOURCE_PATH, STYLE_RESOURCE_PATH};
use crate::platform::paths::LooseleafPaths;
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
    application.connect_startup(|_| {
        register_application_icon_theme();
        gtk4::Window::set_default_icon_name(APP_ID);
        load_application_css();
        if let Ok(paths) = LooseleafPaths::from_xdg() {
            sweep_stale_staging(&paths);
        }
    });
    application.connect_activate(present_main_window);
    application.connect_open(open_files_in_window);

    application.run()
}

fn register_application_actions(application: &adw::Application) {
    let quit = gio::ActionEntry::builder("quit")
        .activate(|app: &adw::Application, _, _| {
            app.quit();
        })
        .build();

    // Keep primary menu items active while Preferences and About are unimplemented.
    let preferences = gio::ActionEntry::builder("preferences")
        .activate(|_, _, _| {})
        .build();
    let about = gio::ActionEntry::builder("about")
        .activate(|_, _, _| {})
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
