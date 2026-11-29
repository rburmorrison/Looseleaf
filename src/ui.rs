mod about_dialog;
mod application;
mod install_dialog;
pub mod install_model;
mod preferences_dialog;
mod window;

use std::path::Path;

use adw::prelude::*;
use gtk4::{gdk, gio, glib};
use libadwaita as adw;

use crate::app_service::launch::LaunchFailureReport;

pub use application::run_application;
pub use install_dialog::LooseleafInstallDialog;
pub use preferences_dialog::LooseleafPreferencesDialog;
pub use window::LooseleafWindow;

pub(crate) enum WorkerEvent<P, R> {
    Progress(P),
    Finished(R),
}

pub(crate) fn show_toast(overlay: &adw::ToastOverlay, title: &str) {
    overlay.add_toast(adw::Toast::builder().title(title).use_markup(false).build());
}

pub(crate) fn on_clicked<T: IsA<glib::Object>>(
    button: &gtk4::Button,
    target: &T,
    handler: impl Fn(&T) + 'static,
) {
    let weak = target.downgrade();
    button.connect_clicked(move |_| {
        if let Some(obj) = weak.upgrade() {
            handler(&obj);
        }
    });
}

pub(crate) fn clear_box(container: &gtk4::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

pub(crate) fn set_image_from_path_or_fallback(image: &gtk4::Image, path: Option<&Path>) {
    if let Some(path) = path
        && let Ok(texture) = gdk::Texture::from_file(&gio::File::for_path(path))
    {
        image.set_paintable(Some(&texture));
        return;
    }
    image.set_icon_name(Some("application-x-executable-symbolic"));
}

pub(crate) fn build_file_filter(name: &str, groups: &[&[&str]]) -> gtk4::FileFilter {
    let filter = gtk4::FileFilter::new();
    filter.set_name(Some(name));
    for patterns in groups {
        for pattern in *patterns {
            filter.add_pattern(pattern);
        }
    }
    filter
}

pub(crate) fn spawn_worker<P: Send + 'static, R: Send + 'static>(
    work: impl FnOnce(&dyn Fn(P)) -> R + Send + 'static,
    mut on_event: impl FnMut(WorkerEvent<P, R>) + 'static,
) {
    let (tx, rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        let result = work(&|progress| {
            let _ = tx.send_blocking(WorkerEvent::Progress(progress));
        });
        let _ = tx.send_blocking(WorkerEvent::Finished(result));
    });

    glib::spawn_future_local(async move {
        while let Ok(event) = rx.recv().await {
            let is_finished = matches!(event, WorkerEvent::Finished(_));
            on_event(event);
            if is_finished {
                break;
            }
        }
    });
}

pub(crate) fn spawn_oneshot<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
    on_done: impl FnOnce(R) + 'static,
) {
    let (tx, rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::spawn_future_local(async move {
        if let Ok(result) = rx.recv().await {
            on_done(result);
        }
    });
}

pub(crate) fn update_apparmor_preview_label(
    label: &gtk4::Label,
    copy_button: &gtk4::Button,
    expand_button: &gtk4::Button,
    preview: Result<&str, &str>,
) {
    let (text, valid) = match preview {
        Ok(contents) => (contents.trim_end(), true),
        Err(reason) => (reason, false),
    };

    label.set_wrap(!valid);
    if valid {
        label.add_css_class("monospace");
    } else {
        label.remove_css_class("monospace");
    }
    label.set_text(text);
    copy_button.set_sensitive(valid);
    expand_button.set_sensitive(valid);
}

pub(crate) fn connect_apparmor_preview_buttons(
    parent: &impl IsA<gtk4::Widget>,
    expander: &adw::ExpanderRow,
    label: &gtk4::Label,
    expand_btn: &gtk4::Button,
    copy_btn: &gtk4::Button,
    toast_overlay: Option<&adw::ToastOverlay>,
) {
    let parent_widget = parent.upcast_ref::<gtk4::Widget>();
    expand_btn.connect_clicked(glib::clone!(
        #[weak]
        parent_widget,
        #[weak]
        expander,
        #[weak]
        label,
        move |_| {
            let text = label.text();
            if !text.is_empty() {
                present_apparmor_preview_dialog(&parent_widget, &expander.subtitle(), &text);
            }
        }
    ));

    let toast_overlay = toast_overlay.cloned();
    copy_btn.connect_clicked(glib::clone!(
        #[weak]
        parent_widget,
        #[weak]
        label,
        move |_| {
            let text = label.text();
            if !text.is_empty() {
                parent_widget.clipboard().set_text(&text);
                if let Some(overlay) = &toast_overlay {
                    show_toast(overlay, "Copied AppArmor profile to clipboard");
                }
            }
        }
    ));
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
        .title_widget(&adw::WindowTitle::new("AppArmor Profile", profile_path))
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
                show_toast(&toast_overlay, "Copied AppArmor profile to clipboard");
            }
        }
    ));

    dialog.present(Some(parent));
}

pub(crate) fn present_launch_failure_dialog(
    parent: &impl IsA<gtk4::Widget>,
    report: &LaunchFailureReport,
) {
    let dialog = adw::Dialog::builder()
        .title("Launch Failed")
        .content_width(680)
        .content_height(360)
        .build();

    let copy_button = gtk4::Button::builder()
        .tooltip_text("Copy Error Output")
        .css_classes(["flat"])
        .sensitive(!report.output.is_empty())
        .child(
            &adw::ButtonContent::builder()
                .icon_name("edit-copy-symbolic")
                .label("Copy")
                .build(),
        )
        .build();

    let header_bar = adw::HeaderBar::builder()
        .title_widget(&adw::WindowTitle::new(
            "Launch Failed",
            &report.status_subtitle(),
        ))
        .build();
    header_bar.pack_start(&copy_button);

    let summary_label = gtk4::Label::builder()
        .label(report.summary_sentence())
        .wrap(true)
        .xalign(0.0)
        .build();

    let body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    body.append(&summary_label);

    if report.output.is_empty() {
        let empty_label = gtk4::Label::builder()
            .label("The application did not print any error output.")
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        body.append(&empty_label);
    } else {
        let output_label = gtk4::Label::builder()
            .label(&report.output)
            .selectable(true)
            .wrap(false)
            .xalign(0.0)
            .yalign(0.0)
            .hexpand(true)
            .css_classes(["monospace", "launch-output-text"])
            .build();

        let scrolled = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Automatic)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .vexpand(true)
            .css_classes(["launch-output-scroll"])
            .child(&output_label)
            .build();
        body.append(&scrolled);

        if report.output_truncated {
            let truncated_note = gtk4::Label::builder()
                .label("Showing the first 32 KiB of output.")
                .wrap(true)
                .xalign(0.0)
                .css_classes(["dim-label", "caption"])
                .build();
            body.append(&truncated_note);
        }
    }

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.set_content(Some(&body));

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&toolbar_view));
    dialog.set_child(Some(&toast_overlay));

    let copied_text = report.output.clone();
    copy_button.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        #[weak]
        toast_overlay,
        move |_| {
            if !copied_text.is_empty() {
                dialog.clipboard().set_text(&copied_text);
                show_toast(&toast_overlay, "Copied error output to clipboard");
            }
        }
    ));

    dialog.present(Some(parent));
}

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
            Self::Empty => "empty",
            Self::Populated => "library",
        }
    }

    /// Reports whether search controls should be visible in the header bar.
    #[must_use]
    pub const fn shows_search_controls(self) -> bool {
        matches!(self, Self::Populated)
    }
}
