# Looseleaf — Design Vision & Architecture

Looseleaf is a native GTK4 + Libadwaita application for Linux that installs, integrates, updates, and manages graphical applications distributed as AppImages, loose directories, archives, or standalone executables.

---

## 1. Product Vision & Principles

Many Linux desktop applications are distributed outside distribution package managers and Flatpak—either as single-file AppImages or as self-contained extracted folders (such as Antigravity, Blender, or tarball builds of Electron/IDE tools) containing an executable alongside bundled libraries and assets. Today, users either manually move folders into `~/.local` and hand-author `.desktop` files, or rely on single-format AppImage launchers that ignore loose directories and archives.

Looseleaf bridges that gap with a cohesive GNOME-native experience: **drop an application in, verify or tweak the detected defaults, and click Install.**

### Core Principles

- **Zero-friction defaults, progressive power:** Auto-detect the application name, primary executable, best icon, and FreeDesktop metadata so most installs take a single click. Expose launch arguments, environment variables, `StartupWMClass`, categories, and CLI symlinks only when needed.
- **Safe inspection before execution:** Never execute an untrusted AppImage or binary to extract icons or metadata. Inspect ELF headers, SquashFS payloads, archives, and directory trees passively in Rust.
- **Strict ownership boundaries:** Looseleaf manages *only* the applications it installed and tracks via its own manifests. It never scans, edits, or deletes system, Flatpak, Snap, or hand-authored user `.desktop` files.
- **Pure domain core, I/O at the edges:** All ranking heuristics, slug generation, path validation, `.desktop` serialization, and update-matching decisions operate as pure functions over ordinary Rust types, decoupled from filesystem I/O and GTK widgets.
- **Native Linux first, XDG-clean:** Looseleaf runs natively on the user's host system and stores all data in standard XDG locations, keeping future Flatpak packaging viable without distorting the v1 architecture.

### Explicit Non-Goals (v1)

- **No unmanaged app adoption or global `.desktop` editor:** Looseleaf lists and edits only Looseleaf-managed apps.
- **No built-in app sandboxing:** Installed apps run natively with the user's normal permissions (no Bubblewrap or Firejail wrapper profiles in v1).
- **No Flatpak portal/host-spawn scaffolding in v1:** Avoids `flatpak-spawn --host` indirection while preserving clean XDG paths for potential future packaging.
- **No automated online update checking/downloading in v1:** Updates are manual and local (in-place replacement from a local file, folder, or archive), while the manifest schema reserves an extensible `[update]` section for future remote providers.
- **No headless CLI subcommands in v1:** `looseleaf <path>` opens the GUI directly to the Install sheet (powering "Open With Looseleaf"). Keeping core logic separate allows adding headless CLI commands later without refactoring.

---

## 2. Supported Input Formats & Processing

Looseleaf accepts four input kinds via drag-and-drop, file/folder chooser dialogs, or `looseleaf <path>`:

### 2.1 AppImage (Type 2 & Legacy Type 1)

- **Passive Inspection (Type 2):** Type 2 AppImages append a SquashFS filesystem immediately after a native ELF runtime stub. Looseleaf parses the ELF64/ELF32 section headers (falling back to the SquashFS `hsqs` magic boundary check at the end of the ELF image) and reads the SquashFS tree directly in memory/streamed file offsets using pure Rust—no execution, no `--appimage-extract`, and no FUSE mount required.
- **Extracted Metadata:** Harvests the root `.desktop` file, `.DirIcon` (resolving internal symlinks), `usr/share/icons/**`, and root PNG/SVG icons.
- **Standard Install (Default):** Moves (or copies) the single `.AppImage` file into the managed app directory, sets executable bits (`0o755`), and writes the extracted icon to Looseleaf's icon store.
- **Opt-In "Install Unpacked" Mode:** A per-install toggle (with a global default in Preferences) extracts the SquashFS payload into `payload/` inside the app's managed directory and configures the `.desktop` entry to execute `./AppRun` directly. This eliminates FUSE (`libfuse2`/`fuse3`) runtime requirements and improves startup time on large AppImages at the cost of extra disk space.
- **Legacy Type 1 AppImages:** Type 1 AppImages embed an ISO9660 image. Looseleaf detects the ISO9660 signature, displays a clear notice if passive metadata extraction is limited, and installs the binary with manual name/icon fallback (or prompts the user clearly if unsupported).

### 2.2 Loose Directories

- **Inspection:** Bounded recursive scan over the source directory for embedded `.desktop` files, candidate binaries/scripts, and icons.
- **Install:** Moves the directory atomically into the managed app directory (`rename` when on the same filesystem, falling back to staged recursive copy + source removal across mount points). Users can flip the per-install toggle to **Copy** to preserve the original folder.

### 2.3 Archives (`.tar.gz`, `.tgz`, `.tar.xz`, `.txz`, `.tar.zst`, `.tar.bz2`, `.zip`)

- **Safe Extraction:** Unpacks into an isolated staging directory with strict path sanitization:
  - Rejects absolute paths, `..` traversal components (zip-slip), and symlinks whose resolved targets escape the staging root.
  - Preserves executable file modes (`0o755`) from tar headers and Unix external attributes in ZIP entries.
- **Wrapper Unwrapping:** If the archive contains a single top-level directory (e.g., `blender-4.3.2-linux-x64/`), Looseleaf unwraps that directory automatically so `payload/` holds the application root directly rather than nesting redundant folders.
- **Source Handling:** Archives are left untouched in their original location by default, with an opt-in **"Trash original archive"** toggle (sent to FreeDesktop Trash via `gio`/trash spec, never silently unlinked).

### 2.4 Standalone Executables & Scripts

- **Detection:** Single ELF executable (non-shared-library, non-AppImage) or text file starting with a `#!` shebang.
- **Install:** Places the single file into `apps/<app-id>/payload/<binary-name>`, ensures `0o755` permissions, derives the app name from the filename, and lets the user pick a custom icon or accept a clean generic application icon.

### 2.5 Source File Handling Summary

| Input Format | Default Source Action | Per-Install Override | Default Install Form | Install Form Override |
| :--- | :--- | :--- | :--- | :--- |
| **AppImage (Type 2)** | Move to managed folder | Copy (keep original) | Single `.AppImage` file | Opt-in **Install unpacked** (`./AppRun`) |
| **Loose Directory** | Move to managed folder | Copy (keep original) | Managed `payload/` directory | — |
| **Archive (`.tar.*`, `.zip`)** | Keep original archive | Opt-in **Trash original** | Unpacked `payload/` directory | — |
| **Standalone Binary/Script** | Move to managed folder | Copy (keep original) | Managed `payload/<bin>` | — |

---

## 3. Detection Heuristics & Desktop Integration

All heuristics run in the pure domain layer over a lightweight inventory collected during inspection.

### 3.1 Embedded `.desktop` Harvesting

If an AppImage or directory contains one or more `.desktop` files (prioritizing root-level entries, then `usr/share/applications/` or `share/applications/`), Looseleaf parses the `[Desktop Entry]` group (ignoring `NoDisplay=true` entries when better candidates exist) to pre-populate:
- `Name` and `Comment`
- `Exec` target filename (used to boost matching executables)
- `Icon` name (used to boost matching icon files)
- `Categories`, `StartupWMClass`, `MimeType`, and `Terminal`

### 3.2 Executable Discovery & Ranking

Looseleaf walks up to a bounded depth (default `4` levels), pruning known non-entrypoint directories (`node_modules`, `.git`, `__pycache__`, `locales`, `translations`, `resources`, `doc`, `docs`, `man`, `include`, `headers`, `icons`).

**Candidate qualification:**
- **AppImage:** Single binary (`<Name>.AppImage`) or `./AppRun` when unpacked.
- **ELF Executables:** Valid ELF magic (`\x7fELF`) with `ET_EXEC` or `ET_DYN` (PIE executable) *excluding* files matching `*.so`, `*.so.*`, or located in `lib/`/`lib64/` unless explicitly referenced by an embedded `.desktop` `Exec`.
- **Scripts:** Files with a `#!` shebang (e.g., `#!/bin/sh`, `#!/usr/bin/env python3`, `#!/usr/bin/env bash`), prioritizing files with executable bits or top-level placement.

**Scoring heuristics (highest score becomes default selection):**
1. **Strong positive signals:** Matches embedded `.desktop` `Exec` basename; named `AppRun`; matches normalized directory/archive name; resides in the root directory or `bin/` subdirectory; has executable bit already set.
2. **Negative signals / demotions:** Known runtime helpers and sidecars (`chrome-sandbox`, `chrome_crashpad_handler`, `crashpad_handler`, `nacl_helper`, `xdg-open`, `xdg-email`, `uninstall*`, `update*`, `updater`, `swiftshader*`, `v8_context_snapshot*`, `*.bin` helper stubs when a matching wrapper script exists).

The Install sheet presents the ranked list in a dropdown (showing relative path and type badge) with a **"Choose another file…"** escape hatch for unusual layouts.

### 3.3 Icon Discovery & Ranking

Looseleaf searches `.DirIcon`, embedded `.desktop` `Icon=` matches across standard sizes, and image assets (`.svg`, `.svgz`, `.png`, `.ico`, `.xpm`) within the app tree, avoiding noisy asset folders like `node_modules` or test fixtures.

- **Deduplication & Probing:** Deduplicate identical files by content hash (SHA-256 or BLAKE3) and resolve symlinks safely inside the package root. Inspect PNG/SVG headers directly to capture dimensions and aspect ratio without decoding full pixel buffers into memory.
- **Ranking:**
  1. Embedded `.desktop` `Icon=` or `.DirIcon` match (when high-res or vector)
  2. Scalable SVG icons matching app name or inside `hicolor/scalable/apps`
  3. High-resolution square PNGs (`>= 128×128`, aspect ratio `1:1`, preferring `256×256` and `512×512`)
  4. Smaller PNGs (`>= 48×48`), `.ico`, `.xpm` (penalize non-square banners or `< 32×32` favicons)
- **UI Presentation:** Shows up to the top 6 deduplicated candidates as selectable icon tiles in the Install sheet, plus **"Choose custom icon…"** and a clean generic fallback if no icon exists.

### 3.4 App Name & Slug Derivation

1. Prefer `Name=` from an embedded `.desktop` file when present.
2. Otherwise derive from the filename or directory name by stripping packaging suffixes (`.AppImage`, `.tar.*`, `.zip`), trailing version numbers (`-v1.14.2`, `_4.3.2`), and architecture/platform tokens (`x86_64`, `amd64`, `aarch64`, `arm64`, `linux`, `gnu`), replacing separators with spaces and applying clean title casing.
3. Derive a stable filesystem-safe `<app-id>` slug (`[a-z0-9-]`), appending `-2`, `-3`, etc. if a distinct managed app already occupies that slug.

### 3.5 Generated `.desktop` Contract

Looseleaf writes `$XDG_DATA_HOME/applications/looseleaf-<app-id>.desktop` (typically `~/.local/share/applications/looseleaf-<app-id>.desktop`):

```ini
[Desktop Entry]
Type=Application
Version=1.5
Name=Antigravity
Comment=Managed by Looseleaf
Exec="/home/user/.local/share/looseleaf/apps/antigravity/payload/antigravity" --ozone-platform=wayland
TryExec=/home/user/.local/share/looseleaf/apps/antigravity/payload/antigravity
Path=/home/user/.local/share/looseleaf/apps/antigravity/payload
Icon=/home/user/.local/share/looseleaf/icons/antigravity.svg
Terminal=false
Categories=Development;IDE;
StartupWMClass=antigravity
X-Looseleaf-Id=antigravity
```

- **Quoting & Env Vars:** Executable paths and arguments follow FreeDesktop `Exec` escaping rules. If the user configures environment variables, `Exec` invokes `env KEY=VALUE "/abs/path/to/exec" ...` (keeping `TryExec` pointed at the executable itself so desktop launchers validate availability accurately).
- **Desktop Refresh:** Runs `update-desktop-database` (if available on `$PATH`) best-effort as a non-fatal post-install/update/uninstall step.

### 3.6 Optional CLI Symlink

Users can enable **"Expose in PATH"** (off by default, or toggled in Advanced / App Details) to create `~/.local/bin/<command-name>` (configurable bin directory in Preferences) symlinked to the managed executable (or a tiny wrapper if launch args/env vars are configured). Before creating or replacing a symlink, Looseleaf verifies no non-Looseleaf regular file or foreign symlink occupies that target name; if a conflict exists, it warns inline and lets the user pick another command name.

---

## 4. Managed Storage Layout, Lifecycle & Safety

### 4.1 Directory Layout

All Looseleaf state follows XDG Base Directory defaults (`$XDG_DATA_HOME`, defaulting to `~/.local/share`):

```text
~/.local/share/
├── applications/
│   └── looseleaf-<app-id>.desktop          # Generated desktop entry
└── looseleaf/
    ├── apps/                               # Configurable root in Preferences
    │   └── <app-id>/
    │       ├── looseleaf.toml              # Source of truth manifest
    │       ├── <Name>.AppImage             # Default AppImage install
    │       └── payload/                    # Loose dir, extracted archive, or unpacked AppImage
    ├── icons/
    │   └── <app-id>.<svg|png|...>          # Extracted or user-selected icon
    └── staging/                            # Ephemeral workspace for atomic installs/updates
```

### 4.2 Manifest Schema (`looseleaf.toml`)

Each managed application owns an explicit `looseleaf.toml` manifest inside its directory. Storing per-app manifests avoids a fragile single monolithic database and makes recovery or external inspection straightforward.

```toml
schema_version = 1
app_id = "antigravity"
name = "Antigravity"
package_kind = "directory" # "appimage" | "appimage_unpacked" | "directory" | "binary"

installed_at = "2026-11-27T20:30:00Z"
updated_at = "2026-11-27T20:30:00Z"
source_origin_name = "Antigravity-linux-x64-1.14.2.tar.gz"
size_bytes = 432013312

[launch]
executable_relpath = "payload/antigravity"
working_dir_relpath = "payload"
arguments = ["--ozone-platform=wayland"]
terminal = false

[launch.env]
ELECTRON_OZONE_PLATFORM_HINT = "auto"

[desktop]
desktop_file_name = "looseleaf-antigravity.desktop"
icon_file_name = "antigravity.svg"
comment = "Agentic IDE"
categories = ["Development", "IDE"]
startup_wm_class = "antigravity"
mime_types = []
cli_symlink_name = "antigravity" # optional

# Reserved for future remote update providers (unused in v1)
[update]
# provider = "github_releases"
# locator = "owner/repo"
```

### 4.3 Atomic Install & In-Place Update Flow

Updates happen in two ways:
1. **Explicit Update:** Clicking **Update…** in an app's Detail Inspector and picking a new AppImage, directory, or archive.
2. **Smart-Match Detection:** Dropping or opening a new file/folder whose normalized slug, `StartupWMClass`, or embedded `.desktop` ID matches an already-installed app. Looseleaf surfaces a prominent banner at the top of the Install sheet: **"Matches installed app *Antigravity* — Update existing in place"** (default action) with a secondary option to **"Install as separate app"**.

```mermaid
flowchart TD
    A["Inspect Source (AppImage / Dir / Archive / Binary)"] --> B["Stage New Payload in staging/<uuid>"]
    B --> C{"Existing App Match\nor Update Mode?"}
    C -- "New Install" --> D["Generate Defaults from Heuristics"]
    C -- "Update In-Place" --> E["Merge & Preserve User Customizations\n(Name, Icon Override, Args, Env, WMClass, CLI)"]
    D --> F["Commit Payload to apps/<app-id>/\n(Atomic Swap with Backup Rollback)"]
    E --> F
    F --> G["Write Icon, looseleaf.toml & .desktop"]
    G --> H["Create/Verify CLI Symlink & Refresh Desktop DB"]
    H --> I{"Source Action?"}
    I -- "Move" --> J["Remove/Trash Staging & Original Source"]
    I -- "Copy / Keep" --> K["Clean Staging Only"]
    I -- "Archive + Trash" --> L["Move Original Archive to Trash"]
```

- **Rollback Safety:** During in-place updates, the previous payload is moved aside to a temporary backup inside `staging/` before placing the new payload, writing `looseleaf.toml`, and updating `.desktop`. If any commit step fails, the backup is restored and staging is cleaned up.
- **Preserved Customizations:** In-place updates preserve user-customized Name, custom Icon (unless the user explicitly selects a newly discovered icon), Launch Arguments, Environment Variables, Categories, `StartupWMClass`, Terminal toggle, and CLI symlink configuration. If a previously selected `executable_relpath` no longer exists in the new release, Looseleaf re-runs executable discovery and prompts/highlights the updated target before committing.

### 4.4 Uninstallation

Clicking **Uninstall** opens an `AdwAlertDialog` summarizing exactly what Looseleaf will permanently delete:
- The managed payload (`~/.local/share/looseleaf/apps/<app-id>/`)
- The desktop entry (`~/.local/share/applications/looseleaf-<app-id>.desktop`)
- The managed icon (`~/.local/share/looseleaf/icons/<app-id>.*`)
- Any Looseleaf-owned CLI symlink (`~/.local/bin/<cmd>`, verified to point into `apps/<app-id>/`)

Application user data (`~/.config`, `~/.cache`, `~/.local/share/<app>`) is **never** touched. The Detail Inspector provides an **Open Folder** button as an easy escape hatch if a user wants to copy out files before permanently uninstalling.

---

## 5. User Interface & Libadwaita Design

### 5.1 Entry Points

1. **Drag-and-Drop Anywhere:** Dropping a file, archive, or folder anywhere onto the Looseleaf window triggers a full-window `GtkDropTarget` highlight overlay and opens the Install sheet immediately.
2. **HeaderBar `+ Install ▾` Menu:** Split/menu button offering **Install File or Archive…** (`GtkFileDialog` filtered for `.AppImage`, `.tar.*`, `.zip`, executables) and **Install Folder…** (`select_folder`).
3. **CLI Path Argument / File Manager Integration:** `looseleaf <path>` launches (or focuses an existing single-instance window via `GtkApplication`) and opens the Install sheet pre-loaded for `<path>`. Looseleaf ships its own `.desktop` entry with `MimeType=application/x-iso9660-appimage;application/vnd.appimage;inode/directory;application/x-executable;` (non-default handler, shown in "Open With Looseleaf").

### 5.2 Window Architecture (`AdwOverlaySplitView` + `AdwBreakpoint`)

The main window uses a calm, single-column list by default (`show-sidebar = false`) inside an `AdwOverlaySplitView` with `sidebar-position = End`. Clicking any application row opens the right-hand **Detail Inspector** pane smoothly without leaving the library context. On narrow windows (`AdwBreakpoint` below ~620px), the split view automatically collapses (`collapsed = true`) so the Detail Inspector slides in as an overlay drawer over the list.

#### State 1: Default Single-Column Library (`show-sidebar = false`)

```text
+-------------------------------------------------------------------+
| [+ Install v]              Looseleaf             [Search] [=] [x] |
+-------------------------------------------------------------------+
|                                                                   |
|        Installed Applications (4)                                 |
|        +---------------------------------------------------+      |
|        | [A]  Antigravity                  [Launch]  >     |      |
|        |      Directory · 412 MB                           |      |
|        |---------------------------------------------------|      |
|        | [O]  Obsidian                     [Launch]  >     |      |
|        |      AppImage · 118 MB                            |      |
|        |---------------------------------------------------|      |
|        | [B]  Blender 4.3                  [Launch]  >     |      |
|        |      Archive · 890 MB                             |      |
|        |---------------------------------------------------|      |
|        | [F]  FreeCAD                      [Launch]  >     |      |
|        |      AppImage (Unpacked) · 1.1 GB                 |      |
|        +---------------------------------------------------+      |
|                                                                   |
+-------------------------------------------------------------------+
```

#### State 2: Wide Window with Detail Split Open (`show-sidebar = true`)

```text
+---------------------------------------+---------------------------+
| [+ Install v]   Looseleaf   [Q][=][x] | Antigravity           [x] |
+---------------------------------------+---------------------------+
|                                       | [A] Antigravity           |
|  +---------------------------------+  |     Directory · 412 MB    |
|  | [A] Antigravity*    [Launch] <  |  | [  Launch  ] [ Update... ]|
|  |---------------------------------|  |                           |
|  | [O] Obsidian        [Launch] >  |  | +-----------------------+ |
|  |---------------------------------|  | | Name      Antigravity | |
|  | [B] Blender 4.3     [Launch] >  |  | | Exec    ./antigravity | |
|  |---------------------------------|  | | Args   --ozone-pl...  | |
|  | [F] FreeCAD         [Launch] >  |  | | Env              None | |
|  +---------------------------------+  | | CLI   ~/.local/bin/.. | |
|                                       | | WMClass   antigravity | |
|                                       | +-----------------------+ |
|                                       | [Open Folder] [Uninstall] |
+---------------------------------------+---------------------------+
```

#### State 3: Narrow Window Overlay Drawer (`collapsed = true` via `AdwBreakpoint`)

```text
+---------------+-----------------------------------+
| [+ Install v] | Antigravity                   [x] |
+---------------+-----------------------------------+
|  (dimmed      | [A] Antigravity · Directory       |
|   app list    | [   Launch   ] [   Update...   ]  |
|   behind      |                                   |
|   scrim)      | +-------------------------------+ |
|               | | Exec        ./antigravity     | |
|               | | Args        --ozone-plat...   | |
|               | | CLI Symlink ~/.local/bin/...  | |
|               | | WMClass     antigravity       | |
|               | +-------------------------------+ |
|               | [Open Folder]       [Uninstall] |
+---------------+-----------------------------------+
```

#### State 4: Install / Update `AdwDialog` Sheet

```text
+---------------------------------------------------+
| [Cancel]       Install Application      [Install] |
+---------------------------------------------------+
|  (i) Matches existing Antigravity -> Update?      |
|                                                   |
|  Discovered Icons:                                |
|  +----------+  +----------+  +----------+  +---+  |
|  | [A] 512  |  | [A] 256  |  | [*] 128  |  |...|  |
|  +----------+  +----------+  +----------+  +---+  |
|                                                   |
|  +---------------------------------------------+  |
|  | Name                          [Antigravity] |  |
|  | Executable               [./antigravity  v] |  |
|  | Source File              (Move) | (Copy)    |  |
|  | Install unpacked (AppImage)           ( o ) |  |
|  +---------------------------------------------+  |
|                                                   |
|  +---------------------------------------------+  |
|  | v Advanced                                  |  |
|  |   Launch Arguments       [--ozone-platform] |  |
|  |   Environment Variables               [Add] |  |
|  |   Categories              [Development;IDE] |  |
|  |   StartupWMClass              [antigravity] |  |
|  |   Run in Terminal                     (o  ) |  |
|  |   CLI Symlink (~/.local/bin)          ( o ) |  |
|  +---------------------------------------------+  |
+---------------------------------------------------+
```

### 5.3 List Rows vs. Detail Inspector

- **List Row (`AdwActionRow`):** Displays the app icon, Display Name, subtle subtitle (`<PackageKind> · <FormattedSize>`), a compact **Launch** button (`event` stopped from opening the split), and a chevron/selected state indicator.
- **Detail Inspector:**
  - Dismissed by clicking the `×` button in its header, clicking the currently selected row again, or pressing `Esc`. Clicking a different row swaps the inspector smoothly in place.
  - **Quick Actions:** Primary **Launch** pill button, **Update…** button, **Open Folder**, **View `.desktop`**, and destructive **Uninstall** button.
  - **Live-Editable Configuration:** Changes to Name, Icon, Executable, Launch Arguments, Environment Variables, Categories, `StartupWMClass`, `Terminal`, or CLI Symlink save cleanly (updating `looseleaf.toml` and regenerating the `.desktop` file).

### 5.4 Empty State, Search & Preferences

- **Empty State:** Uses `AdwStatusPage` ("No Applications Installed", brief drag-and-drop explanation, and a prominent pill **Install App…** button).
- **Search:** Toggling the HeaderBar search icon (or `Ctrl+F`) reveals an `AdwToolbarView` / `GtkSearchBar` filtering installed apps by name, kind, or command name.
- **Preferences (`AdwPreferencesDialog`):**
  - **Storage:** Managed Apps Directory (default `~/.local/share/looseleaf/apps`), CLI Symlink Directory (default `~/.local/bin`).
  - **Install Defaults:** Default handling for AppImages & Directories (`Move` vs. `Copy`), default AppImage installation mode (`Single file` vs. `Unpacked`), and default archive handling (`Keep original` vs. `Trash original`).

### 5.5 Async UX & Error States

- Archive extraction, AppImage SquashFS reading/unpacking, and large cross-device moves run off the main UI thread with a non-blocking spinner/progress indicator and a **Cancel** action in the Install sheet (canceling removes only the temporary staging folder).
- Actionable inline error messages cover corrupt or unsupported archives, missing executable candidates (guiding the user to pick manually), FUSE absence hints when launching an un-unpacked AppImage (suggesting switching to **Install unpacked**), and symlink name collisions.

---

## 6. Rust Technical Architecture

Looseleaf is implemented in Rust using direct **`gtk4-rs`** and **`libadwaita-rs`** bindings with **Blueprint (`.blp`) / GTK UI XML composite templates**, backed by a pure-Rust domain core. This adheres directly to the repository engineering rules in `AGENTS.md`:
- Pure core logic over ordinary named types (no `unwrap()`, no positional tuples or magic strings).
- I/O and filesystem mutations isolated at the edges.
- Strict `clippy::all`, `clippy::pedantic`, and `clippy::nursery` compliance.

### 6.1 Layered Module Architecture

```mermaid
flowchart LR
    UI["ui (gtk4-rs + libadwaita-rs)\nWindow, AdwOverlaySplitView,\nInstall AdwDialog, Preferences"]
    COORD["app_service (Async Orchestrator)\nWorker tasks, progress channels,\nstaging & rollback coordination"]
    CORE["core (Pure Domain Logic)\nHeuristics, slugifier, .desktop codec,\nupdate matcher, path safety"]
    EDGE["platform & extract (I/O Edges)\nSquashFS/tar/zip readers, ELF/PNG probers,\natomic FS ops, process launch"]

    UI --> COORD
    COORD --> CORE
    COORD --> EDGE
    EDGE --> CORE
```

- **`core` (Pure, zero GTK/FS dependencies):**
  - Domain value types: `AppId`, `PackageKind`, `ExecutableCandidate`, `IconCandidate`, `DesktopEntrySpec`, `AppManifest`, `InstallPlan`, `UpdateMatch`, `LaunchConfig`.
  - `heuristics`: Executable & icon scoring, helper binary blocklists, app name cleanup, slug derivation.
  - `desktop_entry`: FreeDesktop `.desktop` parser, `Exec` argument quoting/unescaping, serialization.
  - `safety`: Zip-slip path validation, symlink escape detection, CLI symlink conflict detection.
  - `update_match`: Smart-match scoring between an inspected package and existing `AppManifest` entries.
- **`extract` & `platform` (I/O Edges):**
  - Type 2 AppImage ELF header scanner + pure-Rust SquashFS reader (e.g., `backhand`) for passive inspection and optional unpacking.
  - Archive extractors (`tar`, `flate2`, `xz2`, `zstd`, `bzip2`, `zip`) feeding paths through `core::safety` before writing to disk.
  - Fast header probers for ELF classification (`goblin` or lightweight ELF header parser) and image dimensions (`imagesize` or PNG/SVG metadata checks).
  - Atomic staging/swap filesystem transactions, manifest TOML serialization (`serde` + `toml`), FreeDesktop Trash integration, process spawning (`gio`/detached child), and `update-desktop-database` invocation.
- **`ui` (GTK4 + Libadwaita):**
  - `AdwApplication` with single-instance activation and `Gio::ApplicationFlags::HANDLES_OPEN` for `looseleaf <path>`.
  - Declarative `.blp` / `.ui` templates for `LooseleafWindow`, `AppRow`, `AppInspectorPane`, `InstallDialog`, and `PreferencesDialog`.
  - Background worker threads (`std::thread` / `gio::spawn_blocking`) sending progress and inspection results over channels to the GLib main loop so the UI stays responsive at 60fps.

### 6.2 Testing Strategy

- **Pure Unit Tests (`core`):** Extensive tests for name/slug derivation, executable ranking (e.g., preferring `./antigravity` over `chrome-sandbox` or `chrome_crashpad_handler`), icon ranking, `.desktop` escaping/round-tripping, zip-slip rejection, and smart-match detection.
- **Integration Tests (`extract` / `platform`):** Temporary-directory (`tempfile`) end-to-end tests covering synthetic AppImage/directory/tarball installs, cross-device move fallback, in-place updates preserving customizations, rollback on simulated failure, and strict uninstall cleanup boundaries.

---

## 7. Implementation Roadmap

1. **Phase 1 — Pure Core & Manifest/Desktop Engine:**
   - Implement domain types, slugifier, `.desktop` parser/writer, `AppManifest` (`looseleaf.toml`), executable/icon ranking heuristics, path-safety guards, and comprehensive unit tests.
2. **Phase 2 — Package Inspection, Extraction & Atomic Storage:**
   - Implement directory scanning, Type 2 AppImage ELF+SquashFS passive reader & unpacker, safe `.tar.*`/`.zip` extraction, atomic staging/swap, uninstall cleanup, and integration tests.
3. **Phase 3 — GTK4 + Libadwaita Application:**
   - Build `LooseleafWindow` (`AdwOverlaySplitView` + `AdwBreakpoint`), `AdwStatusPage` empty state, `GtkDropTarget` overlay, live search, the Detail Inspector with inline editing, and the Install `AdwDialog` with progressive disclosure.
4. **Phase 4 — Updates, CLI Integration & Polish:**
   - Wire smart-match in-place updates, `AdwPreferencesDialog`, `~/.local/bin` CLI symlink management, `looseleaf <path>` + "Open With Looseleaf" desktop integration, and distribution packaging (AUR / Cargo / `.deb` / `.rpm`).
5. **Future Extensions (Post-v1):**
   - Optional remote update provider plugins via `[update]` in `looseleaf.toml` (e.g., GitHub Releases, AppImageUpdate zsync).
   - Optional headless CLI subcommands (`looseleaf install`, `looseleaf list`, `looseleaf update`) reusing `core` and `platform`.
   - Flatpak packaging evaluation using XDG portals.
