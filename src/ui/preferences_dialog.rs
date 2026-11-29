use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

use crate::core::preferences::{
    AppImageInstallMode, ArchiveSourceHandling, ColorSchemePreference, PackageSourceHandling,
    StorageDirectoryKind, UserPreferences, format_display_path, validate_custom_directory,
};
use crate::platform::paths::LooseleafPaths;
use crate::platform::preferences::verify_directory_writable;
use crate::ui::on_clicked;

/// Live counts of installed items used to warn before switching storage folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageUsageCounts {
    /// Number of installed Looseleaf-managed applications in the current data folder.
    pub installed_app_count: usize,
    /// Number of installed applications exposing a CLI command in the current CLI bin folder.
    pub cli_command_count: usize,
}

type PreferencesChangeCallback = Rc<dyn Fn(&UserPreferences) -> Result<(), String>>;
type UsageCountsCallback = Rc<dyn Fn() -> StorageUsageCounts>;

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::glib;
    use libadwaita as adw;

    use super::{PreferencesChangeCallback, UsageCountsCallback};
    use crate::core::preferences::UserPreferences;

    #[derive(Default, gtk4::CompositeTemplate)]
    #[template(resource = "/io/github/rburmorrison/Looseleaf/ui/preferences_dialog.ui")]
    pub struct LooseleafPreferencesDialog {
        #[template_child]
        pub color_scheme_row: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub package_source_row: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub archive_source_row: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub appimage_mode_row: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub expose_in_path_row: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub data_dir_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub data_dir_open_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub data_dir_reset_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub data_dir_choose_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub cli_bin_dir_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub cli_bin_dir_open_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub cli_bin_dir_reset_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub cli_bin_dir_choose_button: TemplateChild<gtk4::Button>,

        pub is_syncing_ui: Cell<bool>,
        pub preferences: RefCell<UserPreferences>,
        pub on_change: RefCell<Option<PreferencesChangeCallback>>,
        pub usage_counts: RefCell<Option<UsageCountsCallback>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LooseleafPreferencesDialog {
        const NAME: &'static str = "LooseleafPreferencesDialog";
        type Type = super::LooseleafPreferencesDialog;
        type ParentType = adw::PreferencesDialog;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for LooseleafPreferencesDialog {
        fn constructed(&self) {
            self.parent_constructed();
            let dialog = self.obj();
            dialog.connect_signals();
            dialog.sync_widgets_from_preferences();
        }
    }

    impl WidgetImpl for LooseleafPreferencesDialog {}
    impl AdwDialogImpl for LooseleafPreferencesDialog {}
    impl PreferencesDialogImpl for LooseleafPreferencesDialog {}
}

glib::wrapper! {
    /// Application preferences dialog backed by `preferences_dialog.ui`.
    pub struct LooseleafPreferencesDialog(ObjectSubclass<imp::LooseleafPreferencesDialog>)
        @extends adw::PreferencesDialog, adw::Dialog, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::ShortcutManager;
}

impl LooseleafPreferencesDialog {
    /// Creates a new preferences dialog initialized with `initial_preferences`.
    #[must_use]
    pub fn new(
        initial_preferences: UserPreferences,
        on_change: impl Fn(&UserPreferences) -> Result<(), String> + 'static,
        usage_counts: impl Fn() -> StorageUsageCounts + 'static,
    ) -> Self {
        let dialog: Self = glib::Object::new();
        *dialog.imp().preferences.borrow_mut() = initial_preferences;
        *dialog.imp().on_change.borrow_mut() = Some(Rc::new(on_change));
        *dialog.imp().usage_counts.borrow_mut() = Some(Rc::new(usage_counts));
        dialog.sync_widgets_from_preferences();
        dialog
    }

    fn connect_signals(&self) {
        let imp = self.imp();

        imp.color_scheme_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let scheme = match row.selected() {
                    1 => ColorSchemePreference::Light,
                    2 => ColorSchemePreference::Dark,
                    _ => ColorSchemePreference::FollowSystem,
                };
                dialog.apply_preference_mutation(|prefs| {
                    prefs.color_scheme = scheme;
                });
            }
        ));

        imp.package_source_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let handling = match row.selected() {
                    1 => PackageSourceHandling::CopyKeepOriginal,
                    _ => PackageSourceHandling::MoveToManaged,
                };
                dialog.apply_preference_mutation(|prefs| {
                    prefs.install_defaults.package_source_handling = handling;
                });
            }
        ));

        imp.archive_source_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let handling = match row.selected() {
                    1 => ArchiveSourceHandling::TrashOriginal,
                    _ => ArchiveSourceHandling::KeepOriginal,
                };
                dialog.apply_preference_mutation(|prefs| {
                    prefs.install_defaults.archive_source_handling = handling;
                });
            }
        ));

        imp.appimage_mode_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let mode = match row.selected() {
                    1 => AppImageInstallMode::Unpacked,
                    _ => AppImageInstallMode::SingleFile,
                };
                dialog.apply_preference_mutation(|prefs| {
                    prefs.install_defaults.appimage_mode = mode;
                });
            }
        ));

        imp.expose_in_path_row.connect_active_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let active = row.is_active();
                dialog.apply_preference_mutation(|prefs| {
                    prefs.install_defaults.expose_in_path = active;
                });
            }
        ));

        on_clicked(&imp.data_dir_open_button, self, |dialog| {
            dialog.open_storage_folder(StorageDirectoryKind::DataDir);
        });
        on_clicked(&imp.data_dir_reset_button, self, |dialog| {
            dialog.request_storage_change(StorageDirectoryKind::DataDir, None);
        });
        on_clicked(&imp.data_dir_choose_button, self, |dialog| {
            dialog.choose_storage_folder(StorageDirectoryKind::DataDir);
        });

        on_clicked(&imp.cli_bin_dir_open_button, self, |dialog| {
            dialog.open_storage_folder(StorageDirectoryKind::CliBinDir);
        });
        on_clicked(&imp.cli_bin_dir_reset_button, self, |dialog| {
            dialog.request_storage_change(StorageDirectoryKind::CliBinDir, None);
        });
        on_clicked(&imp.cli_bin_dir_choose_button, self, |dialog| {
            dialog.choose_storage_folder(StorageDirectoryKind::CliBinDir);
        });
    }

    fn sync_widgets_from_preferences(&self) {
        let imp = self.imp();
        let prefs = imp.preferences.borrow().clone();

        imp.is_syncing_ui.set(true);

        imp.color_scheme_row.set_selected(match prefs.color_scheme {
            ColorSchemePreference::FollowSystem => 0,
            ColorSchemePreference::Light => 1,
            ColorSchemePreference::Dark => 2,
        });

        imp.package_source_row
            .set_selected(match prefs.install_defaults.package_source_handling {
                PackageSourceHandling::MoveToManaged => 0,
                PackageSourceHandling::CopyKeepOriginal => 1,
            });

        imp.archive_source_row
            .set_selected(match prefs.install_defaults.archive_source_handling {
                ArchiveSourceHandling::KeepOriginal => 0,
                ArchiveSourceHandling::TrashOriginal => 1,
            });

        imp.appimage_mode_row
            .set_selected(match prefs.install_defaults.appimage_mode {
                AppImageInstallMode::SingleFile => 0,
                AppImageInstallMode::Unpacked => 1,
            });

        imp.expose_in_path_row
            .set_active(prefs.install_defaults.expose_in_path);

        self.sync_storage_rows(&prefs);

        imp.is_syncing_ui.set(false);
    }

    fn sync_storage_rows(&self, prefs: &UserPreferences) {
        let imp = self.imp();
        let home_dir = LooseleafPaths::home_dir();

        let data_subtitle = active_storage_dir(&prefs.storage, StorageDirectoryKind::DataDir)
            .map_or_else(
                |_| "Unavailable".to_owned(),
                |path| format_display_path(&path, home_dir.as_deref()),
            );
        imp.data_dir_row.set_subtitle(&data_subtitle);
        imp.data_dir_reset_button
            .set_visible(prefs.storage.data_dir.is_some());

        let cli_subtitle = active_storage_dir(&prefs.storage, StorageDirectoryKind::CliBinDir)
            .map_or_else(
                |_| "Unavailable".to_owned(),
                |path| format_display_path(&path, home_dir.as_deref()),
            );
        imp.cli_bin_dir_row.set_subtitle(&cli_subtitle);
        imp.cli_bin_dir_reset_button
            .set_visible(prefs.storage.cli_bin_dir.is_some());
    }

    fn apply_preference_mutation(&self, mutate: impl FnOnce(&mut UserPreferences)) {
        if self.imp().is_syncing_ui.get() {
            return;
        }

        let previous = self.imp().preferences.borrow().clone();
        let mut updated = previous.clone();
        mutate(&mut updated);
        if updated == previous {
            return;
        }

        let callback = self.imp().on_change.borrow().clone();
        if let Some(on_change) = callback
            && let Err(error_message) = on_change(&updated)
        {
            *self.imp().preferences.borrow_mut() = previous;
            self.sync_widgets_from_preferences();
            self.show_toast(&error_message);
            return;
        }

        *self.imp().preferences.borrow_mut() = updated;
        self.sync_widgets_from_preferences();
    }

    fn open_storage_folder(&self, kind: StorageDirectoryKind) {
        let prefs = self.imp().preferences.borrow().clone();
        let Ok(folder_path) = active_storage_dir(&prefs.storage, kind) else {
            self.show_toast("Folder location could not be resolved.");
            return;
        };

        if !folder_path.is_dir() {
            self.show_toast("Folder does not exist yet.");
            return;
        }

        let parent_window = self.root().and_downcast::<gtk4::Window>();
        let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(&folder_path)));
        launcher.launch(
            parent_window.as_ref(),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |result| {
                    if let Err(error) = result
                        && !error.matches(gtk4::DialogError::Dismissed)
                    {
                        dialog.show_toast(&format!("Could not open folder: {error}"));
                    }
                }
            ),
        );
    }

    fn choose_storage_folder(&self, kind: StorageDirectoryKind) {
        let title = match kind {
            StorageDirectoryKind::DataDir => "Choose Looseleaf Data Folder",
            StorageDirectoryKind::CliBinDir => "Choose CLI Bin Folder",
        };

        let mut builder = gtk4::FileDialog::builder().title(title).modal(true);
        let prefs = self.imp().preferences.borrow().clone();
        if let Ok(active_path) = active_storage_dir(&prefs.storage, kind)
            && active_path.is_dir()
        {
            builder = builder.initial_folder(&gio::File::for_path(active_path));
        }
        let file_dialog = builder.build();

        let parent_window = self.root().and_downcast::<gtk4::Window>();
        file_dialog.select_folder(
            parent_window.as_ref(),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |result| {
                    dialog.handle_folder_picked(kind, result);
                }
            ),
        );
    }

    fn handle_folder_picked(
        &self,
        kind: StorageDirectoryKind,
        result: Result<gio::File, glib::Error>,
    ) {
        let file = match result {
            Ok(file) => file,
            Err(error) if error.matches(gtk4::DialogError::Dismissed) => return,
            Err(error) => {
                self.show_toast(&format!("Could not choose folder: {error}"));
                return;
            }
        };

        let Some(chosen_path) = file.path() else {
            self.show_toast("Only local folders can be selected.");
            return;
        };

        let home_dir = LooseleafPaths::home_dir();
        let normalized = match validate_custom_directory(&chosen_path, home_dir.as_deref(), kind) {
            Ok(path) => path,
            Err(err) => {
                self.show_toast(&err.to_string());
                return;
            }
        };

        if let Err(err) = verify_directory_writable(&normalized) {
            self.show_toast(&err.to_string());
            return;
        }

        let default_dir = default_storage_dir(kind).ok();
        let next_override = if default_dir.as_deref() == Some(normalized.as_path()) {
            None
        } else {
            Some(normalized)
        };

        self.request_storage_change(kind, next_override);
    }

    fn request_storage_change(&self, kind: StorageDirectoryKind, next_override: Option<PathBuf>) {
        let current_override = {
            let prefs = self.imp().preferences.borrow();
            match kind {
                StorageDirectoryKind::DataDir => prefs.storage.data_dir.clone(),
                StorageDirectoryKind::CliBinDir => prefs.storage.cli_bin_dir.clone(),
            }
        };
        if current_override == next_override {
            return;
        }

        let counts = self.imp().usage_counts.borrow().as_ref().map_or(
            StorageUsageCounts {
                installed_app_count: 0,
                cli_command_count: 0,
            },
            |get_counts| get_counts(),
        );

        let affected_count = match kind {
            StorageDirectoryKind::DataDir => counts.installed_app_count,
            StorageDirectoryKind::CliBinDir => counts.cli_command_count,
        };

        if affected_count == 0 {
            self.commit_storage_change(kind, next_override);
            return;
        }

        let (heading, body) = match kind {
            StorageDirectoryKind::DataDir => {
                let apps_phrase = if affected_count == 1 {
                    "1 installed application".to_owned()
                } else {
                    format!("{affected_count} installed applications")
                };
                (
                    "Switch Data Folder?",
                    format!(
                        "You currently have {apps_phrase} in the active folder. Looseleaf will reload from the new folder without moving existing files, and you can switch back at any time."
                    ),
                )
            }
            StorageDirectoryKind::CliBinDir => {
                let cmd_phrase = if affected_count == 1 {
                    "1 application exposes a CLI command".to_owned()
                } else {
                    format!("{affected_count} applications expose CLI commands")
                };
                (
                    "Switch CLI Bin Folder?",
                    format!(
                        "Currently {cmd_phrase} in the active folder. Existing symlinks will not be moved, and future installs or edits will write to the new folder."
                    ),
                )
            }
        };

        let alert = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .build();
        alert.add_responses(&[("cancel", "Cancel"), ("switch", "Switch Folder")]);
        alert.set_response_appearance("switch", adw::ResponseAppearance::Suggested);
        alert.set_default_response(Some("cancel"));
        alert.set_close_response("cancel");

        alert.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |_, response| {
                    if response == "switch" {
                        dialog.commit_storage_change(kind, next_override.clone());
                    }
                }
            ),
        );
        alert.present(Some(self));
    }

    fn commit_storage_change(&self, kind: StorageDirectoryKind, next_override: Option<PathBuf>) {
        self.apply_preference_mutation(|prefs| match kind {
            StorageDirectoryKind::DataDir => prefs.storage.data_dir = next_override,
            StorageDirectoryKind::CliBinDir => prefs.storage.cli_bin_dir = next_override,
        });
    }

    fn show_toast(&self, title: &str) {
        self.add_toast(adw::Toast::builder().title(title).use_markup(false).build());
    }
}

fn default_storage_dir(kind: StorageDirectoryKind) -> Result<PathBuf, crate::LooseleafError> {
    match kind {
        StorageDirectoryKind::DataDir => LooseleafPaths::default_data_dir(),
        StorageDirectoryKind::CliBinDir => LooseleafPaths::default_cli_bin_dir(),
    }
}

fn active_storage_dir(
    storage: &crate::core::preferences::StoragePreferences,
    kind: StorageDirectoryKind,
) -> Result<PathBuf, crate::LooseleafError> {
    match kind {
        StorageDirectoryKind::DataDir => storage
            .data_dir
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned()
            .map_or_else(LooseleafPaths::default_data_dir, Ok),
        StorageDirectoryKind::CliBinDir => storage
            .cli_bin_dir
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned()
            .map_or_else(LooseleafPaths::default_cli_bin_dir, Ok),
    }
}
