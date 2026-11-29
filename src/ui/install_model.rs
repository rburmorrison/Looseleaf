use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::core::apparmor::{
    AppArmorAbi, AppArmorManagedState, AppArmorProfileSpec, AppArmorTargetResolution,
    profile_file_name, render_apparmor_profile, resolve_apparmor_target_relpath,
};
pub use crate::core::cli_wrapper::is_valid_cli_command;
use crate::core::desktop_entry::is_valid_mime_type;
#[cfg(test)]
use crate::core::heuristics::derive_display_name;
use crate::core::heuristics::{default_cli_slug, derive_cli_slug};
use crate::core::preferences::{
    AppImageInstallMode, ArchiveSourceHandling, InstallDefaults, PackageSourceHandling,
};
use crate::core::types::{AppId, ManifestPackageKind};
use crate::core::update_match::allocate_unique_app_id;
use crate::extract::scanner::file_starts_with_shebang;

const KIBIBYTE: u64 = 1024;
const MEBIBYTE: u64 = 1024 * KIBIBYTE;
const GIBIBYTE: u64 = 1024 * MEBIBYTE;

/// Stable tile ID for the currently installed app icon in update mode.
pub const EXISTING_ICON_ID: &str = "existing";
/// Stable tile ID for the generic fallback application icon.
pub const FALLBACK_ICON_ID: &str = "fallback";
/// Stable tile ID for a user-selected custom icon image.
pub const CUSTOM_ICON_ID: &str = "custom";

/// Supported input package formats recognized by the installation UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPackageKind {
    /// Single-file `AppImage` package.
    AppImage,
    /// Loose application directory on disk.
    Directory,
    /// Compressed archive (`.tar.*` or `.zip`).
    Archive,
    /// Standalone executable binary or script.
    StandaloneBinary,
}

impl InstallPackageKind {
    /// Returns a human-readable label for this package format.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::AppImage => "AppImage",
            Self::Directory => "Directory",
            Self::Archive => "Archive",
            Self::StandaloneBinary => "Standalone Binary",
        }
    }

    /// Reports whether the "Install Unpacked" option applies to this format.
    #[must_use]
    pub const fn supports_unpacked_mode(self) -> bool {
        matches!(self, Self::AppImage)
    }

    /// Reports whether the executable selector row should be shown in Configure.
    #[must_use]
    pub const fn shows_executable_selector(self) -> bool {
        matches!(self, Self::Directory | Self::Archive)
    }

    /// Returns the default source-file handling action for this package format.
    #[must_use]
    pub const fn default_source_action(self) -> SourceFileAction {
        match self {
            Self::Archive => SourceFileAction::KeepOriginal,
            Self::AppImage | Self::Directory | Self::StandaloneBinary => {
                SourceFileAction::MoveToManaged
            }
        }
    }

    /// Returns the two mutually exclusive source-file actions offered in the UI.
    #[must_use]
    pub const fn available_source_actions(self) -> [SourceFileAction; 2] {
        match self {
            Self::Archive => [
                SourceFileAction::KeepOriginal,
                SourceFileAction::TrashOriginal,
            ],
            Self::AppImage | Self::Directory | Self::StandaloneBinary => [
                SourceFileAction::MoveToManaged,
                SourceFileAction::CopyKeepOriginal,
            ],
        }
    }
}

/// How Looseleaf handles the original source file or directory after installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFileAction {
    /// Move the source `AppImage`, directory, or binary into managed storage.
    MoveToManaged,
    /// Copy into managed storage and leave the original untouched.
    CopyKeepOriginal,
    /// Extract the archive and keep the original archive file in place.
    KeepOriginal,
    /// Extract the archive and move the original archive file to Trash.
    TrashOriginal,
}

impl SourceFileAction {
    /// Returns the stable `AdwToggle` identifier name for this action.
    #[must_use]
    pub const fn toggle_name(self) -> &'static str {
        match self {
            Self::MoveToManaged => "move",
            Self::CopyKeepOriginal => "copy",
            Self::KeepOriginal => "keep",
            Self::TrashOriginal => "trash",
        }
    }

    /// Returns the concise segmented-toggle label for this action.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::MoveToManaged => "Move",
            Self::CopyKeepOriginal => "Copy",
            Self::KeepOriginal => "Keep",
            Self::TrashOriginal => "Trash",
        }
    }

    /// Returns an explanatory subtitle describing what happens to the source item.
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::MoveToManaged => "Move into Looseleaf's managed folder",
            Self::CopyKeepOriginal => "Copy and leave the original untouched",
            Self::KeepOriginal => "Leave the original archive in place",
            Self::TrashOriginal => "Move the original archive to Trash after install",
        }
    }

    /// Parses a `SourceFileAction` from an `AdwToggle` name.
    #[must_use]
    pub fn from_toggle_name(name: &str) -> Option<Self> {
        match name {
            "move" => Some(Self::MoveToManaged),
            "copy" => Some(Self::CopyKeepOriginal),
            "keep" => Some(Self::KeepOriginal),
            "trash" => Some(Self::TrashOriginal),
            _ => None,
        }
    }

    /// Resolves the pre-selected source action for `package_kind` from user [`InstallDefaults`].
    #[must_use]
    pub const fn from_install_defaults(
        package_kind: InstallPackageKind,
        defaults: &InstallDefaults,
    ) -> Self {
        match package_kind {
            InstallPackageKind::Archive => match defaults.archive_source_handling {
                ArchiveSourceHandling::KeepOriginal => Self::KeepOriginal,
                ArchiveSourceHandling::TrashOriginal => Self::TrashOriginal,
            },
            InstallPackageKind::AppImage
            | InstallPackageKind::Directory
            | InstallPackageKind::StandaloneBinary => match defaults.package_source_handling {
                PackageSourceHandling::MoveToManaged => Self::MoveToManaged,
                PackageSourceHandling::CopyKeepOriginal => Self::CopyKeepOriginal,
            },
        }
    }
}

/// Active presentation stage of the installation dialog.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum InstallDialogStage {
    /// Passive inspection is running before configuration can begin.
    Inspecting { message: String },
    /// Interactive configuration form is active.
    #[default]
    Configure,
    /// Installation commit is in progress.
    Installing {
        message: String,
        fraction: Option<f64>,
    },
    /// Fatal error state preventing installation.
    Error { title: String, detail: String },
}

impl InstallDialogStage {
    /// Returns the `GtkStack` child name corresponding to this stage.
    #[must_use]
    pub const fn stack_page_name(&self) -> &'static str {
        match self {
            Self::Inspecting { .. } => "inspecting",
            Self::Configure => "configure",
            Self::Installing { .. } => "installing",
            Self::Error { .. } => "error",
        }
    }

    /// Reports whether the header bar's Install/Update submit button may be enabled.
    #[must_use]
    pub const fn allows_submit(&self) -> bool {
        matches!(self, Self::Configure)
    }
}

/// Whether an update target was auto-detected or explicitly chosen by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTargetOrigin {
    /// Auto-detected during inspection via smart-match heuristics.
    SmartMatch,
    /// Explicitly locked to the application whose Update action was clicked.
    ExplicitUpdate,
}

/// Existing managed application matched during package inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingAppMatch {
    /// Existing Looseleaf application identifier slug.
    pub app_id: String,
    /// Human-readable display name of the installed application.
    pub display_name: String,
    /// Whether this target came from smart-match heuristics or an explicit Update button.
    pub origin: UpdateTargetOrigin,
}

/// Whether submitting the dialog installs a new entry or updates a matched one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTargetMode {
    /// Install as a new managed application.
    NewInstall,
    /// Replace the payload of an already-installed application in place.
    UpdateExisting(ExistingAppMatch),
}

/// Candidate executable displayed in the Configure form's Executable dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableCandidate {
    /// Relative path inside the package root (or full path for an out-of-tree pick).
    pub relative_path: String,
    /// Display string shown in the dropdown.
    pub display_label: String,
    /// Whether this candidate is a `#!` launcher script rather than a native ELF binary.
    pub is_script: bool,
}

/// Existing on-disk `AppArmor` profile status captured during package inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExistingAppArmorDiskProfile {
    /// Looseleaf-owned profile file exists at `/etc/apparmor.d/looseleaf-<app-id>`.
    LooseleafOwned {
        /// Target executable absolute path parsed from the existing profile, if readable.
        target_abs_path: Option<String>,
    },
    /// Symlink or non-Looseleaf file occupies `/etc/apparmor.d/looseleaf-<app-id>`.
    UnownedConflict,
}

/// Live `AppArmor` preview and status computed purely from [`InstallFormState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppArmorPreview {
    /// Whether Chromium/Electron `chrome-sandbox` was detected in the package.
    pub is_prominent: bool,
    /// Destination profile path (`/etc/apparmor.d/looseleaf-<app-id>`).
    pub profile_file_path: String,
    /// Current on-disk profile state relative to the predicted executable target.
    pub state: AppArmorManagedState,
    /// Resolved executable target inside `apps/<app-id>/` or unpacked-AppImage notice.
    pub target_resolution: AppArmorTargetResolution,
    /// Verbatim rendered `AppArmor` profile contents or human-readable explanation.
    pub rendered_profile: Result<String, String>,
}

/// Backing source for an icon choice in the Install dialog's icon strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSource {
    /// Generic system icon used when no package or custom icon is selected.
    GenericFallback,
    /// Icon image file discovered in the package or chosen by the user.
    File(PathBuf),
}

/// Selectable icon tile shown in the Icon Picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconCandidate {
    /// Stable identifier within the dialog's icon list.
    pub id: String,
    /// Backing source for preview rendering and submission.
    pub source: IconSource,
    /// Short caption rendered beneath the icon tile.
    pub caption: String,
}

/// Single `KEY=VALUE` environment variable configured for launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentVariableEntry {
    /// Environment variable name.
    pub key: String,
    /// Environment variable value.
    pub value: String,
}

/// Snapshot of editable form fields used to swap between detected defaults and saved updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallFormPreset {
    /// Display name for the application.
    pub app_name: String,
    /// Desktop entry description (`Comment=`).
    pub comment: String,
    /// Selected icon tile identifier.
    pub selected_icon_id: String,
    /// Selected executable relative path, if any.
    pub selected_executable: Option<String>,
    /// `AppImage` payload mode (`SingleFile` or `Unpacked`).
    pub appimage_mode: AppImagePayloadMode,
    /// Shell-style launch arguments text.
    pub launch_arguments_text: String,
    /// Environment variable rows.
    pub environment_variables: Vec<EnvironmentVariableEntry>,
    /// Semicolon-separated categories text.
    pub categories_text: String,
    /// `StartupWMClass` override string.
    pub startup_wm_class: String,
    /// Semicolon-separated `FreeDesktop` MIME types and URL schemes (`MimeType=`).
    pub mime_types_text: String,
    /// Whether the application runs inside a terminal.
    pub run_in_terminal: bool,
    /// Whether to expose a command in `~/.local/bin`.
    pub cli_symlink_enabled: bool,
    /// CLI command name inside `~/.local/bin`.
    pub cli_symlink_name: String,
    /// Opt-in consent to install/update a per-app `AppArmor` profile (`false` by default).
    pub install_apparmor_profile: bool,
    /// Optional non-blocking notice banner text.
    pub notice_message: Option<String>,
}

/// Immutable target metadata for editing an already-installed Looseleaf application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditAppTarget {
    /// Unique Looseleaf application identifier slug.
    pub app_id: String,
    /// Installed storage layout of the application.
    pub package_kind: ManifestPackageKind,
}

/// Inspection snapshot used to initialize `LooseleafInstallDialog` in edit mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditInspectionDraft {
    /// Immutable identifier and storage layout of the installed app.
    pub target: EditAppTarget,
    /// Installed payload size in bytes from the manifest.
    pub installed_size_bytes: u64,
    /// Directory opened when browsing for a custom executable.
    pub browse_root: PathBuf,
    /// Ranked executable candidates discovered in the installed payload.
    pub executable_candidates: Vec<ExecutableCandidate>,
    /// Selectable icon candidates, always including at least the generic fallback.
    pub icon_candidates: Vec<IconCandidate>,
    /// Saved editable form fields loaded from the installed manifest.
    pub initial_preset: InstallFormPreset,
    /// Whether the previously saved executable could not be found on disk.
    pub saved_executable_missing: bool,
    /// Formatted CLI bin folder displayed in the "Expose in PATH" subtitle.
    pub cli_bin_dir_display: String,
}

/// Inspection snapshot used to initialize or refresh `LooseleafInstallDialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallInspectionDraft {
    /// Original path selected or dropped by the user.
    pub source_path: PathBuf,
    /// Filename or folder name shown in the dialog header summary.
    pub source_display_name: String,
    /// Source file size in bytes when known.
    pub source_size_bytes: Option<u64>,
    /// Classified package format.
    pub package_kind: InstallPackageKind,
    /// Directory opened when browsing for a custom executable (e.g. staged payload for archives).
    pub browse_root: PathBuf,
    /// Whether the "Install Unpacked" toggle is supported for this package.
    pub supports_unpacked_mode: bool,
    /// Ranked executable candidates discovered in the package.
    pub executable_candidates: Vec<ExecutableCandidate>,
    /// Selectable icon candidates, always including at least the generic fallback.
    pub icon_candidates: Vec<IconCandidate>,
    /// Optional match against an already-installed Looseleaf application.
    pub existing_match: Option<ExistingAppMatch>,
    /// Detected default editable form fields.
    pub detected_preset: InstallFormPreset,
    /// Saved customizations to pre-populate when `existing_match` is active.
    pub existing_preset: Option<InstallFormPreset>,
    /// High-risk generic `MimeType` values stripped during discovery.
    pub blocked_mime_types: Vec<String>,
    /// Host `AppArmor` ABI when unprivileged userns restrictions and tooling are active.
    pub host_apparmor_abi: Option<AppArmorAbi>,
    /// Invoking user's numeric UID used to namespace per-user `AppArmor` profiles.
    pub owner_uid: u32,
    /// Resolved managed apps directory used to compute accurate profile paths.
    pub apps_dir: PathBuf,
    /// Existing installed `app_id` slugs for accurate collision-free ID prediction.
    pub existing_app_ids: Vec<String>,
    /// Whether `chrome-sandbox` was detected inside the package.
    pub detected_chromium_sandbox: bool,
    /// Relative path to `chrome-sandbox` inside the source payload, if found.
    pub chrome_sandbox_relpath: Option<String>,
    /// Relative path to a sibling ELF binary next to `chrome-sandbox`, if found.
    pub sandbox_sibling_elf_relpath: Option<String>,
    /// On-disk `AppArmor` profile status for a matched existing app, if any.
    pub existing_apparmor_profile: Option<ExistingAppArmorDiskProfile>,
    /// Pre-selected source handling action derived from user preferences.
    pub default_source_action: SourceFileAction,
    /// Formatted CLI bin folder displayed in the "Expose in PATH" subtitle.
    pub cli_bin_dir_display: String,
}

/// Whether an `AppImage` is kept as a single file or unpacked into `payload/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppImagePayloadMode {
    /// Keep the single `.AppImage` file.
    SingleFile,
    /// Extract the `SquashFS` payload into `payload/`.
    Unpacked,
}

impl AppImagePayloadMode {
    /// Converts a persisted [`AppImageInstallMode`] preference into [`AppImagePayloadMode`].
    #[must_use]
    pub const fn from_preference(mode: AppImageInstallMode) -> Self {
        match mode {
            AppImageInstallMode::SingleFile => Self::SingleFile,
            AppImageInstallMode::Unpacked => Self::Unpacked,
        }
    }

    /// Reports whether this mode extracts the `AppImage` payload.
    #[must_use]
    pub const fn is_unpacked(self) -> bool {
        matches!(self, Self::Unpacked)
    }
}

/// Tracks whether the CLI symlink command name is derived or user-edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCommandOrigin {
    /// Automatically tracks the derived slug of `app_name`.
    AutoDerived,
    /// Explicitly edited by the user.
    UserEdited,
}

/// Active lifecycle mode of [`InstallFormState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormMode {
    /// Installing a new package or updating an existing one with a new payload.
    InstallOrUpdate,
    /// Editing an already-installed application's details without touching its payload.
    Edit {
        /// Immutable target identifier and storage layout.
        target: EditAppTarget,
        /// Baseline validated edit request captured on open for dirty tracking.
        initial_request: Option<Box<EditAppRequest>>,
    },
}

/// Mutable form state edited inside `LooseleafInstallDialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallFormState {
    /// Active lifecycle mode (`InstallOrUpdate` or `Edit`).
    pub mode: FormMode,
    /// Original path selected or dropped by the user.
    pub source_path: PathBuf,
    /// Filename or folder name shown in the dialog header summary.
    pub source_display_name: String,
    /// Source file size in bytes when known.
    pub source_size_bytes: Option<u64>,
    /// Classified package format.
    pub package_kind: InstallPackageKind,
    /// Directory opened when choosing a custom executable.
    pub browse_root: PathBuf,
    /// Whether the "Install Unpacked" toggle applies to this package.
    pub supports_unpacked_mode: bool,
    /// Optional matched existing application.
    pub existing_match: Option<ExistingAppMatch>,
    /// Freshly detected defaults saved for toggling back to "Install Separately".
    pub detected_preset: InstallFormPreset,
    /// Saved customizations from the matched existing app, if any.
    pub existing_preset: Option<InstallFormPreset>,
    /// Active install target mode (`NewInstall` or `UpdateExisting`).
    pub target_mode: InstallTargetMode,
    /// Available executable candidates in dropdown order.
    pub executable_candidates: Vec<ExecutableCandidate>,
    /// Available icon candidates in tile-strip order.
    pub icon_candidates: Vec<IconCandidate>,
    /// Selected source-file handling action.
    pub source_action: SourceFileAction,
    /// High-risk generic `MimeType` values blocked from automatic registration.
    pub blocked_mime_types: Vec<String>,
    /// Live collision error reported when `~/.local/bin/<cmd>` is occupied by a foreign file.
    pub cli_conflict_message: Option<String>,
    /// Tracks whether the user manually customized `cli_symlink_name`.
    pub cli_command_origin: CliCommandOrigin,
    /// Host `AppArmor` ABI when userns restrictions are active.
    pub host_apparmor_abi: Option<AppArmorAbi>,
    /// Invoking user's numeric UID used to namespace per-user `AppArmor` profiles.
    pub owner_uid: u32,
    /// Managed apps directory used to compute exact `AppArmor` target paths.
    pub apps_dir: PathBuf,
    /// Existing installed `app_id` slugs for collision-free ID prediction.
    pub existing_app_ids: Vec<String>,
    /// Whether `chrome-sandbox` was detected inside the package.
    pub detected_chromium_sandbox: bool,
    /// Relative path to `chrome-sandbox` inside the source payload, if found.
    pub chrome_sandbox_relpath: Option<String>,
    /// Relative path to a sibling ELF binary next to `chrome-sandbox`, if found.
    pub sandbox_sibling_elf_relpath: Option<String>,
    /// On-disk `AppArmor` profile status for `existing_match`, if any.
    pub existing_apparmor_profile: Option<ExistingAppArmorDiskProfile>,
    /// Formatted CLI bin folder displayed in the "Expose in PATH" subtitle.
    pub cli_bin_dir_display: String,
    /// Current editable form fields.
    pub fields: InstallFormPreset,
}

impl InstallFormState {
    /// Initializes an editable form state from an inspection draft.
    #[must_use]
    pub fn from_draft(draft: &InstallInspectionDraft) -> Self {
        let target_mode = draft.existing_match.clone().map_or(
            InstallTargetMode::NewInstall,
            InstallTargetMode::UpdateExisting,
        );

        let mut detected_preset = draft.detected_preset.clone();
        if detected_preset.cli_symlink_name.is_empty() {
            detected_preset.cli_symlink_name = default_cli_slug(&detected_preset.app_name);
        }

        let mut fields = draft
            .existing_match
            .as_ref()
            .and(draft.existing_preset.as_ref())
            .unwrap_or(&detected_preset)
            .clone();
        if fields.notice_message.is_none() {
            fields
                .notice_message
                .clone_from(&detected_preset.notice_message);
        }

        let cli_command_origin = if fields.cli_symlink_name == derive_cli_slug(&fields.app_name) {
            CliCommandOrigin::AutoDerived
        } else {
            CliCommandOrigin::UserEdited
        };

        Self {
            mode: FormMode::InstallOrUpdate,
            source_path: draft.source_path.clone(),
            source_display_name: draft.source_display_name.clone(),
            source_size_bytes: draft.source_size_bytes,
            package_kind: draft.package_kind,
            browse_root: draft.browse_root.clone(),
            supports_unpacked_mode: draft.supports_unpacked_mode,
            existing_match: draft.existing_match.clone(),
            detected_preset,
            existing_preset: draft.existing_preset.clone(),
            target_mode,
            executable_candidates: draft.executable_candidates.clone(),
            icon_candidates: draft.icon_candidates.clone(),
            source_action: draft.default_source_action,
            blocked_mime_types: draft.blocked_mime_types.clone(),
            cli_conflict_message: None,
            cli_command_origin,
            host_apparmor_abi: draft.host_apparmor_abi,
            owner_uid: draft.owner_uid,
            apps_dir: draft.apps_dir.clone(),
            existing_app_ids: draft.existing_app_ids.clone(),
            detected_chromium_sandbox: draft.detected_chromium_sandbox,
            chrome_sandbox_relpath: draft.chrome_sandbox_relpath.clone(),
            sandbox_sibling_elf_relpath: draft.sandbox_sibling_elf_relpath.clone(),
            existing_apparmor_profile: draft.existing_apparmor_profile.clone(),
            cli_bin_dir_display: draft.cli_bin_dir_display.clone(),
            fields,
        }
    }

    /// Initializes an editable form state for modifying an already-installed application.
    #[must_use]
    pub fn from_edit_draft(draft: &EditInspectionDraft) -> Self {
        let package_kind = match draft.target.package_kind {
            ManifestPackageKind::AppImage => InstallPackageKind::AppImage,
            ManifestPackageKind::AppImageUnpacked | ManifestPackageKind::Directory => {
                InstallPackageKind::Directory
            }
            ManifestPackageKind::Binary => InstallPackageKind::StandaloneBinary,
        };

        let mut fields = draft.initial_preset.clone();
        if fields.cli_symlink_name.is_empty() {
            fields.cli_symlink_name = default_cli_slug(&fields.app_name);
        }

        let mut form = Self {
            mode: FormMode::Edit {
                target: draft.target.clone(),
                initial_request: None,
            },
            source_path: draft.browse_root.clone(),
            source_display_name: fields.app_name.clone(),
            source_size_bytes: Some(draft.installed_size_bytes),
            package_kind,
            browse_root: draft.browse_root.clone(),
            supports_unpacked_mode: false,
            existing_match: None,
            detected_preset: fields.clone(),
            existing_preset: None,
            target_mode: InstallTargetMode::NewInstall,
            executable_candidates: draft.executable_candidates.clone(),
            icon_candidates: draft.icon_candidates.clone(),
            source_action: SourceFileAction::KeepOriginal,
            blocked_mime_types: Vec::new(),
            cli_conflict_message: None,
            // Never auto-rename an existing CLI command when editing the display name.
            cli_command_origin: CliCommandOrigin::UserEdited,
            host_apparmor_abi: None,
            owner_uid: 0,
            apps_dir: PathBuf::new(),
            existing_app_ids: Vec::new(),
            detected_chromium_sandbox: false,
            chrome_sandbox_relpath: None,
            sandbox_sibling_elf_relpath: None,
            existing_apparmor_profile: None,
            cli_bin_dir_display: draft.cli_bin_dir_display.clone(),
            fields,
        };

        let baseline = (!draft.saved_executable_missing)
            .then(|| form.validate_edit().ok().map(Box::new))
            .flatten();
        if let FormMode::Edit {
            initial_request, ..
        } = &mut form.mode
        {
            *initial_request = baseline;
        }

        form
    }

    /// Reports whether the form is editing an already-installed application.
    #[must_use]
    pub const fn is_edit_mode(&self) -> bool {
        matches!(self.mode, FormMode::Edit { .. })
    }

    /// Reports whether the executable selector row should be displayed and required.
    #[must_use]
    pub const fn shows_executable_selector(&self) -> bool {
        match &self.mode {
            FormMode::InstallOrUpdate => self.package_kind.shows_executable_selector(),
            FormMode::Edit { target, .. } => matches!(
                target.package_kind,
                ManifestPackageKind::Directory | ManifestPackageKind::AppImageUnpacked
            ),
        }
    }

    /// Reports whether source-file handling controls apply to this dialog session.
    #[must_use]
    pub const fn shows_source_action(&self) -> bool {
        !self.is_edit_mode()
    }

    /// Reports whether the "Install Unpacked" toggle applies to this dialog session.
    #[must_use]
    pub const fn shows_unpacked_switch(&self) -> bool {
        !self.is_edit_mode() && self.supports_unpacked_mode
    }

    /// Returns the owning `app_id` allowed to keep its existing `~/.local/bin` command.
    #[must_use]
    pub const fn cli_owner_app_id(&self) -> Option<&str> {
        match &self.mode {
            FormMode::Edit { target, .. } => Some(target.app_id.as_str()),
            FormMode::InstallOrUpdate => match &self.target_mode {
                InstallTargetMode::UpdateExisting(matched) => Some(matched.app_id.as_str()),
                InstallTargetMode::NewInstall => None,
            },
        }
    }

    /// Returns the primary title shown in the top summary card of the Configure view.
    #[must_use]
    pub fn summary_title(&self) -> &str {
        match &self.mode {
            FormMode::InstallOrUpdate => &self.source_display_name,
            FormMode::Edit { target, .. } => {
                let trimmed = self.fields.app_name.trim();
                if trimmed.is_empty() {
                    &target.app_id
                } else {
                    trimmed
                }
            }
        }
    }

    /// Returns the metadata subtitle shown in the top summary card of the Configure view.
    #[must_use]
    pub fn summary_meta(&self) -> String {
        let kind_label = match &self.mode {
            FormMode::InstallOrUpdate => self.package_kind.display_label(),
            FormMode::Edit { target, .. } => manifest_package_kind_label(target.package_kind),
        };

        self.source_size_bytes.map_or_else(
            || kind_label.to_owned(),
            |bytes| format!("{kind_label} · {}", format_byte_size(bytes)),
        )
    }

    /// Reports whether a validated submission contains effective changes to save in edit mode.
    #[must_use]
    pub fn has_unsaved_edit_changes(&self, validated: &DialogSubmitRequest) -> bool {
        match (&self.mode, validated) {
            (
                FormMode::Edit {
                    initial_request, ..
                },
                DialogSubmitRequest::Edit(current),
            ) => initial_request.as_deref() != Some(current.as_ref()),
            _ => true,
        }
    }

    /// Updates `app_name` and keeps the suggested CLI command in sync unless customized.
    pub fn set_app_name(&mut self, name: String) {
        self.fields.app_name = name;

        if self.cli_command_origin == CliCommandOrigin::AutoDerived {
            self.fields.cli_symlink_name = derive_cli_slug(&self.fields.app_name);
        }
    }

    /// Updates `cli_symlink_name` and records that the user customized it.
    pub fn set_cli_symlink_name(&mut self, command: String) {
        self.fields.cli_symlink_name = command;
        self.cli_command_origin = CliCommandOrigin::UserEdited;
    }

    /// Toggles between updating the matched app and installing separately when a match exists.
    pub fn toggle_target_mode(&mut self) {
        let Some(matched) = self.existing_match.clone() else {
            return;
        };
        if matched.origin == UpdateTargetOrigin::ExplicitUpdate {
            return;
        }

        self.target_mode = match self.target_mode {
            InstallTargetMode::NewInstall => {
                if let Some(preset) = self.existing_preset.clone() {
                    self.apply_preset(&preset);
                }
                InstallTargetMode::UpdateExisting(matched)
            }
            InstallTargetMode::UpdateExisting(_) => {
                let preset = self.detected_preset.clone();
                self.apply_preset(&preset);
                InstallTargetMode::NewInstall
            }
        };
    }

    fn apply_preset(&mut self, preset: &InstallFormPreset) {
        self.fields = preset.clone();
        if self.fields.notice_message.is_none() {
            self.fields
                .notice_message
                .clone_from(&self.detected_preset.notice_message);
        }

        let auto_slug = derive_cli_slug(&self.fields.app_name);
        self.cli_command_origin = if self.fields.cli_symlink_name == auto_slug {
            CliCommandOrigin::AutoDerived
        } else {
            CliCommandOrigin::UserEdited
        };
    }

    /// Inserts or replaces the `"custom"` icon tile with `path` and selects it.
    pub fn set_custom_icon(&mut self, path: PathBuf) {
        let candidate = IconCandidate {
            id: CUSTOM_ICON_ID.to_owned(),
            source: IconSource::File(path),
            caption: "Custom".to_owned(),
        };

        if let Some(existing) = self
            .icon_candidates
            .iter_mut()
            .find(|item| item.id == CUSTOM_ICON_ID)
        {
            *existing = candidate;
        } else {
            self.icon_candidates.push(candidate);
        }

        CUSTOM_ICON_ID.clone_into(&mut self.fields.selected_icon_id);
    }

    /// Inserts or selects a custom executable path chosen via the file chooser.
    ///
    /// Returns `false` if a package requires an in-tree executable and `path` lies outside
    /// `browse_root`.
    pub fn set_custom_executable(&mut self, path: &Path) -> bool {
        let resolved_rel = (|| -> Option<PathBuf> {
            let canon_root = fs::canonicalize(&self.browse_root).ok()?;
            let canon_path = fs::canonicalize(path).ok()?;
            if !canon_path.is_file() {
                return None;
            }
            let rel = canon_path.strip_prefix(&canon_root).ok()?;
            (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf())
        })();

        let relative_or_full = match resolved_rel {
            Some(rel) => rel.to_string_lossy().into_owned(),
            _ if self.shows_executable_selector() => return false,
            _ => path.to_string_lossy().into_owned(),
        };

        if !self
            .executable_candidates
            .iter()
            .any(|candidate| candidate.relative_path == relative_or_full)
        {
            let probe_path = if Path::new(&relative_or_full).is_absolute() {
                PathBuf::from(&relative_or_full)
            } else {
                self.browse_root.join(&relative_or_full)
            };
            self.executable_candidates.push(ExecutableCandidate {
                relative_path: relative_or_full.clone(),
                display_label: relative_or_full.clone(),
                is_script: file_starts_with_shebang(&probe_path),
            });
        }

        self.fields.selected_executable = Some(relative_or_full);
        true
    }

    /// Computes the live `AppArmor` destination path, state, and verbatim profile preview.
    #[must_use]
    pub fn apparmor_preview(&self) -> Option<AppArmorPreview> {
        if self.is_edit_mode() {
            return None;
        }
        let abi = self.host_apparmor_abi?;
        let app_id = self.predicted_app_id();
        let profile_file_path = format!(
            "/etc/apparmor.d/{}",
            profile_file_name(&app_id, self.owner_uid)
        );

        let is_unpacked_appimage =
            self.supports_unpacked_mode && self.fields.appimage_mode.is_unpacked();
        let is_single_file_appimage =
            self.package_kind == InstallPackageKind::AppImage && !is_unpacked_appimage;

        let (selected_rel, selected_is_script, missing_exec) =
            self.predicted_executable_target(is_unpacked_appimage);

        let chrome_sandbox_rel = self
            .chrome_sandbox_relpath
            .as_deref()
            .map(|rel| format!("payload/{rel}"));
        let sibling_elf_rel = self
            .sandbox_sibling_elf_relpath
            .as_deref()
            .map(|rel| format!("payload/{rel}"));

        let target_resolution = resolve_apparmor_target_relpath(
            is_single_file_appimage,
            &selected_rel,
            selected_is_script,
            chrome_sandbox_rel.as_deref(),
            sibling_elf_rel.as_deref(),
        );

        let (state, rendered_profile) = match &target_resolution {
            AppArmorTargetResolution::RequiresUnpackedAppImage => {
                let state = match (&self.target_mode, &self.existing_apparmor_profile) {
                    (
                        InstallTargetMode::UpdateExisting(_),
                        Some(ExistingAppArmorDiskProfile::UnownedConflict),
                    ) => AppArmorManagedState::UnownedConflict,
                    _ => AppArmorManagedState::NotInstalled,
                };
                (
                    state,
                    Err(
                        "Single-file AppImages mount into ephemeral /tmp/.mount_* paths. Enable Install Unpacked to target payload/ directly."
                            .to_owned(),
                    ),
                )
            }
            AppArmorTargetResolution::Executable { relpath } => {
                let target_abs = self.apps_dir.join(app_id.as_str()).join(relpath);
                let target_abs_str = target_abs.to_string_lossy().into_owned();
                let state = match (&self.target_mode, &self.existing_apparmor_profile) {
                    (
                        InstallTargetMode::UpdateExisting(_),
                        Some(ExistingAppArmorDiskProfile::UnownedConflict),
                    ) => AppArmorManagedState::UnownedConflict,
                    (
                        InstallTargetMode::UpdateExisting(_),
                        Some(ExistingAppArmorDiskProfile::LooseleafOwned { target_abs_path }),
                    ) => {
                        if target_abs_path.as_deref() == Some(target_abs_str.as_str()) {
                            AppArmorManagedState::InstalledCurrent
                        } else {
                            AppArmorManagedState::InstalledStale {
                                current_target: target_abs_path.clone().unwrap_or_default(),
                            }
                        }
                    }
                    _ => AppArmorManagedState::NotInstalled,
                };

                let rendered = if missing_exec {
                    Err(
                        "Select an executable inside the package to preview the AppArmor profile."
                            .to_owned(),
                    )
                } else {
                    render_apparmor_profile(&AppArmorProfileSpec {
                        app_id,
                        owner_uid: self.owner_uid,
                        target_executable_abs_path: target_abs_str,
                        abi,
                    })
                    .map_err(|err| err.to_string())
                };
                (state, rendered)
            }
        };

        Some(AppArmorPreview {
            is_prominent: self.detected_chromium_sandbox,
            profile_file_path,
            state,
            target_resolution,
            rendered_profile,
        })
    }

    fn predicted_app_id(&self) -> AppId {
        if let InstallTargetMode::UpdateExisting(matched) = &self.target_mode
            && let Ok(parsed) = AppId::parse(&matched.app_id)
        {
            return parsed;
        }

        let existing_ids: HashSet<String> = self.existing_app_ids.iter().cloned().collect();
        let base_slug = derive_cli_slug(&self.fields.app_name);
        allocate_unique_app_id(&base_slug, &existing_ids)
    }

    fn predicted_executable_target(&self, is_unpacked_appimage: bool) -> (String, bool, bool) {
        match self.package_kind {
            InstallPackageKind::AppImage if is_unpacked_appimage => {
                ("payload/AppRun".to_owned(), true, false)
            }
            InstallPackageKind::AppImage => (self.source_display_name.clone(), false, false),
            InstallPackageKind::Directory | InstallPackageKind::Archive => {
                let selected = self
                    .fields
                    .selected_executable
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                selected.map_or_else(
                    || ("payload/app".to_owned(), false, true),
                    |rel| {
                        let resolved_rel =
                            resolve_relative_target_in_browse_root(&self.browse_root, rel);
                        let is_script = self
                            .executable_candidates
                            .iter()
                            .find(|candidate| candidate.relative_path == rel)
                            .map_or_else(
                                || file_starts_with_shebang(&self.browse_root.join(&resolved_rel)),
                                |candidate| candidate.is_script,
                            );
                        (format!("payload/{resolved_rel}"), is_script, false)
                    },
                )
            }
            InstallPackageKind::StandaloneBinary => {
                let is_script = self
                    .executable_candidates
                    .first()
                    .is_some_and(|candidate| candidate.is_script);
                (
                    format!("payload/{}", self.source_display_name),
                    is_script,
                    false,
                )
            }
        }
    }

    /// Returns the currently selected `IconSource`, falling back to `GenericFallback`.
    #[must_use]
    pub fn active_icon_source(&self) -> IconSource {
        self.icon_candidates
            .iter()
            .find(|candidate| candidate.id == self.fields.selected_icon_id)
            .map_or(IconSource::GenericFallback, |candidate| {
                candidate.source.clone()
            })
    }

    /// Validates all fields and builds a typed `InstallRequest`, or returns all issues found.
    ///
    /// # Errors
    ///
    /// Returns a non-empty list of [`InstallValidationIssue`] values describing any invalid fields.
    pub fn validate(&self) -> Result<InstallRequest, Vec<InstallValidationIssue>> {
        let mut issues = Vec::new();
        let common = self.validate_common_fields(&mut issues);
        let (install_apparmor_profile, apparmor_target_relpath) =
            self.validate_apparmor_selection(&mut issues);

        if !issues.is_empty() {
            return Err(issues);
        }

        Ok(InstallRequest {
            source_path: self.source_path.clone(),
            package_kind: self.package_kind,
            target_mode: self.target_mode.clone(),
            app_name: common.app_name,
            comment: common.comment,
            selected_icon: common.selected_icon,
            executable_override: common.executable_override,
            source_action: self.source_action,
            install_unpacked: self.supports_unpacked_mode
                && self.fields.appimage_mode.is_unpacked(),
            launch_arguments: common.launch_arguments,
            environment_variables: common.environment_variables,
            categories: common.categories,
            startup_wm_class: common.startup_wm_class,
            mime_types: common.mime_types,
            run_in_terminal: self.fields.run_in_terminal,
            cli_symlink_name: common.cli_symlink_name,
            install_apparmor_profile,
            apparmor_target_relpath,
        })
    }

    /// Validates all fields for an in-place edit and builds an [`EditAppRequest`].
    ///
    /// # Errors
    ///
    /// Returns a non-empty list of [`InstallValidationIssue`] values describing any invalid fields.
    pub fn validate_edit(&self) -> Result<EditAppRequest, Vec<InstallValidationIssue>> {
        let FormMode::Edit { target, .. } = &self.mode else {
            return Err(vec![InstallValidationIssue::EmptyAppName]);
        };

        let mut issues = Vec::new();
        let common = self.validate_common_fields(&mut issues);

        if !issues.is_empty() {
            return Err(issues);
        }

        Ok(EditAppRequest {
            app_id: target.app_id.clone(),
            app_name: common.app_name,
            comment: common.comment,
            selected_icon: common.selected_icon,
            executable_override: common.executable_override,
            launch_arguments: common.launch_arguments,
            environment_variables: common.environment_variables,
            categories: common.categories,
            startup_wm_class: common.startup_wm_class,
            mime_types: common.mime_types,
            run_in_terminal: self.fields.run_in_terminal,
            cli_symlink_name: common.cli_symlink_name,
        })
    }

    /// Validates the form according to its active [`FormMode`] and builds a [`DialogSubmitRequest`].
    ///
    /// # Errors
    ///
    /// Returns a non-empty list of [`InstallValidationIssue`] values describing any invalid fields.
    pub fn validate_submission(&self) -> Result<DialogSubmitRequest, Vec<InstallValidationIssue>> {
        match &self.mode {
            FormMode::InstallOrUpdate => self
                .validate()
                .map(|request| DialogSubmitRequest::Install(Box::new(request))),
            FormMode::Edit { .. } => self
                .validate_edit()
                .map(|request| DialogSubmitRequest::Edit(Box::new(request))),
        }
    }

    fn validate_common_fields(
        &self,
        issues: &mut Vec<InstallValidationIssue>,
    ) -> ValidatedCommonFields {
        let trimmed_name = self.fields.app_name.trim();
        if trimmed_name.is_empty() {
            issues.push(InstallValidationIssue::EmptyAppName);
        }

        let launch_arguments = match parse_launch_arguments(&self.fields.launch_arguments_text) {
            Ok(args) => args,
            Err(issue) => {
                issues.push(issue);
                Vec::new()
            }
        };

        let environment_variables = self.validate_environment_variables(issues);
        let mime_types = match parse_mime_types(&self.fields.mime_types_text) {
            Ok(list) => list,
            Err(issue) => {
                issues.push(issue);
                Vec::new()
            }
        };

        let cli_symlink_name = if self.fields.cli_symlink_enabled {
            let trimmed_cmd = self.fields.cli_symlink_name.trim();
            if !is_valid_cli_command(trimmed_cmd) {
                issues.push(InstallValidationIssue::InvalidCliCommandName {
                    command: trimmed_cmd.to_owned(),
                });
                None
            } else if let Some(reason) = &self.cli_conflict_message {
                issues.push(InstallValidationIssue::CliCommandConflict {
                    command: trimmed_cmd.to_owned(),
                    reason: reason.clone(),
                });
                None
            } else {
                Some(trimmed_cmd.to_owned())
            }
        } else {
            None
        };

        let executable_override = if self.shows_executable_selector() {
            let selected = self
                .fields
                .selected_executable
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if selected.is_none() {
                issues.push(InstallValidationIssue::MissingExecutable);
            }
            selected
        } else {
            self.fields
                .selected_executable
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };

        let startup_wm_class = {
            let trimmed = self.fields.startup_wm_class.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };

        ValidatedCommonFields {
            app_name: trimmed_name.to_owned(),
            comment: self.fields.comment.trim().to_owned(),
            selected_icon: self.active_icon_source(),
            executable_override,
            launch_arguments,
            environment_variables,
            categories: parse_categories(&self.fields.categories_text),
            startup_wm_class,
            mime_types,
            cli_symlink_name,
        }
    }

    fn validate_environment_variables(
        &self,
        issues: &mut Vec<InstallValidationIssue>,
    ) -> Vec<EnvironmentVariableEntry> {
        let mut cleaned_env = Vec::new();
        for (row_index, entry) in self.fields.environment_variables.iter().enumerate() {
            let key = entry.key.trim();
            if key.is_empty() {
                if !entry.value.is_empty() {
                    issues.push(InstallValidationIssue::EmptyEnvironmentKeyWithValue { row_index });
                }
                continue;
            }

            if !is_valid_env_key(key) {
                issues.push(InstallValidationIssue::InvalidEnvironmentKey {
                    row_index,
                    key: key.to_owned(),
                });
                continue;
            }

            cleaned_env.push(EnvironmentVariableEntry {
                key: key.to_owned(),
                value: entry.value.clone(),
            });
        }

        cleaned_env
    }

    fn validate_apparmor_selection(
        &self,
        issues: &mut Vec<InstallValidationIssue>,
    ) -> (bool, Option<String>) {
        if !self.fields.install_apparmor_profile {
            return (false, None);
        }

        let Some(preview) = self.apparmor_preview() else {
            return (false, None);
        };

        if matches!(preview.state, AppArmorManagedState::UnownedConflict) {
            issues.push(InstallValidationIssue::AppArmorProfileUnavailable {
                reason: "Another file already exists at the AppArmor profile path, so Looseleaf will not overwrite it.".to_owned(),
            });
            return (false, None);
        }

        match (preview.target_resolution, preview.rendered_profile) {
            (AppArmorTargetResolution::RequiresUnpackedAppImage, _) => {
                issues.push(InstallValidationIssue::AppArmorProfileUnavailable {
                    reason:
                        "Enable Install Unpacked to create an AppArmor profile for this AppImage."
                            .to_owned(),
                });
                (false, None)
            }
            (AppArmorTargetResolution::Executable { relpath }, Ok(_)) => (true, Some(relpath)),
            (AppArmorTargetResolution::Executable { .. }, Err(reason)) => {
                issues.push(InstallValidationIssue::AppArmorProfileUnavailable { reason });
                (false, None)
            }
        }
    }
}

/// Validation failure detected while checking [`InstallFormState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallValidationIssue {
    /// Application display name is blank.
    EmptyAppName,
    /// Directory or archive requires selecting an executable.
    MissingExecutable,
    /// Launch arguments contain an unclosed single or double quote.
    UnclosedArgumentQuote,
    /// `MimeType=` handler entry is not a valid `type/subtype` token.
    InvalidMimeType {
        /// First malformed MIME type token encountered.
        value: String,
    },
    /// Environment variable key contains unsupported characters or starts with a digit.
    InvalidEnvironmentKey {
        /// Zero-based row index in the environment variable list.
        row_index: usize,
        /// Invalid key text entered by the user.
        key: String,
    },
    /// Environment variable row has a value but an empty key.
    EmptyEnvironmentKeyWithValue {
        /// Zero-based row index in the environment variable list.
        row_index: usize,
    },
    /// CLI symlink command name is empty or contains invalid characters.
    InvalidCliCommandName {
        /// Invalid command name entered by the user.
        command: String,
    },
    /// Target CLI command in `~/.local/bin` is already occupied by a foreign file.
    CliCommandConflict {
        /// Conflicting command name.
        command: String,
        /// Explanation of the existing entry.
        reason: String,
    },
    /// Requested `AppArmor` profile cannot be constructed for the current target.
    AppArmorProfileUnavailable {
        /// Human-readable reason explaining why the profile cannot be generated.
        reason: String,
    },
}

impl InstallValidationIssue {
    /// Formats a concise user-facing error message for this validation issue.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::EmptyAppName => "Application name cannot be empty.".to_owned(),
            Self::MissingExecutable => "Select an executable inside the application.".to_owned(),
            Self::UnclosedArgumentQuote => "Launch arguments contain an unclosed quote.".to_owned(),
            Self::InvalidMimeType { value } => format!(
                "Invalid file or URL handler “{value}”. Use type/subtype format such as text/plain or x-scheme-handler/myapp."
            ),
            Self::InvalidEnvironmentKey { key, .. } => format!(
                "Invalid environment variable name “{key}”. Use letters, digits, and underscores."
            ),
            Self::EmptyEnvironmentKeyWithValue { .. } => {
                "Environment variable rows with a value must specify a key.".to_owned()
            }
            Self::InvalidCliCommandName { command } => {
                if command.is_empty() {
                    "CLI command name cannot be empty when Expose in PATH is enabled.".to_owned()
                } else {
                    format!(
                        "Invalid CLI command “{command}”. Use letters, numbers, dots, underscores, or hyphens."
                    )
                }
            }
            Self::CliCommandConflict { reason, .. }
            | Self::AppArmorProfileUnavailable { reason } => reason.clone(),
        }
    }
}

struct ValidatedCommonFields {
    app_name: String,
    comment: String,
    selected_icon: IconSource,
    executable_override: Option<String>,
    launch_arguments: Vec<String>,
    environment_variables: Vec<EnvironmentVariableEntry>,
    categories: Vec<String>,
    startup_wm_class: Option<String>,
    mime_types: Vec<String>,
    cli_symlink_name: Option<String>,
}

/// Validated installation parameters emitted when the user clicks Install or Update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRequest {
    /// Path to the selected source file or directory.
    pub source_path: PathBuf,
    /// Classified package format.
    pub package_kind: InstallPackageKind,
    /// Whether to create a new installation or update an existing one.
    pub target_mode: InstallTargetMode,
    /// Trimmed display name for the application.
    pub app_name: String,
    /// Desktop entry comment/description.
    pub comment: String,
    /// Selected icon source.
    pub selected_icon: IconSource,
    /// Explicit executable relative path or custom file path, if overridden.
    pub executable_override: Option<String>,
    /// Selected source-file handling action.
    pub source_action: SourceFileAction,
    /// Whether an `AppImage` should be unpacked into `payload/`.
    pub install_unpacked: bool,
    /// Parsed launch arguments.
    pub launch_arguments: Vec<String>,
    /// Validated environment variable entries.
    pub environment_variables: Vec<EnvironmentVariableEntry>,
    /// Parsed and deduplicated `FreeDesktop` categories.
    pub categories: Vec<String>,
    /// Optional `StartupWMClass` override.
    pub startup_wm_class: Option<String>,
    /// Harvested `FreeDesktop` `MimeType` values.
    pub mime_types: Vec<String>,
    /// Whether the application runs inside a terminal.
    pub run_in_terminal: bool,
    /// Optional `~/.local/bin` command symlink name.
    pub cli_symlink_name: Option<String>,
    /// Whether the user explicitly opted in to creating/updating a per-app `AppArmor` profile.
    pub install_apparmor_profile: bool,
    /// Relative executable target inside `apps/<app-id>/` covered by the `AppArmor` profile.
    pub apparmor_target_relpath: Option<String>,
}

/// Validated in-place metadata and configuration changes emitted when saving an installed app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditAppRequest {
    /// Immutable Looseleaf application identifier slug.
    pub app_id: String,
    /// Trimmed display name for the application.
    pub app_name: String,
    /// Trimmed desktop entry comment/description.
    pub comment: String,
    /// Selected icon source.
    pub selected_icon: IconSource,
    /// Relative executable path inside `payload/` for directory and unpacked `AppImage` apps.
    pub executable_override: Option<String>,
    /// Parsed launch arguments.
    pub launch_arguments: Vec<String>,
    /// Validated environment variable entries.
    pub environment_variables: Vec<EnvironmentVariableEntry>,
    /// Parsed and deduplicated `FreeDesktop` categories.
    pub categories: Vec<String>,
    /// Optional `StartupWMClass` override.
    pub startup_wm_class: Option<String>,
    /// Validated `FreeDesktop` `MimeType` values.
    pub mime_types: Vec<String>,
    /// Whether the application runs inside a terminal.
    pub run_in_terminal: bool,
    /// Optional `~/.local/bin` command symlink name.
    pub cli_symlink_name: Option<String>,
}

/// Unified submission payload emitted by `LooseleafInstallDialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogSubmitRequest {
    /// Install a new package or update an existing package's payload.
    Install(Box<InstallRequest>),
    /// Update metadata, icon, executable, launch, and desktop integration in place.
    Edit(Box<EditAppRequest>),
}

/// Returns a human-readable UI label for an installed [`ManifestPackageKind`].
#[must_use]
pub const fn manifest_package_kind_label(kind: ManifestPackageKind) -> &'static str {
    match kind {
        ManifestPackageKind::AppImage => "AppImage",
        ManifestPackageKind::AppImageUnpacked => "AppImage (Unpacked)",
        ManifestPackageKind::Directory => "Directory",
        ManifestPackageKind::Binary => "Executable",
    }
}

/// Formats a list of parsed launch arguments back into a single shell-quoted string.
#[must_use]
pub fn format_launch_arguments(args: &[String]) -> String {
    shlex::try_join(args.iter().map(String::as_str)).unwrap_or_else(|_| args.join(" "))
}

/// Formats a byte count into a human-readable size string (`B`, `KB`, `MB`, `GB`).
#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < KIBIBYTE {
        return format!("{bytes} B");
    }

    if bytes < MEBIBYTE {
        return format_scaled_unit(bytes, KIBIBYTE, "KB");
    }

    if bytes < GIBIBYTE {
        return format_scaled_unit(bytes, MEBIBYTE, "MB");
    }

    format_scaled_unit(bytes, GIBIBYTE, "GB")
}

/// Splits shell-style launch arguments respecting quotes and backslash escapes.
///
/// # Errors
///
/// Returns [`InstallValidationIssue::UnclosedArgumentQuote`] if a single or double quote
/// is left open at the end of `input`.
pub fn parse_launch_arguments(input: &str) -> Result<Vec<String>, InstallValidationIssue> {
    shlex::split(input).ok_or(InstallValidationIssue::UnclosedArgumentQuote)
}

/// Splits semicolon- or comma-separated `FreeDesktop` categories and removes duplicates.
#[must_use]
pub fn parse_categories(input: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut categories = Vec::new();

    for raw in input.split([';', ',']) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        if seen.insert(trimmed.to_owned()) {
            categories.push(trimmed.to_owned());
        }
    }

    categories
}

/// Splits semicolon- or comma-separated MIME handlers, validates `type/subtype` syntax, and
/// deduplicates case-insensitively.
///
/// # Errors
///
/// Returns [`InstallValidationIssue::InvalidMimeType`] on the first malformed token.
pub fn parse_mime_types(input: &str) -> Result<Vec<String>, InstallValidationIssue> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for raw in input.split([';', ',']) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_valid_mime_type(trimmed) {
            return Err(InstallValidationIssue::InvalidMimeType {
                value: trimmed.to_owned(),
            });
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            out.push(trimmed.to_owned());
        }
    }

    Ok(out)
}

pub use crate::core::safety::is_valid_env_key;

fn resolve_relative_target_in_browse_root(browse_root: &Path, rel: &str) -> String {
    let Ok(canon_root) = fs::canonicalize(browse_root) else {
        return rel.to_owned();
    };
    let Ok(canon_target) = fs::canonicalize(browse_root.join(rel)) else {
        return rel.to_owned();
    };
    canon_target
        .strip_prefix(&canon_root)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(
            || rel.to_owned(),
            |p| p.to_string_lossy().replace('\\', "/"),
        )
}

fn format_scaled_unit(bytes: u64, unit: u64, suffix: &str) -> String {
    let rounded_tenths = bytes.saturating_mul(10).saturating_add(unit / 2) / unit;
    let whole = rounded_tenths / 10;
    let tenths = rounded_tenths % 10;

    if whole < 10 && tenths != 0 {
        format!("{whole}.{tenths} {suffix}")
    } else {
        let rounded_whole = bytes.saturating_add(unit / 2) / unit;
        format!("{rounded_whole} {suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_draft(package_kind: InstallPackageKind, name: &str) -> InstallInspectionDraft {
        let fallback_icon_id = FALLBACK_ICON_ID.to_owned();
        InstallInspectionDraft {
            source_path: PathBuf::from(format!("/tmp/{name}")),
            source_display_name: name.to_owned(),
            source_size_bytes: None,
            package_kind,
            browse_root: PathBuf::from("/tmp"),
            supports_unpacked_mode: package_kind.supports_unpacked_mode(),
            executable_candidates: Vec::new(),
            icon_candidates: vec![IconCandidate {
                id: fallback_icon_id.clone(),
                source: IconSource::GenericFallback,
                caption: "Default".to_owned(),
            }],
            existing_match: None,
            detected_preset: InstallFormPreset {
                app_name: name.to_owned(),
                comment: String::new(),
                selected_icon_id: fallback_icon_id,
                selected_executable: None,
                appimage_mode: AppImagePayloadMode::SingleFile,
                launch_arguments_text: String::new(),
                environment_variables: Vec::new(),
                categories_text: String::new(),
                startup_wm_class: String::new(),
                mime_types_text: String::new(),
                run_in_terminal: false,
                cli_symlink_enabled: true,
                cli_symlink_name: derive_cli_slug(name),
                install_apparmor_profile: false,
                notice_message: None,
            },
            existing_preset: None,
            blocked_mime_types: Vec::new(),
            host_apparmor_abi: None,
            owner_uid: 1000,
            apps_dir: PathBuf::from("/home/user/.local/share/looseleaf/apps"),
            existing_app_ids: Vec::new(),
            detected_chromium_sandbox: false,
            chrome_sandbox_relpath: None,
            sandbox_sibling_elf_relpath: None,
            existing_apparmor_profile: None,
            default_source_action: package_kind.default_source_action(),
            cli_bin_dir_display: "~/.local/bin".to_owned(),
        }
    }

    #[test]
    fn derives_clean_display_names_and_cli_slugs() {
        assert_eq!(
            derive_display_name("Antigravity-linux-x64-1.14.2.tar.gz"),
            "Antigravity"
        );
        assert_eq!(
            derive_display_name("blender-4.3.2-linux-x64.tar.xz"),
            "Blender"
        );
        assert_eq!(derive_display_name("Obsidian-1.7.7.AppImage"), "Obsidian");
        assert_eq!(
            derive_display_name("FreeCAD_1.0.0-Linux-x86_64.AppImage"),
            "FreeCAD"
        );
        assert_eq!(
            derive_display_name("visual-studio-code-linux-x64"),
            "Visual Studio Code"
        );
        assert_eq!(derive_cli_slug("Visual Studio Code"), "visual-studio-code");
        assert_eq!(derive_cli_slug("  FreeCAD 1.0! "), "freecad-1-0");
    }

    #[test]
    fn formats_byte_sizes() {
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2 KB");
        assert_eq!(format_byte_size(432_013_312), "412 MB");
        assert_eq!(format_byte_size(1_181_116_006), "1.1 GB");
    }

    #[test]
    fn parses_and_deduplicates_categories() {
        assert_eq!(
            parse_categories("Development; IDE; Development, Utility;;"),
            vec!["Development", "IDE", "Utility"]
        );
    }

    #[test]
    fn validates_form_state_and_produces_typed_request() {
        let mut draft = sample_draft(InstallPackageKind::Archive, "Antigravity");
        draft.detected_preset.selected_executable = Some("antigravity".to_owned());
        draft.existing_match = Some(ExistingAppMatch {
            app_id: "antigravity".to_owned(),
            display_name: "Antigravity".to_owned(),
            origin: UpdateTargetOrigin::SmartMatch,
        });

        let mut form = InstallFormState::from_draft(&draft);
        assert!(form.fields.cli_symlink_enabled);
        assert_eq!(
            form.target_mode,
            InstallTargetMode::UpdateExisting(ExistingAppMatch {
                app_id: "antigravity".to_owned(),
                display_name: "Antigravity".to_owned(),
                origin: UpdateTargetOrigin::SmartMatch,
            })
        );

        form.toggle_target_mode();
        assert_eq!(form.target_mode, InstallTargetMode::NewInstall);

        form.set_app_name("Antigravity Nightly".to_owned());
        assert_eq!(form.fields.cli_symlink_name, "antigravity-nightly");

        form.fields.launch_arguments_text = "--ozone-platform=wayland".to_owned();
        form.fields.categories_text = "Development;IDE;".to_owned();
        form.fields
            .environment_variables
            .push(EnvironmentVariableEntry {
                key: "ELECTRON_OZONE_PLATFORM_HINT".to_owned(),
                value: "auto".to_owned(),
            });
        form.fields
            .environment_variables
            .push(EnvironmentVariableEntry {
                key: String::new(),
                value: String::new(),
            });

        let request = form
            .validate()
            .expect("Valid form should build InstallRequest");
        assert_eq!(request.app_name, "Antigravity Nightly");
        assert_eq!(request.launch_arguments, vec!["--ozone-platform=wayland"]);
        assert_eq!(request.categories, vec!["Development", "IDE"]);
        assert_eq!(request.environment_variables.len(), 1);
        assert_eq!(
            request.cli_symlink_name.as_deref(),
            Some("antigravity-nightly")
        );
    }

    #[test]
    fn validation_reports_empty_name_bad_env_and_bad_cli_command() {
        let draft = sample_draft(InstallPackageKind::AppImage, "App");
        let mut form = InstallFormState::from_draft(&draft);
        form.set_app_name("   ".to_owned());
        form.fields.launch_arguments_text = "'unclosed".to_owned();
        form.fields
            .environment_variables
            .push(EnvironmentVariableEntry {
                key: "1BAD".to_owned(),
                value: "value".to_owned(),
            });
        form.fields
            .environment_variables
            .push(EnvironmentVariableEntry {
                key: String::new(),
                value: "orphan".to_owned(),
            });
        form.fields.cli_symlink_enabled = true;
        form.set_cli_symlink_name("bad/name".to_owned());

        let issues = form
            .validate()
            .expect_err("Invalid form must fail validation");
        assert!(issues.contains(&InstallValidationIssue::EmptyAppName));
        assert!(issues.contains(&InstallValidationIssue::UnclosedArgumentQuote));
        assert!(
            issues.contains(&InstallValidationIssue::InvalidEnvironmentKey {
                row_index: 0,
                key: "1BAD".to_owned(),
            })
        );
        assert!(
            issues.contains(&InstallValidationIssue::EmptyEnvironmentKeyWithValue { row_index: 1 })
        );
        assert!(
            issues.contains(&InstallValidationIssue::InvalidCliCommandName {
                command: "bad/name".to_owned(),
            })
        );

        let dir_draft = sample_draft(InstallPackageKind::Directory, "MyDir");
        let dir_form = InstallFormState::from_draft(&dir_draft);
        let dir_issues = dir_form
            .validate()
            .expect_err("Directory without executable must fail validation");
        assert!(dir_issues.contains(&InstallValidationIssue::MissingExecutable));
    }

    #[test]
    fn parses_and_validates_mime_types() {
        assert_eq!(
            parse_mime_types("text/markdown; x-scheme-handler/obsidian, TEXT/MARKDOWN;;"),
            Ok(vec![
                "text/markdown".to_owned(),
                "x-scheme-handler/obsidian".to_owned(),
            ])
        );
        assert_eq!(
            parse_mime_types("text/plain; not-valid"),
            Err(InstallValidationIssue::InvalidMimeType {
                value: "not-valid".to_owned(),
            })
        );
    }

    #[test]
    fn apparmor_defaults_off_and_updates_preview_live() {
        let mut draft = sample_draft(InstallPackageKind::Directory, "Antigravity");
        draft.host_apparmor_abi = Some(AppArmorAbi::V5_0);
        draft.detected_chromium_sandbox = true;
        draft.chrome_sandbox_relpath = Some("chrome-sandbox".to_owned());
        draft.sandbox_sibling_elf_relpath = Some("antigravity".to_owned());
        draft.executable_candidates = vec![ExecutableCandidate {
            relative_path: "antigravity".to_owned(),
            display_label: "antigravity (ELF)".to_owned(),
            is_script: false,
        }];
        draft.detected_preset.selected_executable = Some("antigravity".to_owned());

        let mut form = InstallFormState::from_draft(&draft);
        assert!(
            !form.fields.install_apparmor_profile,
            "AppArmor must always be strictly opt-in (default OFF)"
        );

        let preview = form
            .apparmor_preview()
            .expect("Preview should be available");
        assert!(preview.is_prominent);
        assert_eq!(
            preview.profile_file_path,
            "/etc/apparmor.d/looseleaf-u1000-antigravity"
        );
        let rendered = preview.rendered_profile.expect("Rendered profile");
        assert!(rendered.contains("profile looseleaf-u1000-antigravity \"/home/user/.local/share/looseleaf/apps/antigravity/payload/antigravity\" flags=(unconfined)"));

        form.set_app_name("Antigravity Beta".to_owned());
        let renamed_preview = form.apparmor_preview().expect("Renamed preview");
        assert_eq!(
            renamed_preview.profile_file_path,
            "/etc/apparmor.d/looseleaf-u1000-antigravity-beta"
        );
        let renamed_rendered = renamed_preview.rendered_profile.expect("Rendered profile");
        assert!(renamed_rendered.contains("apps/antigravity-beta/payload/antigravity"));

        form.fields.install_apparmor_profile = true;
        let req = form.validate().expect("Opt-in AppArmor should validate");
        assert!(req.install_apparmor_profile);
        assert_eq!(
            req.apparmor_target_relpath.as_deref(),
            Some("payload/antigravity")
        );
    }

    #[test]
    fn appimage_apparmor_requires_unpacked_mode_and_resolves_sibling_elf() {
        let mut draft = sample_draft(InstallPackageKind::AppImage, "Obsidian");
        draft.source_display_name = "Obsidian-1.7.7.AppImage".to_owned();
        draft.host_apparmor_abi = Some(AppArmorAbi::V5_0);
        draft.supports_unpacked_mode = true;
        draft.detected_chromium_sandbox = true;
        draft.chrome_sandbox_relpath = Some("chrome-sandbox".to_owned());
        draft.sandbox_sibling_elf_relpath = Some("obsidian".to_owned());

        let mut form = InstallFormState::from_draft(&draft);
        let single_preview = form.apparmor_preview().expect("Preview exists");
        assert_eq!(
            single_preview.target_resolution,
            AppArmorTargetResolution::RequiresUnpackedAppImage
        );
        assert!(single_preview.rendered_profile.is_err());

        form.fields.install_apparmor_profile = true;
        let err = form
            .validate()
            .expect_err("Single-file AppImage cannot opt in without unpacking");
        assert!(matches!(
            err.as_slice(),
            [InstallValidationIssue::AppArmorProfileUnavailable { .. }]
        ));

        form.fields.appimage_mode = AppImagePayloadMode::Unpacked;
        let unpacked_preview = form.apparmor_preview().expect("Unpacked preview");
        assert_eq!(
            unpacked_preview.target_resolution,
            AppArmorTargetResolution::Executable {
                relpath: "payload/obsidian".to_owned(),
            }
        );
        let req = form.validate().expect("Unpacked AppImage should validate");
        assert!(req.install_apparmor_profile);
        assert_eq!(
            req.apparmor_target_relpath.as_deref(),
            Some("payload/obsidian")
        );
    }

    #[test]
    fn custom_executable_rejects_escaping_symlink_inside_browse_root() {
        let temp = tempfile::TempDir::new().expect("Create temp");
        let browse_root = temp.path().join("pkg");
        let outside = temp.path().join("outside-sh");
        fs::create_dir_all(&browse_root).expect("Create pkg dir");
        fs::write(&outside, "#!/bin/sh\necho hi\n").expect("Write outside script");

        let link_inside = browse_root.join("escape");
        std::os::unix::fs::symlink(&outside, &link_inside).expect("Create escaping symlink");

        let mut draft = sample_draft(InstallPackageKind::Directory, "Demo");
        draft.browse_root = browse_root;
        let mut form = InstallFormState::from_draft(&draft);
        assert!(
            !form.set_custom_executable(&link_inside),
            "Escaping symlink inside browse_root must be rejected"
        );
    }

    #[test]
    fn explicit_update_target_cannot_toggle_to_new_install() {
        let mut draft = sample_draft(InstallPackageKind::Archive, "NewRelease");
        draft.detected_preset.selected_executable = Some("new-bin".to_owned());
        draft.existing_match = Some(ExistingAppMatch {
            app_id: "antigravity".to_owned(),
            display_name: "Antigravity".to_owned(),
            origin: UpdateTargetOrigin::ExplicitUpdate,
        });
        let mut saved_preset = draft.detected_preset.clone();
        saved_preset.app_name = "Antigravity".to_owned();
        saved_preset.launch_arguments_text = "--ozone-platform=wayland".to_owned();
        draft.existing_preset = Some(saved_preset);

        let mut form = InstallFormState::from_draft(&draft);
        form.toggle_target_mode();

        assert_eq!(
            form.target_mode,
            InstallTargetMode::UpdateExisting(ExistingAppMatch {
                app_id: "antigravity".to_owned(),
                display_name: "Antigravity".to_owned(),
                origin: UpdateTargetOrigin::ExplicitUpdate,
            })
        );
        assert_eq!(form.fields.app_name, "Antigravity");
        assert_eq!(
            form.fields.launch_arguments_text,
            "--ozone-platform=wayland"
        );
    }

    fn sample_edit_draft(package_kind: ManifestPackageKind) -> EditInspectionDraft {
        let icon_candidates = vec![
            IconCandidate {
                id: EXISTING_ICON_ID.to_owned(),
                source: IconSource::File(PathBuf::from(
                    "/home/user/.local/share/looseleaf/icons/demo.png",
                )),
                caption: "Current".to_owned(),
            },
            IconCandidate {
                id: FALLBACK_ICON_ID.to_owned(),
                source: IconSource::GenericFallback,
                caption: "Default".to_owned(),
            },
        ];

        let executable_candidates = match package_kind {
            ManifestPackageKind::Directory | ManifestPackageKind::AppImageUnpacked => {
                vec![ExecutableCandidate {
                    relative_path: "bin/demo".to_owned(),
                    display_label: "bin/demo (ELF)".to_owned(),
                    is_script: false,
                }]
            }
            ManifestPackageKind::AppImage | ManifestPackageKind::Binary => Vec::new(),
        };

        let selected_executable = executable_candidates
            .first()
            .map(|candidate| candidate.relative_path.clone());

        EditInspectionDraft {
            target: EditAppTarget {
                app_id: "demo".to_owned(),
                package_kind,
            },
            installed_size_bytes: 2048,
            browse_root: PathBuf::from("/tmp/demo/payload"),
            executable_candidates,
            icon_candidates,
            initial_preset: InstallFormPreset {
                app_name: "Demo".to_owned(),
                comment: "Initial description".to_owned(),
                selected_icon_id: EXISTING_ICON_ID.to_owned(),
                selected_executable,
                appimage_mode: AppImagePayloadMode::SingleFile,
                launch_arguments_text: "--flag".to_owned(),
                environment_variables: vec![EnvironmentVariableEntry {
                    key: "FOO".to_owned(),
                    value: "bar".to_owned(),
                }],
                categories_text: "Utility".to_owned(),
                startup_wm_class: "demo".to_owned(),
                mime_types_text: "text/plain".to_owned(),
                run_in_terminal: false,
                cli_symlink_enabled: true,
                cli_symlink_name: "demo".to_owned(),
                install_apparmor_profile: false,
                notice_message: None,
            },
            saved_executable_missing: false,
            cli_bin_dir_display: "~/.local/bin".to_owned(),
        }
    }

    #[test]
    fn edit_mode_tracks_dirty_changes_and_preserves_cli_name_on_rename() {
        let draft = sample_edit_draft(ManifestPackageKind::Directory);
        let mut form = InstallFormState::from_edit_draft(&draft);

        assert!(form.is_edit_mode());
        assert!(form.shows_executable_selector());
        assert!(!form.shows_source_action());
        assert!(!form.shows_unpacked_switch());
        assert!(form.apparmor_preview().is_none());
        assert_eq!(form.cli_owner_app_id(), Some("demo"));
        assert_eq!(form.summary_title(), "Demo");
        assert_eq!(form.summary_meta(), "Directory · 2 KB");

        let unchanged = form
            .validate_submission()
            .expect("Initial edit state should validate");
        assert!(!form.has_unsaved_edit_changes(&unchanged));

        // No-op whitespace and blank env rows keep Save disabled.
        form.fields.app_name = "  Demo  ".to_owned();
        form.fields.comment = " Initial description ".to_owned();
        form.fields.categories_text = "Utility;".to_owned();
        form.fields
            .environment_variables
            .push(EnvironmentVariableEntry {
                key: String::new(),
                value: String::new(),
            });
        let normalized = form.validate_submission().expect("Normalized state valid");
        assert!(!form.has_unsaved_edit_changes(&normalized));

        // Renaming display name in Edit mode must NOT mutate the installed CLI command.
        form.set_app_name("Demo Pro".to_owned());
        assert_eq!(form.fields.cli_symlink_name, "demo");
        assert_eq!(form.summary_title(), "Demo Pro");
        let renamed = form.validate_submission().expect("Renamed state valid");
        assert!(form.has_unsaved_edit_changes(&renamed));

        // Reverting name disables Save again.
        form.set_app_name("Demo".to_owned());
        let reverted = form.validate_submission().expect("Reverted state valid");
        assert!(!form.has_unsaved_edit_changes(&reverted));

        // Updating Description or switching custom icon path enables Save.
        form.fields.comment = "Updated description".to_owned();
        let desc_changed = form.validate_submission().expect("Updated desc valid");
        assert!(form.has_unsaved_edit_changes(&desc_changed));
        form.fields.comment = "Initial description".to_owned();

        form.set_custom_icon(PathBuf::from("/tmp/icon-a.png"));
        let custom_a = form.validate_submission().expect("Custom icon A valid");
        assert!(form.has_unsaved_edit_changes(&custom_a));
        form.set_custom_icon(PathBuf::from("/tmp/icon-b.png"));
        let custom_b = form.validate_submission().expect("Custom icon B valid");
        assert_ne!(custom_a, custom_b);
        assert!(form.has_unsaved_edit_changes(&custom_b));
    }

    #[test]
    fn edit_mode_respects_package_kind_executable_selector_and_missing_saved_exec() {
        let mut unpacked_draft = sample_edit_draft(ManifestPackageKind::AppImageUnpacked);
        unpacked_draft.saved_executable_missing = true;
        let unpacked_form = InstallFormState::from_edit_draft(&unpacked_draft);
        assert!(unpacked_form.shows_executable_selector());
        assert_eq!(unpacked_form.summary_meta(), "AppImage (Unpacked) · 2 KB");
        let repair_req = unpacked_form
            .validate_submission()
            .expect("Fallback executable validates");
        assert!(
            unpacked_form.has_unsaved_edit_changes(&repair_req),
            "Missing saved executable must allow saving the suggested fallback immediately"
        );

        let appimage_form =
            InstallFormState::from_edit_draft(&sample_edit_draft(ManifestPackageKind::AppImage));
        assert!(!appimage_form.shows_executable_selector());
        assert_eq!(appimage_form.summary_meta(), "AppImage · 2 KB");

        let binary_form =
            InstallFormState::from_edit_draft(&sample_edit_draft(ManifestPackageKind::Binary));
        assert!(!binary_form.shows_executable_selector());
        assert_eq!(binary_form.summary_meta(), "Executable · 2 KB");
    }

    #[test]
    fn description_round_trips_and_swaps_between_update_and_new_install_presets() {
        let mut draft = sample_draft(InstallPackageKind::Archive, "Notes");
        draft.detected_preset.selected_executable = Some("notes".to_owned());
        draft.detected_preset.comment = "Detected comment".to_owned();
        draft.existing_match = Some(ExistingAppMatch {
            app_id: "notes".to_owned(),
            display_name: "Notes".to_owned(),
            origin: UpdateTargetOrigin::SmartMatch,
        });
        let mut saved = draft.detected_preset.clone();
        saved.comment = "Custom saved description".to_owned();
        draft.existing_preset = Some(saved);

        let mut form = InstallFormState::from_draft(&draft);
        assert_eq!(form.fields.comment, "Custom saved description");
        let update_req = form.validate().expect("Update validates");
        assert_eq!(update_req.comment, "Custom saved description");

        form.toggle_target_mode();
        assert_eq!(form.fields.comment, "Detected comment");
        form.fields.comment = "  Edited comment  ".to_owned();
        let new_req = form.validate().expect("New install validates");
        assert_eq!(new_req.comment, "Edited comment");
    }
}
