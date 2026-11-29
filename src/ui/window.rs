use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk4::{gdk, gio, glib, subclass::prelude::*};
use libadwaita as adw;

use crate::LooseleafError;
use crate::app_service::apparmor::{
    InstalledAppAppArmorSummary, apply_apparmor_profile_for_installed_app,
    inspect_installed_app_apparmor, remove_apparmor_profile_for_installed_app,
};
use crate::app_service::edit::{execute_edit, inspect_installed_app_for_edit};
use crate::app_service::inspect::{
    inspect_package_for_update_with_defaults, inspect_package_with_defaults,
};
use crate::app_service::install::execute_install;
use crate::app_service::launch::{LaunchOutcome, launch_installed_app};
use crate::app_service::uninstall::{UninstallPlan, build_uninstall_plan, execute_uninstall};
use crate::core::apparmor::{AppArmorManagedState, AppArmorTargetResolution};
use crate::core::heuristics::path_display_name;
use crate::core::preferences::{InstallDefaults, UserPreferences, format_display_path};
use crate::core::types::{AppId, AppManifest};
use crate::extract::CancelToken;
use crate::platform::cli::ensure_cli_target_available;
use crate::platform::desktop::resolve_managed_icon_path;
use crate::platform::fs_ops::remove_any_path;
use crate::platform::paths::LooseleafPaths;
use crate::platform::preferences::{load_preferences_or_default, save_preferences};
use crate::platform::store::load_all_manifests;
use crate::ui::about_dialog;
use crate::ui::application::apply_color_scheme;
use crate::ui::install_model::{
    DialogSubmitRequest, EditAppRequest, InstallDialogStage, InstallRequest, format_byte_size,
    manifest_package_kind_label,
};
use crate::ui::preferences_dialog::StorageUsageCounts;
use crate::ui::{
    LibraryViewState, LooseleafInstallDialog, LooseleafPreferencesDialog, WorkerEvent,
    build_file_filter, connect_apparmor_preview_buttons, on_clicked, present_launch_failure_dialog,
    set_image_from_path_or_fallback, show_toast, spawn_oneshot, spawn_worker,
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

struct ActiveInstallSession {
    staging_dir: PathBuf,
    existing_manifest: Option<AppManifest>,
}

struct ActiveEditSession {
    staging_dir: PathBuf,
    existing_manifest: AppManifest,
}

struct UpdateChooserTarget {
    app_id: String,
    app_name: String,
}

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::CompositeTemplate;
    use gtk4::{glib, prelude::*, subclass::prelude::*};
    use libadwaita as adw;

    use crate::core::preferences::UserPreferences;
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
        pub inspector_edit_button: TemplateChild<gtk4::Button>,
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
        pub inspector_update_split_button: TemplateChild<adw::SplitButton>,
        #[template_child]
        pub inspector_open_folder_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub inspector_uninstall_spinner: TemplateChild<adw::Spinner>,
        #[template_child]
        pub inspector_uninstall_button: TemplateChild<gtk4::Button>,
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
        pub preferences: RefCell<UserPreferences>,
        pub selected_app_id: RefCell<Option<String>>,
        pub uninstalling_app_id: RefCell<Option<String>>,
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
            window.load_initial_preferences();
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
        show_toast(&self.imp().toast_overlay, title);
    }

    /// Presents the Preferences dialog backed by `$XDG_CONFIG_HOME/looseleaf/config.toml`.
    pub fn present_preferences_dialog(&self) {
        let initial_preferences = self.imp().preferences.borrow().clone();
        let dialog = LooseleafPreferencesDialog::new(
            initial_preferences,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                Err("Main window is no longer available.".to_owned()),
                move |updated| window.apply_updated_preferences(updated)
            ),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                StorageUsageCounts {
                    installed_app_count: 0,
                    cli_command_count: 0,
                },
                move || window.current_storage_usage_counts()
            ),
        );
        dialog.present(Some(self));
    }

    /// Presents the About Looseleaf dialog with version, license, and debug information.
    pub fn present_about_dialog(&self) {
        let resolved = self.resolved_paths().ok();
        let installed_app_count = self.imp().manifests.borrow().len();
        about_dialog::present_about_dialog(self, resolved.as_ref(), installed_app_count);
    }

    fn load_initial_preferences(&self) {
        let (prefs, warning) = load_preferences_or_default();
        apply_color_scheme(prefs.color_scheme);
        *self.imp().preferences.borrow_mut() = prefs;
        if let Some(message) = warning {
            self.show_toast(&message);
        }
    }

    fn resolved_paths(&self) -> Result<LooseleafPaths, LooseleafError> {
        LooseleafPaths::from_xdg_with_preferences(&self.imp().preferences.borrow())
    }

    fn current_storage_usage_counts(&self) -> StorageUsageCounts {
        let manifests = self.imp().manifests.borrow();
        let cli_command_count = manifests
            .iter()
            .filter(|manifest| {
                manifest
                    .desktop
                    .cli_symlink_name
                    .as_deref()
                    .is_some_and(|cmd| !cmd.is_empty())
            })
            .count();

        StorageUsageCounts {
            installed_app_count: manifests.len(),
            cli_command_count,
        }
    }

    fn apply_updated_preferences(&self, updated: &UserPreferences) -> Result<(), String> {
        let previous = self.imp().preferences.borrow().clone();
        save_preferences(updated).map_err(|err| err.to_string())?;
        *self.imp().preferences.borrow_mut() = updated.clone();
        apply_color_scheme(updated.color_scheme);

        let data_dir_changed = previous.storage.data_dir != updated.storage.data_dir;
        let cli_dir_changed = previous.storage.cli_bin_dir != updated.storage.cli_bin_dir;

        if data_dir_changed {
            self.close_inspector();
            self.reload_library();
        } else if cli_dir_changed {
            self.reload_library();
        }

        Ok(())
    }

    /// Reloads installed application manifests from disk and refreshes the library and inspector.
    pub fn reload_library(&self) {
        let Ok(paths) = self.resolved_paths() else {
            self.imp().manifests.borrow_mut().clear();
            self.apply_view_state(LibraryViewState::Empty);
            self.close_inspector();
            return;
        };

        let manifests = load_all_manifests(&paths);
        let is_empty = manifests.is_empty();
        *self.imp().manifests.borrow_mut() = manifests;

        if is_empty {
            self.apply_view_state(LibraryViewState::Empty);
            self.close_inspector();
            return;
        }

        self.apply_view_state(LibraryViewState::Populated);
        self.rebuild_library_rows(&paths);

        let selected_id = self.imp().selected_app_id.borrow().clone();
        if let Some(app_id) = selected_id {
            self.refresh_inspector_for_app(&paths, &app_id);
        }
    }

    fn close_inspector(&self) {
        self.imp().split_view.set_show_sidebar(false);
        *self.imp().selected_app_id.borrow_mut() = None;
    }

    fn find_manifest(&self, app_id: &str) -> Option<AppManifest> {
        self.imp()
            .manifests
            .borrow()
            .iter()
            .find(|manifest| manifest.app_id == app_id)
            .cloned()
    }

    fn selected_app_context(&self) -> Option<(LooseleafPaths, AppManifest)> {
        let selected_id = self.imp().selected_app_id.borrow().clone()?;
        let manifest = self.find_manifest(&selected_id)?;
        let paths = self.resolved_paths().ok()?;
        Some((paths, manifest))
    }

    fn connect_library_signals(&self) {
        let imp = self.imp();

        imp.search_entry.connect_search_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Ok(paths) = window.resolved_paths() {
                    window.rebuild_library_rows(&paths);
                }
            }
        ));

        on_clicked(
            &imp.inspector_edit_button,
            self,
            Self::open_edit_dialog_for_selected_app,
        );
        on_clicked(&imp.inspector_close_button, self, Self::close_inspector);
        on_clicked(
            &imp.inspector_launch_button,
            self,
            Self::launch_selected_app,
        );
        on_clicked(
            &imp.inspector_open_folder_button,
            self,
            Self::open_selected_app_folder,
        );
        on_clicked(
            &imp.inspector_uninstall_button,
            self,
            Self::confirm_uninstall_selected_app,
        );
        on_clicked(
            &imp.inspector_apparmor_apply_button,
            self,
            Self::trigger_selected_apparmor_apply,
        );
        on_clicked(
            &imp.inspector_apparmor_remove_button,
            self,
            Self::confirm_selected_apparmor_remove,
        );
        connect_apparmor_preview_buttons(
            self,
            &imp.inspector_apparmor_preview_expander,
            &imp.inspector_apparmor_preview_label,
            &imp.inspector_apparmor_expand_button,
            &imp.inspector_apparmor_copy_button,
            Some(&imp.toast_overlay),
        );
    }

    fn rebuild_library_rows(&self, paths: &LooseleafPaths) {
        let imp = self.imp();
        imp.library_list_box.remove_all();

        let query = imp.search_entry.text().trim().to_ascii_lowercase();
        let manifests = imp.manifests.borrow();
        let total_count = manifests.len();

        let filtered: Vec<&AppManifest> = manifests
            .iter()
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
            let row = self.create_library_row(paths, manifest);
            imp.library_list_box.append(&row);
        }
    }

    fn create_library_row(&self, paths: &LooseleafPaths, manifest: &AppManifest) -> adw::ActionRow {
        let mut subtitle = format_app_meta(manifest);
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
        on_clicked(&launch_button, self, move |window| {
            window.trigger_app_launch(launch_paths.clone(), launch_manifest.clone());
        });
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
        let Ok(paths) = self.resolved_paths() else {
            return;
        };

        let currently_open = self.imp().split_view.shows_sidebar()
            && self.imp().selected_app_id.borrow().as_deref() == Some(app_id);
        if currently_open {
            self.close_inspector();
            return;
        }

        *self.imp().selected_app_id.borrow_mut() = Some(app_id.to_owned());
        self.refresh_inspector_for_app(&paths, app_id);
    }

    fn refresh_inspector_for_app(&self, paths: &LooseleafPaths, app_id: &str) {
        let Some(manifest) = self.find_manifest(app_id) else {
            self.close_inspector();
            return;
        };

        let imp = self.imp();
        imp.inspector_title.set_title(&manifest.name);
        imp.inspector_name.set_text(&manifest.name);
        imp.inspector_meta.set_text(&format_app_meta(&manifest));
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
        self.sync_inspector_action_sensitivity();
        imp.split_view.set_show_sidebar(true);
    }

    fn is_selected_app_uninstalling(&self) -> bool {
        let selected_id = self.imp().selected_app_id.borrow().clone();
        selected_id.is_some() && *self.imp().uninstalling_app_id.borrow() == selected_id
    }

    fn is_selected_app_mutation_busy(&self) -> bool {
        self.imp().apparmor_busy.get() || self.is_selected_app_uninstalling()
    }

    fn sync_inspector_action_sensitivity(&self) {
        let imp = self.imp();
        let uninstalling_selected = self.is_selected_app_uninstalling();
        let mutation_busy = imp.apparmor_busy.get() || uninstalling_selected;

        imp.inspector_launch_button
            .set_sensitive(!uninstalling_selected);
        imp.inspector_open_folder_button
            .set_sensitive(!uninstalling_selected);
        imp.inspector_edit_button.set_sensitive(!mutation_busy);
        imp.inspector_update_split_button
            .set_sensitive(!mutation_busy);
        imp.inspector_uninstall_button.set_sensitive(!mutation_busy);
        imp.inspector_uninstall_spinner
            .set_visible(uninstalling_selected);

        if uninstalling_selected {
            imp.inspector_apparmor_apply_button.set_sensitive(false);
            imp.inspector_apparmor_remove_button.set_sensitive(false);
        }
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

        let busy = imp.apparmor_busy.get() || self.is_selected_app_uninstalling();
        imp.inspector_apparmor_spinner
            .set_visible(imp.apparmor_busy.get());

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
        if self.is_selected_app_uninstalling() {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
            return;
        };
        self.trigger_app_launch(paths, manifest);
    }

    fn trigger_app_launch(&self, paths: LooseleafPaths, manifest: AppManifest) {
        let weak = self.downgrade();
        spawn_oneshot(
            move || launch_installed_app(&paths, &manifest),
            move |result| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(LaunchOutcome::Running) => {}
                    Ok(LaunchOutcome::FailedEarly(report)) => {
                        present_launch_failure_dialog(&window, &report);
                    }
                    Err(err) => window.show_toast(&err.to_string()),
                }
            },
        );
    }

    fn open_selected_app_folder(&self) {
        if self.is_selected_app_uninstalling() {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
            return;
        };
        let Ok(app_id) = AppId::parse(&manifest.app_id) else {
            self.show_toast("Application folder could not be resolved.");
            return;
        };
        let app_dir = paths.app_dir(&app_id);
        if !app_dir.is_dir() {
            self.show_toast("Application folder could not be found.");
            self.reload_library();
            return;
        }

        let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(&app_dir)));
        launcher.launch(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| {
                    if let Err(error) = result
                        && !error.matches(gtk4::DialogError::Dismissed)
                    {
                        window.show_toast(&format!("Could not open folder: {error}"));
                    }
                }
            ),
        );
    }

    fn confirm_uninstall_selected_app(&self) {
        if self.is_selected_app_mutation_busy() || self.imp().uninstalling_app_id.borrow().is_some()
        {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
            return;
        };

        let plan = match build_uninstall_plan(&paths, &manifest) {
            Ok(plan) => plan,
            Err(err) => {
                self.show_toast(&err.to_string());
                return;
            }
        };

        let dialog = build_uninstall_alert_dialog(&plan);
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, response| {
                    if response == "uninstall"
                        && !window.is_selected_app_mutation_busy()
                        && window.imp().uninstalling_app_id.borrow().is_none()
                    {
                        window.run_uninstall_task(paths.clone(), plan.clone());
                    }
                }
            ),
        );
        dialog.present(Some(self));
    }

    fn run_uninstall_task(&self, paths: LooseleafPaths, plan: UninstallPlan) {
        let app_id = plan.app_id.as_str().to_owned();
        let app_name = plan.app_name.clone();
        *self.imp().uninstalling_app_id.borrow_mut() = Some(app_id.clone());
        self.sync_inspector_action_sensitivity();

        let window_weak = self.downgrade();
        spawn_oneshot(
            move || execute_uninstall(&paths, &plan),
            move |result| {
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                *window.imp().uninstalling_app_id.borrow_mut() = None;

                match result {
                    Ok(()) => {
                        let still_selected = window.imp().selected_app_id.borrow().as_deref()
                            == Some(app_id.as_str());
                        if still_selected {
                            window.close_inspector();
                        }
                        window.reload_library();
                        window.show_toast(&format!("Uninstalled {app_name}"));
                    }
                    Err(LooseleafError::Cancelled) => {
                        if let (Ok(reload_paths), Some(selected_id)) = (
                            window.resolved_paths(),
                            window.imp().selected_app_id.borrow().clone(),
                        ) {
                            window.refresh_inspector_for_app(&reload_paths, &selected_id);
                        } else {
                            window.sync_inspector_action_sensitivity();
                        }
                        window.show_toast("Administrator authentication cancelled");
                    }
                    Err(err) => {
                        window.reload_library();
                        window.show_toast(&err.to_string());
                    }
                }
            },
        );
    }

    fn set_apparmor_busy(&self, busy: bool) {
        let imp = self.imp();
        imp.apparmor_busy.set(busy);
        imp.inspector_apparmor_spinner.set_visible(busy);
        if busy {
            imp.inspector_apparmor_apply_button.set_sensitive(false);
            imp.inspector_apparmor_remove_button.set_sensitive(false);
            self.sync_inspector_action_sensitivity();
        } else if let (Ok(paths), Some(app_id)) =
            (self.resolved_paths(), imp.selected_app_id.borrow().clone())
        {
            self.refresh_inspector_for_app(&paths, &app_id);
        } else {
            self.sync_inspector_action_sensitivity();
        }
    }

    fn trigger_selected_apparmor_apply(&self) {
        if self.is_selected_app_mutation_busy() {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
            return;
        };

        self.run_apparmor_task(
            paths,
            manifest,
            "AppArmor profile active for",
            apply_apparmor_profile_for_installed_app,
        );
    }

    fn confirm_selected_apparmor_remove(&self) {
        if self.is_selected_app_mutation_busy() {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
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
                    if response == "remove" && !window.is_selected_app_mutation_busy() {
                        window.run_apparmor_task(
                            paths.clone(),
                            manifest.clone(),
                            "Removed AppArmor profile for",
                            remove_apparmor_profile_for_installed_app,
                        );
                    }
                }
            ),
        );
        dialog.present(Some(self));
    }

    fn run_apparmor_task(
        &self,
        paths: LooseleafPaths,
        manifest: AppManifest,
        success_prefix: &'static str,
        op: fn(&LooseleafPaths, &AppManifest) -> Result<AppManifest, LooseleafError>,
    ) {
        self.set_apparmor_busy(true);
        let window_weak = self.downgrade();
        spawn_oneshot(
            move || op(&paths, &manifest),
            move |result| {
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                window.set_apparmor_busy(false);
                match result {
                    Ok(updated) => {
                        window.show_toast(&format!("{success_prefix} {}", updated.name));
                        window.reload_library();
                    }
                    Err(LooseleafError::Cancelled) => {
                        window.show_toast("Administrator authentication cancelled");
                    }
                    Err(err) => {
                        window.show_toast(&err.to_string());
                    }
                }
            },
        );
    }

    /// Opens the installation sheet initialized from `path` using background inspection and install.
    pub fn open_install_dialog_for_path(&self, path: PathBuf) {
        self.open_install_dialog_for_path_with_target(path, None);
    }

    fn open_install_dialog_for_path_with_target(
        &self,
        path: PathBuf,
        explicit_update_app_id: Option<String>,
    ) {
        let source_label = path_display_name(&path);

        let paths = match self.resolved_paths() {
            Ok(resolved) => resolved,
            Err(error) => {
                let error_dialog =
                    LooseleafInstallDialog::new_error("Storage Unavailable", &error.to_string());
                error_dialog.present(Some(self));
                return;
            }
        };

        let install_defaults = self.imp().preferences.borrow().install_defaults.clone();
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

        spawn_inspect_worker(
            &dialog,
            &paths,
            path,
            explicit_update_app_id,
            install_defaults,
            &cancel_token,
            &active_session,
        );

        dialog.connect_submit(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            dialog,
            #[strong]
            cancel_token,
            #[strong]
            active_session,
            move |submission| {
                let DialogSubmitRequest::Install(request) = submission else {
                    return;
                };
                let Some(session) = active_session.borrow_mut().take() else {
                    dialog.set_stage(InstallDialogStage::Error {
                        title: "Installation Failed".to_owned(),
                        detail: "Staged package session is no longer available.".to_owned(),
                    });
                    return;
                };

                let install_cancel = CancelToken::new();
                *cancel_token.borrow_mut() = install_cancel.clone();
                spawn_install_worker(&window, &dialog, &paths, *request, session, &install_cancel);
            }
        ));

        dialog.present(Some(self));
    }

    fn open_edit_dialog_for_selected_app(&self) {
        if self.is_selected_app_mutation_busy() {
            return;
        }
        let Some((paths, manifest)) = self.selected_app_context() else {
            return;
        };

        let dialog = LooseleafInstallDialog::new_inspecting_edit(&manifest.name);
        let cancel_token = Rc::new(RefCell::new(CancelToken::new()));
        let active_session: Rc<RefCell<Option<ActiveEditSession>>> = Rc::new(RefCell::new(None));

        let check_paths = paths.clone();
        dialog.set_cli_conflict_checker(move |command_name, owner_app_id| {
            ensure_cli_target_available(&check_paths, owner_app_id, command_name)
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

        spawn_edit_inspect_worker(
            &dialog,
            &paths,
            manifest.app_id,
            &cancel_token,
            &active_session,
        );

        dialog.connect_submit(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            dialog,
            #[strong]
            active_session,
            move |submission| {
                let DialogSubmitRequest::Edit(request) = submission else {
                    return;
                };
                let Some(session) = active_session.borrow_mut().take() else {
                    dialog.set_stage(InstallDialogStage::Error {
                        title: "Failed to Save Changes".to_owned(),
                        detail: "Application edit session is no longer available.".to_owned(),
                    });
                    return;
                };

                spawn_edit_save_worker(&window, &dialog, &paths, *request, session);
            }
        ));

        dialog.present(Some(self));
    }

    fn register_install_actions(&self) {
        let install_file = gio::ActionEntry::builder("install-file")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.open_file_chooser_with_target(None)
            ))
            .build();

        let install_folder = gio::ActionEntry::builder("install-folder")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.open_folder_chooser_with_target(None)
            ))
            .build();

        let update_selected_file = gio::ActionEntry::builder("update-selected-file")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.start_update_file_chooser()
            ))
            .build();

        let update_selected_folder = gio::ActionEntry::builder("update-selected-folder")
            .activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _, _| window.start_update_folder_chooser()
            ))
            .build();

        self.add_action_entries([
            install_file,
            install_folder,
            update_selected_file,
            update_selected_folder,
        ]);
    }

    fn selected_update_target(&self) -> Option<UpdateChooserTarget> {
        if self.is_selected_app_mutation_busy() {
            return None;
        }
        let (_, manifest) = self.selected_app_context()?;
        Some(UpdateChooserTarget {
            app_id: manifest.app_id,
            app_name: manifest.name,
        })
    }

    fn start_update_file_chooser(&self) {
        if let Some(target) = self.selected_update_target() {
            self.open_file_chooser_with_target(Some(target));
        }
    }

    fn start_update_folder_chooser(&self) {
        if let Some(target) = self.selected_update_target() {
            self.open_folder_chooser_with_target(Some(target));
        }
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

    fn open_file_chooser_with_target(&self, update_target: Option<UpdateChooserTarget>) {
        let supported_filter = build_file_filter(
            "Supported Applications & Archives",
            &[APPIMAGE_PATTERNS, ARCHIVE_PATTERNS],
        );
        let appimage_filter = build_file_filter("AppImages", &[APPIMAGE_PATTERNS]);
        let archive_filter = build_file_filter("Archives", &[ARCHIVE_PATTERNS]);
        let all_files_filter = build_file_filter("All Files", &[&["*"]]);

        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&supported_filter);
        filters.append(&appimage_filter);
        filters.append(&archive_filter);
        filters.append(&all_files_filter);

        let title = update_target.as_ref().map_or_else(
            || "Install Application File or Archive".to_owned(),
            |target| format!("Update {} from File or Archive", target.app_name),
        );
        let target_app_id = update_target.map(|target| target.app_id);

        let file_dialog = gtk4::FileDialog::builder()
            .title(title)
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
                move |result| window.handle_chooser_result(result, "file", target_app_id)
            ),
        );
    }

    fn open_folder_chooser_with_target(&self, update_target: Option<UpdateChooserTarget>) {
        let title = update_target.as_ref().map_or_else(
            || "Install Application Folder".to_owned(),
            |target| format!("Update {} from Folder", target.app_name),
        );
        let target_app_id = update_target.map(|target| target.app_id);

        let file_dialog = gtk4::FileDialog::builder().title(title).modal(true).build();

        file_dialog.select_folder(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| window.handle_chooser_result(result, "folder", target_app_id)
            ),
        );
    }

    fn handle_chooser_result(
        &self,
        result: Result<gio::File, glib::Error>,
        item_kind: &str,
        explicit_update_app_id: Option<String>,
    ) {
        match result {
            Ok(file) => {
                if let Some(path) = file.path() {
                    self.open_install_dialog_for_path_with_target(path, explicit_update_app_id);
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
    explicit_update_app_id: Option<String>,
    install_defaults: InstallDefaults,
    cancel_token: &Rc<RefCell<CancelToken>>,
    active_session: &Rc<RefCell<Option<ActiveInstallSession>>>,
) {
    let worker_paths = paths.clone();
    let worker_cancel = cancel_token.borrow().clone();
    let dialog_weak = dialog.downgrade();
    let cancel_token = Rc::clone(cancel_token);
    let active_session = Rc::clone(active_session);

    spawn_worker(
        move |report| {
            let result = explicit_update_app_id.as_deref().map_or_else(
                || {
                    inspect_package_with_defaults(
                        &worker_paths,
                        &path,
                        &install_defaults,
                        &worker_cancel,
                        &|message| {
                            report(message.to_owned());
                        },
                    )
                },
                |target_app_id| {
                    inspect_package_for_update_with_defaults(
                        &worker_paths,
                        &path,
                        target_app_id,
                        &install_defaults,
                        &worker_cancel,
                        &|message| {
                            report(message.to_owned());
                        },
                    )
                },
            );
            Box::new(result)
        },
        move |event| {
            let Some(dialog) = dialog_weak.upgrade() else {
                if let WorkerEvent::Finished(boxed) = event
                    && let Ok(staged) = *boxed
                {
                    let _ = remove_any_path(&staged.staging_dir);
                }
                return;
            };
            match event {
                WorkerEvent::Progress(message) => {
                    if !cancel_token.borrow().is_cancelled() {
                        dialog.set_stage(InstallDialogStage::Inspecting { message });
                    }
                }
                WorkerEvent::Finished(boxed) => match *boxed {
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
                },
            }
        },
    );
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

    let worker_paths = paths.clone();
    let worker_cancel = install_cancel.clone();
    let window_weak = window.downgrade();
    let dialog_weak = dialog.downgrade();

    spawn_worker(
        move |report| {
            execute_install(
                &worker_paths,
                &request,
                &session.staging_dir,
                session.existing_manifest.as_ref(),
                &worker_cancel,
                &|progress| {
                    report(progress);
                },
            )
        },
        move |event| {
            let Some(dialog) = dialog_weak.upgrade() else {
                return;
            };
            match event {
                WorkerEvent::Progress(progress) => {
                    dialog.set_stage(InstallDialogStage::Installing {
                        message: progress.message,
                        fraction: progress.fraction,
                    });
                }
                WorkerEvent::Finished(Ok(outcome)) => {
                    dialog.mark_submitted();
                    dialog.close();
                    if let Some(window) = window_weak.upgrade() {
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
                    }
                }
                WorkerEvent::Finished(Err(LooseleafError::Cancelled)) => {}
                WorkerEvent::Finished(Err(error)) => {
                    dialog.set_stage(InstallDialogStage::Error {
                        title: "Installation Failed".to_owned(),
                        detail: error.to_string(),
                    });
                }
            }
        },
    );
}

fn spawn_edit_inspect_worker(
    dialog: &LooseleafInstallDialog,
    paths: &LooseleafPaths,
    app_id: String,
    cancel_token: &Rc<RefCell<CancelToken>>,
    active_session: &Rc<RefCell<Option<ActiveEditSession>>>,
) {
    let worker_paths = paths.clone();
    let worker_cancel = cancel_token.borrow().clone();
    let dialog_weak = dialog.downgrade();
    let cancel_token = Rc::clone(cancel_token);
    let active_session = Rc::clone(active_session);

    spawn_worker(
        move |report| {
            let result = inspect_installed_app_for_edit(
                &worker_paths,
                &app_id,
                &worker_cancel,
                &|message| {
                    report(message.to_owned());
                },
            );
            Box::new(result)
        },
        move |event| {
            let Some(dialog) = dialog_weak.upgrade() else {
                if let WorkerEvent::Finished(boxed) = event
                    && let Ok(staged) = *boxed
                {
                    let _ = remove_any_path(&staged.staging_dir);
                }
                return;
            };
            match event {
                WorkerEvent::Progress(message) => {
                    if !cancel_token.borrow().is_cancelled() {
                        dialog.set_stage(InstallDialogStage::Inspecting { message });
                    }
                }
                WorkerEvent::Finished(boxed) => match *boxed {
                    Ok(staged) => {
                        if cancel_token.borrow().is_cancelled() {
                            let _ = remove_any_path(&staged.staging_dir);
                        } else {
                            *active_session.borrow_mut() = Some(ActiveEditSession {
                                staging_dir: staged.staging_dir,
                                existing_manifest: staged.existing_manifest,
                            });
                            dialog.apply_edit_draft(&staged.draft);
                        }
                    }
                    Err(LooseleafError::Cancelled) => {}
                    Err(error) => {
                        if !cancel_token.borrow().is_cancelled() {
                            dialog.set_stage(InstallDialogStage::Error {
                                title: "Cannot Load Application Details".to_owned(),
                                detail: error.to_string(),
                            });
                        }
                    }
                },
            }
        },
    );
}

fn spawn_edit_save_worker(
    window: &LooseleafWindow,
    dialog: &LooseleafInstallDialog,
    paths: &LooseleafPaths,
    request: EditAppRequest,
    session: ActiveEditSession,
) {
    dialog.set_stage(InstallDialogStage::Installing {
        message: "Saving application changes…".to_owned(),
        fraction: None,
    });

    let worker_paths = paths.clone();
    let window_weak = window.downgrade();
    let dialog_weak = dialog.downgrade();

    spawn_oneshot(
        move || {
            execute_edit(
                &worker_paths,
                &request,
                &session.staging_dir,
                &session.existing_manifest,
            )
        },
        move |result| {
            let Some(dialog) = dialog_weak.upgrade() else {
                return;
            };
            match result {
                Ok(outcome) => {
                    dialog.mark_submitted();
                    dialog.close();
                    if let Some(window) = window_weak.upgrade() {
                        window.reload_library();
                        let toast = match outcome.warning {
                            Some(warn) => format!("Saved {}. {warn}", outcome.app_name),
                            None => format!("Saved {}", outcome.app_name),
                        };
                        window.show_toast(&toast);
                    }
                }
                Err(error) => {
                    dialog.set_stage(InstallDialogStage::Error {
                        title: "Failed to Save Changes".to_owned(),
                        detail: error.to_string(),
                    });
                }
            }
        },
    );
}

fn build_uninstall_alert_dialog(plan: &UninstallPlan) -> adw::AlertDialog {
    let body = if plan.requires_apparmor_removal {
        "Looseleaf will ask for administrator authentication to remove the AppArmor profile and permanently delete the managed files listed below. Application data in your home config and cache folders will not be touched."
    } else {
        "Looseleaf will permanently delete the managed files listed below. Application data in your home config and cache folders will not be touched."
    };

    let dialog = adw::AlertDialog::builder()
        .heading(format!("Uninstall {}?", plan.app_name))
        .body(body)
        .build();

    if !plan.artifacts.is_empty() {
        let home_dir = LooseleafPaths::home_dir();
        let list_box = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        for artifact in &plan.artifacts {
            let row = adw::ActionRow::builder()
                .title(artifact.kind.label())
                .subtitle(format_display_path(&artifact.path, home_dir.as_deref()))
                .use_markup(false)
                .activatable(false)
                .build();
            list_box.append(&row);
        }
        dialog.set_extra_child(Some(&list_box));
    }

    dialog.add_responses(&[("cancel", "Cancel"), ("uninstall", "Uninstall")]);
    dialog.set_response_appearance("uninstall", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog
}

fn format_app_meta(manifest: &AppManifest) -> String {
    format!(
        "{} · {}",
        manifest_package_kind_label(manifest.package_kind),
        format_byte_size(manifest.size_bytes)
    )
}

fn apply_manifest_icon(image: &gtk4::Image, paths: &LooseleafPaths, manifest: &AppManifest) {
    let icon_path = manifest
        .desktop
        .icon_file_name
        .as_deref()
        .and_then(|name| resolve_managed_icon_path(paths, name));
    set_image_from_path_or_fallback(image, icon_path.as_deref());
}
