use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk4::{gdk, gio, glib, subclass::prelude::*};
use libadwaita as adw;

use crate::LooseleafError;
use crate::app_service::apparmor::{
    InstalledAppAppArmorSummary, apply_apparmor_profile_for_installed_app,
    inspect_installed_app_apparmor, launch_installed_app,
    remove_apparmor_profile_for_installed_app,
};
use crate::app_service::inspect::{StagedInspection, inspect_package};
use crate::app_service::install::{InstallOutcome, InstallProgress, execute_install};
use crate::core::apparmor::{AppArmorManagedState, AppArmorTargetResolution};
use crate::core::heuristics::path_display_name;
use crate::core::types::{AppManifest, ManifestPackageKind};
use crate::extract::CancelToken;
use crate::platform::cli::ensure_cli_target_available;
use crate::platform::desktop::resolve_managed_icon_path;
use crate::platform::fs_ops::remove_any_path;
use crate::platform::paths::LooseleafPaths;
use crate::platform::store::load_all_manifests;
use crate::ui::install_model::{InstallDialogStage, InstallRequest, format_byte_size};
use crate::ui::{
    LibraryViewState, LooseleafInstallDialog, present_apparmor_preview_dialog,
    update_apparmor_preview_label,
};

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
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::CompositeTemplate;
    use gtk4::{glib, prelude::*, subclass::prelude::*};
    use libadwaita as adw;

    use crate::core::types::AppManifest;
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
        pub search_entry: TemplateChild<gtk4::SearchEntry>,
        #[template_child]
        pub content_stack: TemplateChild<gtk4::Stack>,
        #[template_child]
        pub library_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub library_list_box: TemplateChild<gtk4::ListBox>,
        #[template_child]
        pub search_empty_page: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub inspector_title: TemplateChild<adw::WindowTitle>,
        #[template_child]
        pub inspector_close_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_icon: TemplateChild<gtk4::Image>,
        #[template_child]
        pub inspector_name: TemplateChild<gtk4::Label>,
        #[template_child]
        pub inspector_meta: TemplateChild<gtk4::Label>,
        #[template_child]
        pub inspector_launch_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_exec_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub inspector_cli_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub inspector_apparmor_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub inspector_apparmor_status_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub inspector_apparmor_preview_expander: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub inspector_apparmor_expand_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_apparmor_copy_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_apparmor_preview_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub inspector_apparmor_actions_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub inspector_apparmor_spinner: TemplateChild<adw::Spinner>,
        #[template_child]
        pub inspector_apparmor_apply_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_apparmor_remove_button: TemplateChild<gtk4::Button>,

        pub manifests: RefCell<Vec<AppManifest>>,
        pub selected_app_id: RefCell<Option<String>>,
        pub apparmor_busy: Cell<bool>,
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
            window.connect_library_signals();
            window.setup_drop_target();
            window.apply_view_state(LibraryViewState::Empty);
            window.reload_library();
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
        self.imp()
            .toast_overlay
            .add_toast(adw::Toast::builder().title(title).use_markup(false).build());
    }

    /// Reloads installed application manifests from disk and refreshes the library and inspector.
    pub fn reload_library(&self) {
        let Ok(paths) = LooseleafPaths::from_xdg() else {
            self.imp().manifests.borrow_mut().clear();
            self.apply_view_state(LibraryViewState::Empty);
            self.imp().split_view.set_show_sidebar(false);
            return;
        };

        let manifests = load_all_manifests(&paths);
        let is_empty = manifests.is_empty();
        *self.imp().manifests.borrow_mut() = manifests;

        if is_empty {
            self.apply_view_state(LibraryViewState::Empty);
            self.imp().split_view.set_show_sidebar(false);
            *self.imp().selected_app_id.borrow_mut() = None;
            return;
        }

        self.apply_view_state(LibraryViewState::Populated);
        self.rebuild_library_rows(&paths);

        let selected_id = self.imp().selected_app_id.borrow().clone();
        if let Some(app_id) = selected_id {
            self.refresh_inspector_for_app(&paths, &app_id);
        }
    }

    fn connect_library_signals(&self) {
        let imp = self.imp();

        imp.search_entry.connect_search_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Ok(paths) = LooseleafPaths::from_xdg() {
                    window.rebuild_library_rows(&paths);
                }
            }
        ));

        imp.inspector_close_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.imp().split_view.set_show_sidebar(false);
                *window.imp().selected_app_id.borrow_mut() = None;
            }
        ));

        imp.inspector_launch_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.launch_selected_app();
            }
        ));

        imp.inspector_apparmor_expand_button
            .connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    let imp = window.imp();
                    let text = imp.inspector_apparmor_preview_label.text();
                    if !text.is_empty() {
                        let path = imp
                            .inspector_apparmor_preview_expander
                            .subtitle()
                            .to_string();
                        present_apparmor_preview_dialog(&window, &path, &text);
                    }
                }
            ));

        imp.inspector_apparmor_copy_button
            .connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    let text = window.imp().inspector_apparmor_preview_label.text();
                    if !text.is_empty() {
                        window.clipboard().set_text(&text);
                        window.show_toast("Copied AppArmor profile to clipboard");
                    }
                }
            ));

        imp.inspector_apparmor_apply_button
            .connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    window.trigger_selected_apparmor_apply();
                }
            ));

        imp.inspector_apparmor_remove_button
            .connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    window.confirm_selected_apparmor_remove();
                }
            ));
    }

    fn rebuild_library_rows(&self, paths: &LooseleafPaths) {
        let imp = self.imp();
        imp.library_list_box.remove_all();

        let query = imp.search_entry.text().trim().to_ascii_lowercase();
        let manifests = imp.manifests.borrow().clone();
        let total_count = manifests.len();

        let filtered: Vec<AppManifest> = manifests
            .into_iter()
            .filter(|manifest| {
                query.is_empty()
                    || manifest.name.to_ascii_lowercase().contains(&query)
                    || manifest.app_id.to_ascii_lowercase().contains(&query)
                    || manifest
                        .desktop
                        .cli_symlink_name
                        .as_deref()
                        .is_some_and(|cmd| cmd.to_ascii_lowercase().contains(&query))
            })
            .collect();

        imp.library_group
            .set_title(&format!("Installed Applications ({total_count})"));
        imp.library_group.set_visible(!filtered.is_empty());
        imp.search_empty_page.set_visible(filtered.is_empty());

        for manifest in filtered {
            let row = self.create_library_row(paths, &manifest);
            imp.library_list_box.append(&row);
        }
    }

    fn create_library_row(&self, paths: &LooseleafPaths, manifest: &AppManifest) -> adw::ActionRow {
        let mut subtitle = format!(
            "{} · {}",
            package_kind_label(manifest.package_kind),
            format_byte_size(manifest.size_bytes)
        );
        if manifest.apparmor.is_some() {
            subtitle.push_str(" · AppArmor");
        }

        let row = adw::ActionRow::builder()
            .title(&manifest.name)
            .subtitle(&subtitle)
            .use_markup(false)
            .activatable(true)
            .build();

        let icon = gtk4::Image::builder().pixel_size(32).build();
        apply_manifest_icon(&icon, paths, manifest);
        row.add_prefix(&icon);

        let launch_button = gtk4::Button::builder()
            .label("Launch")
            .valign(gtk4::Align::Center)
            .css_classes(["flat"])
            .build();
        let launch_manifest = manifest.clone();
        let launch_paths = paths.clone();
        launch_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Err(err) = launch_installed_app(&launch_paths, &launch_manifest) {
                    window.show_toast(&err.to_string());
                }
            }
        ));
        row.add_suffix(&launch_button);

        let chevron = gtk4::Image::builder()
            .icon_name("go-next-symbolic")
            .valign(gtk4::Align::Center)
            .css_classes(["dim-label"])
            .build();
        row.add_suffix(&chevron);

        let app_id = manifest.app_id.clone();
        row.connect_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.select_app(&app_id);
            }
        ));

        row
    }

    fn select_app(&self, app_id: &str) {
        let Ok(paths) = LooseleafPaths::from_xdg() else {
            return;
        };

        let currently_open = self.imp().split_view.shows_sidebar()
            && self.imp().selected_app_id.borrow().as_deref() == Some(app_id);
        if currently_open {
            self.imp().split_view.set_show_sidebar(false);
            *self.imp().selected_app_id.borrow_mut() = None;
            return;
        }

        *self.imp().selected_app_id.borrow_mut() = Some(app_id.to_owned());
        self.refresh_inspector_for_app(&paths, app_id);
    }

    fn selected_manifest(&self) -> Option<AppManifest> {
        let selected_id = self.imp().selected_app_id.borrow().clone()?;
        self.imp()
            .manifests
            .borrow()
            .iter()
            .find(|manifest| manifest.app_id == selected_id)
            .cloned()
    }

    fn refresh_inspector_for_app(&self, paths: &LooseleafPaths, app_id: &str) {
        let imp = self.imp();
        let maybe_manifest = imp
            .manifests
            .borrow()
            .iter()
            .find(|manifest| manifest.app_id == app_id)
            .cloned();

        let Some(manifest) = maybe_manifest else {
            imp.split_view.set_show_sidebar(false);
            *imp.selected_app_id.borrow_mut() = None;
            return;
        };

        imp.inspector_title.set_title(&manifest.name);
        imp.inspector_name.set_text(&manifest.name);
        imp.inspector_meta.set_text(&format!(
            "{} · {}",
            package_kind_label(manifest.package_kind),
            format_byte_size(manifest.size_bytes)
        ));
        apply_manifest_icon(&imp.inspector_icon, paths, &manifest);

        imp.inspector_exec_row
            .set_subtitle(&manifest.launch.executable_relpath);
        match &manifest.desktop.cli_symlink_name {
            Some(cmd) if !cmd.is_empty() => {
                imp.inspector_cli_row.set_visible(true);
                imp.inspector_cli_row.set_subtitle(cmd);
            }
            _ => {
                imp.inspector_cli_row.set_visible(false);
            }
        }

        let summary = inspect_installed_app_apparmor(paths, &manifest);
        self.apply_inspector_apparmor_summary(&summary);
        imp.split_view.set_show_sidebar(true);
    }

    fn apply_inspector_apparmor_summary(&self, summary: &InstalledAppAppArmorSummary) {
        let imp = self.imp();
        if summary.host_abi.is_none() {
            imp.inspector_apparmor_group.set_visible(false);
            return;
        }

        imp.inspector_apparmor_group.set_visible(true);
        let profile_display = summary.profile_path.to_string_lossy().into_owned();
        imp.inspector_apparmor_preview_expander
            .set_subtitle(&profile_display);

        update_apparmor_preview_label(
            &imp.inspector_apparmor_preview_label,
            &imp.inspector_apparmor_copy_button,
            &imp.inspector_apparmor_expand_button,
            summary.preview_text.as_deref().map_err(String::as_str),
        );

        let busy = imp.apparmor_busy.get();
        imp.inspector_apparmor_spinner.set_visible(busy);

        let can_target = matches!(
            summary.target_resolution,
            AppArmorTargetResolution::Executable { .. }
        );
        match &summary.state {
            AppArmorManagedState::NotInstalled => {
                let status = if summary.detected_chromium_sandbox {
                    "Not Installed (Chromium Sandbox Detected)"
                } else {
                    "Not Installed"
                };
                imp.inspector_apparmor_status_row.set_subtitle(status);
                imp.inspector_apparmor_apply_button
                    .set_label("Add Profile…");
                imp.inspector_apparmor_apply_button.set_visible(true);
                imp.inspector_apparmor_apply_button
                    .set_sensitive(!busy && can_target);
                imp.inspector_apparmor_remove_button.set_visible(false);
            }
            AppArmorManagedState::InstalledCurrent => {
                imp.inspector_apparmor_status_row
                    .set_subtitle("Active (Current Executable)");
                imp.inspector_apparmor_apply_button.set_visible(false);
                imp.inspector_apparmor_remove_button.set_visible(true);
                imp.inspector_apparmor_remove_button.set_sensitive(!busy);
            }
            AppArmorManagedState::InstalledStale { .. } => {
                imp.inspector_apparmor_status_row
                    .set_subtitle("Needs Update (Points to Older Executable)");
                imp.inspector_apparmor_apply_button
                    .set_label("Update Profile…");
                imp.inspector_apparmor_apply_button.set_visible(true);
                imp.inspector_apparmor_apply_button
                    .set_sensitive(!busy && can_target);
                imp.inspector_apparmor_remove_button.set_visible(true);
                imp.inspector_apparmor_remove_button.set_sensitive(!busy);
            }
            AppArmorManagedState::UnownedConflict => {
                imp.inspector_apparmor_status_row
                    .set_subtitle("Conflict (File Not Managed by Looseleaf)");
                imp.inspector_apparmor_apply_button.set_visible(false);
                imp.inspector_apparmor_remove_button.set_visible(false);
            }
        }
    }

    fn launch_selected_app(&self) {
        let Some(manifest) = self.selected_manifest() else {
            return;
        };
        let Ok(paths) = LooseleafPaths::from_xdg() else {
            return;
        };
        if let Err(err) = launch_installed_app(&paths, &manifest) {
            self.show_toast(&err.to_string());
        }
    }

    fn set_apparmor_busy(&self, busy: bool) {
        let imp = self.imp();
        imp.apparmor_busy.set(busy);
        imp.inspector_apparmor_spinner.set_visible(busy);
        if busy {
            imp.inspector_apparmor_apply_button.set_sensitive(false);
            imp.inspector_apparmor_remove_button.set_sensitive(false);
        } else if let (Ok(paths), Some(app_id)) = (
            LooseleafPaths::from_xdg(),
            imp.selected_app_id.borrow().clone(),
        ) {
            self.refresh_inspector_for_app(&paths, &app_id);
        }
    }

    fn trigger_selected_apparmor_apply(&self) {
        if self.imp().apparmor_busy.get() {
            return;
        }
        let Some(manifest) = self.selected_manifest() else {
            return;
        };
        let Ok(paths) = LooseleafPaths::from_xdg() else {
            return;
        };

        self.set_apparmor_busy(true);
        let (tx, rx) = async_channel::unbounded::<Result<AppManifest, LooseleafError>>();

        std::thread::spawn(move || {
            let result = apply_apparmor_profile_for_installed_app(&paths, &manifest);
            let _ = tx.send_blocking(result);
        });

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                if let Ok(result) = rx.recv().await {
                    window.set_apparmor_busy(false);
                    match result {
                        Ok(updated) => {
                            window.show_toast(&format!(
                                "AppArmor profile active for {}",
                                updated.name
                            ));
                            window.reload_library();
                        }
                        Err(LooseleafError::Cancelled) => {
                            window.show_toast("Administrator authentication cancelled");
                        }
                        Err(err) => {
                            window.show_toast(&err.to_string());
                        }
                    }
                }
            }
        ));
    }

    fn confirm_selected_apparmor_remove(&self) {
        if self.imp().apparmor_busy.get() {
            return;
        }
        let Some(manifest) = self.selected_manifest() else {
            return;
        };
        let Ok(paths) = LooseleafPaths::from_xdg() else {
            return;
        };

        let summary = inspect_installed_app_apparmor(&paths, &manifest);
        let dialog = adw::AlertDialog::builder()
            .heading("Remove AppArmor Profile?")
            .body(format!(
                "This will ask for administrator authentication to unload and delete {}.",
                summary.profile_path.display()
            ))
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("remove", "Remove Profile")]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, response| {
                    if response == "remove" {
                        window.trigger_selected_apparmor_remove(manifest.clone(), paths.clone());
                    }
                }
            ),
        );
        dialog.present(Some(self));
    }

    fn trigger_selected_apparmor_remove(&self, manifest: AppManifest, paths: LooseleafPaths) {
        if self.imp().apparmor_busy.get() {
            return;
        }

        self.set_apparmor_busy(true);
        let (tx, rx) = async_channel::unbounded::<Result<AppManifest, LooseleafError>>();

        std::thread::spawn(move || {
            let result = remove_apparmor_profile_for_installed_app(&paths, &manifest);
            let _ = tx.send_blocking(result);
        });

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                if let Ok(result) = rx.recv().await {
                    window.set_apparmor_busy(false);
                    match result {
                        Ok(updated) => {
                            window.show_toast(&format!(
                                "Removed AppArmor profile for {}",
                                updated.name
                            ));
                            window.reload_library();
                        }
                        Err(LooseleafError::Cancelled) => {
                            window.show_toast("Administrator authentication cancelled");
                        }
                        Err(err) => {
                            window.show_toast(&err.to_string());
                        }
                    }
                }
            }
        ));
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
                        window.reload_library();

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

const fn package_kind_label(kind: ManifestPackageKind) -> &'static str {
    match kind {
        ManifestPackageKind::AppImage => "AppImage",
        ManifestPackageKind::AppImageUnpacked => "AppImage (Unpacked)",
        ManifestPackageKind::Directory => "Directory",
        ManifestPackageKind::Binary => "Executable",
    }
}

fn apply_manifest_icon(image: &gtk4::Image, paths: &LooseleafPaths, manifest: &AppManifest) {
    if let Some(icon_name) = &manifest.desktop.icon_file_name
        && let Some(canon_icon) = resolve_managed_icon_path(paths, icon_name)
        && let Ok(texture) = gdk::Texture::from_file(&gio::File::for_path(&canon_icon))
    {
        image.set_paintable(Some(&texture));
        return;
    }
    image.set_icon_name(Some("application-x-executable-symbolic"));
}
