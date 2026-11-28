use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4::{gdk, gio, glib};
use libadwaita as adw;

use crate::ui::install_model::{
    AppImagePayloadMode, CliCommandOrigin, EnvironmentVariableEntry, IconSource,
    InstallDialogStage, InstallFormState, InstallInspectionDraft, InstallRequest,
    InstallTargetMode, InstallValidationIssue, SourceFileAction, format_byte_size,
};

#[derive(Clone)]
pub(super) struct EnvRowWidgets {
    container: gtk4::Box,
    key_entry: gtk4::Entry,
}

pub(super) type SubmitCallback = Rc<dyn Fn(InstallRequest)>;
pub(super) type CancelCallback = Rc<dyn Fn()>;

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::glib;
    use libadwaita as adw;

    use super::{CancelCallback, EnvRowWidgets, SubmitCallback};
    use crate::ui::install_model::{InstallDialogStage, InstallFormState};

    #[derive(gtk4::CompositeTemplate)]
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
        pub(super) env_row_widgets: RefCell<Vec<EnvRowWidgets>>,
        pub(super) on_submit: RefCell<Option<SubmitCallback>>,
        pub(super) on_cancel: RefCell<Option<CancelCallback>>,
    }

    impl Default for LooseleafInstallDialog {
        fn default() -> Self {
            Self {
                cancel_button: TemplateChild::default(),
                header_title: TemplateChild::default(),
                submit_button: TemplateChild::default(),
                smart_match_banner: TemplateChild::default(),
                validation_banner: TemplateChild::default(),
                stage_stack: TemplateChild::default(),
                inspecting_message_label: TemplateChild::default(),
                preview_icon_image: TemplateChild::default(),
                source_name_label: TemplateChild::default(),
                source_meta_label: TemplateChild::default(),
                icon_tiles_box: TemplateChild::default(),
                choose_icon_button: TemplateChild::default(),
                name_row: TemplateChild::default(),
                executable_row: TemplateChild::default(),
                choose_executable_button: TemplateChild::default(),
                source_action_row: TemplateChild::default(),
                source_action_toggle_group: TemplateChild::default(),
                unpacked_switch_row: TemplateChild::default(),
                launch_args_row: TemplateChild::default(),
                add_env_button: TemplateChild::default(),
                env_list_row: TemplateChild::default(),
                env_rows_box: TemplateChild::default(),
                categories_row: TemplateChild::default(),
                wm_class_row: TemplateChild::default(),
                terminal_row: TemplateChild::default(),
                cli_symlink_row: TemplateChild::default(),
                cli_command_row: TemplateChild::default(),
                cli_warning_row: TemplateChild::default(),
                cli_warning_label: TemplateChild::default(),
                installing_title_label: TemplateChild::default(),
                installing_message_label: TemplateChild::default(),
                installing_progress_bar: TemplateChild::default(),
                error_status_page: TemplateChild::default(),
                error_close_button: TemplateChild::default(),
                form_state: RefCell::new(None),
                stage: RefCell::new(InstallDialogStage::Configure),
                is_syncing_ui: Cell::new(false),
                env_row_widgets: RefCell::new(Vec::new()),
                on_submit: RefCell::new(None),
                on_cancel: RefCell::new(None),
            }
        }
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
    /// Creates an install dialog initialized in the `Configure` stage for `draft`.
    #[must_use]
    pub fn new(draft: &InstallInspectionDraft) -> Self {
        let dialog: Self = glib::Object::new();
        dialog.apply_inspection_draft(draft);
        dialog
    }

    /// Creates an install dialog initialized in the `Inspecting` progress stage.
    #[must_use]
    pub fn new_inspecting(source_label: &str) -> Self {
        let dialog: Self = glib::Object::new();
        dialog.set_stage(InstallDialogStage::Inspecting {
            message: format!("Scanning {source_label}…"),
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
        let state = InstallFormState::from_draft(draft);
        *self.imp().form_state.borrow_mut() = Some(state);
        self.sync_widgets_from_state();
        self.set_stage(InstallDialogStage::Configure);
    }

    /// Transitions the dialog to a new lifecycle stage and updates chrome accordingly.
    pub fn set_stage(&self, stage: InstallDialogStage) {
        let imp = self.imp();

        imp.stage_stack
            .set_visible_child_name(stage.stack_page_name());

        match &stage {
            InstallDialogStage::Inspecting { message } => {
                imp.inspecting_message_label.set_text(message);
                imp.smart_match_banner.set_revealed(false);
                imp.validation_banner.set_revealed(false);
            }
            InstallDialogStage::Configure => {
                self.refresh_smart_match_and_headers();
            }
            InstallDialogStage::Installing { message, fraction } => {
                let app_name = imp
                    .form_state
                    .borrow()
                    .as_ref()
                    .map(|state| state.app_name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "Application".to_owned());

                imp.installing_title_label
                    .set_text(&format!("Installing {app_name}…"));
                imp.installing_message_label.set_text(message);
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
                imp.error_status_page.set_title(title);
                imp.error_status_page.set_description(Some(detail));
                imp.smart_match_banner.set_revealed(false);
                imp.validation_banner.set_revealed(false);
            }
        }

        *imp.stage.borrow_mut() = stage;
        self.revalidate_and_refresh();
    }

    /// Registers a callback invoked with the validated [`InstallRequest`] on submit.
    pub fn connect_submit<F: Fn(InstallRequest) + 'static>(&self, callback: F) {
        *self.imp().on_submit.borrow_mut() = Some(Rc::new(callback));
    }

    /// Registers a callback invoked when the user cancels or closes from the error state.
    pub fn connect_cancel<F: Fn() + 'static>(&self, callback: F) {
        *self.imp().on_cancel.borrow_mut() = Some(Rc::new(callback));
    }

    fn connect_signals(&self) {
        self.connect_header_and_picker_signals();
        self.connect_core_form_signals();
        self.connect_advanced_text_signals();
        self.connect_advanced_toggle_signals();
    }

    fn connect_header_and_picker_signals(&self) {
        let imp = self.imp();

        imp.cancel_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| dialog.trigger_cancel()
        ));

        imp.error_close_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| dialog.trigger_cancel()
        ));

        imp.submit_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| dialog.trigger_submit()
        ));

        imp.smart_match_banner.connect_button_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                {
                    let mut guard = dialog.imp().form_state.borrow_mut();
                    if let Some(state) = guard.as_mut() {
                        state.toggle_target_mode();
                    }
                }
                dialog.refresh_smart_match_and_headers();
            }
        ));

        imp.choose_icon_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| dialog.open_custom_icon_chooser()
        ));

        imp.choose_executable_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| dialog.open_custom_executable_chooser()
        ));
    }

    fn connect_core_form_signals(&self) {
        let imp = self.imp();

        imp.name_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                let updated_cli = {
                    let mut guard = imp.form_state.borrow_mut();
                    let Some(state) = guard.as_mut() else {
                        return;
                    };
                    state.set_app_name(row.text().to_string());
                    (state.cli_command_origin == CliCommandOrigin::AutoDerived)
                        .then(|| state.cli_symlink_name.clone())
                };

                if let Some(cli_name) = updated_cli {
                    imp.is_syncing_ui.set(true);
                    imp.cli_command_row.set_text(&cli_name);
                    imp.is_syncing_ui.set(false);
                }

                dialog.revalidate_and_refresh();
            }
        ));

        imp.executable_row.connect_selected_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                let selected_index = row.selected() as usize;
                let mut guard = imp.form_state.borrow_mut();
                if let Some(state) = guard.as_mut() {
                    state.selected_executable = state
                        .executable_candidates
                        .get(selected_index)
                        .map(|candidate| candidate.relative_path.clone());
                }
            }
        ));

        imp.source_action_toggle_group
            .connect_active_name_notify(glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |group| {
                    let imp = dialog.imp();
                    if imp.is_syncing_ui.get() {
                        return;
                    }

                    let Some(name) = group.active_name() else {
                        return;
                    };
                    let Some(action) = SourceFileAction::from_toggle_name(name.as_str()) else {
                        return;
                    };

                    {
                        let mut guard = imp.form_state.borrow_mut();
                        if let Some(state) = guard.as_mut() {
                            state.source_action = action;
                        }
                    }

                    imp.source_action_row.set_subtitle(action.subtitle());
                }
            ));

        imp.unpacked_switch_row.connect_active_notify(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                if let Some(state) = imp.form_state.borrow_mut().as_mut() {
                    state.appimage_mode = if row.is_active() {
                        AppImagePayloadMode::Unpacked
                    } else {
                        AppImagePayloadMode::SingleFile
                    };
                }
            }
        ));
    }

    fn connect_advanced_text_signals(&self) {
        let imp = self.imp();

        imp.launch_args_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                {
                    let mut guard = imp.form_state.borrow_mut();
                    if let Some(state) = guard.as_mut() {
                        state.launch_arguments_text = row.text().to_string();
                    }
                }
                dialog.revalidate_and_refresh();
            }
        ));

        imp.categories_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                if let Some(state) = imp.form_state.borrow_mut().as_mut() {
                    state.categories_text = row.text().to_string();
                }
            }
        ));

        imp.wm_class_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                if let Some(state) = imp.form_state.borrow_mut().as_mut() {
                    state.startup_wm_class = row.text().to_string();
                }
            }
        ));

        imp.cli_command_row.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |row| {
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                {
                    let mut guard = imp.form_state.borrow_mut();
                    if let Some(state) = guard.as_mut() {
                        state.set_cli_symlink_name(row.text().to_string());
                    }
                }
                dialog.revalidate_and_refresh();
            }
        ));
    }

    fn connect_advanced_toggle_signals(&self) {
        let imp = self.imp();

        imp.add_env_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                {
                    let mut guard = dialog.imp().form_state.borrow_mut();
                    if let Some(state) = guard.as_mut() {
                        state.environment_variables.push(EnvironmentVariableEntry {
                            key: String::new(),
                            value: String::new(),
                        });
                    }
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
                let imp = dialog.imp();
                if imp.is_syncing_ui.get() {
                    return;
                }

                if let Some(state) = imp.form_state.borrow_mut().as_mut() {
                    state.run_in_terminal = row.is_active();
                }
            }
        ));

        imp.cli_symlink_row
            .connect_enable_expansion_notify(glib::clone!(
                #[weak(rename_to = dialog)]
                self,
                move |row| {
                    let imp = dialog.imp();
                    if imp.is_syncing_ui.get() {
                        return;
                    }

                    {
                        let mut guard = imp.form_state.borrow_mut();
                        if let Some(state) = guard.as_mut() {
                            state.cli_symlink_enabled = row.enables_expansion();
                        }
                    }
                    dialog.revalidate_and_refresh();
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

        imp.source_name_label.set_text(&state.source_display_name);
        let meta_text = state.source_size_bytes.map_or_else(
            || state.package_kind.display_label().to_owned(),
            |bytes| {
                format!(
                    "{} · {}",
                    state.package_kind.display_label(),
                    format_byte_size(bytes)
                )
            },
        );
        imp.source_meta_label.set_text(&meta_text);

        imp.name_row.set_text(&state.app_name);
        imp.unpacked_switch_row
            .set_visible(state.package_kind.supports_unpacked_mode());
        imp.unpacked_switch_row
            .set_active(state.appimage_mode.is_unpacked());

        imp.launch_args_row.set_text(&state.launch_arguments_text);
        imp.categories_row.set_text(&state.categories_text);
        imp.wm_class_row.set_text(&state.startup_wm_class);
        imp.terminal_row.set_active(state.run_in_terminal);
        imp.cli_symlink_row
            .set_enable_expansion(state.cli_symlink_enabled);
        imp.cli_command_row.set_text(&state.cli_symlink_name);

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
        self.revalidate_and_refresh();
    }

    fn rebuild_executable_dropdown(&self) {
        let imp = self.imp();
        let snapshot = imp.form_state.borrow().clone();
        let Some(state) = snapshot else {
            return;
        };

        imp.executable_row
            .set_visible(state.package_kind.shows_executable_selector());

        let labels: Vec<&str> = if state.executable_candidates.is_empty() {
            vec!["Auto-detect on install"]
        } else {
            state
                .executable_candidates
                .iter()
                .map(|candidate| candidate.display_label.as_str())
                .collect()
        };

        let selected_index = state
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
        while let Some(child) = imp.icon_tiles_box.first_child() {
            imp.icon_tiles_box.remove(&child);
        }

        let snapshot = imp.form_state.borrow().clone();
        let Some(state) = snapshot else {
            return;
        };

        imp.is_syncing_ui.set(true);

        let mut first_toggle: Option<gtk4::ToggleButton> = None;
        for candidate in state.icon_candidates {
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
                .active(candidate.id == state.selected_icon_id)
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
                    if !btn.is_active() || dialog.imp().is_syncing_ui.get() {
                        return;
                    }

                    if let Some(form) = dialog.imp().form_state.borrow_mut().as_mut() {
                        form.selected_icon_id.clone_from(&candidate_id);
                    }
                    dialog.refresh_preview_icon();
                }
            ));

            imp.icon_tiles_box.append(&toggle);
        }

        imp.is_syncing_ui.set(false);
    }

    fn rebuild_env_rows(&self) {
        let imp = self.imp();
        while let Some(child) = imp.env_rows_box.first_child() {
            imp.env_rows_box.remove(&child);
        }
        imp.env_row_widgets.borrow_mut().clear();

        let entries = {
            let guard = imp.form_state.borrow();
            guard
                .as_ref()
                .map(|state| state.environment_variables.clone())
                .unwrap_or_default()
        };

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
                if dialog.imp().is_syncing_ui.get() {
                    return;
                }

                {
                    let mut guard = dialog.imp().form_state.borrow_mut();
                    if let Some(state) = guard.as_mut()
                        && let Some(item) = state.environment_variables.get_mut(row_index)
                    {
                        item.key = widget.text().to_string();
                    }
                }
                dialog.revalidate_and_refresh();
            }
        ));

        value_entry.connect_changed(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |widget| {
                if dialog.imp().is_syncing_ui.get() {
                    return;
                }

                {
                    let mut guard = dialog.imp().form_state.borrow_mut();
                    if let Some(state) = guard.as_mut()
                        && let Some(item) = state.environment_variables.get_mut(row_index)
                    {
                        item.value = widget.text().to_string();
                    }
                }
                dialog.revalidate_and_refresh();
            }
        ));

        remove_button.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            self,
            move |_| {
                {
                    let mut guard = dialog.imp().form_state.borrow_mut();
                    if let Some(state) = guard.as_mut()
                        && row_index < state.environment_variables.len()
                    {
                        state.environment_variables.remove(row_index);
                    }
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

        let (target_mode, existing_match) = {
            let guard = imp.form_state.borrow();
            guard
                .as_ref()
                .map_or((InstallTargetMode::NewInstall, None), |state| {
                    (state.target_mode.clone(), state.existing_match.clone())
                })
        };

        match target_mode {
            InstallTargetMode::UpdateExisting { display_name, .. } => {
                self.set_title("Update Application");
                imp.header_title.set_title("Update Application");
                imp.submit_button.set_label("Update");

                if stage_allows_configure {
                    imp.smart_match_banner.set_title(&format!(
                        "Matches installed app “{display_name}”. Existing installation will be updated."
                    ));
                    imp.smart_match_banner
                        .set_button_label(Some("Install Separately"));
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

    fn revalidate_and_refresh(&self) {
        let imp = self.imp();
        let allows_submit = imp.stage.borrow().allows_submit();

        if !allows_submit {
            imp.submit_button.set_sensitive(false);
            imp.validation_banner.set_revealed(false);
            return;
        }

        let validation = {
            let guard = imp.form_state.borrow();
            guard.as_ref().map(InstallFormState::validate)
        };

        imp.name_row.remove_css_class("error");
        imp.launch_args_row.remove_css_class("error");
        imp.cli_command_row.remove_css_class("error");
        imp.cli_warning_row.set_visible(false);
        for row in imp.env_row_widgets.borrow().iter() {
            row.key_entry.remove_css_class("error");
            row.container.set_tooltip_text(None);
        }

        match validation {
            Some(Ok(_)) => {
                imp.submit_button.set_sensitive(true);
                imp.validation_banner.set_revealed(false);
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
                        InstallValidationIssue::UnclosedArgumentQuote => {
                            imp.launch_args_row.add_css_class("error");
                        }
                        InstallValidationIssue::InvalidEnvironmentKey { row_index, .. }
                        | InstallValidationIssue::EmptyEnvironmentKeyWithValue { row_index } => {
                            if let Some(row) = imp.env_row_widgets.borrow().get(*row_index) {
                                row.key_entry.add_css_class("error");
                                row.container.set_tooltip_text(Some(&issue.user_message()));
                            }
                        }
                        InstallValidationIssue::InvalidCliCommandName { .. } => {
                            imp.cli_command_row.add_css_class("error");
                            imp.cli_warning_label.set_text(&issue.user_message());
                            imp.cli_warning_row.set_visible(true);
                        }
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
        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("Icon Images (SVG, PNG, ICO, XPM)"));
        for pattern in ["*.svg", "*.svgz", "*.png", "*.ico", "*.xpm"] {
            filter.add_pattern(pattern);
        }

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

                    {
                        let mut guard = dialog.imp().form_state.borrow_mut();
                        if let Some(state) = guard.as_mut() {
                            state.set_custom_icon(path);
                        }
                    }
                    dialog.rebuild_icon_tiles();
                    dialog.refresh_preview_icon();
                }
            ),
        );
    }

    fn open_custom_executable_chooser(&self) {
        let initial_folder_path: Option<PathBuf> = {
            let guard = self.imp().form_state.borrow();
            guard.as_ref().and_then(|state| {
                if state.package_kind.shows_executable_selector() && state.source_path.is_dir() {
                    Some(state.source_path.clone())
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

                    {
                        let mut guard = dialog.imp().form_state.borrow_mut();
                        if let Some(state) = guard.as_mut() {
                            state.set_custom_executable(&path);
                        }
                    }
                    dialog.rebuild_executable_dropdown();
                }
            ),
        );
    }

    fn trigger_submit(&self) {
        let validation = {
            let guard = self.imp().form_state.borrow();
            guard.as_ref().map(InstallFormState::validate)
        };

        match validation {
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
        let callback = self.imp().on_cancel.borrow().clone();
        if let Some(cb) = callback {
            cb();
        }
        self.close();
    }
}

fn apply_icon_source_to_image(image: &gtk4::Image, source: &IconSource) {
    match source {
        IconSource::GenericFallback => {
            image.set_icon_name(Some("application-x-executable-symbolic"));
        }
        IconSource::DiscoveredFile { path, .. } | IconSource::CustomFile { path } => {
            let file = gio::File::for_path(path);
            if let Ok(texture) = gdk::Texture::from_file(&file) {
                image.set_paintable(Some(&texture));
            } else {
                image.set_icon_name(Some("application-x-executable-symbolic"));
            }
        }
    }
}
