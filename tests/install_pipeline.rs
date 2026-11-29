use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use backhand::{FilesystemWriter, NodeHeader};
use bzip2::write::BzEncoder;
use flate2::Compression;
use flate2::write::GzEncoder;
use liblzma::write::XzEncoder;
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

use looseleaf::LooseleafError;
use looseleaf::app_service::apparmor::{inspect_installed_app_apparmor, launch_installed_app};
use looseleaf::app_service::inspect::{StagedInspection, inspect_package};
use looseleaf::app_service::install::{InstallOutcome, execute_install};
use looseleaf::core::apparmor::{AppArmorAbi, AppArmorTargetResolution};
use looseleaf::core::cli_wrapper::parse_wrapper_owner;
use looseleaf::core::types::{
    AppId, AppManifest, CliTargetState, DesktopConfig, LaunchConfig, ManifestPackageKind,
};
use looseleaf::extract::CancelToken;
use looseleaf::extract::appimage::unpack_type2_appimage;
use looseleaf::platform::cli::{inspect_cli_target, install_cli_exposure};
use looseleaf::platform::paths::LooseleafPaths;
use looseleaf::platform::store::{load_all_manifests, write_manifest_atomic};
use looseleaf::ui::install_model::{
    AppImagePayloadMode, EnvironmentVariableEntry, InstallFormState, InstallPackageKind,
    InstallRequest, InstallTargetMode, SourceFileAction,
};

struct TestEnv {
    _temp: TempDir,
    root: PathBuf,
    paths: LooseleafPaths,
    cancel: CancelToken,
}

impl TestEnv {
    fn new() -> Self {
        let temp = TempDir::new().expect("Create temp root");
        let root = temp.path().to_path_buf();
        let paths = LooseleafPaths::for_test_root(&root.join("home"));
        Self {
            _temp: temp,
            root,
            paths,
            cancel: CancelToken::new(),
        }
    }

    fn inspect(&self, path: &Path) -> Result<StagedInspection, LooseleafError> {
        inspect_package(&self.paths, path, &self.cancel, &|_| {})
    }

    fn install(
        &self,
        request: &InstallRequest,
        staged: &StagedInspection,
    ) -> Result<InstallOutcome, LooseleafError> {
        execute_install(
            &self.paths,
            request,
            &staged.staging_dir,
            staged.existing_manifest.as_ref(),
            &self.cancel,
            &|_| {},
        )
    }
}

fn build_minimal_elf64_exec() -> Vec<u8> {
    let mut elf = vec![0_u8; 64];
    elf[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&0x3E_u16.to_le_bytes()); // x86_64
    elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
    elf[52..54].copy_from_slice(&64_u16.to_le_bytes());
    elf
}

fn build_minimal_elf64_shared_lib() -> Vec<u8> {
    let mut elf = vec![0_u8; 64 + 56];
    elf[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf[4] = 2;
    elf[5] = 1;
    elf[6] = 1;
    elf[16..18].copy_from_slice(&3_u16.to_le_bytes()); // ET_DYN
    elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
    elf[54..56].copy_from_slice(&56_u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1_u16.to_le_bytes());
    elf[64..68].copy_from_slice(&1_u32.to_le_bytes()); // PT_LOAD (no PT_INTERP)
    elf
}

fn build_fake_png(width_px: u32, height_px: u32, extra_byte: u8) -> Vec<u8> {
    let mut png = Vec::new();
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&width_px.to_be_bytes());
    png.extend_from_slice(&height_px.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, extra_byte]);
    png
}

fn build_asar_bytes(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut files_map = serde_json::Map::new();
    let mut data_blob = Vec::new();
    let mut offset = 0_usize;

    for (name, bytes) in entries {
        let mut entry_obj = serde_json::Map::new();
        entry_obj.insert("size".to_owned(), serde_json::json!(bytes.len()));
        entry_obj.insert("offset".to_owned(), serde_json::json!(offset.to_string()));
        files_map.insert((*name).to_owned(), serde_json::Value::Object(entry_obj));
        data_blob.extend_from_slice(bytes);
        offset += bytes.len();
    }

    let index_json = serde_json::json!({ "files": files_map });
    let mut json_bytes = serde_json::to_vec(&index_json).expect("ASAR JSON must serialize");
    let json_len = json_bytes.len();
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(0);
    }

    let header_pickle_size = 8 + json_bytes.len();
    let mut out = Vec::with_capacity(16 + json_bytes.len() + data_blob.len());
    out.extend_from_slice(&4_u32.to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(header_pickle_size)
            .expect("header pickle size fits u32")
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u32::try_from(header_pickle_size - 4)
            .expect("payload pickle size fits u32")
            .to_le_bytes(),
    );
    out.extend_from_slice(
        &u32::try_from(json_len)
            .expect("json length fits u32")
            .to_le_bytes(),
    );
    out.extend_from_slice(&json_bytes);
    out.extend_from_slice(&data_blob);
    out
}

fn append_tar_file(builder: &mut tar::Builder<impl Write>, path: &str, data: &[u8], mode: u32) {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    builder
        .append_data(&mut header, path, Cursor::new(data))
        .expect("Append tar entry");
}

fn append_tar_symlink(builder: &mut tar::Builder<impl Write>, path: &str, target: &str) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    builder
        .append_link(&mut header, path, target)
        .expect("Append tar symlink");
}

fn write_single_file_zip(path: &Path, entry_name: &str, data: &[u8], mode: Option<u32>) {
    let file = File::create(path).expect("Create zip");
    let mut zw = zip::ZipWriter::new(file);
    let mut opts = SimpleFileOptions::default();
    if let Some(m) = mode {
        opts = opts.unix_permissions(m);
    }
    zw.start_file(entry_name, opts).expect("Start zip entry");
    zw.write_all(data).expect("Write zip entry");
    zw.finish().expect("Finish zip");
}

fn create_script_dir(dir: &Path, exec_name: &str, body: &str, icon: Option<(&str, &[u8])>) {
    fs::create_dir_all(dir).expect("Create script dir");
    let exec_path = dir.join(exec_name);
    fs::write(&exec_path, body).expect("Write script");
    fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    if let Some((icon_name, icon_bytes)) = icon {
        fs::write(dir.join(icon_name), icon_bytes).expect("Write icon");
    }
}

fn create_electron_tar_gz(archive_path: &Path, wrapper_dir: &str, icon_extra: u8) {
    let file = File::create(archive_path).expect("Create archive");
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));

    let pkg_json = br#"{"name": "antigravity", "productName": "Antigravity", "description": "Agentic Desktop IDE"}"#;
    let asar = build_asar_bytes(&[
        ("package.json", pkg_json.to_vec()),
        ("trayTemplate.png", build_fake_png(22, 22, 1)),
        ("icon.png", build_fake_png(512, 512, icon_extra)),
    ]);

    for bin in ["chrome-sandbox", "chrome_crashpad_handler", "antigravity"] {
        append_tar_file(
            &mut tar,
            &format!("{wrapper_dir}/{bin}"),
            &build_minimal_elf64_exec(),
            0o755,
        );
    }
    append_tar_file(
        &mut tar,
        &format!("{wrapper_dir}/libffmpeg.so"),
        &build_minimal_elf64_shared_lib(),
        0o755,
    );
    append_tar_file(
        &mut tar,
        &format!("{wrapper_dir}/resources/app.asar"),
        &asar,
        0o644,
    );

    tar.into_inner()
        .expect("Finish tar")
        .finish()
        .expect("Finish gzip");
}

#[test]
fn electron_tar_gz_installs_with_asar_icon_executable_detection_and_cli_wrapper() {
    let env = TestEnv::new();
    let archive_path = env.root.join("Antigravity.tar.gz");
    create_electron_tar_gz(&archive_path, "Antigravity-x64", 1);

    let staged = env
        .inspect(&archive_path)
        .expect("Inspect Electron tarball");
    assert_eq!(staged.draft.package_kind, InstallPackageKind::Archive);
    assert_eq!(staged.draft.detected_preset.app_name, "Antigravity");
    assert_eq!(staged.draft.comment, "Agentic Desktop IDE");
    assert_eq!(staged.draft.detected_preset.startup_wm_class, "antigravity");
    assert_eq!(
        staged.draft.detected_preset.selected_executable.as_deref(),
        Some("antigravity")
    );
    assert!(staged.draft.icon_candidates.iter().any(|icon| {
        icon.id == staged.draft.detected_preset.selected_icon_id && icon.caption == "512px"
    }));

    let mut form = InstallFormState::from_draft(&staged.draft);
    form.fields.launch_arguments_text = "--ozone-platform=wayland".to_owned();
    form.fields
        .environment_variables
        .push(EnvironmentVariableEntry {
            key: "ELECTRON_OZONE_PLATFORM_HINT".to_owned(),
            value: "auto".to_owned(),
        });
    let request = form.validate().expect("Form should validate");
    let outcome = env
        .install(&request, &staged)
        .expect("Install should succeed");

    assert_eq!(outcome.app_id, "antigravity");
    assert!(!outcome.was_update);
    assert!(!staged.staging_dir.exists());

    let app_dir = env.paths.apps_dir.join("antigravity");
    let manifest: AppManifest = toml::from_str(
        &fs::read_to_string(app_dir.join("looseleaf.toml")).expect("Manifest should exist"),
    )
    .expect("Manifest should parse");
    assert_eq!(manifest.package_kind, ManifestPackageKind::Directory);
    assert_eq!(manifest.launch.executable_relpath, "payload/antigravity");
    assert_eq!(
        manifest.desktop.icon_file_name.as_deref(),
        Some("antigravity.png")
    );
    assert!(app_dir.join("payload/antigravity").is_file());
    assert!(env.paths.icons_dir.join("antigravity.png").is_file());

    let desktop_contents = fs::read_to_string(
        env.paths
            .applications_dir
            .join("looseleaf-antigravity.desktop"),
    )
    .expect("Desktop entry should exist");
    assert!(desktop_contents.contains("Name=Antigravity\n"));
    assert!(desktop_contents.contains("X-Looseleaf-Id=antigravity\n"));
    assert!(desktop_contents.contains("ELECTRON_OZONE_PLATFORM_HINT=auto"));

    let cli_wrapper = fs::read_to_string(env.paths.cli_bin_dir.join("antigravity"))
        .expect("CLI wrapper should exist when args/env are configured");
    assert_eq!(
        parse_wrapper_owner(&cli_wrapper).as_deref(),
        Some("antigravity")
    );
    assert_eq!(
        inspect_cli_target(&env.paths, "antigravity"),
        CliTargetState::OwnedByApp {
            app_id: "antigravity".to_owned()
        }
    );
}

#[test]
fn loose_icon_in_archive_and_move_directory_installs_without_enoent() {
    let env = TestEnv::new();

    // 1. Archive containing a loose icon on disk (no app.asar)
    let arc_path = env.root.join("LooseIconArchive.tar.gz");
    {
        let file = File::create(&arc_path).expect("Create archive");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_file(&mut tar, "MyApp/myapp", &build_minimal_elf64_exec(), 0o755);
        append_tar_file(
            &mut tar,
            "MyApp/assets/myapp.png",
            &build_fake_png(256, 256, 4),
            0o644,
        );
        tar.into_inner().expect("tar").finish().expect("gzip");
    }

    let staged_arc = env.inspect(&arc_path).expect("Inspect loose-icon archive");
    let req_arc = InstallFormState::from_draft(&staged_arc.draft)
        .validate()
        .expect("Valid archive form");
    let out_arc = env
        .install(&req_arc, &staged_arc)
        .expect("Install loose-icon archive");
    assert!(
        env.paths
            .icons_dir
            .join(format!("{}.png", out_arc.app_id))
            .is_file()
    );

    // 2. MoveToManaged directory where the selected custom icon sits inside the moved folder
    let dir_path = env.root.join("MovedIconApp");
    create_script_dir(
        &dir_path,
        "moved-app",
        "#!/bin/sh\necho ok\n",
        Some(("brand.png", &build_fake_png(128, 128, 9))),
    );
    let staged_dir = env.inspect(&dir_path).expect("Inspect loose-icon dir");
    let mut form_dir = InstallFormState::from_draft(&staged_dir.draft);
    form_dir.source_action = SourceFileAction::MoveToManaged;
    form_dir.set_custom_icon(dir_path.join("brand.png"));
    let req_dir = form_dir.validate().expect("Valid dir form");
    let out_dir = env
        .install(&req_dir, &staged_dir)
        .expect("MoveToManaged with internal icon should succeed");
    assert!(!dir_path.exists());
    assert!(
        env.paths
            .icons_dir
            .join(format!("{}.png", out_dir.app_id))
            .is_file()
    );
}

#[test]
fn smart_match_updates_in_place_and_isolates_install_separately() {
    let env = TestEnv::new();
    let v1_archive = env.root.join("Antigravity-1.0.tar.gz");
    create_electron_tar_gz(&v1_archive, "Antigravity-x64", 1);

    let staged_v1 = env.inspect(&v1_archive).expect("Inspect v1");
    let mut form_v1 = InstallFormState::from_draft(&staged_v1.draft);
    form_v1.fields.app_name = "My Antigravity".to_owned();
    form_v1.fields.launch_arguments_text = "--custom-flag".to_owned();
    form_v1.set_cli_symlink_name("ag".to_owned());
    let req_v1 = form_v1.validate().expect("Valid v1");
    env.install(&req_v1, &staged_v1).expect("Install v1");

    // Foreign file occupying ~/.local/bin/foreign-cmd
    fs::create_dir_all(&env.paths.cli_bin_dir).expect("Create bin dir");
    let foreign_cli = env.paths.cli_bin_dir.join("foreign-cmd");
    fs::write(&foreign_cli, "#!/bin/sh\necho foreign\n").expect("Write foreign script");

    // Inspect v2 and verify smart-match preset + toggle behavior
    let v2_archive = env.root.join("Antigravity-2.0.tar.gz");
    create_electron_tar_gz(&v2_archive, "Antigravity-x64", 2);
    let staged_v2 = env.inspect(&v2_archive).expect("Inspect v2");
    assert_eq!(
        staged_v2
            .draft
            .existing_match
            .as_ref()
            .map(|m| m.app_id.as_str()),
        Some("my-antigravity")
    );

    let mut form_v2 = InstallFormState::from_draft(&staged_v2.draft);
    assert_eq!(form_v2.fields.app_name, "My Antigravity");
    assert_eq!(form_v2.fields.launch_arguments_text, "--custom-flag");
    assert_eq!(form_v2.fields.cli_symlink_name, "ag");

    // Switching to NewInstall reverts to detected defaults and clears update aliasing
    form_v2.toggle_target_mode();
    assert_eq!(form_v2.target_mode, InstallTargetMode::NewInstall);
    assert_eq!(form_v2.fields.app_name, "Antigravity");
    let req_sep = form_v2.validate().expect("Valid separate install");
    let out_sep = env
        .install(&req_sep, &staged_v2)
        .expect("Separate install should succeed");
    assert_eq!(out_sep.app_id, "antigravity");
    assert!(!out_sep.was_update);
    assert!(env.paths.icons_dir.join("antigravity.png").is_file());
    assert!(env.paths.icons_dir.join("my-antigravity.png").is_file());

    // Foreign CLI target is never overwritten, and pre-commit rejection preserves existing metadata
    let staged_v2_again = env.inspect(&v2_archive).expect("Re-inspect v2");
    let mut bad_req = InstallFormState::from_draft(&staged_v2_again.draft)
        .validate()
        .expect("Valid update form");
    bad_req.cli_symlink_name = Some("foreign-cmd".to_owned());
    let err = env
        .install(&bad_req, &staged_v2_again)
        .expect_err("Colliding CLI target must fail");
    assert!(err.to_string().contains("already exists"));
    assert_eq!(
        fs::read_to_string(&foreign_cli).expect("Foreign CLI preserved"),
        "#!/bin/sh\necho foreign\n"
    );
    assert!(
        env.paths.icons_dir.join("my-antigravity.png").is_file(),
        "Pre-commit update failure must not remove existing app icon"
    );
    assert!(
        env.paths
            .applications_dir
            .join("looseleaf-my-antigravity.desktop")
            .is_file(),
        "Pre-commit update failure must preserve existing desktop file"
    );
}

#[test]
fn supports_zip_xz_zst_bz2_and_rejects_zip_slip_and_symlink_chains() {
    let env = TestEnv::new();

    let zip_path = env.root.join("sample-tool.zip");
    write_single_file_zip(
        &zip_path,
        "sample-tool/run.sh",
        b"#!/bin/sh\necho ok\n",
        Some(0o755),
    );
    let staged_zip = env.inspect(&zip_path).expect("Inspect zip");
    assert_eq!(
        staged_zip
            .draft
            .detected_preset
            .selected_executable
            .as_deref(),
        Some("run.sh")
    );
    let req_zip = InstallFormState::from_draft(&staged_zip.draft)
        .validate()
        .expect("Valid zip form");
    env.install(&req_zip, &staged_zip).expect("Install zip");
    assert!(
        env.paths
            .apps_dir
            .join("sample-tool/payload/run.sh")
            .is_file()
    );

    for (filename, kind) in [
        ("xztool.tar.xz", "xz"),
        ("zsttool.tar.zst", "zst"),
        ("bz2tool.tar.bz2", "bz2"),
    ] {
        let arc_path = env.root.join(filename);
        let file = File::create(&arc_path).expect("Create archive");
        let script = b"#!/bin/sh\necho hello\n";
        match kind {
            "xz" => {
                let mut tar = tar::Builder::new(XzEncoder::new(file, 1));
                append_tar_file(&mut tar, "bin/tool", script, 0o755);
                tar.into_inner().expect("tar").finish().expect("xz");
            }
            "zst" => {
                let enc = zstd::stream::write::Encoder::new(file, 1).expect("Create zstd encoder");
                let mut tar = tar::Builder::new(enc);
                append_tar_file(&mut tar, "bin/tool", script, 0o755);
                tar.into_inner().expect("tar").finish().expect("zst");
            }
            "bz2" => {
                let mut tar = tar::Builder::new(BzEncoder::new(file, bzip2::Compression::fast()));
                append_tar_file(&mut tar, "bin/tool", script, 0o755);
                tar.into_inner().expect("tar").finish().expect("bz2");
            }
            _ => unreachable!(),
        }

        let staged = env.inspect(&arc_path).expect("Inspect compressed archive");
        assert_eq!(
            staged.draft.detected_preset.selected_executable.as_deref(),
            Some("bin/tool")
        );
        let _ = fs::remove_dir_all(&staged.staging_dir);
    }

    // Direct zip-slip
    let evil_zip = env.root.join("evil.zip");
    write_single_file_zip(&evil_zip, "../escape.sh", b"evil", None);
    let err = env
        .inspect(&evil_zip)
        .expect_err("Zip-slip traversal must be rejected");
    assert!(err.to_string().contains("parent traversal"));

    // Symlink-chaining traversal inside tarball: a/b -> .. followed by a/b/c -> ../..
    let chain_tar = env.root.join("chain.tar.gz");
    {
        let file = File::create(&chain_tar).expect("Create chain tar");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_symlink(&mut tar, "a/b", "..");
        append_tar_symlink(&mut tar, "a/b/c", "../..");
        tar.into_inner().expect("tar").finish().expect("gzip");
    }
    let chain_err = env
        .inspect(&chain_tar)
        .expect_err("Symlink chaining in tar must be rejected");
    assert!(chain_err.to_string().contains("symlink"));

    // Symlink + child file conflict inside tarball: a/b -> .. followed by a/b/evil
    let conflict_tar = env.root.join("conflict.tar.gz");
    {
        let file = File::create(&conflict_tar).expect("Create conflict tar");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_symlink(&mut tar, "a/b", "..");
        append_tar_file(&mut tar, "a/b/evil", b"escaped", 0o644);
        tar.into_inner().expect("tar").finish().expect("gzip");
    }
    env.inspect(&conflict_tar)
        .expect_err("Symlink overwriting extracted directory must be rejected");
}

#[test]
fn directory_standalone_and_hsqs_elf_guard_work() {
    let env = TestEnv::new();

    // 1. Loose directory MoveToManaged + symlink CLI check
    let loose_dir = env.root.join("CoolApp-1.0");
    fs::create_dir_all(&loose_dir).expect("Create loose dir");
    fs::write(loose_dir.join("coolapp"), build_minimal_elf64_exec()).expect("Write binary");
    fs::set_permissions(loose_dir.join("coolapp"), fs::Permissions::from_mode(0o755))
        .expect("chmod");

    let staged_dir = env.inspect(&loose_dir).expect("Inspect dir");
    let mut form_dir = InstallFormState::from_draft(&staged_dir.draft);
    form_dir.source_action = SourceFileAction::MoveToManaged;
    let req_dir = form_dir.validate().expect("Valid dir form");
    env.install(&req_dir, &staged_dir).expect("Install dir");
    assert!(!loose_dir.exists());
    assert!(env.paths.apps_dir.join("coolapp/payload/coolapp").is_file());
    assert!(
        fs::symlink_metadata(env.paths.cli_bin_dir.join("coolapp"))
            .expect("CLI symlink")
            .file_type()
            .is_symlink()
    );

    // 2. Standalone ELF containing literal "hsqs" bytes must NOT be misclassified as AppImage
    let hsqs_elf = env.root.join("mksquashfs-tool");
    let mut elf_bytes = build_minimal_elf64_exec();
    elf_bytes.extend_from_slice(&[0_u8; 64]);
    elf_bytes.extend_from_slice(b"hsqs");
    elf_bytes.extend_from_slice(&[0_u8; 128]);
    fs::write(&hsqs_elf, elf_bytes).expect("Write ELF with hsqs string");
    let staged_elf = env.inspect(&hsqs_elf).expect("Inspect standalone ELF");
    assert_eq!(
        staged_elf.draft.package_kind,
        InstallPackageKind::StandaloneBinary
    );
    let _ = fs::remove_dir_all(&staged_elf.staging_dir);

    // 3. Unsupported plain text file
    let txt_path = env.root.join("notes.txt");
    fs::write(&txt_path, "just plain text").expect("Write txt");
    let txt_err = env
        .inspect(&txt_path)
        .expect_err("Plain text must be rejected");
    assert!(txt_err.to_string().contains("Unsupported file format"));
}

#[test]
fn appimage_type2_unpacked_and_type1_legacy_work() {
    let env = TestEnv::new();

    let appimage_path = env.root.join("WidgetApp-1.0-x86_64.AppImage");
    {
        let mut elf_stub = build_minimal_elf64_exec();
        elf_stub[8..11].copy_from_slice(b"AI\x02");

        let mut writer = FilesystemWriter::default();
        writer
            .push_file(
                Cursor::new(b"#!/bin/sh\necho widget\n".to_vec()),
                "AppRun",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push AppRun");
        writer
            .push_file(
                Cursor::new(
                    b"[Desktop Entry]\nType=Application\nName=Widget App\nExec=AppRun\nIcon=widget\n"
                        .to_vec(),
                ),
                "widget.desktop",
                NodeHeader::new(0o644, 0, 0, 0),
            )
            .expect("Push .desktop");
        writer
            .push_file(
                Cursor::new(build_fake_png(256, 256, 7)),
                "widget.png",
                NodeHeader::new(0o644, 0, 0, 0),
            )
            .expect("Push icon");
        writer
            .push_symlink("widget.png", ".DirIcon", NodeHeader::new(0o777, 0, 0, 0))
            .expect("Push .DirIcon symlink");

        let mut squashfs_buf = Cursor::new(Vec::new());
        writer.write(&mut squashfs_buf).expect("Write SquashFS");

        let mut out = File::create(&appimage_path).expect("Create AppImage");
        out.write_all(&elf_stub).expect("Write ELF stub");
        out.write_all(squashfs_buf.get_ref())
            .expect("Append SquashFS");
    }

    let staged_ai = env
        .inspect(&appimage_path)
        .expect("Inspect Type 2 AppImage");
    assert_eq!(staged_ai.draft.package_kind, InstallPackageKind::AppImage);
    assert!(staged_ai.draft.supports_unpacked_mode);
    assert_eq!(staged_ai.draft.detected_preset.app_name, "Widget App");
    assert!(
        staged_ai
            .draft
            .icon_candidates
            .iter()
            .any(|icon| icon.caption == "256px")
    );

    let mut form_ai = InstallFormState::from_draft(&staged_ai.draft);
    form_ai.fields.appimage_mode = AppImagePayloadMode::Unpacked;
    form_ai.source_action = SourceFileAction::CopyKeepOriginal;
    let req_ai = form_ai.validate().expect("Valid AppImage form");
    env.install(&req_ai, &staged_ai)
        .expect("Unpacked AppImage install");
    assert!(
        env.paths
            .apps_dir
            .join("widget-app/payload/AppRun")
            .is_file()
    );
    assert!(env.paths.icons_dir.join("widget-app.png").is_file());
    assert!(appimage_path.is_file());

    // MoveToManaged on an unpacked Type 2 AppImage should remove the original source file.
    let moved_appimage_path = env.root.join("MovedWidget-1.0.AppImage");
    fs::copy(&appimage_path, &moved_appimage_path).expect("Copy AppImage for Move test");
    let staged_moved_ai = env
        .inspect(&moved_appimage_path)
        .expect("Inspect AppImage for Move");
    let mut form_moved_ai = InstallFormState::from_draft(&staged_moved_ai.draft);
    form_moved_ai.toggle_target_mode();
    form_moved_ai.set_app_name("Moved Widget".to_owned());
    form_moved_ai.fields.appimage_mode = AppImagePayloadMode::Unpacked;
    form_moved_ai.source_action = SourceFileAction::MoveToManaged;
    let req_moved_ai = form_moved_ai.validate().expect("Valid Move AppImage form");
    env.install(&req_moved_ai, &staged_moved_ai)
        .expect("Move unpacked AppImage install");
    assert!(
        env.paths
            .apps_dir
            .join("moved-widget/payload/AppRun")
            .is_file()
    );
    assert!(
        !moved_appimage_path.exists(),
        "Unpacked AppImage with MoveToManaged must remove original source"
    );

    // Type 1 legacy AppImage fallback notice
    let type1_path = env.root.join("Legacy-1.0.AppImage");
    let mut buf = build_minimal_elf64_exec();
    buf[8..11].copy_from_slice(b"AI\x01");
    fs::write(&type1_path, buf).expect("Write Type 1 AppImage");

    let staged_t1 = env.inspect(&type1_path).expect("Inspect Type 1 AppImage");
    assert!(!staged_t1.draft.supports_unpacked_mode);
    assert!(staged_t1.draft.detected_preset.notice_message.is_some());
    let _ = fs::remove_dir_all(&staged_t1.staging_dir);
}

#[test]
fn rollback_restores_payload_manifest_icon_and_desktop_on_commit_failure() {
    let env = TestEnv::new();

    let v1_dir = env.root.join("RollbackApp-v1");
    create_script_dir(
        &v1_dir,
        "rollback-app",
        "#!/bin/sh\necho v1\n",
        Some(("icon.png", &build_fake_png(256, 256, 1))),
    );
    let staged_v1 = env.inspect(&v1_dir).expect("Inspect v1");
    let mut form_v1 = InstallFormState::from_draft(&staged_v1.draft);
    form_v1.source_action = SourceFileAction::CopyKeepOriginal;
    let req_v1 = form_v1.validate().expect("Valid v1");
    env.install(&req_v1, &staged_v1).expect("Install v1");

    let v1_icon = fs::read(env.paths.icons_dir.join("rollbackapp.png")).expect("v1 icon");
    let v1_desktop = fs::read_to_string(
        env.paths
            .applications_dir
            .join("looseleaf-rollbackapp.desktop"),
    )
    .expect("v1 desktop");

    let v2_dir = env.root.join("RollbackApp-v2");
    create_script_dir(
        &v2_dir,
        "rollback-app",
        "#!/bin/sh\necho v2\n",
        Some(("icon.png", &build_fake_png(512, 512, 2))),
    );
    let staged_v2 = env.inspect(&v2_dir).expect("Inspect v2");
    let mut form_v2 = InstallFormState::from_draft(&staged_v2.draft);
    form_v2.source_action = SourceFileAction::CopyKeepOriginal;
    // Pick the newly discovered 512px icon so v2 overwrites the icon file before failing desktop write.
    let new_icon_id = form_v2
        .icon_candidates
        .iter()
        .find(|c| c.caption == "512px")
        .expect("512px icon candidate")
        .id
        .clone();
    form_v2.fields.selected_icon_id = new_icon_id;
    let req_v2 = form_v2.validate().expect("Valid v2");

    // Make applications_dir read-only so write_desktop_entry_atomic fails post-swap.
    fs::set_permissions(
        &env.paths.applications_dir,
        fs::Permissions::from_mode(0o555),
    )
    .expect("chmod applications_dir read-only");
    let install_res = env.install(&req_v2, &staged_v2);
    fs::set_permissions(
        &env.paths.applications_dir,
        fs::Permissions::from_mode(0o755),
    )
    .expect("restore applications_dir mode");
    install_res.expect_err("Post-swap desktop write failure must fail update");

    let restored_script =
        fs::read_to_string(env.paths.apps_dir.join("rollbackapp/payload/rollback-app"))
            .expect("Previous payload restored");
    assert!(restored_script.contains("echo v1"));
    assert!(
        env.paths
            .apps_dir
            .join("rollbackapp/looseleaf.toml")
            .is_file()
    );
    assert_eq!(
        fs::read(env.paths.icons_dir.join("rollbackapp.png")).expect("v1 icon restored"),
        v1_icon
    );
    assert_eq!(
        fs::read_to_string(
            env.paths
                .applications_dir
                .join("looseleaf-rollbackapp.desktop")
        )
        .expect("v1 desktop restored"),
        v1_desktop
    );
    assert!(!staged_v2.staging_dir.exists());
}

#[test]
fn cli_target_rejects_path_traversal_commands() {
    let env = TestEnv::new();
    let app_id = AppId::parse("sample").expect("Valid app id");
    let launch = LaunchConfig {
        executable_relpath: "payload/sample".to_owned(),
        working_dir_relpath: "payload".to_owned(),
        arguments: Vec::new(),
        terminal: false,
        env: std::collections::BTreeMap::new(),
    };

    for bad_cmd in ["", ".", "..", "../escape", "/etc/passwd", "a/b"] {
        assert!(matches!(
            inspect_cli_target(&env.paths, bad_cmd),
            CliTargetState::OccupiedByForeign { .. }
        ));
        install_cli_exposure(
            &env.paths,
            &app_id,
            bad_cmd,
            Path::new("/tmp/nonexistent"),
            &launch,
        )
        .expect_err("Invalid CLI command must be rejected");
    }
}

#[test]
#[ignore = "Reads external ~/Downloads/Antigravity.tar.gz archive when explicitly invoked"]
fn antigravity_downloads_smoke() {
    let home = std::env::var_os("HOME").expect("HOME must be set");
    let archive_path = PathBuf::from(home).join("Downloads/Antigravity.tar.gz");
    assert!(
        archive_path.is_file(),
        "Expected {}",
        archive_path.display()
    );

    let env = TestEnv::new();
    let staged = env
        .inspect(&archive_path)
        .expect("Antigravity.tar.gz inspection should succeed");
    assert_eq!(staged.draft.detected_preset.app_name, "Antigravity");
    assert_eq!(
        staged.draft.detected_preset.selected_executable.as_deref(),
        Some("antigravity")
    );
    assert!(
        staged.draft.icon_candidates.iter().any(|icon| {
            icon.id == staged.draft.detected_preset.selected_icon_id && icon.caption == "512px"
        }),
        "Expected 512px icon from Antigravity resources/app.asar, got {:?}",
        staged.draft.icon_candidates
    );

    let req = InstallFormState::from_draft(&staged.draft)
        .validate()
        .expect("Antigravity form should validate");
    let outcome = env
        .install(&req, &staged)
        .expect("Isolated Antigravity install should succeed");

    assert_eq!(outcome.app_id, "antigravity");
    assert!(
        env.paths
            .apps_dir
            .join("antigravity/payload/antigravity")
            .is_file()
    );
    assert!(env.paths.icons_dir.join("antigravity.png").is_file());
    assert!(
        env.paths
            .applications_dir
            .join("looseleaf-antigravity.desktop")
            .is_file()
    );
    assert!(env.paths.cli_bin_dir.join("antigravity").exists());
}

#[test]
fn detects_chromium_sandbox_and_generates_opt_in_apparmor_preview() {
    let env = TestEnv::new();

    // 1. Electron directory with chrome-sandbox
    let electron_dir = env.root.join("ElectronSample-1.0");
    fs::create_dir_all(&electron_dir).expect("Create electron dir");
    fs::write(
        electron_dir.join("electronsample"),
        build_minimal_elf64_exec(),
    )
    .expect("Write main elf");
    fs::set_permissions(
        electron_dir.join("electronsample"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod main elf");
    fs::write(
        electron_dir.join("chrome-sandbox"),
        build_minimal_elf64_exec(),
    )
    .expect("Write chrome-sandbox");
    fs::set_permissions(
        electron_dir.join("chrome-sandbox"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod chrome-sandbox");

    let mut staged_dir = env.inspect(&electron_dir).expect("Inspect electron dir");
    assert!(staged_dir.draft.detected_chromium_sandbox);
    assert_eq!(
        staged_dir.draft.chrome_sandbox_relpath.as_deref(),
        Some("chrome-sandbox")
    );
    assert_eq!(
        staged_dir.draft.sandbox_sibling_elf_relpath.as_deref(),
        Some("electronsample")
    );

    // Simulate a userns-restricted Ubuntu host deterministically in the draft.
    staged_dir.draft.host_apparmor_abi = Some(AppArmorAbi::V5_0);
    let mut form_dir = InstallFormState::from_draft(&staged_dir.draft);
    assert!(
        !form_dir.fields.install_apparmor_profile,
        "AppArmor profile must stay strictly opt-in (default OFF)"
    );
    let preview = form_dir
        .apparmor_preview()
        .expect("Preview available on Ubuntu host");
    assert!(preview.is_prominent);
    let expected_profile_path = format!(
        "/etc/apparmor.d/looseleaf-u{}-electronsample",
        staged_dir.draft.owner_uid
    );
    assert_eq!(preview.profile_file_path, expected_profile_path);
    let rendered = preview.rendered_profile.expect("Rendered profile");
    assert!(rendered.contains("payload/electronsample"));

    form_dir.source_action = SourceFileAction::CopyKeepOriginal;
    let req_dir = form_dir.validate().expect("Valid dir form");
    assert!(!req_dir.install_apparmor_profile);
    env.install(&req_dir, &staged_dir)
        .expect("Install without AppArmor should succeed");

    let installed_manifest: AppManifest = toml::from_str(
        &fs::read_to_string(env.paths.apps_dir.join("electronsample/looseleaf.toml"))
            .expect("Read installed manifest"),
    )
    .expect("Parse installed manifest");
    assert!(installed_manifest.apparmor.is_none());

    let post_summary = inspect_installed_app_apparmor(&env.paths, &installed_manifest);
    assert!(post_summary.detected_chromium_sandbox);
    assert_eq!(
        post_summary.target_resolution,
        AppArmorTargetResolution::Executable {
            relpath: "payload/electronsample".to_owned(),
        }
    );

    // 2. Archive containing chrome-sandbox
    let arc_path = env.root.join("ElectronArc-1.0.tar.gz");
    {
        let file = File::create(&arc_path).expect("Create archive");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_file(
            &mut tar,
            "ElectronArc/electronarc",
            &build_minimal_elf64_exec(),
            0o755,
        );
        append_tar_file(
            &mut tar,
            "ElectronArc/chrome-sandbox",
            &build_minimal_elf64_exec(),
            0o755,
        );
        tar.into_inner().expect("tar").finish().expect("gzip");
    }
    let staged_arc = env.inspect(&arc_path).expect("Inspect electron archive");
    assert!(staged_arc.draft.detected_chromium_sandbox);
    let _ = fs::remove_dir_all(&staged_arc.staging_dir);
}

#[test]
fn detects_chromium_sandbox_in_type2_appimage_and_requires_unpacked_mode() {
    let env = TestEnv::new();

    // Type 2 AppImage containing chrome-sandbox + sibling ELF + AppRun script
    let appimage_path = env.root.join("ElectronWidget-1.0.AppImage");
    {
        let mut elf_stub = build_minimal_elf64_exec();
        elf_stub[8..11].copy_from_slice(b"AI\x02");

        let mut writer = FilesystemWriter::default();
        writer
            .push_file(
                Cursor::new(b"#!/bin/sh\nexec \"$HERE/widgetbin\" \"$@\"\n".to_vec()),
                "AppRun",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push AppRun");
        writer
            .push_file(
                Cursor::new(build_minimal_elf64_exec()),
                "widgetbin",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push widgetbin ELF");
        writer
            .push_file(
                Cursor::new(build_minimal_elf64_exec()),
                "chrome-sandbox",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push chrome-sandbox");

        let mut squashfs_buf = Cursor::new(Vec::new());
        writer.write(&mut squashfs_buf).expect("Write SquashFS");

        let mut out = File::create(&appimage_path).expect("Create AppImage");
        out.write_all(&elf_stub).expect("Write ELF stub");
        out.write_all(squashfs_buf.get_ref())
            .expect("Append SquashFS");
    }

    let mut staged_ai = env
        .inspect(&appimage_path)
        .expect("Inspect electron AppImage");
    assert!(staged_ai.draft.detected_chromium_sandbox);
    assert_eq!(
        staged_ai.draft.sandbox_sibling_elf_relpath.as_deref(),
        Some("widgetbin")
    );

    staged_ai.draft.host_apparmor_abi = Some(AppArmorAbi::V5_0);
    let mut form_ai = InstallFormState::from_draft(&staged_ai.draft);
    assert_eq!(
        form_ai
            .apparmor_preview()
            .expect("Single-file preview")
            .target_resolution,
        AppArmorTargetResolution::RequiresUnpackedAppImage
    );

    form_ai.fields.appimage_mode = AppImagePayloadMode::Unpacked;
    assert_eq!(
        form_ai
            .apparmor_preview()
            .expect("Unpacked preview")
            .target_resolution,
        AppArmorTargetResolution::Executable {
            relpath: "payload/widgetbin".to_owned(),
        }
    );
    let _ = fs::remove_dir_all(&staged_ai.staging_dir);
}

#[test]
fn rejects_chained_symlinks_post_unwrap_escapes_and_moved_dir_escapes() {
    let env = TestEnv::new();
    let outside_secret = env.root.join("outside-secret");
    fs::write(&outside_secret, "do-not-chmod").expect("Write outside file");
    fs::set_permissions(&outside_secret, fs::Permissions::from_mode(0o600)).expect("chmod 600");

    // 1. Chained pivot symlink escape in tarball:
    //    a/b/c/pivot -> ../../.. (lexically resolves to 'a')
    //    AppRun -> a/b/c/pivot/../../outside-secret (lexically pops b, c, a -> outside!)
    let chained_tar = env.root.join("chained-symlink.tar.gz");
    {
        let file = File::create(&chained_tar).expect("Create chained tar");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_symlink(&mut tar, "a/b/c/pivot", "../../..");
        append_tar_symlink(&mut tar, "AppRun", "a/b/c/pivot/../../outside-secret");
        tar.into_inner().expect("tar").finish().expect("gzip");
    }
    env.inspect(&chained_tar)
        .expect_err("Chained pivot symlink escape in tarball must be rejected");

    // 2. Post-unwrap '..' symlink escape in tarball:
    //    Wrapper/sub/escape -> ../../outside-secret (valid inside raw_dir, escapes payload/ after unwrap)
    let unwrap_tar = env.root.join("unwrap-escape.tar.gz");
    {
        let file = File::create(&unwrap_tar).expect("Create unwrap tar");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        append_tar_file(&mut tar, "Wrapper/app", &build_minimal_elf64_exec(), 0o755);
        append_tar_symlink(&mut tar, "Wrapper/sub/escape", "../../outside-secret");
        tar.into_inner().expect("tar").finish().expect("gzip");
    }
    env.inspect(&unwrap_tar)
        .expect_err("Post-unwrap symlink escape in tarball must be rejected");

    // 3. Chained pivot symlink escape in Type 2 AppImage SquashFS
    let chained_ai = env.root.join("ChainedEscape-1.0.AppImage");
    {
        let mut elf_stub = build_minimal_elf64_exec();
        elf_stub[8..11].copy_from_slice(b"AI\x02");

        let mut writer = FilesystemWriter::default();
        writer
            .push_dir("a", NodeHeader::new(0o755, 0, 0, 0))
            .expect("Push dir a");
        writer
            .push_dir("a/b", NodeHeader::new(0o755, 0, 0, 0))
            .expect("Push dir a/b");
        writer
            .push_dir("a/b/c", NodeHeader::new(0o755, 0, 0, 0))
            .expect("Push dir a/b/c");
        writer
            .push_symlink("../../..", "a/b/c/pivot", NodeHeader::new(0o777, 0, 0, 0))
            .expect("Push pivot symlink");
        writer
            .push_symlink(
                "a/b/c/pivot/../../outside-secret",
                "AppRun",
                NodeHeader::new(0o777, 0, 0, 0),
            )
            .expect("Push AppRun chained symlink");

        let mut squashfs_buf = Cursor::new(Vec::new());
        writer.write(&mut squashfs_buf).expect("Write SquashFS");

        let mut out = File::create(&chained_ai).expect("Create chained AppImage");
        out.write_all(&elf_stub).expect("Write ELF stub");
        out.write_all(squashfs_buf.get_ref())
            .expect("Append SquashFS");
    }
    let dest_ai_payload = env.root.join("unpacked-chained");
    unpack_type2_appimage(&chained_ai, &dest_ai_payload, &env.cancel, &|_, _| {})
        .expect_err("Chained AppImage symlink must be rejected before chmod");
    assert_eq!(
        fs::metadata(&outside_secret)
            .expect("Stat outside file")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "Outside file permissions must remain untouched"
    );

    // 4. Escaping symlink inside a MoveToManaged directory must be rejected
    let escape_dir = env.root.join("EscapeMoveDir");
    fs::create_dir_all(&escape_dir).expect("Create escape dir");
    fs::write(escape_dir.join("app"), build_minimal_elf64_exec()).expect("Write exec");
    fs::set_permissions(escape_dir.join("app"), fs::Permissions::from_mode(0o755)).expect("chmod");
    let staged_move = env.inspect(&escape_dir).expect("Inspect clean dir");
    std::os::unix::fs::symlink("../../outside-secret", escape_dir.join("sneaky-link"))
        .expect("Add escaping symlink");
    let mut form_move = InstallFormState::from_draft(&staged_move.draft);
    form_move.source_action = SourceFileAction::MoveToManaged;
    let req_move = form_move.validate().expect("Valid form");
    env.install(&req_move, &staged_move)
        .expect_err("MoveToManaged must reject directory containing escaping symlink");
    assert!(
        escape_dir.exists(),
        "Rejected source dir must remain in place"
    );
}

#[test]
fn nested_chrome_sandbox_and_shebang_script_resolve_to_sibling_elf_post_install() {
    let env = TestEnv::new();

    let app_src = env.root.join("NestedBrowser-1.0");
    let lib_dir = app_src.join("usr/lib/nestedbrowser");
    fs::create_dir_all(&lib_dir).expect("Create nested dir");
    fs::write(
        app_src.join("AppRun"),
        "#!/bin/sh\nexec ./usr/lib/nestedbrowser/nestedbrowser \"$@\"\n",
    )
    .expect("Write AppRun");
    fs::set_permissions(app_src.join("AppRun"), fs::Permissions::from_mode(0o755))
        .expect("chmod AppRun");
    fs::write(lib_dir.join("nestedbrowser"), build_minimal_elf64_exec()).expect("Write ELF");
    fs::set_permissions(
        lib_dir.join("nestedbrowser"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod ELF");
    fs::write(lib_dir.join("chrome-sandbox"), build_minimal_elf64_exec())
        .expect("Write chrome-sandbox");
    fs::set_permissions(
        lib_dir.join("chrome-sandbox"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod sandbox");

    let staged = env.inspect(&app_src).expect("Inspect nested browser");
    let mut form = InstallFormState::from_draft(&staged.draft);
    form.fields.selected_executable = Some("AppRun".to_owned());
    form.source_action = SourceFileAction::CopyKeepOriginal;
    let req = form.validate().expect("Valid form");
    env.install(&req, &staged).expect("Install nested browser");

    let manifest = load_all_manifests(&env.paths)
        .into_iter()
        .find(|m| m.app_id == "nestedbrowser")
        .expect("Manifest loaded");
    let summary = inspect_installed_app_apparmor(&env.paths, &manifest);
    assert!(summary.detected_chromium_sandbox);
    assert_eq!(
        summary.target_resolution,
        AppArmorTargetResolution::Executable {
            relpath: "payload/usr/lib/nestedbrowser/nestedbrowser".to_owned(),
        }
    );
}

#[test]
fn rejects_tampered_manifests_with_mismatched_ids_or_escaping_launch_paths() {
    let env = TestEnv::new();

    let mismatched_dir = env.paths.apps_dir.join("good-id");
    fs::create_dir_all(mismatched_dir.join("payload")).expect("Create mismatched dir");
    let mut mismatched = AppManifest {
        schema_version: 1,
        app_id: "other-id".to_owned(),
        name: "Bad".to_owned(),
        package_kind: ManifestPackageKind::Directory,
        installed_at: "2026-11-28T00:00:00Z".to_owned(),
        updated_at: "2026-11-28T00:00:00Z".to_owned(),
        source_origin_name: "bad".to_owned(),
        size_bytes: 10,
        launch: LaunchConfig {
            executable_relpath: "payload/app".to_owned(),
            working_dir_relpath: "payload".to_owned(),
            arguments: Vec::new(),
            terminal: false,
            env: std::collections::BTreeMap::new(),
        },
        desktop: DesktopConfig {
            desktop_file_name: "looseleaf-other-id.desktop".to_owned(),
            icon_file_name: None,
            comment: None,
            categories: Vec::new(),
            startup_wm_class: None,
            mime_types: Vec::new(),
            cli_symlink_name: None,
        },
        apparmor: None,
    };
    write_manifest_atomic(&mismatched_dir, &mismatched).expect("Write mismatched manifest");
    assert!(
        load_all_manifests(&env.paths).is_empty(),
        "load_all_manifests must ignore manifests whose app_id mismatches directory name"
    );

    mismatched.app_id = "good-id".to_owned();
    mismatched.launch.executable_relpath = "/bin/sh".to_owned();
    launch_installed_app(&env.paths, &mismatched)
        .expect_err("Absolute executable_relpath must be rejected");

    mismatched.launch.executable_relpath = "../../outside".to_owned();
    launch_installed_app(&env.paths, &mismatched)
        .expect_err("Traversal executable_relpath must be rejected");

    let valid_exec = mismatched_dir.join("payload/app");
    fs::write(&valid_exec, "#!/bin/sh\n").expect("Write exec");
    fs::set_permissions(&valid_exec, fs::Permissions::from_mode(0o755)).expect("chmod");
    mismatched.launch.executable_relpath = "payload/app".to_owned();
    mismatched.launch.working_dir_relpath = "../../etc".to_owned();
    launch_installed_app(&env.paths, &mismatched)
        .expect_err("Traversal working_dir_relpath must be rejected");
}

#[test]
fn rejects_chained_dangling_symlink_in_copy_keep_original_directory_install() {
    let env = TestEnv::new();

    let src_dir = env.root.join("DanglingCopy-1.0");
    fs::create_dir_all(src_dir.join("a/b/c")).expect("Create nested dirs");
    fs::write(src_dir.join("appbin"), build_minimal_elf64_exec()).expect("Write exec");
    fs::set_permissions(src_dir.join("appbin"), fs::Permissions::from_mode(0o755))
        .expect("chmod exec");
    std::os::unix::fs::symlink("../../..", src_dir.join("a/b/c/pivot")).expect("Create pivot");
    std::os::unix::fs::symlink("a/b/c/pivot/../../outside-target", src_dir.join("escape"))
        .expect("Create chained escape");

    let staged = env.inspect(&src_dir).expect("Inspect dir");
    let mut form = InstallFormState::from_draft(&staged.draft);
    form.source_action = SourceFileAction::CopyKeepOriginal;
    let req = form.validate().expect("Valid form");

    env.install(&req, &staged)
        .expect_err("CopyKeepOriginal install with chained dangling escape must fail");
    assert!(
        !env.paths
            .apps_dir
            .join(req.app_name.to_lowercase())
            .exists()
    );
}

#[test]
fn strips_world_writable_and_special_bits_on_archive_and_moved_dir_installs() {
    let env = TestEnv::new();

    // 1. Archive with 0777 dir and 0777 executable
    let tar_path = env.root.join("PermArchive-1.0.tar.gz");
    {
        let file = File::create(&tar_path).expect("Create tar.gz");
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        let mut dir_hdr = tar::Header::new_gnu();
        dir_hdr.set_entry_type(tar::EntryType::Directory);
        dir_hdr.set_mode(0o777);
        dir_hdr.set_size(0);
        dir_hdr.set_cksum();
        tar.append_data(&mut dir_hdr, "PermApp/sub", Cursor::new(&[]))
            .expect("Append dir");
        append_tar_file(
            &mut tar,
            "PermApp/sub/permapp",
            &build_minimal_elf64_exec(),
            0o777,
        );
        tar.into_inner().expect("tar").finish().expect("gzip");
    }

    let staged_arc = env.inspect(&tar_path).expect("Inspect tar.gz");
    let form_arc = InstallFormState::from_draft(&staged_arc.draft);
    let req_arc = form_arc.validate().expect("Valid archive form");
    env.install(&req_arc, &staged_arc)
        .expect("Archive install succeeds");

    let sub_mode = fs::symlink_metadata(env.paths.apps_dir.join("permapp/payload/sub"))
        .expect("Stat sub")
        .permissions()
        .mode();
    let bin_mode = fs::symlink_metadata(env.paths.apps_dir.join("permapp/payload/sub/permapp"))
        .expect("Stat bin")
        .permissions()
        .mode();
    assert_eq!(sub_mode & 0o7022, 0, "Subdir must not keep o+w or g+w");
    assert_eq!(bin_mode & 0o7022, 0, "Exec must not keep o+w or g+w");

    // 2. MoveToManaged directory with 0777 dir and 0777 file
    let dir_src = env.root.join("MovePerm-1.0");
    let dir_sub = dir_src.join("bin");
    fs::create_dir_all(&dir_sub).expect("Create dir_sub");
    let moved_bin = dir_sub.join("moveperm");
    fs::write(&moved_bin, build_minimal_elf64_exec()).expect("Write moved_bin");
    fs::set_permissions(&moved_bin, fs::Permissions::from_mode(0o777)).expect("chmod 777 bin");
    fs::set_permissions(&dir_sub, fs::Permissions::from_mode(0o777)).expect("chmod 777 dir");

    let staged_dir = env.inspect(&dir_src).expect("Inspect dir_src");
    let mut form_dir = InstallFormState::from_draft(&staged_dir.draft);
    form_dir.source_action = SourceFileAction::MoveToManaged;
    let req_dir = form_dir.validate().expect("Valid move form");
    env.install(&req_dir, &staged_dir)
        .expect("MoveToManaged dir install succeeds");

    let moved_sub_mode = fs::symlink_metadata(env.paths.apps_dir.join("moveperm/payload/bin"))
        .expect("Stat moved sub")
        .permissions()
        .mode();
    let moved_bin_mode =
        fs::symlink_metadata(env.paths.apps_dir.join("moveperm/payload/bin/moveperm"))
            .expect("Stat moved bin")
            .permissions()
            .mode();
    assert_eq!(moved_sub_mode & 0o7022, 0);
    assert_eq!(moved_bin_mode & 0o7022, 0);
}

#[test]
fn ignores_tampered_manifest_icon_traversal_during_update() {
    let env = TestEnv::new();
    let outside_icon = env.root.join("outside.png");
    fs::write(&outside_icon, build_fake_png(64, 64, 1)).expect("Write outside icon");

    let v1_dir = env.root.join("IconSafe-1.0");
    fs::create_dir_all(&v1_dir).expect("Create v1 dir");
    fs::write(v1_dir.join("iconsafe"), build_minimal_elf64_exec()).expect("Write v1 bin");
    fs::set_permissions(v1_dir.join("iconsafe"), fs::Permissions::from_mode(0o755))
        .expect("chmod v1");

    let staged_v1 = env.inspect(&v1_dir).expect("Inspect v1");
    let mut form_v1 = InstallFormState::from_draft(&staged_v1.draft);
    form_v1.source_action = SourceFileAction::CopyKeepOriginal;
    let req_v1 = form_v1.validate().expect("Valid v1");
    env.install(&req_v1, &staged_v1).expect("Install v1");

    // Tamper stored manifest to point outside icons_dir.
    let app_dir = env.paths.apps_dir.join("iconsafe");
    let mut manifest: AppManifest =
        toml::from_str(&fs::read_to_string(app_dir.join("looseleaf.toml")).expect("Read manifest"))
            .expect("Parse manifest");
    manifest.desktop.icon_file_name = Some("../../outside.png".to_owned());
    write_manifest_atomic(&app_dir, &manifest).expect("Write tampered manifest");

    let v2_dir = env.root.join("IconSafe-2.0");
    fs::create_dir_all(&v2_dir).expect("Create v2 dir");
    fs::write(v2_dir.join("iconsafe"), build_minimal_elf64_exec()).expect("Write v2 bin");
    fs::set_permissions(v2_dir.join("iconsafe"), fs::Permissions::from_mode(0o755))
        .expect("chmod v2");

    let staged_v2 = env.inspect(&v2_dir).expect("Inspect v2");
    assert!(
        !staged_v2
            .draft
            .icon_candidates
            .iter()
            .any(|cand| cand.id == looseleaf::ui::install_model::EXISTING_ICON_ID),
        "Tampered escaping icon_file_name must not be loaded as existing icon candidate"
    );

    let mut form_v2 = InstallFormState::from_draft(&staged_v2.draft);
    form_v2.source_action = SourceFileAction::CopyKeepOriginal;
    let req_v2 = form_v2.validate().expect("Valid v2");
    env.install(&req_v2, &staged_v2).expect("Install v2");

    let desktop_text = fs::read_to_string(
        env.paths
            .applications_dir
            .join("looseleaf-iconsafe.desktop"),
    )
    .expect("Read desktop entry");
    assert!(!desktop_text.contains("outside.png"));
}

#[test]
fn single_file_appimage_named_looseleaf_toml_uses_safe_fallback_name() {
    let env = TestEnv::new();
    let ai_path = env.root.join("looseleaf.toml");
    {
        let mut elf_stub = build_minimal_elf64_exec();
        elf_stub[8..11].copy_from_slice(b"AI\x02");

        let mut writer = FilesystemWriter::default();
        writer
            .push_file(
                Cursor::new(build_minimal_elf64_exec()),
                "AppRun",
                NodeHeader::new(0o755, 0, 0, 0),
            )
            .expect("Push AppRun");

        let mut squashfs_buf = Cursor::new(Vec::new());
        writer.write(&mut squashfs_buf).expect("Write SquashFS");

        let mut out = File::create(&ai_path).expect("Create AppImage named looseleaf.toml");
        out.write_all(&elf_stub).expect("Write stub");
        out.write_all(squashfs_buf.get_ref())
            .expect("Append SquashFS");
    }

    let staged = env.inspect(&ai_path).expect("Inspect AppImage");
    let mut form = InstallFormState::from_draft(&staged.draft);
    form.set_app_name("Reserved Name App".to_owned());
    form.source_action = SourceFileAction::CopyKeepOriginal;
    let req = form.validate().expect("Valid form");
    let outcome = env
        .install(&req, &staged)
        .expect("Single-file AppImage named looseleaf.toml must not collide with manifest");

    let manifest_raw = fs::read_to_string(
        env.paths
            .apps_dir
            .join(&outcome.app_id)
            .join("looseleaf.toml"),
    )
    .expect("Manifest must still be valid TOML text");
    let manifest: AppManifest = toml::from_str(&manifest_raw).expect("Parse manifest");
    assert_ne!(manifest.launch.executable_relpath, "looseleaf.toml");
    assert!(
        env.paths
            .apps_dir
            .join(&outcome.app_id)
            .join(&manifest.launch.executable_relpath)
            .is_file()
    );
}

#[test]
fn filters_restricted_mime_handlers_and_uses_private_modes_for_user_files() {
    let env = TestEnv::new();

    let src_dir = env.root.join("HandlerApp-1.0");
    fs::create_dir_all(&src_dir).expect("Create app dir");
    fs::write(src_dir.join("handlerapp"), build_minimal_elf64_exec()).expect("Write exec");
    fs::set_permissions(
        src_dir.join("handlerapp"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod exec");
    fs::write(src_dir.join("handlerapp.png"), build_fake_png(64, 64, 1)).expect("Write icon");
    fs::write(
        src_dir.join("handlerapp.desktop"),
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Handler App\n\
         Exec=handlerapp\n\
         Icon=handlerapp\n\
         MimeType=x-scheme-handler/https;inode/directory;x-scheme-handler/myapp;text/plain;bad mime;\n",
    )
    .expect("Write desktop");

    let staged = env.inspect(&src_dir).expect("Inspect app");
    assert_eq!(
        staged.draft.blocked_mime_types,
        vec!["x-scheme-handler/https", "inode/directory"]
    );
    assert_eq!(
        staged.draft.detected_preset.mime_types_text,
        "x-scheme-handler/myapp; text/plain"
    );

    let mut form = InstallFormState::from_draft(&staged.draft);
    form.source_action = SourceFileAction::CopyKeepOriginal;
    form.fields
        .environment_variables
        .push(EnvironmentVariableEntry {
            key: "APP_SECRET_TOKEN".to_owned(),
            value: "secret-123".to_owned(),
        });
    let req = form.validate().expect("Valid form");
    env.install(&req, &staged).expect("Install succeeds");

    let desktop_path = env
        .paths
        .applications_dir
        .join("looseleaf-handler-app.desktop");
    let desktop_text = fs::read_to_string(&desktop_path).expect("Read desktop entry");
    assert!(desktop_text.contains("MimeType=x-scheme-handler/myapp;text/plain;\n"));
    assert!(!desktop_text.contains("x-scheme-handler/https"));
    assert!(!desktop_text.contains("inode/directory"));
    assert!(!desktop_text.contains("bad mime"));

    let manifest_mode = fs::symlink_metadata(env.paths.apps_dir.join("handler-app/looseleaf.toml"))
        .expect("Stat manifest")
        .permissions()
        .mode()
        & 0o777;
    let desktop_mode = fs::symlink_metadata(&desktop_path)
        .expect("Stat desktop")
        .permissions()
        .mode()
        & 0o777;
    let icon_mode = fs::symlink_metadata(env.paths.icons_dir.join("handler-app.png"))
        .expect("Stat icon")
        .permissions()
        .mode()
        & 0o777;
    let wrapper_mode = fs::symlink_metadata(env.paths.cli_bin_dir.join("handler-app"))
        .expect("Stat CLI wrapper")
        .permissions()
        .mode()
        & 0o777;

    assert_eq!(manifest_mode, 0o600);
    assert_eq!(desktop_mode, 0o600);
    assert_eq!(icon_mode, 0o600);
    assert_eq!(wrapper_mode, 0o700);
}
