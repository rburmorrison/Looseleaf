use std::path::PathBuf;

use adw::prelude::*;
use gtk4::{gdk, gio, glib, subclass::prelude::*};
use libadwaita as adw;

use crate::ui::install_model::build_path_inspection_draft;
use crate::ui::{LibraryViewState, LooseleafInstallDialog};

mod imp {
    use adw::subclass::prelude::*;
    use gtk4::CompositeTemplate;
    use gtk4::{glib, prelude::*, subclass::prelude::*};
    use libadwaita as adw;

    use crate::ui::LibraryViewState;

    #[derive(Debug, Default, CompositeTemplate)]
    #[template(resource = "/io/github/rburmorrison/Looseleaf/ui/window.ui")]
    pub struct LooseleafWindow {
        #[template_child]
        pub toast_overlay: TemplateChild<adw::ToastOverlay>,
        #[template_child]
        pub drop_overlay_container: TemplateChild<gtk4::Overlay>,
        #[template_child]
        pub drop_overlay: TemplateChild<gtk4::Box>,
        #[template_child]
        pub split_view: TemplateChild<adw::OverlaySplitView>,
        #[template_child]
        pub search_button: TemplateChild<gtk4::ToggleButton>,
        #[template_child]
        pub search_bar: TemplateChild<gtk4::SearchBar>,
        #[template_child]
        pub content_stack: TemplateChild<gtk4::Stack>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LooseleafWindow {
        const NAME: &'static str = "LooseleafWindow";
        type Type = super::LooseleafWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for LooseleafWindow {
        fn constructed(&self) {
            self.parent_constructed();

            self.search_button
                .bind_property("active", &*self.search_bar, "search-mode-enabled")
                .bidirectional()
                .sync_create()
                .build();

            let window = self.obj();
            window.register_install_actions();
            window.setup_drop_target();
            window.apply_view_state(LibraryViewState::Empty);
        }
    }

    impl WidgetImpl for LooseleafWindow {}
    impl WindowImpl for LooseleafWindow {}
    impl ApplicationWindowImpl for LooseleafWindow {}
    impl AdwApplicationWindowImpl for LooseleafWindow {}
}

glib::wrapper! {
    /// Primary Looseleaf window backed by the `window.ui` composite template.
    pub struct LooseleafWindow(ObjectSubclass<imp::LooseleafWindow>)
        @extends adw::ApplicationWindow, gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable,
                    gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

impl LooseleafWindow {
    /// Creates a new Looseleaf main window attached to `application`.
    #[must_use]
    pub fn new(application: &adw::Application) -> Self {
        glib::Object::builder()
            .property("application", application)
            .build()
    }

    /// Updates visible chrome and stack page for the given library state.
    pub fn apply_view_state(&self, view_state: LibraryViewState) {
        let imp = self.imp();

        imp.content_stack
            .set_visible_child_name(view_state.stack_page_name());
        imp.search_button
            .set_visible(view_state.shows_search_controls());

        if !view_state.shows_search_controls() {
            imp.search_bar.set_search_mode(false);
        }
    }

    /// Displays an informational toast notification over the main window.
    pub fn show_toast(&self, title: &str) {
        self.imp().toast_overlay.add_toast(adw::Toast::new(title));
    }

    /// Opens the installation sheet initialized from `path`.
    pub fn open_install_dialog_for_path(&self, path: PathBuf) {
        let dialog = match std::fs::metadata(&path) {
            Ok(metadata) => {
                let is_directory = metadata.is_dir();
                let size_bytes = (!is_directory).then_some(metadata.len());
                let draft = build_path_inspection_draft(path, is_directory, size_bytes);
                LooseleafInstallDialog::new(&draft)
            }
            Err(error) => {
                LooseleafInstallDialog::new_error("Cannot Open Selected Item", &error.to_string())
            }
        };

        dialog.connect_submit(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            dialog,
            move |request| {
                dialog.close();
                window.show_toast(&format!(
                    "Prepared install for {}. Install backend is not connected yet.",
                    request.app_name
                ));
            }
        ));

        dialog.present(Some(self));
    }

    fn register_install_actions(&self) {
        let install_file = gio::ActionEntry::builder("install-file")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.open_file_chooser()
            ))
            .build();

        let install_folder = gio::ActionEntry::builder("install-folder")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.open_folder_chooser()
            ))
            .build();

        self.add_action_entries([install_file, install_folder]);
    }

    fn setup_drop_target(&self) {
        let drop_target =
            gtk4::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);

        drop_target.connect_enter(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            gdk::DragAction::empty(),
            move |_, _, _| {
                window.imp().drop_overlay.set_visible(true);
                gdk::DragAction::COPY
            }
        ));

        drop_target.connect_leave(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.imp().drop_overlay.set_visible(false);
            }
        ));

        drop_target.connect_drop(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                window.imp().drop_overlay.set_visible(false);

                let Ok(file_list) = value.get::<gdk::FileList>() else {
                    return false;
                };

                let Some(path) = file_list.files().into_iter().find_map(|file| file.path()) else {
                    window.show_toast("Only local files or folders can be installed.");
                    return false;
                };

                window.open_install_dialog_for_path(path);
                true
            }
        ));

        self.imp()
            .drop_overlay_container
            .add_controller(drop_target);
    }

    fn open_file_chooser(&self) {
        let supported_filter = build_pattern_filter(
            "Supported Applications & Archives",
            &[
                "*.AppImage",
                "*.appimage",
                "*.tar.gz",
                "*.tgz",
                "*.tar.xz",
                "*.txz",
                "*.tar.zst",
                "*.tzst",
                "*.tar.bz2",
                "*.tbz2",
                "*.zip",
            ],
        );
        let appimage_filter = build_pattern_filter("AppImages", &["*.AppImage", "*.appimage"]);
        let archive_filter = build_pattern_filter(
            "Archives",
            &[
                "*.tar.gz",
                "*.tgz",
                "*.tar.xz",
                "*.txz",
                "*.tar.zst",
                "*.tzst",
                "*.tar.bz2",
                "*.tbz2",
                "*.zip",
            ],
        );
        let all_files_filter = build_pattern_filter("All Files", &["*"]);

        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&supported_filter);
        filters.append(&appimage_filter);
        filters.append(&archive_filter);
        filters.append(&all_files_filter);

        let file_dialog = gtk4::FileDialog::builder()
            .title("Install Application File or Archive")
            .modal(true)
            .filters(&filters)
            .default_filter(&supported_filter)
            .build();

        file_dialog.open(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| {
                    window.handle_chooser_result(result, "file");
                }
            ),
        );
    }

    fn open_folder_chooser(&self) {
        let file_dialog = gtk4::FileDialog::builder()
            .title("Install Application Folder")
            .modal(true)
            .build();

        file_dialog.select_folder(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| {
                    window.handle_chooser_result(result, "folder");
                }
            ),
        );
    }

    fn handle_chooser_result(&self, result: Result<gio::File, glib::Error>, item_kind: &str) {
        match result {
            Ok(file) => {
                if let Some(path) = file.path() {
                    self.open_install_dialog_for_path(path);
                } else {
                    self.show_toast("Only local files or folders can be installed.");
                }
            }
            Err(error) => {
                if !error.matches(gtk4::DialogError::Dismissed) {
                    self.show_toast(&format!("Could not open {item_kind}: {error}"));
                }
            }
        }
    }
}

fn build_pattern_filter(name: &str, patterns: &[&str]) -> gtk4::FileFilter {
    let filter = gtk4::FileFilter::new();
    filter.set_name(Some(name));
    for pattern in patterns {
        filter.add_pattern(pattern);
    }
    filter
}
