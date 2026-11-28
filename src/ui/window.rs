use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk4::{gdk, gio, glib, subclass::prelude::*};
use libadwaita as adw;

use crate::LooseleafError;
use crate::app_service::inspect::{StagedInspection, inspect_package};
use crate::app_service::install::{InstallOutcome, InstallProgress, execute_install};
use crate::core::heuristics::path_display_name;
use crate::core::types::AppManifest;
use crate::extract::CancelToken;
use crate::platform::cli::ensure_cli_target_available;
use crate::platform::fs_ops::remove_any_path;
use crate::platform::paths::LooseleafPaths;
use crate::ui::install_model::{InstallDialogStage, InstallRequest};
use crate::ui::{LibraryViewState, LooseleafInstallDialog};

const APPIMAGE_PATTERNS: &[&str] = &["*.AppImage", "*.appimage"];
const ARCHIVE_PATTERNS: &[&str] = &[
    "*.tar.gz",
    "*.tgz",
    "*.tar.xz",
    "*.txz",
    "*.tar.zst",
    "*.tzst",
    "*.tar.bz2",
    "*.tbz2",
    "*.zip",
];

enum InspectWorkerEvent {
    Progress(String),
    Finished(Box<Result<StagedInspection, LooseleafError>>),
}

enum InstallWorkerEvent {
    Progress(InstallProgress),
    Finished(Result<InstallOutcome, LooseleafError>),
}

struct ActiveInstallSession {
    staging_dir: PathBuf,
    existing_manifest: Option<AppManifest>,
}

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

    /// Opens the installation sheet initialized from `path` using background inspection and install.
    pub fn open_install_dialog_for_path(&self, path: PathBuf) {
        let source_label = path_display_name(&path);

        let paths = match LooseleafPaths::from_xdg() {
            Ok(resolved) => resolved,
            Err(error) => {
                let error_dialog =
                    LooseleafInstallDialog::new_error("Storage Unavailable", &error.to_string());
                error_dialog.present(Some(self));
                return;
            }
        };

        let dialog = LooseleafInstallDialog::new_inspecting(&source_label);
        let cancel_token = Rc::new(RefCell::new(CancelToken::new()));
        let active_session: Rc<RefCell<Option<ActiveInstallSession>>> = Rc::new(RefCell::new(None));

        let check_paths = paths.clone();
        dialog.set_cli_conflict_checker(move |command_name, updating_app_id| {
            ensure_cli_target_available(&check_paths, updating_app_id, command_name)
                .err()
                .map(|err| err.to_string())
        });

        dialog.connect_cancel(glib::clone!(
            #[strong]
            cancel_token,
            #[strong]
            active_session,
            move || {
                cancel_token.borrow().cancel();
                if let Some(session) = active_session.borrow_mut().take() {
                    let _ = remove_any_path(&session.staging_dir);
                }
            }
        ));

        spawn_inspect_worker(&dialog, &paths, path, &cancel_token, &active_session);

        dialog.connect_submit(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            dialog,
            #[strong]
            cancel_token,
            #[strong]
            active_session,
            move |request| {
                let Some(session) = active_session.borrow_mut().take() else {
                    dialog.set_stage(InstallDialogStage::Error {
                        title: "Installation Failed".to_owned(),
                        detail: "Staged package session is no longer available.".to_owned(),
                    });
                    return;
                };

                let install_cancel = CancelToken::new();
                *cancel_token.borrow_mut() = install_cancel.clone();
                spawn_install_worker(&window, &dialog, &paths, request, session, &install_cancel);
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
            &[APPIMAGE_PATTERNS, ARCHIVE_PATTERNS],
        );
        let appimage_filter = build_pattern_filter("AppImages", &[APPIMAGE_PATTERNS]);
        let archive_filter = build_pattern_filter("Archives", &[ARCHIVE_PATTERNS]);
        let all_files_filter = build_pattern_filter("All Files", &[&["*"]]);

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
                move |result| window.handle_chooser_result(result, "file")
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
                move |result| window.handle_chooser_result(result, "folder")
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
            Err(error) if !error.matches(gtk4::DialogError::Dismissed) => {
                self.show_toast(&format!("Could not open {item_kind}: {error}"));
            }
            Err(_) => {}
        }
    }
}

fn spawn_inspect_worker(
    dialog: &LooseleafInstallDialog,
    paths: &LooseleafPaths,
    path: PathBuf,
    cancel_token: &Rc<RefCell<CancelToken>>,
    active_session: &Rc<RefCell<Option<ActiveInstallSession>>>,
) {
    let (inspect_tx, inspect_rx) = async_channel::unbounded::<InspectWorkerEvent>();
    let worker_paths = paths.clone();
    let worker_cancel = cancel_token.borrow().clone();

    std::thread::spawn(move || {
        let result = inspect_package(&worker_paths, &path, &worker_cancel, &|message| {
            let _ = inspect_tx.send_blocking(InspectWorkerEvent::Progress(message.to_owned()));
        });
        let _ = inspect_tx.send_blocking(InspectWorkerEvent::Finished(Box::new(result)));
    });

    glib::spawn_future_local(glib::clone!(
        #[weak]
        dialog,
        #[strong]
        cancel_token,
        #[strong]
        active_session,
        async move {
            while let Ok(event) = inspect_rx.recv().await {
                match event {
                    InspectWorkerEvent::Progress(message) => {
                        if !cancel_token.borrow().is_cancelled() {
                            dialog.set_stage(InstallDialogStage::Inspecting { message });
                        }
                    }
                    InspectWorkerEvent::Finished(boxed) => {
                        match *boxed {
                            Ok(staged) => {
                                if cancel_token.borrow().is_cancelled() {
                                    let _ = remove_any_path(&staged.staging_dir);
                                } else {
                                    *active_session.borrow_mut() = Some(ActiveInstallSession {
                                        staging_dir: staged.staging_dir,
                                        existing_manifest: staged.existing_manifest,
                                    });
                                    dialog.apply_inspection_draft(&staged.draft);
                                }
                            }
                            Err(LooseleafError::Cancelled) => {}
                            Err(error) => {
                                if !cancel_token.borrow().is_cancelled() {
                                    dialog.set_stage(InstallDialogStage::Error {
                                        title: "Cannot Open Selected Item".to_owned(),
                                        detail: error.to_string(),
                                    });
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    ));
}

fn spawn_install_worker(
    window: &LooseleafWindow,
    dialog: &LooseleafInstallDialog,
    paths: &LooseleafPaths,
    request: InstallRequest,
    session: ActiveInstallSession,
    install_cancel: &CancelToken,
) {
    dialog.set_stage(InstallDialogStage::Installing {
        message: "Preparing installation…".to_owned(),
        fraction: Some(0.05),
    });

    let (install_tx, install_rx) = async_channel::unbounded::<InstallWorkerEvent>();
    let worker_paths = paths.clone();
    let worker_cancel = install_cancel.clone();

    std::thread::spawn(move || {
        let result = execute_install(
            &worker_paths,
            &request,
            &session.staging_dir,
            session.existing_manifest.as_ref(),
            &worker_cancel,
            &|progress| {
                let _ = install_tx.send_blocking(InstallWorkerEvent::Progress(progress));
            },
        );
        let _ = install_tx.send_blocking(InstallWorkerEvent::Finished(result));
    });

    glib::spawn_future_local(glib::clone!(
        #[weak]
        window,
        #[weak]
        dialog,
        async move {
            while let Ok(event) = install_rx.recv().await {
                match event {
                    InstallWorkerEvent::Progress(progress) => {
                        dialog.set_stage(InstallDialogStage::Installing {
                            message: progress.message,
                            fraction: progress.fraction,
                        });
                    }
                    InstallWorkerEvent::Finished(Ok(outcome)) => {
                        dialog.mark_submitted();
                        dialog.close();

                        let verb = if outcome.was_update {
                            "Updated"
                        } else {
                            "Installed"
                        };
                        let toast = match outcome.warning {
                            Some(warn) => format!("{verb} {} ({warn})", outcome.app_name),
                            None => format!("{verb} {}", outcome.app_name),
                        };
                        window.show_toast(&toast);
                        break;
                    }
                    InstallWorkerEvent::Finished(Err(LooseleafError::Cancelled)) => break,
                    InstallWorkerEvent::Finished(Err(error)) => {
                        dialog.set_stage(InstallDialogStage::Error {
                            title: "Installation Failed".to_owned(),
                            detail: error.to_string(),
                        });
                        break;
                    }
                }
            }
        }
    ));
}

fn build_pattern_filter(name: &str, groups: &[&[&str]]) -> gtk4::FileFilter {
    let filter = gtk4::FileFilter::new();
    filter.set_name(Some(name));
    for patterns in groups {
        for pattern in *patterns {
            filter.add_pattern(pattern);
        }
    }
    filter
}
