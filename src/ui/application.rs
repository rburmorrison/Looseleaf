use gtk4::{gdk, gio, glib, prelude::*};
use libadwaita as adw;

use crate::app_info::{APP_ID, STYLE_RESOURCE_PATH};
use crate::ui::LooseleafWindow;

/// Entry point wrapper around `adw::Application`.
#[derive(Debug, Clone)]
pub struct LooseleafApplication {
    inner: adw::Application,
}

impl LooseleafApplication {
    /// Constructs a new Looseleaf application with its actions and activation handler.
    #[must_use]
    pub fn new() -> Self {
        let inner = adw::Application::builder().application_id(APP_ID).build();

        register_application_actions(&inner);
        inner.set_accels_for_action("app.quit", &["<Control>q"]);
        inner.connect_startup(|_| load_application_css());
        inner.connect_activate(present_main_window);

        Self { inner }
    }

    /// Runs the GLib/GTK main loop until the application exits.
    #[must_use]
    pub fn run(&self) -> glib::ExitCode {
        self.inner.run()
    }
}

impl Default for LooseleafApplication {
    fn default() -> Self {
        Self::new()
    }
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
    if let Some(existing_window) = application.active_window() {
        existing_window.present();
        return;
    }

    let window = LooseleafWindow::new(application);
    window.present();
}
