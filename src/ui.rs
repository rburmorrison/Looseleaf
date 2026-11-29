mod application;
mod install_dialog;
pub mod install_model;
mod window;

use adw::prelude::*;
use gtk4::glib;
use libadwaita as adw;

pub use application::run_application;
pub use install_dialog::LooseleafInstallDialog;
pub use window::LooseleafWindow;

pub(crate) fn update_apparmor_preview_label(
    label: &gtk4::Label,
    copy_button: &gtk4::Button,
    expand_button: &gtk4::Button,
    preview: Result<&str, &str>,
) {
    match preview {
        Ok(contents) => {
            label.set_wrap(false);
            label.add_css_class("monospace");
            label.set_text(contents.trim_end());
            copy_button.set_sensitive(true);
            expand_button.set_sensitive(true);
        }
        Err(reason) => {
            label.set_wrap(true);
            label.remove_css_class("monospace");
            label.set_text(reason);
            copy_button.set_sensitive(false);
            expand_button.set_sensitive(false);
        }
    }
}

pub(crate) fn present_apparmor_preview_dialog(
    parent: &impl IsA<gtk4::Widget>,
    profile_path: &str,
    profile_contents: &str,
) {
    let dialog = adw::Dialog::builder()
        .title("AppArmor Profile")
        .content_width(780)
        .content_height(320)
        .build();

    let title_widget = adw::WindowTitle::builder()
        .title("AppArmor Profile")
        .subtitle(profile_path)
        .build();

    let copy_button = gtk4::Button::builder()
        .tooltip_text("Copy Profile Contents")
        .css_classes(["flat"])
        .child(
            &adw::ButtonContent::builder()
                .icon_name("edit-copy-symbolic")
                .label("Copy")
                .build(),
        )
        .build();

    let header_bar = adw::HeaderBar::builder()
        .title_widget(&title_widget)
        .build();
    header_bar.pack_start(&copy_button);

    let code_label = gtk4::Label::builder()
        .label(profile_contents.trim_end())
        .selectable(true)
        .wrap(false)
        .xalign(0.0)
        .yalign(0.0)
        .hexpand(true)
        .css_classes(["monospace", "apparmor-code-text"])
        .build();

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .vexpand(true)
        .css_classes(["apparmor-code-scroll"])
        .child(&code_label)
        .build();

    let security_note = gtk4::Label::builder()
        .label("Grants only this exact executable path permission to create unprivileged user namespaces. Because Looseleaf installs apps in your home folder, other programs running as your user could modify that file.")
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();

    let body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    body.append(&scrolled);
    body.append(&security_note);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.set_content(Some(&body));

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&toolbar_view));
    dialog.set_child(Some(&toast_overlay));

    let copied_text = profile_contents.trim_end().to_owned();
    copy_button.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        #[weak]
        toast_overlay,
        move |_| {
            if !copied_text.is_empty() {
                dialog.clipboard().set_text(&copied_text);
                toast_overlay.add_toast(
                    adw::Toast::builder()
                        .title("Copied AppArmor profile to clipboard")
                        .use_markup(false)
                        .build(),
                );
            }
        }
    ));

    dialog.present(Some(parent));
}

const EMPTY_STACK_PAGE_NAME: &str = "empty";
const LIBRARY_STACK_PAGE_NAME: &str = "library";

/// High-level presentation state of the main library view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryViewState {
    /// No managed applications are installed; show the onboarding status page.
    Empty,
    /// At least one managed application exists; show the searchable library list.
    Populated,
}

impl LibraryViewState {
    /// Returns the `GtkStack` child name corresponding to this view state.
    #[must_use]
    pub const fn stack_page_name(self) -> &'static str {
        match self {
            Self::Empty => EMPTY_STACK_PAGE_NAME,
            Self::Populated => LIBRARY_STACK_PAGE_NAME,
        }
    }

    /// Reports whether search controls should be visible in the header bar.
    #[must_use]
    pub const fn shows_search_controls(self) -> bool {
        match self {
            Self::Empty => false,
            Self::Populated => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_state_hides_search_and_selects_empty_page() {
        let state = LibraryViewState::Empty;

        assert_eq!(state.stack_page_name(), "empty");
        assert!(!state.shows_search_controls());
    }

    #[test]
    fn populated_state_shows_search_and_selects_library_page() {
        let state = LibraryViewState::Populated;

        assert_eq!(state.stack_page_name(), "library");
        assert!(state.shows_search_controls());
    }
}
