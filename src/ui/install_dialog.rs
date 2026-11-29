use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

use crate::core::apparmor::{AppArmorManagedState, AppArmorTargetResolution};
use crate::ui::install_model::{
    AppImagePayloadMode, CliCommandOrigin, DialogSubmitRequest, EXISTING_ICON_ID,
    EditInspectionDraft, EnvironmentVariableEntry, IconSource, InstallDialogStage,
    InstallFormState, InstallInspectionDraft, InstallTargetMode, InstallValidationIssue,
    SourceFileAction, UpdateTargetOrigin, is_valid_cli_command,
};
use crate::ui::{
    build_file_filter, clear_box, connect_apparmor_preview_buttons, on_clicked,
    set_image_from_path_or_fallback, update_apparmor_preview_label,
};

#[derive(Clone)]
pub(super) struct EnvRowWidgets {
    container: gtk4::Box,
    key_entry: gtk4::Entry,
}

pub(super) type SubmitCallback = Rc<dyn Fn(DialogSubmitRequest)>;
pub(super) type CancelCallback = Rc<dyn Fn()>;
pub(super) type CliConflictChecker = Rc<dyn Fn(&str, Option<&str>) -> Option<String>>;

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::glib;
    use libadwaita as adw;

    use super::{CancelCallback, CliConflictChecker, EnvRowWidgets, SubmitCallback};
    use crate::ui::install_model::{InstallDialogStage, InstallFormState};

    #[derive(Default, gtk4::CompositeTemplate)]
    #[template(resource = "/io/github/rburmorrison/Looseleaf/ui/install_dialog.ui")]
    pub struct LooseleafInstallDialog {
        #[template_child]
        pub cancel_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub header_title: TemplateChild<adw::WindowTitle>,
        #[template_child]
        pub submit_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub smart_match_banner: TemplateChild<adw::Banner>,
        #[template_child]
        pub validation_banner: TemplateChild<adw::Banner>,
        #[template_child]
        pub stage_stack: TemplateChild<gtk4::Stack>,
        #[template_child]
        pub inspecting_title_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub inspecting_message_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub preview_icon_image: TemplateChild<gtk4::Image>,
        #[template_child]
        pub source_name_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub source_meta_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub icon_tiles_box: TemplateChild<gtk4::Box>,
        #[template_child]
        pub choose_icon_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub name_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub description_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub executable_row: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub choose_executable_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub source_action_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub source_action_toggle_group: TemplateChild<adw::ToggleGroup>,
        #[template_child]
        pub unpacked_switch_row: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub launch_args_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub add_env_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub env_list_row: TemplateChild<gtk4::ListBoxRow>,
        #[template_child]
        pub env_rows_box: TemplateChild<gtk4::Box>,
        #[template_child]
        pub categories_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mime_types_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mime_types_notice_row: TemplateChild<gtk4::ListBoxRow>,
        #[template_child]
        pub mime_types_notice_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub wm_class_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub terminal_row: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub cli_symlink_row: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub cli_command_row: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub cli_warning_row: TemplateChild<gtk4::ListBoxRow>,
        #[template_child]
        pub cli_warning_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub configure_box: TemplateChild<gtk4::Box>,
        #[template_child]
        pub core_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub advanced_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub advanced_expander_row: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub apparmor_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub apparmor_switch_row: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub apparmor_preview_expander: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub apparmor_expand_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub apparmor_copy_button: TemplateChild<gtk4::Button>,
        #[template_child]
        pub apparmor_preview_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub installing_title_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub installing_message_label: TemplateChild<gtk4::Label>,
        #[template_child]
        pub installing_progress_bar: TemplateChild<gtk4::ProgressBar>,
        #[template_child]
        pub error_status_page: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub error_close_button: TemplateChild<gtk4::Button>,

        pub form_state: RefCell<Option<InstallFormState>>,
        pub stage: RefCell<InstallDialogStage>,
        pub is_syncing_ui: Cell<bool>,
        pub did_submit: Cell<bool>,
        pub did_cancel: Cell<bool>,
        pub(super) env_row_widgets: RefCell<Vec<EnvRowWidgets>>,
        pub(super) on_submit: RefCell<Option<SubmitCallback>>,
        pub(super) on_cancel: RefCell<Option<CancelCallback>>,
        pub(super) cli_conflict_checker: RefCell<Option<CliConflictChecker>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LooseleafInstallDialog {
        const NAME: &'static str = "LooseleafInstallDialog";
        type Type = super::LooseleafInstallDialog;
        type ParentType = adw::Dialog;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for LooseleafInstallDialog {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().connect_signals();
        }
    }

    impl WidgetImpl for LooseleafInstallDialog {}
    impl AdwDialogImpl for LooseleafInstallDialog {}
}

glib::wrapper! {
    /// Multi-stage installation and update sheet backed by `install_dialog.ui`.
    pub struct LooseleafInstallDialog(ObjectSubclass<imp::LooseleafInstallDialog>)
        @extends adw::Dialog, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::ShortcutManager;
}

impl LooseleafInstallDialog {
    /// Creates an install dialog initialized in the `Inspecting` progress stage.
    #[must_use]
    pub fn new_inspecting(source_label: &str) -> Self {
        let dialog: Self = glib::Object::new();
        dialog.set_stage(InstallDialogStage::Inspecting {
            message: format!("Scanning {source_label}…"),
        });
        dialog
    }

    /// Creates an edit dialog initialized in the `Inspecting` progress stage while scanning
    /// an already-installed application.
    #[must_use]
    pub fn new_inspecting_edit(app_name: &str) -> Self {
        let dialog: Self = glib::Object::new();
        let imp = dialog.imp();
        dialog.set_title("Edit Application");
        imp.header_title.set_title("Edit Application");
        imp.submit_button.set_label("Save");
        imp.inspecting_title_label
            .set_text("Loading Application Details…");
        dialog.set_stage(InstallDialogStage::Inspecting {
            message: format!("Scanning {app_name}…"),
        });
        dialog
    }

    /// Creates an install dialog initialized in the `Error` stage.
    #[must_use]
    pub fn new_error(title: &str, detail: &str) -> Self {
        let dialog: Self = glib::Object::new();
        dialog.set_stage(InstallDialogStage::Error {
            title: title.to_owned(),
            detail: detail.to_owned(),
        });
        dialog
    }

    /// Populates the configuration form from an inspection draft and enters `Configure`.
    pub fn apply_inspection_draft(&self, draft: &InstallInspectionDraft) {
        let imp = self.imp();
        imp.did_submit.set(false);
        imp.did_cancel.set(false);
        *imp.form_state.borrow_mut() = Some(InstallFormState::from_draft(draft));
        self.set_stage(InstallDialogStage::Configure);
        self.sync_widgets_from_state();
    }

    /// Populates the configuration form from an installed-app edit draft and enters `Configure`.
    pub fn apply_edit_draft(&self, draft: &EditInspectionDraft) {
        let imp = self.imp();
        imp.did_submit.set(false);
        imp.did_cancel.set(false);
        *imp.form_state.borrow_mut() = Some(InstallFormState::from_edit_draft(draft));
        self.set_stage(InstallDialogStage::Configure);
        self.sync_widgets_from_state();
    }

    /// Transitions the dialog to a new lifecycle stage and updates chrome accordingly.
    pub fn set_stage(&self, stage: InstallDialogStage) {
        let imp = self.imp();

        imp.stage_stack
            .set_visible_child_name(stage.stack_page_name());
        *imp.stage.borrow_mut() = stage.clone();

        match stage {
            InstallDialogStage::Inspecting { message } => {
                imp.inspecting_message_label.set_text(&message);
                imp.smart_match_banner.set_revealed(false);
                imp.validation_banner.set_revealed(false);
            }
            InstallDialogStage::Configure => {
                self.refresh_smart_match_and_headers();
            }
            InstallDialogStage::Installing { message, fraction } => {
                let (verb, app_name) = imp.form_state.borrow().as_ref().map_or_else(
                    || ("Installing", "Application".to_owned()),
                    |state| {
                        let verb = if state.is_edit_mode() {
                            "Saving"
                        } else {
                            match state.target_mode {
                                InstallTargetMode::UpdateExisting(_) => "Updating",
                                InstallTargetMode::NewInstall => "Installing",
                            }
                        };
                        let trimmed = state.fields.app_name.trim();
                        let name = if trimmed.is_empty() {
                            "Application".to_owned()
                        } else {
                            trimmed.to_owned()
                        };
                        (verb, name)
                    },
                );

                imp.installing_title_label
                    .set_text(&format!("{verb} {app_name}…"));
                imp.installing_message_label.set_text(&message);
                match fraction {
                    Some(value) => {
                        imp.installing_progress_bar
                            .set_fraction(value.clamp(0.0, 1.0));
                        imp.installing_progress_bar.set_visible(true);
                    }
                    None => imp.installing_progress_bar.set_visible(false),
                }
                imp.smart_match_banner.set_revealed(false);
                imp.validation_banner.set_revealed(false);
            }
            InstallDialogStage::Error { title, detail } => {
                imp.error_status_page.set_title(&title);
                let escaped_detail = glib::markup_escape_text(&detail);
                imp.error_status_page.set_description(Some(&escaped_detail));
                imp.smart_match_banner.set_revealed(false);
                imp.validation_banner.set_revealed(false);
            }
        }

        self.revalidate_and_refresh();
    }

    /// Registers a callback invoked with the validated [`DialogSubmitRequest`] on submit.
    pub fn connect_submit<F: Fn(DialogSubmitRequest) + 'static>(&self, callback: F) {
        *self.imp().on_submit.borrow_mut() = Some(Rc::new(callback));
    }

    /// Registers a callback invoked when the user cancels or closes from the error state.
    pub fn connect_cancel<F: Fn() + 'static>(&self, callback: F) {
        *self.imp().on_cancel.borrow_mut() = Some(Rc::new(callback));
    }

    /// Registers a live collision checker for the CLI command name in `~/.local/bin`.
    pub fn set_cli_conflict_checker<F: Fn(&str, Option<&str>) -> Option<String> + 'static>(
        &self,
        checker: F,
    ) {
        *self.imp().cli_conflict_checker.borrow_mut() = Some(Rc::new(checker));
        self.refresh_cli_conflict();
        self.revalidate_and_refresh();
    }

    /// Marks the dialog as completed so closing it will not invoke cancel cleanup.
    pub fn mark_submitted(&self) {
        self.imp().did_submit.set(true);
    }

    fn with_syncing_ui(&self, f: impl FnOnce(&imp::LooseleafInstallDialog)) {
        let imp = self.imp();
        imp.is_syncing_ui.set(true);
        f(imp);
        imp.is_syncing_ui.set(false);
    }

    fn mutate_form_state(&self, update: impl FnOnce(&mut InstallFormState)) -> bool {
        let imp = self.imp();
        if imp.is_syncing_ui.get() {
            return false;
        }
        let mut guard = imp.form_state.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        update(state);
        true
    }

    fn emit_cancel_once(&self) {
        let imp = self.imp();
        if !imp.did_submit.get() && !imp.did_cancel.get() {
            imp.did_cancel.set(true);
            let callback = imp.on_cancel.borrow().clone();
            if let Some(cb) = callback {
                cb();
            }
        }
    }

    fn connect_signals(&self) {
        self.connect_header_and_picker_signals();
        self.connect_core_form_signals();
        self.connect_apparmor_signals();
        self.connect_advanced_signals();
        self.connect_closed(Self::emit_cancel_once);
    }

    fn connect_header_and_picker_signals(&self) {
        let imp = self.imp();

        on_clicked(&imp.cancel_button, self, Self::trigger_cancel);
        on_clicked(&imp.error_close_button, self, Self::trigger_cancel);
        on_clicked(&imp.submit_button, self, Self::trigger_submit);

        imp.smart_match_banner.connect_button_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                if let Some(state) = dialog.imp().form_state.borrow_mut().as_mut() {
                    state.toggle_target_mode();
                }
                dialog.sync_widgets_from_state();
            }
        ));

        on_clicked(
            &imp.choose_icon_button,
            self,
            Self::open_custom_icon_chooser,
        );
        on_clicked(
            &imp.choose_executable_button,
            self,
            Self::open_custom_executable_chooser,
        );
    }

    fn connect_core_form_signals(&self) {
        let imp = self.imp();

        imp.name_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let mut updated_cli = None;
                let mut updated_summary_title = None;
                if !dialog.mutate_form_state(|state| {
                    state.set_app_name(row.text().to_string());
                    if state.cli_command_origin == CliCommandOrigin::AutoDerived {
                        updated_cli = Some(state.fields.cli_symlink_name.clone());
                    }
                    if state.is_edit_mode() {
                        updated_summary_title = Some(state.summary_title().to_owned());
                    }
                }) {
                    return;
                }

                if let Some(cli_name) = updated_cli {
                    dialog.with_syncing_ui(|imp| imp.cli_command_row.set_text(&cli_name));
                }
                if let Some(title) = updated_summary_title {
                    dialog.imp().source_name_label.set_text(&title);
                }

                dialog.refresh_cli_conflict();
                dialog.refresh_apparmor_ui();
                dialog.revalidate_and_refresh();
            }
        ));

        self.connect_entry_row(&imp.description_row, true, |state, text| {
            state.fields.comment = text;
        });

        imp.executable_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let selected_index = row.selected() as usize;
                if dialog.mutate_form_state(|state| {
                    state.fields.selected_executable = state
                        .executable_candidates
                        .get(selected_index)
                        .map(|candidate| candidate.relative_path.clone());
                }) {
                    dialog.refresh_apparmor_ui();
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        imp.source_action_toggle_group
            .connect_active_name_notify(glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |group| {
                    let Some(name) = group.active_name() else {
                        return;
                    };
                    let Some(action) = SourceFileAction::from_toggle_name(name.as_str()) else {
                        return;
                    };

                    if dialog.mutate_form_state(|state| state.source_action = action) {
                        dialog
                            .imp()
                            .source_action_row
                            .set_subtitle(action.subtitle());
                    }
                }
            ));

        imp.unpacked_switch_row.connect_active_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                if dialog.mutate_form_state(|state| {
                    state.fields.appimage_mode = if row.is_active() {
                        AppImagePayloadMode::Unpacked
                    } else {
                        AppImagePayloadMode::SingleFile
                    };
                }) {
                    dialog.refresh_apparmor_ui();
                    dialog.revalidate_and_refresh();
                }
            }
        ));
    }

    fn connect_apparmor_signals(&self) {
        let imp = self.imp();

        imp.apparmor_switch_row.connect_active_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                if dialog.mutate_form_state(|state| {
                    state.fields.install_apparmor_profile = row.is_active();
                }) {
                    dialog.refresh_apparmor_ui();
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        connect_apparmor_preview_buttons(
            self,
            &imp.apparmor_preview_expander,
            &imp.apparmor_preview_label,
            &imp.apparmor_expand_button,
            &imp.apparmor_copy_button,
            None,
        );
    }

    fn connect_advanced_signals(&self) {
        let imp = self.imp();

        self.connect_entry_row(&imp.launch_args_row, true, |state, text| {
            state.fields.launch_arguments_text = text;
        });
        self.connect_entry_row(&imp.categories_row, true, |state, text| {
            state.fields.categories_text = text;
        });
        self.connect_entry_row(&imp.mime_types_row, true, |state, text| {
            state.fields.mime_types_text = text;
        });
        self.connect_entry_row(&imp.wm_class_row, true, |state, text| {
            state.fields.startup_wm_class = text;
        });

        imp.cli_command_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                if dialog
                    .mutate_form_state(|state| state.set_cli_symlink_name(row.text().to_string()))
                {
                    dialog.refresh_cli_conflict();
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        imp.add_env_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                if let Some(state) = dialog.imp().form_state.borrow_mut().as_mut() {
                    state
                        .fields
                        .environment_variables
                        .push(EnvironmentVariableEntry {
                            key: String::new(),
                            value: String::new(),
                        });
                }

                dialog.rebuild_env_rows();
                if let Some(last_row) = dialog.imp().env_row_widgets.borrow().last() {
                    last_row.key_entry.grab_focus();
                }
                dialog.revalidate_and_refresh();
            }
        ));

        imp.terminal_row.connect_active_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                if dialog.mutate_form_state(|state| state.fields.run_in_terminal = row.is_active())
                {
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        imp.cli_symlink_row
            .connect_enable_expansion_notify(glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |row| {
                    if dialog.mutate_form_state(|state| {
                        state.fields.cli_symlink_enabled = row.enables_expansion();
                    }) {
                        dialog.refresh_cli_conflict();
                        dialog.revalidate_and_refresh();
                    }
                }
            ));
    }

    fn connect_entry_row(
        &self,
        row: &adw::EntryRow,
        revalidate: bool,
        update: impl Fn(&mut InstallFormState, String) + 'static,
    ) {
        row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |entry| {
                if dialog.mutate_form_state(|state| update(state, entry.text().to_string()))
                    && revalidate
                {
                    dialog.revalidate_and_refresh();
                }
            }
        ));
    }

    fn sync_widgets_from_state(&self) {
        let imp = self.imp();
        let snapshot = imp.form_state.borrow().clone();
        let Some(state) = snapshot else {
            return;
        };

        imp.is_syncing_ui.set(true);

        imp.source_name_label.set_text(state.summary_title());
        imp.source_meta_label.set_text(&state.summary_meta());

        imp.name_row.set_text(&state.fields.app_name);
        imp.description_row.set_text(&state.fields.comment);
        imp.source_action_row
            .set_visible(state.shows_source_action());
        imp.unpacked_switch_row
            .set_visible(state.shows_unpacked_switch());
        imp.unpacked_switch_row
            .set_active(state.fields.appimage_mode.is_unpacked());
        imp.advanced_expander_row.set_expanded(state.is_edit_mode());

        imp.launch_args_row
            .set_text(&state.fields.launch_arguments_text);
        imp.categories_row.set_text(&state.fields.categories_text);
        imp.mime_types_row.set_text(&state.fields.mime_types_text);
        if state.blocked_mime_types.is_empty() {
            imp.mime_types_notice_row.set_visible(false);
            imp.mime_types_notice_label.set_text("");
        } else {
            imp.mime_types_notice_label.set_text(&format!(
                "Blocked automatic registration of system handlers: {}. Add them above only if you trust this app.",
                state.blocked_mime_types.join(", ")
            ));
            imp.mime_types_notice_row.set_visible(true);
        }
        imp.wm_class_row.set_text(&state.fields.startup_wm_class);
        imp.terminal_row.set_active(state.fields.run_in_terminal);
        imp.cli_symlink_row.set_subtitle(&format!(
            "Create a command symlink in {}",
            state.cli_bin_dir_display
        ));
        imp.cli_symlink_row
            .set_enable_expansion(state.fields.cli_symlink_enabled);
        imp.cli_command_row.set_text(&state.fields.cli_symlink_name);

        imp.source_action_toggle_group.remove_all();
        for action in state.package_kind.available_source_actions() {
            let toggle = adw::Toggle::builder()
                .name(action.toggle_name())
                .label(action.short_label())
                .build();
            imp.source_action_toggle_group.add(toggle);
        }
        imp.source_action_toggle_group
            .set_active_name(Some(state.source_action.toggle_name()));
        imp.source_action_row
            .set_subtitle(state.source_action.subtitle());

        imp.is_syncing_ui.set(false);

        self.rebuild_executable_dropdown();
        self.rebuild_icon_tiles();
        self.rebuild_env_rows();
        self.refresh_preview_icon();
        self.refresh_smart_match_and_headers();
        self.refresh_cli_conflict();
        self.refresh_apparmor_ui();
        self.revalidate_and_refresh();
    }

    fn refresh_apparmor_ui(&self) {
        let imp = self.imp();
        let preview_opt = imp
            .form_state
            .borrow()
            .as_ref()
            .and_then(InstallFormState::apparmor_preview);
        let opt_in_active = imp
            .form_state
            .borrow()
            .as_ref()
            .is_some_and(|state| state.fields.install_apparmor_profile);

        let Some(preview) = preview_opt else {
            imp.apparmor_group.set_visible(false);
            return;
        };

        imp.apparmor_group.set_visible(true);
        if preview.is_prominent {
            imp.configure_box
                .reorder_child_after(&*imp.apparmor_group, Some(&*imp.core_group));
            imp.apparmor_group.set_description(Some(
                "Chromium/Electron sandbox detected. Ubuntu restricts unprivileged user namespaces, so this app may fail to launch without a profile. Leave off to test without it first, or enable to install one (prompts for administrator password).",
            ));
        } else {
            imp.configure_box
                .reorder_child_after(&*imp.apparmor_group, Some(&*imp.advanced_group));
            imp.apparmor_group.set_description(Some(
                "Optional. Only needed on Ubuntu for apps that use unprivileged user namespaces (such as Chromium or Electron).",
            ));
        }

        imp.is_syncing_ui.set(true);
        let mut clear_opt_in = false;
        match (&preview.target_resolution, &preview.state) {
            (AppArmorTargetResolution::RequiresUnpackedAppImage, _) => {
                clear_opt_in = true;
                imp.apparmor_switch_row.set_title("Create AppArmor Profile");
                imp.apparmor_switch_row.set_subtitle(
                    "Enable Install Unpacked above to create a per-app profile (single-file AppImages run from temporary /tmp mounts).",
                );
                imp.apparmor_switch_row.set_active(false);
                imp.apparmor_switch_row.set_sensitive(false);
            }
            (_, AppArmorManagedState::InstalledCurrent) => {
                imp.apparmor_switch_row.set_title("AppArmor Profile Active");
                imp.apparmor_switch_row.set_subtitle(
                    "Already installed for this executable. No administrator password is needed for updates.",
                );
                imp.apparmor_switch_row.set_active(true);
                imp.apparmor_switch_row.set_sensitive(false);
            }
            (_, AppArmorManagedState::UnownedConflict) => {
                clear_opt_in = true;
                imp.apparmor_switch_row.set_title("Create AppArmor Profile");
                imp.apparmor_switch_row.set_subtitle(
                    "Another file already exists at this path, so Looseleaf will not overwrite it.",
                );
                imp.apparmor_switch_row.set_active(false);
                imp.apparmor_switch_row.set_sensitive(false);
            }
            (_, AppArmorManagedState::InstalledStale { .. }) => {
                imp.apparmor_switch_row.set_title("Update AppArmor Profile");
                imp.apparmor_switch_row.set_subtitle(if opt_in_active {
                    "Will prompt for administrator password during installation to update this profile."
                } else {
                    "Existing profile points to a different path. Turn on to update it during installation."
                });
                imp.apparmor_switch_row.set_active(opt_in_active);
                imp.apparmor_switch_row.set_sensitive(true);
            }
            (_, AppArmorManagedState::NotInstalled) => {
                imp.apparmor_switch_row.set_title("Create AppArmor Profile");
                imp.apparmor_switch_row.set_subtitle(if opt_in_active {
                    "Will prompt for your administrator password during installation to create and load this file."
                } else {
                    "Off by default. Turn on to create and load this profile during installation."
                });
                imp.apparmor_switch_row.set_active(opt_in_active);
                imp.apparmor_switch_row.set_sensitive(true);
            }
        }
        imp.is_syncing_ui.set(false);
        if clear_opt_in && let Some(state) = imp.form_state.borrow_mut().as_mut() {
            state.fields.install_apparmor_profile = false;
        }

        imp.apparmor_preview_expander
            .set_subtitle(&preview.profile_file_path);
        update_apparmor_preview_label(
            &imp.apparmor_preview_label,
            &imp.apparmor_copy_button,
            &imp.apparmor_expand_button,
            preview.rendered_profile.as_deref().map_err(String::as_str),
        );
    }

    fn rebuild_executable_dropdown(&self) {
        let imp = self.imp();
        let snapshot = imp.form_state.borrow().clone();
        let Some(state) = snapshot else {
            return;
        };

        imp.executable_row
            .set_visible(state.shows_executable_selector());

        let labels: Vec<&str> = if state.executable_candidates.is_empty() {
            vec!["No executable detected"]
        } else {
            state
                .executable_candidates
                .iter()
                .map(|candidate| candidate.display_label.as_str())
                .collect()
        };

        let selected_index = state
            .fields
            .selected_executable
            .as_deref()
            .and_then(|target| {
                state
                    .executable_candidates
                    .iter()
                    .position(|candidate| candidate.relative_path == target)
            })
            .and_then(|idx| u32::try_from(idx).ok())
            .unwrap_or(0);

        imp.is_syncing_ui.set(true);
        let model = gtk4::StringList::new(&labels);
        imp.executable_row.set_model(Some(&model));
        imp.executable_row.set_selected(selected_index);
        imp.is_syncing_ui.set(false);
    }

    fn rebuild_icon_tiles(&self) {
        let imp = self.imp();
        clear_box(&imp.icon_tiles_box);

        let snapshot = imp.form_state.borrow().clone();
        let Some(state) = snapshot else {
            return;
        };

        let hide_existing_icon =
            !state.is_edit_mode() && matches!(state.target_mode, InstallTargetMode::NewInstall);
        self.with_syncing_ui(|imp| {
            let mut first_toggle: Option<gtk4::ToggleButton> = None;

            for candidate in state.icon_candidates {
                if hide_existing_icon && candidate.id == EXISTING_ICON_ID {
                    continue;
                }

                let tile_box = gtk4::Box::builder()
                    .orientation(gtk4::Orientation::Vertical)
                    .spacing(6)
                    .halign(gtk4::Align::Center)
                    .valign(gtk4::Align::Center)
                    .build();

                let icon_image = gtk4::Image::builder().pixel_size(32).build();
                apply_icon_source_to_image(&icon_image, &candidate.source);

                let caption_label = gtk4::Label::builder()
                    .label(&candidate.caption)
                    .ellipsize(gtk4::pango::EllipsizeMode::End)
                    .max_width_chars(9)
                    .css_classes(["caption"])
                    .build();

                tile_box.append(&icon_image);
                tile_box.append(&caption_label);

                let toggle = gtk4::ToggleButton::builder()
                    .css_classes(["icon-tile"])
                    .tooltip_text(&candidate.caption)
                    .active(candidate.id == state.fields.selected_icon_id)
                    .child(&tile_box)
                    .build();

                if let Some(group) = &first_toggle {
                    toggle.set_group(Some(group));
                } else {
                    first_toggle = Some(toggle.clone());
                }

                let candidate_id = candidate.id;
                toggle.connect_toggled(glib::clone!(
                    #[weak(rename_to = dialog)]
                    self,
                    move |btn| {
                        if btn.is_active()
                            && dialog.mutate_form_state(|form| {
                                form.fields.selected_icon_id.clone_from(&candidate_id);
                            })
                        {
                            dialog.refresh_preview_icon();
                            dialog.revalidate_and_refresh();
                        }
                    }
                ));

                imp.icon_tiles_box.append(&toggle);
            }
        });
    }

    fn rebuild_env_rows(&self) {
        let imp = self.imp();
        clear_box(&imp.env_rows_box);
        imp.env_row_widgets.borrow_mut().clear();

        let entries = imp
            .form_state
            .borrow()
            .as_ref()
            .map(|state| state.fields.environment_variables.clone())
            .unwrap_or_default();

        imp.env_list_row.set_visible(!entries.is_empty());

        for (row_index, entry) in entries.into_iter().enumerate() {
            let widgets = self.create_env_row_widgets(row_index, &entry);
            imp.env_rows_box.append(&widgets.container);
            imp.env_row_widgets.borrow_mut().push(widgets);
        }
    }

    fn create_env_row_widgets(
        &self,
        row_index: usize,
        entry: &EnvironmentVariableEntry,
    ) -> EnvRowWidgets {
        let row_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .build();

        let key_entry = gtk4::Entry::builder()
            .placeholder_text("KEY")
            .text(&entry.key)
            .hexpand(true)
            .width_chars(12)
            .build();

        let equals_label = gtk4::Label::builder()
            .label("=")
            .css_classes(["dim-label"])
            .build();

        let value_entry = gtk4::Entry::builder()
            .placeholder_text("Value")
            .text(&entry.value)
            .hexpand(true)
            .width_chars(14)
            .build();

        let remove_button = gtk4::Button::builder()
            .icon_name("window-close-symbolic")
            .valign(gtk4::Align::Center)
            .tooltip_text("Remove variable")
            .css_classes(["flat"])
            .build();

        key_entry.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |widget| {
                if dialog.mutate_form_state(|state| {
                    if let Some(item) = state.fields.environment_variables.get_mut(row_index) {
                        item.key = widget.text().to_string();
                    }
                }) {
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        value_entry.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |widget| {
                if dialog.mutate_form_state(|state| {
                    if let Some(item) = state.fields.environment_variables.get_mut(row_index) {
                        item.value = widget.text().to_string();
                    }
                }) {
                    dialog.revalidate_and_refresh();
                }
            }
        ));

        remove_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                if let Some(state) = dialog.imp().form_state.borrow_mut().as_mut()
                    && row_index < state.fields.environment_variables.len()
                {
                    state.fields.environment_variables.remove(row_index);
                }
                dialog.rebuild_env_rows();
                dialog.revalidate_and_refresh();
            }
        ));

        row_box.append(&key_entry);
        row_box.append(&equals_label);
        row_box.append(&value_entry);
        row_box.append(&remove_button);

        EnvRowWidgets {
            container: row_box,
            key_entry,
        }
    }

    fn refresh_preview_icon(&self) {
        let imp = self.imp();
        let source = imp.form_state.borrow().as_ref().map_or(
            IconSource::GenericFallback,
            InstallFormState::active_icon_source,
        );

        apply_icon_source_to_image(&imp.preview_icon_image, &source);
    }

    fn refresh_smart_match_and_headers(&self) {
        let imp = self.imp();
        let stage_allows_configure = matches!(*imp.stage.borrow(), InstallDialogStage::Configure);

        let (is_edit_mode, target_mode, existing_match) = imp.form_state.borrow().as_ref().map_or(
            (false, InstallTargetMode::NewInstall, None),
            |state| {
                (
                    state.is_edit_mode(),
                    state.target_mode.clone(),
                    state.existing_match.clone(),
                )
            },
        );

        if is_edit_mode {
            self.set_title("Edit Application");
            imp.header_title.set_title("Edit Application");
            imp.submit_button.set_label("Save");
            imp.smart_match_banner.set_revealed(false);
            return;
        }

        match target_mode {
            InstallTargetMode::UpdateExisting(matched) => {
                self.set_title("Update Application");
                imp.header_title.set_title("Update Application");
                imp.submit_button.set_label("Update");

                if stage_allows_configure {
                    match matched.origin {
                        UpdateTargetOrigin::ExplicitUpdate => {
                            imp.smart_match_banner.set_title(&format!(
                                "Updating “{}”. Existing settings will be preserved.",
                                matched.display_name
                            ));
                            imp.smart_match_banner.set_button_label(None);
                        }
                        UpdateTargetOrigin::SmartMatch => {
                            imp.smart_match_banner.set_title(&format!(
                                "Matches installed app “{}”. Existing installation will be updated.",
                                matched.display_name
                            ));
                            imp.smart_match_banner
                                .set_button_label(Some("Install Separately"));
                        }
                    }
                    imp.smart_match_banner.set_revealed(true);
                }
            }
            InstallTargetMode::NewInstall => {
                self.set_title("Install Application");
                imp.header_title.set_title("Install Application");
                imp.submit_button.set_label("Install");

                if stage_allows_configure && let Some(matched) = existing_match {
                    imp.smart_match_banner.set_title(&format!(
                        "Installing separately from existing “{}”",
                        matched.display_name
                    ));
                    imp.smart_match_banner
                        .set_button_label(Some("Update Existing"));
                    imp.smart_match_banner.set_revealed(true);
                } else {
                    imp.smart_match_banner.set_revealed(false);
                }
            }
        }
    }

    fn refresh_cli_conflict(&self) {
        let imp = self.imp();
        let checker = imp.cli_conflict_checker.borrow().clone();
        let mut guard = imp.form_state.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };

        if !state.fields.cli_symlink_enabled {
            state.cli_conflict_message = None;
            return;
        }

        let trimmed_cmd = state.fields.cli_symlink_name.trim();
        if !is_valid_cli_command(trimmed_cmd) {
            state.cli_conflict_message = None;
            return;
        }

        let owner_app_id = state.cli_owner_app_id().map(str::to_owned);

        state.cli_conflict_message =
            checker.and_then(|check| check(trimmed_cmd, owner_app_id.as_deref()));
    }

    fn revalidate_and_refresh(&self) {
        let imp = self.imp();
        let allows_submit = imp.stage.borrow().allows_submit();

        if !allows_submit {
            imp.submit_button.set_sensitive(false);
            imp.validation_banner.set_revealed(false);
            return;
        }

        let (validation, has_changes, notice_message) = {
            let guard = imp.form_state.borrow();
            let validation = guard.as_ref().map(InstallFormState::validate_submission);
            let has_changes = match (guard.as_ref(), &validation) {
                (Some(state), Some(Ok(request))) => state.has_unsaved_edit_changes(request),
                _ => false,
            };
            let notice = guard
                .as_ref()
                .and_then(|state| state.fields.notice_message.clone());
            (validation, has_changes, notice)
        };

        imp.name_row.remove_css_class("error");
        imp.executable_row.remove_css_class("error");
        imp.launch_args_row.remove_css_class("error");
        imp.mime_types_row.remove_css_class("error");
        imp.cli_command_row.remove_css_class("error");
        imp.cli_warning_row.set_visible(false);
        for row in imp.env_row_widgets.borrow().iter() {
            row.key_entry.remove_css_class("error");
            row.container.set_tooltip_text(None);
        }

        match validation {
            Some(Ok(_)) => {
                imp.submit_button.set_sensitive(has_changes);
                if let Some(notice) = notice_message {
                    imp.validation_banner.set_title(&notice);
                    imp.validation_banner.set_revealed(true);
                } else {
                    imp.validation_banner.set_revealed(false);
                }
            }
            Some(Err(issues)) => {
                imp.submit_button.set_sensitive(false);
                if let Some(first) = issues.first() {
                    imp.validation_banner.set_title(&first.user_message());
                    imp.validation_banner.set_revealed(true);
                }

                for issue in &issues {
                    match issue {
                        InstallValidationIssue::EmptyAppName => {
                            imp.name_row.add_css_class("error");
                        }
                        InstallValidationIssue::MissingExecutable => {
                            imp.executable_row.add_css_class("error");
                        }
                        InstallValidationIssue::UnclosedArgumentQuote => {
                            imp.launch_args_row.add_css_class("error");
                        }
                        InstallValidationIssue::InvalidMimeType { .. } => {
                            imp.mime_types_row.add_css_class("error");
                        }
                        InstallValidationIssue::InvalidEnvironmentKey { row_index, .. }
                        | InstallValidationIssue::EmptyEnvironmentKeyWithValue { row_index } => {
                            if let Some(row) = imp.env_row_widgets.borrow().get(*row_index) {
                                row.key_entry.add_css_class("error");
                                row.container.set_tooltip_text(Some(&issue.user_message()));
                            }
                        }
                        InstallValidationIssue::InvalidCliCommandName { .. }
                        | InstallValidationIssue::CliCommandConflict { .. } => {
                            imp.cli_command_row.add_css_class("error");
                            imp.cli_warning_label.set_text(&issue.user_message());
                            imp.cli_warning_row.set_visible(true);
                        }
                        InstallValidationIssue::AppArmorProfileUnavailable { .. } => {}
                    }
                }
            }
            None => {
                imp.submit_button.set_sensitive(false);
                imp.validation_banner.set_revealed(false);
            }
        }
    }

    fn open_custom_icon_chooser(&self) {
        let filter = build_file_filter(
            "Icon Images (SVG, PNG, ICO)",
            &[&["*.svg", "*.png", "*.ico"]],
        );

        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);

        let file_dialog = gtk4::FileDialog::builder()
            .title("Choose Application Icon")
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();

        let parent_window = self.root().and_downcast::<gtk4::Window>();
        file_dialog.open(
            parent_window.as_ref(),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |result| {
                    let Ok(file) = result else {
                        return;
                    };
                    let Some(path) = file.path() else {
                        return;
                    };

                    if let Some(state) = dialog.imp().form_state.borrow_mut().as_mut() {
                        state.set_custom_icon(path);
                    }
                    dialog.rebuild_icon_tiles();
                    dialog.refresh_preview_icon();
                    dialog.revalidate_and_refresh();
                }
            ),
        );
    }

    fn open_custom_executable_chooser(&self) {
        let initial_folder_path: Option<PathBuf> = {
            let guard = self.imp().form_state.borrow();
            guard.as_ref().and_then(|state| {
                if state.browse_root.is_dir() {
                    Some(state.browse_root.clone())
                } else {
                    state.source_path.parent().map(std::path::Path::to_path_buf)
                }
            })
        };

        let builder = gtk4::FileDialog::builder()
            .title("Choose Application Executable")
            .modal(true);

        let file_dialog = if let Some(folder) = initial_folder_path {
            builder.initial_folder(&gio::File::for_path(folder)).build()
        } else {
            builder.build()
        };

        let parent_window = self.root().and_downcast::<gtk4::Window>();
        file_dialog.open(
            parent_window.as_ref(),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |result| {
                    let Ok(file) = result else {
                        return;
                    };
                    let Some(path) = file.path() else {
                        return;
                    };

                    let accepted = dialog
                        .imp()
                        .form_state
                        .borrow_mut()
                        .as_mut()
                        .is_some_and(|state| state.set_custom_executable(&path));

                    if !accepted {
                        dialog.imp().validation_banner.set_title(
                            "Selected executable must be inside the application folder.",
                        );
                        dialog.imp().validation_banner.set_revealed(true);
                        return;
                    }

                    dialog.rebuild_executable_dropdown();
                    dialog.refresh_apparmor_ui();
                    dialog.revalidate_and_refresh();
                }
            ),
        );
    }

    fn trigger_submit(&self) {
        if !self.imp().stage.borrow().allows_submit() {
            return;
        }

        let submission = {
            let guard = self.imp().form_state.borrow();
            guard.as_ref().and_then(|state| {
                let result = state.validate_submission();
                match result {
                    Ok(request) if state.has_unsaved_edit_changes(&request) => Some(Ok(request)),
                    Ok(_) => None,
                    Err(issues) => Some(Err(issues)),
                }
            })
        };

        match submission {
            Some(Ok(request)) => {
                let callback = self.imp().on_submit.borrow().clone();
                if let Some(cb) = callback {
                    cb(request);
                }
            }
            Some(Err(_)) | None => {
                self.revalidate_and_refresh();
            }
        }
    }

    fn trigger_cancel(&self) {
        self.emit_cancel_once();
        self.close();
    }
}

fn apply_icon_source_to_image(image: &gtk4::Image, source: &IconSource) {
    let path = match source {
        IconSource::GenericFallback => None,
        IconSource::File(path) => Some(path.as_path()),
    };
    set_image_from_path_or_fallback(image, path);
}
