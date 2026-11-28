use std::collections::HashSet;
use std::path::{Path, PathBuf};

const KIBIBYTE: u64 = 1024;
const MEBIBYTE: u64 = 1024 * KIBIBYTE;
const GIBIBYTE: u64 = 1024 * MEBIBYTE;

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
#[derive(Debug, Clone, PartialEq)]
pub enum InstallDialogStage {
    /// Passive inspection is running before configuration can begin.
    Inspecting { message: String },
    /// Interactive configuration form is active.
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
    UpdateExisting {
        /// Existing Looseleaf application identifier slug.
        app_id: String,
        /// Existing human-readable display name.
        display_name: String,
    },
}

/// Classification for a discovered or manually chosen executable candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutableCandidateKind {
    /// Native ELF binary.
    ElfBinary,
    /// Shebang script.
    Script,
    /// `AppImage` executable.
    AppImage,
    /// User-selected file via the file chooser.
    CustomFile,
}

/// Candidate executable displayed in the Configure form's Executable dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableCandidate {
    /// Relative path inside the package root (or full path for an out-of-tree pick).
    pub relative_path: String,
    /// Classification of this candidate.
    pub kind: ExecutableCandidateKind,
    /// Display string shown in the dropdown.
    pub display_label: String,
}

/// Backing source for an icon choice in the Install dialog's icon strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSource {
    /// Generic system icon used when no package or custom icon is selected.
    GenericFallback,
    /// Icon extracted or discovered inside the inspected package.
    DiscoveredFile {
        /// Path to the discovered icon image.
        path: PathBuf,
        /// Short resolution or format badge (e.g. `SVG`, `256px`).
        label: String,
    },
    /// User-chosen custom icon file on disk.
    CustomFile {
        /// Path to the user-selected icon image.
        path: PathBuf,
    },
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
    /// Suggested application display name.
    pub suggested_name: String,
    /// Ranked executable candidates discovered in the package.
    pub executable_candidates: Vec<ExecutableCandidate>,
    /// Initially selected executable relative path, if any.
    pub selected_executable: Option<String>,
    /// Selectable icon candidates, always including at least the generic fallback.
    pub icon_candidates: Vec<IconCandidate>,
    /// Identifier of the initially selected icon candidate.
    pub selected_icon_id: String,
    /// Optional match against an already-installed Looseleaf application.
    pub existing_match: Option<ExistingAppMatch>,
    /// Initial launch arguments text.
    pub launch_arguments: String,
    /// Initial semicolon-separated `FreeDesktop` categories.
    pub categories: String,
    /// Initial `StartupWMClass` value.
    pub startup_wm_class: String,
    /// Whether the application should run inside a terminal.
    pub run_in_terminal: bool,
    /// Suggested CLI symlink command name when PATH exposure is enabled.
    pub default_cli_command: String,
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
    /// Optional matched existing application.
    pub existing_match: Option<ExistingAppMatch>,
    /// Active install target mode (`NewInstall` or `UpdateExisting`).
    pub target_mode: InstallTargetMode,
    /// Available executable candidates in dropdown order.
    pub executable_candidates: Vec<ExecutableCandidate>,
    /// Currently selected executable path override, if any.
    pub selected_executable: Option<String>,
    /// Available icon candidates in tile-strip order.
    pub icon_candidates: Vec<IconCandidate>,
    /// Identifier of the currently selected icon candidate.
    pub selected_icon_id: String,
    /// Editable application display name.
    pub app_name: String,
    /// Selected source-file handling action.
    pub source_action: SourceFileAction,
    /// Whether an `AppImage` should be kept as a single file or extracted into `payload/`.
    pub appimage_mode: AppImagePayloadMode,
    /// Raw launch arguments text before shell-style splitting.
    pub launch_arguments_text: String,
    /// Configured environment variable rows.
    pub environment_variables: Vec<EnvironmentVariableEntry>,
    /// Raw categories text before splitting and deduplication.
    pub categories_text: String,
    /// Editable `StartupWMClass` string.
    pub startup_wm_class: String,
    /// Whether to set `Terminal=true`.
    pub run_in_terminal: bool,
    /// Whether to expose a symlink in `~/.local/bin`.
    pub cli_symlink_enabled: bool,
    /// Editable CLI symlink command name.
    pub cli_symlink_name: String,
    /// Tracks whether the user manually customized `cli_symlink_name`.
    pub cli_command_origin: CliCommandOrigin,
}

impl InstallFormState {
    /// Initializes an editable form state from an inspection draft.
    #[must_use]
    pub fn from_draft(draft: &InstallInspectionDraft) -> Self {
        let target_mode =
            draft
                .existing_match
                .as_ref()
                .map_or(InstallTargetMode::NewInstall, |matched| {
                    InstallTargetMode::UpdateExisting {
                        app_id: matched.app_id.clone(),
                        display_name: matched.display_name.clone(),
                    }
                });

        let default_cli = if draft.default_cli_command.is_empty() {
            let derived = derive_cli_slug(&draft.suggested_name);
            if derived.is_empty() {
                "app".to_owned()
            } else {
                derived
            }
        } else {
            draft.default_cli_command.clone()
        };

        Self {
            source_path: draft.source_path.clone(),
            source_display_name: draft.source_display_name.clone(),
            source_size_bytes: draft.source_size_bytes,
            package_kind: draft.package_kind,
            existing_match: draft.existing_match.clone(),
            target_mode,
            executable_candidates: draft.executable_candidates.clone(),
            selected_executable: draft.selected_executable.clone(),
            icon_candidates: draft.icon_candidates.clone(),
            selected_icon_id: draft.selected_icon_id.clone(),
            app_name: draft.suggested_name.clone(),
            source_action: draft.package_kind.default_source_action(),
            appimage_mode: AppImagePayloadMode::SingleFile,
            launch_arguments_text: draft.launch_arguments.clone(),
            environment_variables: Vec::new(),
            categories_text: draft.categories.clone(),
            startup_wm_class: draft.startup_wm_class.clone(),
            run_in_terminal: draft.run_in_terminal,
            cli_symlink_enabled: true,
            cli_symlink_name: default_cli,
            cli_command_origin: CliCommandOrigin::AutoDerived,
        }
    }

    /// Updates `app_name` and keeps the suggested CLI command in sync unless customized.
    pub fn set_app_name(&mut self, name: String) {
        self.app_name = name;

        if self.cli_command_origin == CliCommandOrigin::AutoDerived {
            self.cli_symlink_name = derive_cli_slug(&self.app_name);
        }
    }

    /// Updates `cli_symlink_name` and records that the user customized it.
    pub fn set_cli_symlink_name(&mut self, command: String) {
        self.cli_symlink_name = command;
        self.cli_command_origin = CliCommandOrigin::UserEdited;
    }

    /// Toggles between updating the matched app and installing separately when a match exists.
    pub fn toggle_target_mode(&mut self) {
        let Some(matched) = &self.existing_match else {
            return;
        };

        self.target_mode = match self.target_mode {
            InstallTargetMode::NewInstall => InstallTargetMode::UpdateExisting {
                app_id: matched.app_id.clone(),
                display_name: matched.display_name.clone(),
            },
            InstallTargetMode::UpdateExisting { .. } => InstallTargetMode::NewInstall,
        };
    }

    /// Inserts or replaces the `"custom"` icon tile with `path` and selects it.
    pub fn set_custom_icon(&mut self, path: PathBuf) {
        const CUSTOM_ICON_ID: &str = "custom";

        let candidate = IconCandidate {
            id: CUSTOM_ICON_ID.to_owned(),
            source: IconSource::CustomFile { path },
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

        CUSTOM_ICON_ID.clone_into(&mut self.selected_icon_id);
    }

    /// Inserts or selects a custom executable path chosen via the file chooser.
    pub fn set_custom_executable(&mut self, path: &Path) {
        let relative_or_full = path.strip_prefix(&self.source_path).ok().map_or_else(
            || path.to_string_lossy().into_owned(),
            |rel| rel.to_string_lossy().into_owned(),
        );

        if !self
            .executable_candidates
            .iter()
            .any(|candidate| candidate.relative_path == relative_or_full)
        {
            self.executable_candidates.push(ExecutableCandidate {
                relative_path: relative_or_full.clone(),
                kind: ExecutableCandidateKind::CustomFile,
                display_label: relative_or_full.clone(),
            });
        }

        self.selected_executable = Some(relative_or_full);
    }

    /// Returns the currently selected `IconSource`, falling back to `GenericFallback`.
    #[must_use]
    pub fn active_icon_source(&self) -> IconSource {
        self.icon_candidates
            .iter()
            .find(|candidate| candidate.id == self.selected_icon_id)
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

        let trimmed_name = self.app_name.trim();
        if trimmed_name.is_empty() {
            issues.push(InstallValidationIssue::EmptyAppName);
        }

        let launch_arguments = match parse_launch_arguments(&self.launch_arguments_text) {
            Ok(args) => args,
            Err(issue) => {
                issues.push(issue);
                Vec::new()
            }
        };

        let mut cleaned_env = Vec::new();
        for (row_index, entry) in self.environment_variables.iter().enumerate() {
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

        let cli_symlink_name = if self.cli_symlink_enabled {
            let trimmed_cmd = self.cli_symlink_name.trim();
            if is_valid_cli_command(trimmed_cmd) {
                Some(trimmed_cmd.to_owned())
            } else {
                issues.push(InstallValidationIssue::InvalidCliCommandName {
                    command: trimmed_cmd.to_owned(),
                });
                None
            }
        } else {
            None
        };

        if !issues.is_empty() {
            return Err(issues);
        }

        let executable_override = self
            .selected_executable
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        let startup_wm_class = {
            let trimmed = self.startup_wm_class.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };

        Ok(InstallRequest {
            source_path: self.source_path.clone(),
            package_kind: self.package_kind,
            target_mode: self.target_mode.clone(),
            app_name: trimmed_name.to_owned(),
            selected_icon: self.active_icon_source(),
            executable_override,
            source_action: self.source_action,
            install_unpacked: self.package_kind.supports_unpacked_mode()
                && self.appimage_mode.is_unpacked(),
            launch_arguments,
            environment_variables: cleaned_env,
            categories: parse_categories(&self.categories_text),
            startup_wm_class,
            run_in_terminal: self.run_in_terminal,
            cli_symlink_name,
        })
    }
}

/// Validation failure detected while checking [`InstallFormState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallValidationIssue {
    /// Application display name is blank.
    EmptyAppName,
    /// Launch arguments contain an unclosed single or double quote.
    UnclosedArgumentQuote,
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
}

impl InstallValidationIssue {
    /// Formats a concise user-facing error message for this validation issue.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::EmptyAppName => "Application name cannot be empty.".to_owned(),
            Self::UnclosedArgumentQuote => "Launch arguments contain an unclosed quote.".to_owned(),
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
    /// Whether the application runs inside a terminal.
    pub run_in_terminal: bool,
    /// Optional `~/.local/bin` command symlink name.
    pub cli_symlink_name: Option<String>,
}

/// Builds a deterministic UI inspection draft from a local path and basic metadata.
#[must_use]
pub fn build_path_inspection_draft(
    path: PathBuf,
    is_directory: bool,
    source_size_bytes: Option<u64>,
) -> InstallInspectionDraft {
    let source_display_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let package_kind = classify_package_kind(&path, is_directory);
    let suggested_name = derive_display_name(&source_display_name);
    let default_cli_command = derive_cli_slug(&suggested_name);

    let fallback_icon_id = "fallback".to_owned();
    let icon_candidates = vec![IconCandidate {
        id: fallback_icon_id.clone(),
        source: IconSource::GenericFallback,
        caption: "Default".to_owned(),
    }];

    InstallInspectionDraft {
        source_path: path,
        source_display_name,
        source_size_bytes,
        package_kind,
        suggested_name,
        executable_candidates: Vec::new(),
        selected_executable: None,
        icon_candidates,
        selected_icon_id: fallback_icon_id,
        existing_match: None,
        launch_arguments: String::new(),
        categories: String::new(),
        startup_wm_class: String::new(),
        run_in_terminal: false,
        default_cli_command,
    }
}

/// Classifies a source path into its [`InstallPackageKind`] from directory status and suffix.
#[must_use]
pub fn classify_package_kind(path: &Path, is_directory: bool) -> InstallPackageKind {
    const ARCHIVE_SUFFIXES: [&str; 9] = [
        ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.bz2", ".tbz2", ".zip",
    ];

    if is_directory {
        return InstallPackageKind::Directory;
    }

    let Some(file_name) = path.file_name().map(|name| name.to_string_lossy()) else {
        return InstallPackageKind::StandaloneBinary;
    };

    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".appimage") {
        return InstallPackageKind::AppImage;
    }

    if ARCHIVE_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return InstallPackageKind::Archive;
    }

    InstallPackageKind::StandaloneBinary
}

/// Derives a clean application display name from a package filename or directory name.
#[must_use]
pub fn derive_display_name(file_name: &str) -> String {
    let trimmed = file_name.trim();
    if trimmed.is_empty() {
        return "Application".to_owned();
    }

    let without_suffix = strip_packaging_suffix(trimmed);
    let mut tokens: Vec<&str> = without_suffix
        .split(['-', '_', ' '])
        .filter(|token| !token.is_empty())
        .collect();

    while tokens.len() > 1 {
        if tokens.len() > 2
            && let [.., prev, last] = tokens.as_slice()
            && prev.eq_ignore_ascii_case("x86")
            && *last == "64"
        {
            tokens.pop();
            tokens.pop();
            continue;
        }

        let Some(last) = tokens.last().copied() else {
            break;
        };
        if is_platform_or_arch_token(last) || is_version_token(last) {
            tokens.pop();
        } else {
            break;
        }
    }

    let mut filtered = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if index > 0 && token.eq_ignore_ascii_case("x86") && tokens.get(index + 1) == Some(&"64") {
            index += 2;
            continue;
        }
        if index > 0 && is_platform_or_arch_token(token) {
            index += 1;
            continue;
        }
        filtered.push(token);
        index += 1;
    }

    if filtered.is_empty() {
        return without_suffix.to_owned();
    }

    let words: Vec<String> = filtered
        .into_iter()
        .flat_map(|token| {
            if is_version_token(token) {
                vec![token.to_owned()]
            } else {
                token
                    .split('.')
                    .filter(|part| !part.is_empty())
                    .map(capitalize_word)
                    .collect()
            }
        })
        .collect();

    if words.is_empty() {
        "Application".to_owned()
    } else {
        words.join(" ")
    }
}

/// Derives a lowercase filesystem/CLI slug (`[a-z0-9-]`) from an application name.
#[must_use]
pub fn derive_cli_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_was_dash = true;

    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    slug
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
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QuoteMode {
        Unquoted,
        Single,
        Double,
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote = QuoteMode::Unquoted;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            has_token = true;
            escaped = false;
            continue;
        }

        match quote {
            QuoteMode::Unquoted => match ch {
                '\\' => {
                    escaped = true;
                    has_token = true;
                }
                '\'' => {
                    quote = QuoteMode::Single;
                    has_token = true;
                }
                '"' => {
                    quote = QuoteMode::Double;
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        args.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
            QuoteMode::Single => {
                if ch == '\'' {
                    quote = QuoteMode::Unquoted;
                } else {
                    current.push(ch);
                }
            }
            QuoteMode::Double => match ch {
                '\\' => escaped = true,
                '"' => quote = QuoteMode::Unquoted,
                c => current.push(c),
            },
        }
    }

    if quote != QuoteMode::Unquoted {
        return Err(InstallValidationIssue::UnclosedArgumentQuote);
    }

    if escaped {
        current.push('\\');
        has_token = true;
    }

    if has_token {
        args.push(current);
    }

    Ok(args)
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

/// Checks whether `key` is a valid POSIX environment variable identifier (`[A-Za-z_][A-Za-z0-9_]*`).
#[must_use]
pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }

    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Checks whether `command` is a safe single-segment CLI symlink filename.
#[must_use]
pub fn is_valid_cli_command(command: &str) -> bool {
    if command.is_empty() || command == "." || command == ".." {
        return false;
    }

    command
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn strip_packaging_suffix(name: &str) -> &str {
    const SUFFIXES: [&str; 10] = [
        ".appimage",
        ".tar.gz",
        ".tgz",
        ".tar.xz",
        ".txz",
        ".tar.zst",
        ".tzst",
        ".tar.bz2",
        ".tbz2",
        ".zip",
    ];

    let lower = name.to_ascii_lowercase();
    for suffix in SUFFIXES {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return &name[..name.len() - suffix.len()];
        }
    }

    name
}

fn is_platform_or_arch_token(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "x86_64"
            | "x86-64"
            | "x64"
            | "amd64"
            | "aarch64"
            | "arm64"
            | "i386"
            | "i686"
            | "linux"
            | "gnu"
            | "musl"
            | "portable"
            | "appimage"
    )
}

fn is_version_token(token: &str) -> bool {
    let stripped = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);

    if stripped.is_empty() {
        return false;
    }

    let mut has_digit = false;
    let mut has_dot = false;
    for ch in stripped.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if ch == '.' {
            has_dot = true;
        } else {
            return false;
        }
    }

    has_digit && (has_dot || token.starts_with('v') || token.starts_with('V'))
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };

    if first.is_lowercase() {
        let mut out = String::with_capacity(word.len());
        out.extend(first.to_uppercase());
        out.push_str(chars.as_str());
        out
    } else {
        word.to_owned()
    }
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

    #[test]
    fn classifies_supported_package_formats() {
        assert_eq!(
            classify_package_kind(Path::new("/tmp/Obsidian-1.7.7.AppImage"), false),
            InstallPackageKind::AppImage
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/my-tool.appimage"), false),
            InstallPackageKind::AppImage
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/Antigravity-linux-x64.tar.gz"), false),
            InstallPackageKind::Archive
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/blender-4.3.2-linux-x64.tar.xz"), false),
            InstallPackageKind::Archive
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/tool.tar.zst"), false),
            InstallPackageKind::Archive
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/archive.zip"), false),
            InstallPackageKind::Archive
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/Antigravity"), true),
            InstallPackageKind::Directory
        );
        assert_eq!(
            classify_package_kind(Path::new("/tmp/ripgrep"), false),
            InstallPackageKind::StandaloneBinary
        );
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
        let mut draft = build_path_inspection_draft(
            PathBuf::from("/tmp/Antigravity-linux-x64-1.14.2.tar.gz"),
            false,
            Some(432_013_312),
        );
        draft.existing_match = Some(ExistingAppMatch {
            app_id: "antigravity".to_owned(),
            display_name: "Antigravity".to_owned(),
        });

        let mut form = InstallFormState::from_draft(&draft);
        assert!(form.cli_symlink_enabled);
        assert_eq!(
            form.target_mode,
            InstallTargetMode::UpdateExisting {
                app_id: "antigravity".to_owned(),
                display_name: "Antigravity".to_owned(),
            }
        );

        form.toggle_target_mode();
        assert_eq!(form.target_mode, InstallTargetMode::NewInstall);

        form.set_app_name("Antigravity Nightly".to_owned());
        assert_eq!(form.cli_symlink_name, "antigravity-nightly");

        form.launch_arguments_text = "--ozone-platform=wayland".to_owned();
        form.categories_text = "Development;IDE;".to_owned();
        form.environment_variables.push(EnvironmentVariableEntry {
            key: "ELECTRON_OZONE_PLATFORM_HINT".to_owned(),
            value: "auto".to_owned(),
        });
        form.environment_variables.push(EnvironmentVariableEntry {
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
        let draft = build_path_inspection_draft(PathBuf::from("/tmp/app.AppImage"), false, None);
        let mut form = InstallFormState::from_draft(&draft);
        form.set_app_name("   ".to_owned());
        form.launch_arguments_text = "'unclosed".to_owned();
        form.environment_variables.push(EnvironmentVariableEntry {
            key: "1BAD".to_owned(),
            value: "value".to_owned(),
        });
        form.environment_variables.push(EnvironmentVariableEntry {
            key: String::new(),
            value: "orphan".to_owned(),
        });
        form.cli_symlink_enabled = true;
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
    }
}
