use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::core::apparmor::{
    AppArmorAbi, AppArmorManagedState, AppArmorProfileSpec, AppArmorTargetResolution,
    profile_file_name, render_apparmor_profile, resolve_apparmor_target_relpath,
};
pub use crate::core::cli_wrapper::is_valid_cli_command;
use crate::core::desktop_entry::is_valid_mime_type;
pub use crate::core::heuristics::{
    default_cli_slug, derive_cli_slug, derive_display_name, path_display_name,
};
use crate::core::types::AppId;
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

/// Existing managed application matched during package inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingAppMatch {
    /// Existing Looseleaf application identifier slug.
    pub app_id: String,
    /// Human-readable display name of the installed application.
    pub display_name: String,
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
    /// Suggested desktop entry comment/description.
    pub comment: String,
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

/// Mutable form state edited inside `LooseleafInstallDialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallFormState {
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
    /// Harvested comment/description preserved for `.desktop` and manifest.
    pub comment: String,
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
            comment: draft.comment.clone(),
            source_action: draft.package_kind.default_source_action(),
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
            fields,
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
            _ if self.package_kind.shows_executable_selector() => return false,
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

        let cleaned_env = self.validate_environment_variables(&mut issues);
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

        let executable_override = self
            .fields
            .selected_executable
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        if self.package_kind.shows_executable_selector() && executable_override.is_none() {
            issues.push(InstallValidationIssue::MissingExecutable);
        }

        let (install_apparmor_profile, apparmor_target_relpath) =
            self.validate_apparmor_selection(&mut issues);

        if !issues.is_empty() {
            return Err(issues);
        }

        let startup_wm_class = {
            let trimmed = self.fields.startup_wm_class.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };

        Ok(InstallRequest {
            source_path: self.source_path.clone(),
            package_kind: self.package_kind,
            target_mode: self.target_mode.clone(),
            app_name: trimmed_name.to_owned(),
            comment: self.comment.clone(),
            selected_icon: self.active_icon_source(),
            executable_override,
            source_action: self.source_action,
            install_unpacked: self.supports_unpacked_mode
                && self.fields.appimage_mode.is_unpacked(),
            launch_arguments,
            environment_variables: cleaned_env,
            categories: parse_categories(&self.fields.categories_text),
            startup_wm_class,
            mime_types,
            run_in_terminal: self.fields.run_in_terminal,
            cli_symlink_name,
            install_apparmor_profile,
            apparmor_target_relpath,
        })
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
            Self::MissingExecutable => {
                "Select an executable inside the application before installing.".to_owned()
            }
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
            comment: String::new(),
            executable_candidates: Vec::new(),
            icon_candidates: vec![IconCandidate {
                id: fallback_icon_id.clone(),
                source: IconSource::GenericFallback,
                caption: "Default".to_owned(),
            }],
            existing_match: None,
            detected_preset: InstallFormPreset {
                app_name: name.to_owned(),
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
    fn package_kind_exposes_expected_source_actions_and_controls() {
        assert_eq!(
            InstallPackageKind::AppImage.default_source_action(),
            SourceFileAction::MoveToManaged
        );
        assert_eq!(
            InstallPackageKind::AppImage.available_source_actions(),
            [
                SourceFileAction::MoveToManaged,
                SourceFileAction::CopyKeepOriginal
            ]
        );
        assert!(InstallPackageKind::AppImage.supports_unpacked_mode());
        assert!(!InstallPackageKind::AppImage.shows_executable_selector());

        assert_eq!(
            InstallPackageKind::Archive.default_source_action(),
            SourceFileAction::KeepOriginal
        );
        assert_eq!(
            InstallPackageKind::Archive.available_source_actions(),
            [
                SourceFileAction::KeepOriginal,
                SourceFileAction::TrashOriginal
            ]
        );
        assert!(!InstallPackageKind::Archive.supports_unpacked_mode());
        assert!(InstallPackageKind::Archive.shows_executable_selector());

        assert!(InstallPackageKind::Directory.shows_executable_selector());
        assert!(!InstallPackageKind::StandaloneBinary.shows_executable_selector());
    }

    #[test]
    fn parses_launch_arguments_with_quotes_and_escapes() {
        assert_eq!(
            parse_launch_arguments("--ozone-platform=wayland --title=\"My App\" 'foo bar' a\\ b")
                .expect("Valid launch arguments should parse"),
            vec![
                "--ozone-platform=wayland",
                "--title=My App",
                "foo bar",
                "a b"
            ]
        );
        assert_eq!(
            parse_launch_arguments("   ").expect("Blank input should produce empty args"),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_launch_arguments("--flag \"unterminated"),
            Err(InstallValidationIssue::UnclosedArgumentQuote)
        );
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
        });

        let mut form = InstallFormState::from_draft(&draft);
        assert!(form.fields.cli_symlink_enabled);
        assert_eq!(
            form.target_mode,
            InstallTargetMode::UpdateExisting(ExistingAppMatch {
                app_id: "antigravity".to_owned(),
                display_name: "Antigravity".to_owned(),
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
}
