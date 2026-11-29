use std::collections::BTreeMap;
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
use looseleaf::app_service::apparmor::inspect_installed_app_apparmor;
use looseleaf::app_service::edit::{
    EditOutcome, StagedEditInspection, execute_edit, inspect_installed_app_for_edit,
};
use looseleaf::app_service::inspect::{
    StagedInspection, inspect_package, inspect_package_for_update,
    inspect_package_for_update_with_defaults, inspect_package_with_defaults,
};
use looseleaf::app_service::install::{InstallOutcome, execute_install};
use looseleaf::app_service::launch::launch_installed_app;
use looseleaf::app_service::uninstall::{
    UninstallArtifactKind, build_uninstall_plan, execute_uninstall,
};
use looseleaf::core::apparmor::{AppArmorAbi, AppArmorTargetResolution};
use looseleaf::core::cli_wrapper::parse_wrapper_owner;
use looseleaf::core::preferences::{
    AppImageInstallMode, ArchiveSourceHandling, InstallDefaults, PackageSourceHandling,
};
use looseleaf::core::types::{
    AppId, AppManifest, CliTargetState, DesktopConfig, LaunchConfig, ManifestPackageKind,
};
use looseleaf::extract::CancelToken;
use looseleaf::extract::appimage::unpack_type2_appimage;
use looseleaf::platform::cli::{inspect_cli_target, install_cli_exposure};
use looseleaf::platform::paths::LooseleafPaths;
use looseleaf::platform::store::{load_all_manifests, write_manifest_atomic};
use looseleaf::ui::install_model::{
    AppImagePayloadMode, EXISTING_ICON_ID, EnvironmentVariableEntry, FALLBACK_ICON_ID,
    InstallFormState, InstallPackageKind, InstallRequest, InstallTargetMode, SourceFileAction,
    UpdateTargetOrigin,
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

    fn install_with(
        &self,
        source: &Path,
        configure: impl FnOnce(&mut InstallFormState),
    ) -> Result<InstallOutcome, LooseleafError> {
        let staged = self.inspect(source)?;
        let mut form = InstallFormState::from_draft(&staged.draft);
        configure(&mut form);
        let request = form.validate().expect("Form should validate");
        self.install(&request, &staged)
    }

    fn inspect_for_edit(&self, app_id: &str) -> Result<StagedEditInspection, LooseleafError> {
        inspect_installed_app_for_edit(&self.paths, app_id, &self.cancel, &|_| {})
    }

    fn edit_with(
        &self,
        app_id: &str,
        configure: impl FnOnce(&mut InstallFormState),
    ) -> Result<EditOutcome, LooseleafError> {
        let staged = self.inspect_for_edit(app_id)?;
        let mut form = InstallFormState::from_edit_draft(&staged.draft);
        configure(&mut form);
        let request = form.validate_edit().expect("Edit form should validate");
        execute_edit(
            &self.paths,
            &request,
            &staged.staging_dir,
            &staged.existing_manifest,
        )
    }

    fn install_default(&self, source: &Path) -> InstallOutcome {
        self.install_with(source, |_| {})
            .expect("Default install should succeed")
    }

    fn app_file(&self, rel: &str) -> PathBuf {
        self.paths.apps_dir.join(rel)
    }

    fn icon_file(&self, name: &str) -> PathBuf {
        self.paths.icons_dir.join(name)
    }

    fn desktop_file(&self, app_id: &str) -> PathBuf {
        self.paths
            .applications_dir
            .join(format!("looseleaf-{app_id}.desktop"))
    }

    fn cli_file(&self, name: &str) -> PathBuf {
        self.paths.cli_bin_dir.join(name)
    }

    fn read_manifest(&self, app_id: &str) -> AppManifest {
        let raw = fs::read_to_string(self.app_file(&format!("{app_id}/looseleaf.toml")))
            .expect("Manifest");
        toml::from_str(&raw).expect("Parse manifest")
    }

    fn read_desktop(&self, app_id: &str) -> String {
        fs::read_to_string(self.desktop_file(app_id)).expect("Desktop entry")
    }
}

enum TarEntry<'a> {
    File(&'a str, &'a [u8], u32),
    Dir(&'a str, u32),
    Symlink(&'a str, &'a str),
}

enum SquashEntry<'a> {
    File(&'a str, &'a [u8], u16),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
}

fn write_file_mode(path: &Path, data: impl AsRef<[u8]>, mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("Create parent dirs");
    }
    fs::write(path, data).expect("Write file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

fn write_exec(path: &Path, data: impl AsRef<[u8]>) {
    write_file_mode(path, data, 0o755);
}

fn symlink_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("Stat path")
        .permissions()
        .mode()
        & 0o777
}

fn build_elf64_stub(extra_len: usize, elf_type: u16) -> Vec<u8> {
    let mut elf = vec![0_u8; 64 + extra_len];
    elf[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf[4..7].copy_from_slice(&[2, 1, 1]);
    elf[16..18].copy_from_slice(&elf_type.to_le_bytes());
    elf
}

fn build_minimal_elf64_exec() -> Vec<u8> {
    let mut elf = build_elf64_stub(0, 2);
    elf[18..20].copy_from_slice(&0x3E_u16.to_le_bytes());
    elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
    elf[52..54].copy_from_slice(&64_u16.to_le_bytes());
    elf
}

fn build_minimal_elf64_shared_lib() -> Vec<u8> {
    let mut elf = build_elf64_stub(56, 3);
    elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
    elf[54..56].copy_from_slice(&56_u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1_u16.to_le_bytes());
    elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
    elf
}

fn build_fake_png(width_px: u32, height_px: u32, extra_byte: u8) -> Vec<u8> {
    let mut png = Vec::from([0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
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
    for (name, bytes) in entries {
        files_map.insert(
            (*name).to_owned(),
            serde_json::json!({ "size": bytes.len(), "offset": data_blob.len().to_string() }),
        );
        data_blob.extend_from_slice(bytes);
    }

    let mut json_bytes =
        serde_json::to_vec(&serde_json::json!({ "files": files_map })).expect("Serialize ASAR");
    let json_len = json_bytes.len();
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(0);
    }

    let header_pickle_size = 8 + json_bytes.len();
    let mut out = Vec::with_capacity(16 + json_bytes.len() + data_blob.len());
    for word in [4, header_pickle_size, header_pickle_size - 4, json_len] {
        out.extend_from_slice(&u32::try_from(word).expect("ASAR header word").to_le_bytes());
    }
    out.extend_from_slice(&json_bytes);
    out.extend_from_slice(&data_blob);
    out
}

fn write_tar_entries<W: Write>(writer: W, entries: &[TarEntry<'_>]) -> W {
    let mut tar = tar::Builder::new(writer);
    for entry in entries {
        let mut hdr = tar::Header::new_gnu();
        match entry {
            TarEntry::File(path, data, mode) => {
                hdr.set_size(data.len() as u64);
                hdr.set_mode(*mode);
                hdr.set_cksum();
                tar.append_data(&mut hdr, path, Cursor::new(*data))
                    .expect("Append tar file");
            }
            TarEntry::Dir(path, mode) => {
                hdr.set_entry_type(tar::EntryType::Directory);
                hdr.set_size(0);
                hdr.set_mode(*mode);
                hdr.set_cksum();
                tar.append_data(&mut hdr, path, Cursor::new(&[]))
                    .expect("Append tar dir");
            }
            TarEntry::Symlink(path, target) => {
                hdr.set_entry_type(tar::EntryType::Symlink);
                hdr.set_size(0);
                hdr.set_mode(0o777);
                hdr.set_cksum();
                tar.append_link(&mut hdr, path, target)
                    .expect("Append tar symlink");
            }
        }
    }
    tar.into_inner().expect("Finish tar")
}

fn write_tar_gz(path: &Path, entries: &[TarEntry<'_>]) {
    let encoder = GzEncoder::new(
        File::create(path).expect("Create tar.gz"),
        Compression::default(),
    );
    write_tar_entries(encoder, entries)
        .finish()
        .expect("Finish gzip");
}

fn write_single_file_zip(path: &Path, entry_name: &str, data: &[u8], mode: Option<u32>) {
    let mut zw = zip::ZipWriter::new(File::create(path).expect("Create zip"));
    let opts = mode.map_or_else(SimpleFileOptions::default, |m| {
        SimpleFileOptions::default().unix_permissions(m)
    });
    zw.start_file(entry_name, opts).expect("Start zip entry");
    zw.write_all(data).expect("Write zip entry");
    zw.finish().expect("Finish zip");
}

fn write_type2_appimage(path: &Path, entries: &[SquashEntry<'_>]) {
    let mut elf_stub = build_minimal_elf64_exec();
    elf_stub[8..11].copy_from_slice(b"AI\x02");

    let mut writer = FilesystemWriter::default();
    for entry in entries {
        match entry {
            SquashEntry::File(p, data, mode) => writer
                .push_file(
                    Cursor::new(data.to_vec()),
                    p,
                    NodeHeader::new(*mode, 0, 0, 0),
                )
                .expect("Push file"),
            SquashEntry::Dir(p) => writer
                .push_dir(p, NodeHeader::new(0o755, 0, 0, 0))
                .expect("Push dir"),
            SquashEntry::Symlink(target, link) => writer
                .push_symlink(*target, *link, NodeHeader::new(0o777, 0, 0, 0))
                .expect("Push symlink"),
        }
    }
    let mut squashfs_buf = Cursor::new(Vec::new());
    writer.write(&mut squashfs_buf).expect("Write SquashFS");

    let mut out = File::create(path).expect("Create AppImage");
    out.write_all(&elf_stub).expect("Write ELF stub");
    out.write_all(squashfs_buf.get_ref())
        .expect("Append SquashFS");
}

fn create_script_dir(dir: &Path, exec_name: &str, body: &str, icon: Option<(&str, &[u8])>) {
    write_exec(&dir.join(exec_name), body);
    if let Some((icon_name, icon_bytes)) = icon {
        fs::write(dir.join(icon_name), icon_bytes).expect("Write icon");
    }
}

fn create_electron_tar_gz(archive_path: &Path, wrapper_dir: &str, icon_extra: u8) {
    let pkg_json = br#"{"name": "antigravity", "productName": "Antigravity", "description": "Agentic Desktop IDE"}"#;
    let asar = build_asar_bytes(&[
        ("package.json", pkg_json.to_vec()),
        ("trayTemplate.png", build_fake_png(22, 22, 1)),
        ("icon.png", build_fake_png(512, 512, icon_extra)),
    ]);
    let exec = build_minimal_elf64_exec();
    let lib = build_minimal_elf64_shared_lib();
    let paths: Vec<String> = [
        "chrome-sandbox",
        "chrome_crashpad_handler",
        "antigravity",
        "libffmpeg.so",
        "resources/app.asar",
    ]
    .into_iter()
    .map(|rel| format!("{wrapper_dir}/{rel}"))
    .collect();

    write_tar_gz(
        archive_path,
        &[
            TarEntry::File(&paths[0], &exec, 0o755),
            TarEntry::File(&paths[1], &exec, 0o755),
            TarEntry::File(&paths[2], &exec, 0o755),
            TarEntry::File(&paths[3], &lib, 0o755),
            TarEntry::File(&paths[4], &asar, 0o644),
        ],
    );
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
    assert_eq!(staged.draft.detected_preset.comment, "Agentic Desktop IDE");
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
    let outcome = env
        .install(&form.validate().expect("Form validates"), &staged)
        .expect("Install should succeed");

    assert_eq!(outcome.app_id, "antigravity");
    assert!(!outcome.was_update && !staged.staging_dir.exists());

    let manifest = env.read_manifest("antigravity");
    assert_eq!(manifest.package_kind, ManifestPackageKind::Directory);
    assert_eq!(manifest.launch.executable_relpath, "payload/antigravity");
    assert_eq!(
        manifest.desktop.icon_file_name.as_deref(),
        Some("antigravity.png")
    );
    assert!(env.app_file("antigravity/payload/antigravity").is_file());
    assert!(env.icon_file("antigravity.png").is_file());

    let desktop_contents = env.read_desktop("antigravity");
    assert!(desktop_contents.contains("Name=Antigravity\n"));
    assert!(desktop_contents.contains("X-Looseleaf-Id=antigravity\n"));
    assert!(desktop_contents.contains("ELECTRON_OZONE_PLATFORM_HINT=auto"));

    let cli_wrapper = fs::read_to_string(env.cli_file("antigravity")).expect("CLI wrapper");
    assert_eq!(
        parse_wrapper_owner(&cli_wrapper).as_deref(),
        Some("antigravity")
    );
    assert_eq!(
        inspect_cli_target(&env.paths, "antigravity"),
        CliTargetState::OwnedByApp {
            app_id: "antigravity".to_owned(),
        }
    );
}

#[test]
fn loose_icon_in_archive_and_move_directory_installs_without_enoent() {
    let env = TestEnv::new();

    let arc_path = env.root.join("LooseIconArchive.tar.gz");
    write_tar_gz(
        &arc_path,
        &[
            TarEntry::File("MyApp/myapp", &build_minimal_elf64_exec(), 0o755),
            TarEntry::File(
                "MyApp/assets/myapp.png",
                &build_fake_png(256, 256, 4),
                0o644,
            ),
        ],
    );
    let out_arc = env.install_default(&arc_path);
    assert!(env.icon_file(&format!("{}.png", out_arc.app_id)).is_file());

    let dir_path = env.root.join("MovedIconApp");
    create_script_dir(
        &dir_path,
        "moved-app",
        "#!/bin/sh\necho ok\n",
        Some(("brand.png", &build_fake_png(128, 128, 9))),
    );
    let out_dir = env
        .install_with(&dir_path, |form| {
            form.source_action = SourceFileAction::MoveToManaged;
            form.set_custom_icon(dir_path.join("brand.png"));
        })
        .expect("MoveToManaged with internal icon should succeed");
    assert!(!dir_path.exists());
    assert!(env.icon_file(&format!("{}.png", out_dir.app_id)).is_file());
}

#[test]
fn smart_match_updates_in_place_and_isolates_install_separately() {
    let env = TestEnv::new();
    let v1_archive = env.root.join("Antigravity-1.0.tar.gz");
    create_electron_tar_gz(&v1_archive, "Antigravity-x64", 1);
    env.install_with(&v1_archive, |form| {
        form.fields.app_name = "My Antigravity".to_owned();
        form.fields.launch_arguments_text = "--custom-flag".to_owned();
        form.set_cli_symlink_name("ag".to_owned());
    })
    .expect("Install v1");

    fs::create_dir_all(&env.paths.cli_bin_dir).expect("Create bin dir");
    let foreign_cli = env.cli_file("foreign-cmd");
    fs::write(&foreign_cli, "#!/bin/sh\necho foreign\n").expect("Write foreign script");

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

    form_v2.toggle_target_mode();
    assert_eq!(form_v2.target_mode, InstallTargetMode::NewInstall);
    assert_eq!(form_v2.fields.app_name, "Antigravity");
    let out_sep = env
        .install(
            &form_v2.validate().expect("Valid separate install"),
            &staged_v2,
        )
        .expect("Separate install should succeed");
    assert_eq!(out_sep.app_id, "antigravity");
    assert!(!out_sep.was_update);
    assert!(
        env.icon_file("antigravity.png").is_file() && env.icon_file("my-antigravity.png").is_file()
    );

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
        fs::read_to_string(&foreign_cli).expect("Foreign CLI"),
        "#!/bin/sh\necho foreign\n"
    );
    assert!(env.icon_file("my-antigravity.png").is_file());
    assert!(env.desktop_file("my-antigravity").is_file());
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
    assert!(env.app_file("sample-tool/payload/run.sh").is_file());

    let entry = [TarEntry::File(
        "bin/tool",
        b"#!/bin/sh\necho hello\n",
        0o755,
    )];
    for (filename, kind) in [
        ("xztool.tar.xz", "xz"),
        ("zsttool.tar.zst", "zst"),
        ("bz2tool.tar.bz2", "bz2"),
    ] {
        let arc_path = env.root.join(filename);
        let file = File::create(&arc_path).expect("Create archive");
        match kind {
            "xz" => {
                write_tar_entries(XzEncoder::new(file, 1), &entry)
                    .finish()
                    .expect("xz");
            }
            "zst" => {
                let enc = zstd::stream::write::Encoder::new(file, 1).expect("zstd");
                write_tar_entries(enc, &entry).finish().expect("zst");
            }
            "bz2" => {
                write_tar_entries(BzEncoder::new(file, bzip2::Compression::fast()), &entry)
                    .finish()
                    .expect("bz2");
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

    let evil_zip = env.root.join("evil.zip");
    write_single_file_zip(&evil_zip, "../escape.sh", b"evil", None);
    assert!(
        env.inspect(&evil_zip)
            .expect_err("Zip-slip traversal must be rejected")
            .to_string()
            .contains("parent traversal")
    );

    let chain_tar = env.root.join("chain.tar.gz");
    write_tar_gz(
        &chain_tar,
        &[
            TarEntry::Symlink("a/b", ".."),
            TarEntry::Symlink("a/b/c", "../.."),
        ],
    );
    assert!(
        env.inspect(&chain_tar)
            .expect_err("Symlink chaining in tar must be rejected")
            .to_string()
            .contains("symlink")
    );

    let conflict_tar = env.root.join("conflict.tar.gz");
    write_tar_gz(
        &conflict_tar,
        &[
            TarEntry::Symlink("a/b", ".."),
            TarEntry::File("a/b/evil", b"escaped", 0o644),
        ],
    );
    env.inspect(&conflict_tar)
        .expect_err("Symlink overwriting extracted directory must be rejected");
}

#[test]
fn directory_standalone_and_hsqs_elf_guard_work() {
    let env = TestEnv::new();

    let loose_dir = env.root.join("CoolApp-1.0");
    write_exec(&loose_dir.join("coolapp"), build_minimal_elf64_exec());
    env.install_with(&loose_dir, |f| {
        f.source_action = SourceFileAction::MoveToManaged;
    })
    .expect("Install dir");
    assert!(!loose_dir.exists());
    assert!(env.app_file("coolapp/payload/coolapp").is_file());
    assert!(
        fs::symlink_metadata(env.cli_file("coolapp"))
            .expect("CLI symlink")
            .file_type()
            .is_symlink()
    );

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

    let txt_path = env.root.join("notes.txt");
    fs::write(&txt_path, "just plain text").expect("Write txt");
    assert!(
        env.inspect(&txt_path)
            .expect_err("Plain text must be rejected")
            .to_string()
            .contains("Unsupported file format")
    );
}

#[test]
fn appimage_type2_unpacked_and_type1_legacy_work() {
    let env = TestEnv::new();
    let appimage_path = env.root.join("WidgetApp-1.0-x86_64.AppImage");
    let png = build_fake_png(256, 256, 7);
    write_type2_appimage(
        &appimage_path,
        &[
            SquashEntry::File("AppRun", b"#!/bin/sh\necho widget\n", 0o755),
            SquashEntry::File(
                "widget.desktop",
                b"[Desktop Entry]\nType=Application\nName=Widget App\nExec=AppRun\nIcon=widget\n",
                0o644,
            ),
            SquashEntry::File("widget.png", &png, 0o644),
            SquashEntry::Symlink("widget.png", ".DirIcon"),
        ],
    );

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
    env.install(
        &form_ai.validate().expect("Valid AppImage form"),
        &staged_ai,
    )
    .expect("Unpacked AppImage install");
    assert!(env.app_file("widget-app/payload/AppRun").is_file());
    assert!(env.icon_file("widget-app.png").is_file());
    assert!(appimage_path.is_file());

    let moved_appimage_path = env.root.join("MovedWidget-1.0.AppImage");
    fs::copy(&appimage_path, &moved_appimage_path).expect("Copy AppImage for Move test");
    env.install_with(&moved_appimage_path, |form| {
        form.toggle_target_mode();
        form.set_app_name("Moved Widget".to_owned());
        form.fields.appimage_mode = AppImagePayloadMode::Unpacked;
        form.source_action = SourceFileAction::MoveToManaged;
    })
    .expect("Move unpacked AppImage install");
    assert!(env.app_file("moved-widget/payload/AppRun").is_file());
    assert!(
        !moved_appimage_path.exists(),
        "Unpacked AppImage with MoveToManaged must remove original source"
    );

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
    env.install_with(&v1_dir, |f| {
        f.source_action = SourceFileAction::CopyKeepOriginal;
    })
    .expect("Install v1");

    let v1_icon = fs::read(env.icon_file("rollbackapp.png")).expect("v1 icon");
    let v1_desktop = env.read_desktop("rollbackapp");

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
    let new_icon_id = form_v2
        .icon_candidates
        .iter()
        .find(|c| c.caption == "512px")
        .expect("512px icon candidate")
        .id
        .clone();
    form_v2.fields.selected_icon_id = new_icon_id;
    let req_v2 = form_v2.validate().expect("Valid v2");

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
        fs::read_to_string(env.app_file("rollbackapp/payload/rollback-app")).expect("Restored");
    assert!(restored_script.contains("echo v1"));
    assert!(env.app_file("rollbackapp/looseleaf.toml").is_file());
    assert_eq!(
        fs::read(env.icon_file("rollbackapp.png")).expect("v1 icon"),
        v1_icon
    );
    assert_eq!(env.read_desktop("rollbackapp"), v1_desktop);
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
        env: BTreeMap::new(),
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
fn detects_chromium_sandbox_and_generates_opt_in_apparmor_preview() {
    let env = TestEnv::new();
    let electron_dir = env.root.join("ElectronSample-1.0");
    write_exec(
        &electron_dir.join("electronsample"),
        build_minimal_elf64_exec(),
    );
    write_exec(
        &electron_dir.join("chrome-sandbox"),
        build_minimal_elf64_exec(),
    );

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

    staged_dir.draft.host_apparmor_abi = Some(AppArmorAbi::V5_0);
    let mut form_dir = InstallFormState::from_draft(&staged_dir.draft);
    assert!(
        !form_dir.fields.install_apparmor_profile,
        "AppArmor profile must stay strictly opt-in (default OFF)"
    );
    let preview = form_dir.apparmor_preview().expect("Preview available");
    assert!(preview.is_prominent);
    assert_eq!(
        preview.profile_file_path,
        format!(
            "/etc/apparmor.d/looseleaf-u{}-electronsample",
            staged_dir.draft.owner_uid
        )
    );
    assert!(
        preview
            .rendered_profile
            .expect("Rendered")
            .contains("payload/electronsample")
    );

    form_dir.source_action = SourceFileAction::CopyKeepOriginal;
    let req_dir = form_dir.validate().expect("Valid dir form");
    assert!(!req_dir.install_apparmor_profile);
    env.install(&req_dir, &staged_dir)
        .expect("Install without AppArmor should succeed");

    let installed_manifest = env.read_manifest("electronsample");
    assert!(installed_manifest.apparmor.is_none());

    let post_summary = inspect_installed_app_apparmor(&env.paths, &installed_manifest);
    assert!(post_summary.detected_chromium_sandbox);
    assert_eq!(
        post_summary.target_resolution,
        AppArmorTargetResolution::Executable {
            relpath: "payload/electronsample".to_owned(),
        }
    );

    let arc_path = env.root.join("ElectronArc-1.0.tar.gz");
    let exec = build_minimal_elf64_exec();
    write_tar_gz(
        &arc_path,
        &[
            TarEntry::File("ElectronArc/electronarc", &exec, 0o755),
            TarEntry::File("ElectronArc/chrome-sandbox", &exec, 0o755),
        ],
    );
    let staged_arc = env.inspect(&arc_path).expect("Inspect electron archive");
    assert!(staged_arc.draft.detected_chromium_sandbox);
    let _ = fs::remove_dir_all(&staged_arc.staging_dir);
}

#[test]
fn detects_chromium_sandbox_in_type2_appimage_and_requires_unpacked_mode() {
    let env = TestEnv::new();
    let appimage_path = env.root.join("ElectronWidget-1.0.AppImage");
    let exec = build_minimal_elf64_exec();
    write_type2_appimage(
        &appimage_path,
        &[
            SquashEntry::File(
                "AppRun",
                b"#!/bin/sh\nexec \"$HERE/widgetbin\" \"$@\"\n",
                0o755,
            ),
            SquashEntry::File("widgetbin", &exec, 0o755),
            SquashEntry::File("chrome-sandbox", &exec, 0o755),
        ],
    );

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
    write_file_mode(&outside_secret, "do-not-chmod", 0o600);

    let chained_tar = env.root.join("chained-symlink.tar.gz");
    write_tar_gz(
        &chained_tar,
        &[
            TarEntry::Symlink("a/b/c/pivot", "../../.."),
            TarEntry::Symlink("AppRun", "a/b/c/pivot/../../outside-secret"),
        ],
    );
    env.inspect(&chained_tar)
        .expect_err("Chained pivot symlink escape in tarball must be rejected");

    let unwrap_tar = env.root.join("unwrap-escape.tar.gz");
    write_tar_gz(
        &unwrap_tar,
        &[
            TarEntry::File("Wrapper/app", &build_minimal_elf64_exec(), 0o755),
            TarEntry::Symlink("Wrapper/sub/escape", "../../outside-secret"),
        ],
    );
    env.inspect(&unwrap_tar)
        .expect_err("Post-unwrap symlink escape in tarball must be rejected");

    let chained_ai = env.root.join("ChainedEscape-1.0.AppImage");
    write_type2_appimage(
        &chained_ai,
        &[
            SquashEntry::Dir("a"),
            SquashEntry::Dir("a/b"),
            SquashEntry::Dir("a/b/c"),
            SquashEntry::Symlink("../../..", "a/b/c/pivot"),
            SquashEntry::Symlink("a/b/c/pivot/../../outside-secret", "AppRun"),
        ],
    );
    unpack_type2_appimage(
        &chained_ai,
        &env.root.join("unpacked-chained"),
        &env.cancel,
        &|_, _| {},
    )
    .expect_err("Chained AppImage symlink must be rejected before chmod");
    assert_eq!(symlink_mode(&outside_secret), 0o600);

    let escape_dir = env.root.join("EscapeMoveDir");
    write_exec(&escape_dir.join("app"), build_minimal_elf64_exec());
    let staged_move = env.inspect(&escape_dir).expect("Inspect clean dir");
    std::os::unix::fs::symlink("../../outside-secret", escape_dir.join("sneaky-link"))
        .expect("Add escaping symlink");
    let mut form_move = InstallFormState::from_draft(&staged_move.draft);
    form_move.source_action = SourceFileAction::MoveToManaged;
    env.install(&form_move.validate().expect("Valid form"), &staged_move)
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
    write_exec(
        &app_src.join("AppRun"),
        "#!/bin/sh\nexec ./usr/lib/nestedbrowser/nestedbrowser \"$@\"\n",
    );
    write_exec(&lib_dir.join("nestedbrowser"), build_minimal_elf64_exec());
    write_exec(&lib_dir.join("chrome-sandbox"), build_minimal_elf64_exec());

    env.install_with(&app_src, |form| {
        form.fields.selected_executable = Some("AppRun".to_owned());
        form.source_action = SourceFileAction::CopyKeepOriginal;
    })
    .expect("Install nested browser");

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
    let mismatched_dir = env.app_file("good-id");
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
            env: BTreeMap::new(),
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
    for bad_exec in ["/bin/sh", "../../outside"] {
        mismatched.launch.executable_relpath = bad_exec.to_owned();
        launch_installed_app(&env.paths, &mismatched)
            .expect_err("Escaping executable_relpath must be rejected");
    }

    write_exec(&mismatched_dir.join("payload/app"), "#!/bin/sh\n");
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
    write_exec(&src_dir.join("appbin"), build_minimal_elf64_exec());
    std::os::unix::fs::symlink("../../..", src_dir.join("a/b/c/pivot")).expect("Create pivot");
    std::os::unix::fs::symlink("a/b/c/pivot/../../outside-target", src_dir.join("escape"))
        .expect("Create chained escape");

    env.install_with(&src_dir, |f| {
        f.source_action = SourceFileAction::CopyKeepOriginal;
    })
    .expect_err("CopyKeepOriginal install with chained dangling escape must fail");
    assert!(!env.app_file("danglingcopy").exists());
}

#[test]
fn strips_world_writable_and_special_bits_on_archive_and_moved_dir_installs() {
    let env = TestEnv::new();

    let tar_path = env.root.join("PermArchive-1.0.tar.gz");
    write_tar_gz(
        &tar_path,
        &[
            TarEntry::Dir("PermApp/sub", 0o777),
            TarEntry::File("PermApp/sub/permapp", &build_minimal_elf64_exec(), 0o777),
        ],
    );
    env.install_default(&tar_path);
    assert_eq!(
        symlink_mode(&env.app_file("permapp/payload/sub")) & 0o7022,
        0
    );
    assert_eq!(
        symlink_mode(&env.app_file("permapp/payload/sub/permapp")) & 0o7022,
        0
    );

    let dir_src = env.root.join("MovePerm-1.0");
    let dir_sub = dir_src.join("bin");
    write_file_mode(&dir_sub.join("moveperm"), build_minimal_elf64_exec(), 0o777);
    fs::set_permissions(&dir_sub, fs::Permissions::from_mode(0o777)).expect("chmod 777 dir");

    env.install_with(&dir_src, |f| {
        f.source_action = SourceFileAction::MoveToManaged;
    })
    .expect("MoveToManaged dir install succeeds");
    assert_eq!(
        symlink_mode(&env.app_file("moveperm/payload/bin")) & 0o7022,
        0
    );
    assert_eq!(
        symlink_mode(&env.app_file("moveperm/payload/bin/moveperm")) & 0o7022,
        0
    );
}

#[test]
fn ignores_tampered_manifest_icon_traversal_during_update() {
    let env = TestEnv::new();
    fs::write(env.root.join("outside.png"), build_fake_png(64, 64, 1)).expect("Outside icon");

    let v1_dir = env.root.join("IconSafe-1.0");
    write_exec(&v1_dir.join("iconsafe"), build_minimal_elf64_exec());
    env.install_with(&v1_dir, |f| {
        f.source_action = SourceFileAction::CopyKeepOriginal;
    })
    .expect("Install v1");

    let mut manifest = env.read_manifest("iconsafe");
    manifest.desktop.icon_file_name = Some("../../outside.png".to_owned());
    write_manifest_atomic(&env.app_file("iconsafe"), &manifest).expect("Write tampered manifest");

    let v2_dir = env.root.join("IconSafe-2.0");
    write_exec(&v2_dir.join("iconsafe"), build_minimal_elf64_exec());
    let staged_v2 = env.inspect(&v2_dir).expect("Inspect v2");
    assert!(
        !staged_v2
            .draft
            .icon_candidates
            .iter()
            .any(|cand| cand.id == EXISTING_ICON_ID),
        "Tampered escaping icon_file_name must not be loaded as existing icon candidate"
    );

    let mut form_v2 = InstallFormState::from_draft(&staged_v2.draft);
    form_v2.source_action = SourceFileAction::CopyKeepOriginal;
    env.install(&form_v2.validate().expect("Valid v2"), &staged_v2)
        .expect("Install v2");
    assert!(!env.read_desktop("iconsafe").contains("outside.png"));
}

#[test]
fn single_file_appimage_named_looseleaf_toml_uses_safe_fallback_name() {
    let env = TestEnv::new();
    let ai_path = env.root.join("looseleaf.toml");
    write_type2_appimage(
        &ai_path,
        &[SquashEntry::File(
            "AppRun",
            &build_minimal_elf64_exec(),
            0o755,
        )],
    );

    let outcome = env
        .install_with(&ai_path, |form| {
            form.set_app_name("Reserved Name App".to_owned());
            form.source_action = SourceFileAction::CopyKeepOriginal;
        })
        .expect("Single-file AppImage named looseleaf.toml must not collide with manifest");

    let manifest = env.read_manifest(&outcome.app_id);
    assert_ne!(manifest.launch.executable_relpath, "looseleaf.toml");
    assert!(
        env.app_file(&format!(
            "{}/{}",
            outcome.app_id, manifest.launch.executable_relpath
        ))
        .is_file()
    );
}

#[test]
fn filters_restricted_mime_handlers_and_uses_private_modes_for_user_files() {
    let env = TestEnv::new();
    let src_dir = env.root.join("HandlerApp-1.0");
    write_exec(&src_dir.join("handlerapp"), build_minimal_elf64_exec());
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
    env.install(&form.validate().expect("Valid form"), &staged)
        .expect("Install succeeds");

    let desktop_text = env.read_desktop("handler-app");
    assert!(desktop_text.contains("MimeType=x-scheme-handler/myapp;text/plain;\n"));
    assert!(!desktop_text.contains("x-scheme-handler/https"));
    assert!(!desktop_text.contains("inode/directory"));
    assert!(!desktop_text.contains("bad mime"));

    assert_eq!(
        symlink_mode(&env.app_file("handler-app/looseleaf.toml")),
        0o600
    );
    assert_eq!(symlink_mode(&env.desktop_file("handler-app")), 0o600);
    assert_eq!(symlink_mode(&env.icon_file("handler-app.png")), 0o600);
    assert_eq!(symlink_mode(&env.cli_file("handler-app")), 0o700);
}

#[test]
fn explicit_update_targets_chosen_app_even_with_different_package_name() {
    let env = TestEnv::new();
    let v1_dir = env.root.join("OriginalTool-1.0");
    write_exec(&v1_dir.join("original-bin"), build_minimal_elf64_exec());
    fs::write(v1_dir.join("original.png"), build_fake_png(128, 128, 1)).expect("Write icon");

    let installed = env
        .install_with(&v1_dir, |form| {
            form.set_app_name("My Custom Tool".to_owned());
            form.source_action = SourceFileAction::CopyKeepOriginal;
            form.fields.launch_arguments_text = "--flag-v1".to_owned();
            form.fields
                .environment_variables
                .push(EnvironmentVariableEntry {
                    key: "TOOL_MODE".to_owned(),
                    value: "custom".to_owned(),
                });
            form.set_cli_symlink_name("mytool".to_owned());
        })
        .expect("Initial install succeeds");
    assert_eq!(installed.app_id, "my-custom-tool");

    let v2_tar = env.root.join("completely-renamed-release-2.0.tar.gz");
    write_tar_gz(
        &v2_tar,
        &[
            TarEntry::File("pkg/original-bin", &build_minimal_elf64_exec(), 0o755),
            TarEntry::File("pkg/new-icon.png", &build_fake_png(256, 256, 2), 0o644),
        ],
    );

    let staged =
        inspect_package_for_update(&env.paths, &v2_tar, &installed.app_id, &env.cancel, &|_| {})
            .expect("Explicit update inspection succeeds");

    let matched = staged
        .draft
        .existing_match
        .as_ref()
        .expect("Explicit target must populate existing_match");
    assert_eq!(matched.app_id, "my-custom-tool");
    assert_eq!(matched.origin, UpdateTargetOrigin::ExplicitUpdate);
    assert_eq!(
        staged
            .draft
            .existing_preset
            .as_ref()
            .and_then(|preset| preset.notice_message.as_deref()),
        None
    );

    let mut form = InstallFormState::from_draft(&staged.draft);
    form.toggle_target_mode();
    assert!(matches!(
        form.target_mode,
        InstallTargetMode::UpdateExisting(_)
    ));

    let request = form.validate().expect("Update form validates");
    let outcome = env
        .install(&request, &staged)
        .expect("Explicit update commits");
    assert!(outcome.was_update);
    assert_eq!(outcome.app_id, "my-custom-tool");
    assert_eq!(load_all_manifests(&env.paths).len(), 1);

    let updated = env.read_manifest("my-custom-tool");
    assert_eq!(updated.name, "My Custom Tool");
    assert_eq!(updated.launch.arguments, vec!["--flag-v1"]);
    assert_eq!(
        updated.launch.env.get("TOOL_MODE").map(String::as_str),
        Some("custom")
    );
    assert_eq!(updated.desktop.cli_symlink_name.as_deref(), Some("mytool"));
    assert_eq!(
        updated.source_origin_name,
        "completely-renamed-release-2.0.tar.gz"
    );
}

#[test]
fn explicit_update_warns_when_package_matches_another_installed_app() {
    let env = TestEnv::new();

    let alpha_dir = env.root.join("AlphaApp-1.0");
    write_exec(&alpha_dir.join("alpha"), build_minimal_elf64_exec());
    let alpha = env
        .install_with(&alpha_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
        })
        .expect("Install Alpha");

    let beta_dir = env.root.join("BetaApp-1.0");
    write_exec(&beta_dir.join("beta"), build_minimal_elf64_exec());
    env.install_with(&beta_dir, |f| {
        f.source_action = SourceFileAction::CopyKeepOriginal;
    })
    .expect("Install Beta");

    let beta_v2_dir = env.root.join("BetaApp-2.0");
    write_exec(&beta_v2_dir.join("beta"), build_minimal_elf64_exec());

    let staged = inspect_package_for_update(
        &env.paths,
        &beta_v2_dir,
        &alpha.app_id,
        &env.cancel,
        &|_| {},
    )
    .expect("Explicit update inspection succeeds even on mismatch");

    let matched = staged
        .draft
        .existing_match
        .as_ref()
        .expect("Explicit target stays locked to Alpha");
    assert_eq!(matched.app_id, alpha.app_id);
    assert_eq!(matched.origin, UpdateTargetOrigin::ExplicitUpdate);

    let notice = staged
        .draft
        .existing_preset
        .as_ref()
        .and_then(|preset| preset.notice_message.as_deref())
        .expect("Mismatch notice should be surfaced");
    assert!(notice.contains("BetaApp"));
    assert!(notice.contains("AlphaApp"));

    let form = InstallFormState::from_draft(&staged.draft);
    assert!(
        form.validate().is_ok(),
        "Mismatch notice must remain non-blocking"
    );
}

#[test]
fn explicit_update_rejects_missing_target_without_leaving_staging() {
    let env = TestEnv::new();
    let pkg_dir = env.root.join("SomeApp-1.0");
    write_exec(&pkg_dir.join("someapp"), build_minimal_elf64_exec());

    let err =
        inspect_package_for_update(&env.paths, &pkg_dir, "does-not-exist", &env.cancel, &|_| {})
            .expect_err("Missing target app must return error");
    assert!(err.to_string().contains("does-not-exist"));
    assert!(!env.paths.staging_dir.exists());
}

#[test]
fn uninstall_removes_only_owned_artifacts_and_preserves_other_apps_and_user_data() {
    let env = TestEnv::new();

    let first_app_dir = env.root.join("AppOne-1.0");
    write_exec(&first_app_dir.join("appone"), build_minimal_elf64_exec());
    fs::write(first_app_dir.join("appone.png"), build_fake_png(64, 64, 1)).expect("Write icon 1");
    let first_app = env
        .install_with(&first_app_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.set_cli_symlink_name("app-one-cli".to_owned());
        })
        .expect("Install AppOne");

    let second_app_dir = env.root.join("AppTwo-1.0");
    write_exec(&second_app_dir.join("apptwo"), build_minimal_elf64_exec());
    fs::write(second_app_dir.join("apptwo.png"), build_fake_png(64, 64, 2)).expect("Write icon 2");
    let second_app = env
        .install_with(&second_app_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.set_cli_symlink_name("app-two-cli".to_owned());
        })
        .expect("Install AppTwo");

    let foreign_cli = env.cli_file("user-script");
    fs::write(&foreign_cli, "#!/bin/sh\necho keep me\n").expect("Write foreign CLI");

    let user_config_file = env.root.join("home/.config/appone/settings.json");
    fs::create_dir_all(user_config_file.parent().expect("Config parent"))
        .expect("Create config dir");
    fs::write(&user_config_file, r#"{"theme":"dark"}"#).expect("Write user config");

    let manifest_first = env.read_manifest(&first_app.app_id);
    let plan = build_uninstall_plan(&env.paths, &manifest_first).expect("Build uninstall plan");
    assert!(!plan.requires_apparmor_removal);
    assert_eq!(plan.cli_command_name.as_deref(), Some("app-one-cli"));
    assert!(
        plan.artifacts
            .iter()
            .any(|item| item.kind == UninstallArtifactKind::ApplicationDirectory)
    );
    assert!(
        plan.artifacts
            .iter()
            .any(|item| item.kind == UninstallArtifactKind::DesktopEntry)
    );
    assert!(
        plan.artifacts
            .iter()
            .any(|item| item.kind == UninstallArtifactKind::ManagedIcon)
    );
    assert!(
        plan.artifacts
            .iter()
            .any(|item| item.kind == UninstallArtifactKind::CliCommand)
    );

    execute_uninstall(&env.paths, &plan).expect("Uninstall AppOne succeeds");

    assert!(!env.app_file(&first_app.app_id).exists());
    assert!(!env.desktop_file(&first_app.app_id).exists());
    assert!(!env.icon_file("appone.png").exists());
    assert!(!env.icon_file(&format!("{}.png", first_app.app_id)).exists());
    assert!(env.cli_file("app-one-cli").symlink_metadata().is_err());

    // AppTwo, foreign CLI scripts, and user config data remain completely untouched.
    assert!(env.app_file(&second_app.app_id).is_dir());
    assert!(env.desktop_file(&second_app.app_id).is_file());
    assert!(env.cli_file("app-two-cli").symlink_metadata().is_ok());
    assert!(foreign_cli.is_file());
    assert!(user_config_file.is_file());
}

#[test]
fn edit_directory_app_updates_metadata_icon_executable_and_cli_without_touching_payload() {
    let env = TestEnv::new();
    let pkg_dir = env.root.join("StudioApp-1.0");
    write_exec(&pkg_dir.join("bin/studio"), build_minimal_elf64_exec());
    write_exec(&pkg_dir.join("bin/studio-alt"), "#!/bin/sh\necho alt\n");
    fs::write(pkg_dir.join("studio.png"), build_fake_png(128, 128, 7)).expect("Write icon 1");
    fs::write(pkg_dir.join("alt.png"), build_fake_png(64, 64, 9)).expect("Write icon 2");
    fs::write(pkg_dir.join("payload-marker.txt"), "untouched").expect("Write marker");

    let installed = env
        .install_with(&pkg_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.comment = "Original comment".to_owned();
            f.set_cli_symlink_name("studio-cli".to_owned());
        })
        .expect("Install StudioApp");
    let before = env.read_manifest(&installed.app_id);
    assert!(
        env.cli_file("studio-cli")
            .symlink_metadata()
            .expect("Initial CLI symlink")
            .file_type()
            .is_symlink()
    );

    // Edit all metadata fields, switch executable, pick custom icon, and rename CLI with wrapper args/env.
    let custom_icon = env.root.join("custom-studio.png");
    let custom_icon_bytes = build_fake_png(256, 256, 42);
    fs::write(&custom_icon, &custom_icon_bytes).expect("Write custom icon");

    let staged = env
        .inspect_for_edit(&installed.app_id)
        .expect("Inspect installed directory app for edit");
    assert_eq!(
        staged.draft.initial_preset.selected_icon_id,
        EXISTING_ICON_ID
    );
    assert!(
        staged
            .draft
            .executable_candidates
            .iter()
            .any(|c| c.relative_path == "bin/studio-alt")
    );
    assert!(staged.draft.icon_candidates.len() >= 3);

    let mut form = InstallFormState::from_edit_draft(&staged.draft);
    form.set_app_name("Studio Pro".to_owned());
    form.fields.comment = "Custom edited description".to_owned();
    form.set_custom_icon(custom_icon);
    form.fields.selected_executable = Some("bin/studio-alt".to_owned());
    form.fields.launch_arguments_text = "--ozone-platform=wayland --verbose".to_owned();
    form.fields.environment_variables = vec![EnvironmentVariableEntry {
        key: "STUDIO_MODE".to_owned(),
        value: "pro".to_owned(),
    }];
    form.fields.categories_text = "Development;AudioVideo;".to_owned();
    form.fields.mime_types_text = "text/plain; x-scheme-handler/studio".to_owned();
    form.fields.startup_wm_class = "StudioPro".to_owned();
    form.fields.run_in_terminal = true;
    form.set_cli_symlink_name("studio-pro".to_owned());

    let request = form.validate_edit().expect("Edited form validates");
    let outcome = execute_edit(
        &env.paths,
        &request,
        &staged.staging_dir,
        &staged.existing_manifest,
    )
    .expect("Edit should succeed");
    assert_eq!(outcome.app_id, installed.app_id);
    assert_eq!(outcome.app_name, "Studio Pro");
    assert!(outcome.warning.is_none());
    assert!(
        !staged.staging_dir.exists(),
        "Staging dir must be cleaned up"
    );

    assert_studio_pro_artifacts(&env, &before, &installed.app_id, &custom_icon_bytes);
}

fn assert_studio_pro_artifacts(
    env: &TestEnv,
    before: &AppManifest,
    app_id: &str,
    custom_icon_bytes: &[u8],
) {
    let after = env.read_manifest(app_id);
    assert_eq!(after.app_id, before.app_id);
    assert_eq!(after.installed_at, before.installed_at);
    assert_eq!(after.source_origin_name, before.source_origin_name);
    assert_eq!(after.size_bytes, before.size_bytes);
    assert_eq!(after.package_kind, ManifestPackageKind::Directory);
    assert_eq!(after.name, "Studio Pro");
    assert_eq!(
        after.desktop.comment.as_deref(),
        Some("Custom edited description")
    );
    assert_eq!(after.launch.executable_relpath, "payload/bin/studio-alt");
    assert_eq!(
        after.launch.arguments,
        vec!["--ozone-platform=wayland", "--verbose"]
    );
    assert_eq!(
        after.launch.env.get("STUDIO_MODE").map(String::as_str),
        Some("pro")
    );
    assert!(after.launch.terminal);
    assert_eq!(after.desktop.categories, vec!["Development", "AudioVideo"]);
    assert_eq!(
        after.desktop.mime_types,
        vec!["text/plain", "x-scheme-handler/studio"]
    );
    assert_eq!(after.desktop.startup_wm_class.as_deref(), Some("StudioPro"));
    assert_eq!(
        after.desktop.cli_symlink_name.as_deref(),
        Some("studio-pro")
    );
    let icon_name = after.desktop.icon_file_name.as_deref().expect("Icon name");
    assert_eq!(
        fs::read(env.icon_file(icon_name)).expect("Read updated icon"),
        custom_icon_bytes
    );

    assert_eq!(
        fs::read_to_string(env.app_file(&format!("{app_id}/payload/payload-marker.txt")))
            .expect("Read payload marker"),
        "untouched"
    );

    let desktop = env.read_desktop(app_id);
    assert!(desktop.contains("Name=Studio Pro\n"));
    assert!(desktop.contains("Comment=Custom edited description\n"));
    assert!(desktop.contains("STUDIO_MODE=pro"));
    assert!(desktop.contains("payload/bin/studio-alt"));
    assert!(desktop.contains("--ozone-platform=wayland --verbose"));
    assert!(desktop.contains("Terminal=true\n"));
    assert!(desktop.contains("Categories=Development;AudioVideo;\n"));
    assert!(desktop.contains("StartupWMClass=StudioPro\n"));
    assert!(desktop.contains("MimeType=text/plain;x-scheme-handler/studio;\n"));

    assert!(env.cli_file("studio-cli").symlink_metadata().is_err());
    let wrapper_text = fs::read_to_string(env.cli_file("studio-pro")).expect("Read CLI wrapper");
    assert_eq!(parse_wrapper_owner(&wrapper_text).as_deref(), Some(app_id));
    assert!(wrapper_text.contains("STUDIO_MODE"));
    assert!(wrapper_text.contains("payload/bin/studio-alt"));
}

#[test]
fn edit_can_clear_icon_description_and_cli_exposure() {
    let env = TestEnv::new();
    let pkg_dir = env.root.join("ClearApp-1.0");
    write_exec(&pkg_dir.join("clearapp"), build_minimal_elf64_exec());
    fs::write(pkg_dir.join("clearapp.png"), build_fake_png(64, 64, 3)).expect("Write icon");

    let installed = env
        .install_with(&pkg_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.comment = "Temporary description".to_owned();
            f.set_cli_symlink_name("clear-cli".to_owned());
        })
        .expect("Install ClearApp");

    env.edit_with(&installed.app_id, |f| {
        f.fields.selected_icon_id = FALLBACK_ICON_ID.to_owned();
        f.fields.cli_symlink_enabled = false;
        f.fields.comment.clear();
    })
    .expect("Clear edit should succeed");

    let cleared = env.read_manifest(&installed.app_id);
    assert!(cleared.desktop.icon_file_name.is_none());
    assert!(cleared.desktop.cli_symlink_name.is_none());
    assert!(cleared.desktop.comment.is_none());
    assert!(env.cli_file("clear-cli").symlink_metadata().is_err());
    let cleared_desktop = env.read_desktop(&installed.app_id);
    assert!(cleared_desktop.contains("Icon=application-x-executable\n"));
    assert!(cleared_desktop.contains("Comment=Managed by Looseleaf\n"));
}

fn create_notes_type2_appimage(path: &Path, bundled_icon: &[u8]) {
    write_type2_appimage(
        path,
        &[
            SquashEntry::File("AppRun", b"#!/bin/sh\necho appimage\n", 0o755),
            SquashEntry::File(
                "notes.desktop",
                b"[Desktop Entry]\nType=Application\nName=Notes\nIcon=notes\n",
                0o644,
            ),
            SquashEntry::File("notes.png", bundled_icon, 0o644),
            SquashEntry::Dir("bin"),
            SquashEntry::File("bin/notes-bin", &build_minimal_elf64_exec(), 0o755),
        ],
    );
}

#[test]
fn edit_single_file_appimage_discovers_bundled_icons_and_preserves_payload() {
    let env = TestEnv::new();
    let appimage_path = env.root.join("Notes-1.0.AppImage");
    let bundled_icon = build_fake_png(128, 128, 33);
    create_notes_type2_appimage(&appimage_path, &bundled_icon);

    let single_ai = env
        .install_with(&appimage_path, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.selected_icon_id = FALLBACK_ICON_ID.to_owned();
        })
        .expect("Install single-file AppImage");

    let staged_ai = env
        .inspect_for_edit(&single_ai.app_id)
        .expect("Inspect installed AppImage for edit");
    assert_eq!(
        staged_ai.draft.initial_preset.selected_icon_id,
        FALLBACK_ICON_ID
    );
    let discovered_icon_id = staged_ai
        .draft
        .icon_candidates
        .iter()
        .find(|c| c.id.starts_with("discovered-"))
        .expect("Type 2 AppImage should expose bundled SquashFS icon during edit")
        .id
        .clone();

    let mut ai_form = InstallFormState::from_edit_draft(&staged_ai.draft);
    assert!(!ai_form.shows_executable_selector());
    ai_form.fields.selected_icon_id = discovered_icon_id;
    ai_form.fields.comment = "Fast markdown notes".to_owned();
    let ai_req = ai_form.validate_edit().expect("AppImage edit validates");
    execute_edit(
        &env.paths,
        &ai_req,
        &staged_ai.staging_dir,
        &staged_ai.existing_manifest,
    )
    .expect("Single-file AppImage edit succeeds");

    let updated_ai = env.read_manifest(&single_ai.app_id);
    assert_eq!(updated_ai.package_kind, ManifestPackageKind::AppImage);
    assert_eq!(
        updated_ai.launch.executable_relpath,
        staged_ai.existing_manifest.launch.executable_relpath
    );
    assert_eq!(
        updated_ai.desktop.comment.as_deref(),
        Some("Fast markdown notes")
    );
    let icon_name = updated_ai
        .desktop
        .icon_file_name
        .as_deref()
        .expect("Bundled icon should now be installed");
    assert_eq!(
        fs::read(env.icon_file(icon_name)).expect("Read installed bundled icon"),
        bundled_icon
    );
}

#[test]
fn edit_unpacked_appimage_and_binary_respect_executable_rules() {
    let env = TestEnv::new();
    let appimage_path = env.root.join("Notes-1.0.AppImage");
    let bundled_icon = build_fake_png(128, 128, 33);
    create_notes_type2_appimage(&appimage_path, &bundled_icon);

    let unpacked_ai = env
        .install_with(&appimage_path, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.appimage_mode = AppImagePayloadMode::Unpacked;
        })
        .expect("Install unpacked AppImage");

    let staged_unpacked = env
        .inspect_for_edit(&unpacked_ai.app_id)
        .expect("Inspect unpacked AppImage for edit");
    assert_eq!(
        staged_unpacked
            .draft
            .initial_preset
            .selected_executable
            .as_deref(),
        Some("AppRun")
    );
    assert!(
        staged_unpacked
            .draft
            .executable_candidates
            .iter()
            .any(|c| c.relative_path == "bin/notes-bin")
    );

    let mut unpacked_form = InstallFormState::from_edit_draft(&staged_unpacked.draft);
    assert!(unpacked_form.shows_executable_selector());
    unpacked_form.fields.selected_executable = Some("bin/notes-bin".to_owned());
    let unpacked_req = unpacked_form
        .validate_edit()
        .expect("Unpacked edit validates");
    execute_edit(
        &env.paths,
        &unpacked_req,
        &staged_unpacked.staging_dir,
        &staged_unpacked.existing_manifest,
    )
    .expect("Unpacked AppImage edit succeeds");

    let updated_unpacked = env.read_manifest(&unpacked_ai.app_id);
    assert_eq!(
        updated_unpacked.package_kind,
        ManifestPackageKind::AppImageUnpacked
    );
    assert_eq!(
        updated_unpacked.launch.executable_relpath,
        "payload/bin/notes-bin"
    );

    // Standalone binary supports metadata and CLI edits while preserving payload.
    let bin_path = env.root.join("mytool");
    write_exec(&bin_path, build_minimal_elf64_exec());
    let binary = env
        .install_with(&bin_path, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
        })
        .expect("Install standalone binary");

    env.edit_with(&binary.app_id, |f| {
        assert!(!f.shows_executable_selector());
        f.set_app_name("My Tool Renamed".to_owned());
        f.fields.launch_arguments_text = "--color=always".to_owned();
    })
    .expect("Binary edit succeeds");

    let updated_bin = env.read_manifest(&binary.app_id);
    assert_eq!(updated_bin.name, "My Tool Renamed");
    assert_eq!(updated_bin.launch.executable_relpath, "payload/mytool");
    assert_eq!(updated_bin.launch.arguments, vec!["--color=always"]);
}

#[test]
fn edit_rolls_back_cleanly_on_cli_conflict_and_recovers_missing_executable_and_preserves_description_on_update()
 {
    let env = TestEnv::new();
    let pkg_dir = env.root.join("DeskApp-1.0");
    write_exec(&pkg_dir.join("desk-old"), build_minimal_elf64_exec());
    write_exec(&pkg_dir.join("desk-new"), build_minimal_elf64_exec());
    fs::write(pkg_dir.join("desk.png"), build_fake_png(64, 64, 5)).expect("Write icon");

    let installed = env
        .install_with(&pkg_dir, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.selected_executable = Some("desk-old".to_owned());
            f.set_cli_symlink_name("desk-cli".to_owned());
        })
        .expect("Install DeskApp");

    let original_manifest = env.read_manifest(&installed.app_id);
    let original_desktop = env.read_desktop(&installed.app_id);

    // Foreign CLI file blocks rename without mutating manifest, desktop entry, or old CLI command.
    let foreign_cli = env.cli_file("taken-cmd");
    fs::write(&foreign_cli, "#!/bin/sh\necho foreign\n").expect("Write foreign CLI");

    let conflict_err = env
        .edit_with(&installed.app_id, |f| {
            f.set_app_name("Should Roll Back".to_owned());
            f.set_cli_symlink_name("taken-cmd".to_owned());
        })
        .expect_err("Foreign CLI conflict must fail edit");
    assert!(conflict_err.to_string().contains("taken-cmd"));
    assert_eq!(env.read_manifest(&installed.app_id), original_manifest);
    assert_eq!(env.read_desktop(&installed.app_id), original_desktop);
    assert_eq!(
        inspect_cli_target(&env.paths, "desk-cli"),
        CliTargetState::OwnedByApp {
            app_id: installed.app_id.clone(),
        }
    );
    assert_eq!(
        fs::read_to_string(&foreign_cli).expect("Foreign CLI intact"),
        "#!/bin/sh\necho foreign\n"
    );

    // Deleting the saved executable surfaces a repairable fallback in Edit mode.
    fs::remove_file(env.app_file(&format!("{}/payload/desk-old", installed.app_id)))
        .expect("Remove old executable");
    let staged_broken = env
        .inspect_for_edit(&installed.app_id)
        .expect("Inspect broken executable app");
    assert!(staged_broken.draft.saved_executable_missing);
    assert_eq!(
        staged_broken
            .draft
            .initial_preset
            .selected_executable
            .as_deref(),
        Some("desk-new")
    );
    assert!(
        staged_broken
            .draft
            .initial_preset
            .notice_message
            .as_deref()
            .is_some_and(|msg| msg.contains("desk-old"))
    );

    let mut repair_form = InstallFormState::from_edit_draft(&staged_broken.draft);
    repair_form.fields.comment = "Preserved across updates".to_owned();
    let repair_submission = repair_form
        .validate_submission()
        .expect("Repair form validates");
    assert!(repair_form.has_unsaved_edit_changes(&repair_submission));
    let repair_req = repair_form.validate_edit().expect("Repair edit validates");
    execute_edit(
        &env.paths,
        &repair_req,
        &staged_broken.staging_dir,
        &staged_broken.existing_manifest,
    )
    .expect("Repair edit succeeds");
    assert_eq!(
        env.read_manifest(&installed.app_id)
            .launch
            .executable_relpath,
        "payload/desk-new"
    );

    // Subsequent Update preserves the Description customized in Edit mode.
    let pkg_v2 = env.root.join("DeskApp-2.0");
    write_exec(&pkg_v2.join("desk-new"), build_minimal_elf64_exec());
    let update_staged =
        inspect_package_for_update(&env.paths, &pkg_v2, &installed.app_id, &env.cancel, &|_| {})
            .expect("Inspect v2 update");
    let update_form = InstallFormState::from_draft(&update_staged.draft);
    assert_eq!(update_form.fields.comment, "Preserved across updates");
    let update_req = update_form.validate().expect("Update validates");
    env.install(&update_req, &update_staged)
        .expect("Update succeeds");
    assert_eq!(
        env.read_manifest(&installed.app_id)
            .desktop
            .comment
            .as_deref(),
        Some("Preserved across updates")
    );
}

#[test]
fn inspect_respects_user_install_defaults_while_preserving_update_customizations() {
    let env = TestEnv::new();
    let defaults = InstallDefaults {
        package_source_handling: PackageSourceHandling::CopyKeepOriginal,
        archive_source_handling: ArchiveSourceHandling::TrashOriginal,
        appimage_mode: AppImageInstallMode::Unpacked,
        expose_in_path: false,
    };

    // 1. Type 2 AppImage picks up Copy, Unpacked, and expose_in_path = false.
    let appimage_path = env.root.join("Notes-1.0.AppImage");
    let bundled_icon = build_fake_png(128, 128, 33);
    create_notes_type2_appimage(&appimage_path, &bundled_icon);
    let ai_staged =
        inspect_package_with_defaults(&env.paths, &appimage_path, &defaults, &env.cancel, &|_| {})
            .expect("Inspect AppImage with custom defaults");
    let ai_form = InstallFormState::from_draft(&ai_staged.draft);
    assert_eq!(ai_form.source_action, SourceFileAction::CopyKeepOriginal);
    assert_eq!(ai_form.fields.appimage_mode, AppImagePayloadMode::Unpacked);
    assert!(!ai_form.fields.cli_symlink_enabled);

    // 2. Directory picks up Copy and expose_in_path = false.
    let dir_path = env.root.join("ScriptApp");
    create_script_dir(&dir_path, "script-app", "#!/bin/sh\nexit 0\n", None);
    let dir_staged =
        inspect_package_with_defaults(&env.paths, &dir_path, &defaults, &env.cancel, &|_| {})
            .expect("Inspect directory with custom defaults");
    let dir_form = InstallFormState::from_draft(&dir_staged.draft);
    assert_eq!(dir_form.source_action, SourceFileAction::CopyKeepOriginal);
    assert!(!dir_form.fields.cli_symlink_enabled);

    // 3. Archive picks up TrashOriginal and expose_in_path = false.
    let archive_path = env.root.join("ArchiveApp-1.0.tar.gz");
    create_electron_tar_gz(&archive_path, "ArchiveApp-1.0", 9);
    let arc_staged =
        inspect_package_with_defaults(&env.paths, &archive_path, &defaults, &env.cancel, &|_| {})
            .expect("Inspect archive with custom defaults");
    let arc_form = InstallFormState::from_draft(&arc_staged.draft);
    assert_eq!(arc_form.source_action, SourceFileAction::TrashOriginal);
    assert!(!arc_form.fields.cli_symlink_enabled);

    // 4. Updating an existing single-file AppImage with CLI enabled preserves those customizations
    //    even when global InstallDefaults prefer Unpacked + expose_in_path = false.
    let installed_ai = env
        .install_with(&appimage_path, |f| {
            f.source_action = SourceFileAction::CopyKeepOriginal;
            f.fields.appimage_mode = AppImagePayloadMode::SingleFile;
            f.fields.cli_symlink_enabled = true;
            f.set_cli_symlink_name("notes-custom".to_owned());
        })
        .expect("Install single-file AppImage");

    let update_staged = inspect_package_for_update_with_defaults(
        &env.paths,
        &appimage_path,
        &installed_ai.app_id,
        &defaults,
        &env.cancel,
        &|_| {},
    )
    .expect("Inspect update with custom defaults");
    let update_form = InstallFormState::from_draft(&update_staged.draft);
    assert_eq!(
        update_form.source_action,
        SourceFileAction::CopyKeepOriginal
    );
    assert_eq!(
        update_form.fields.appimage_mode,
        AppImagePayloadMode::SingleFile
    );
    assert!(update_form.fields.cli_symlink_enabled);
    assert_eq!(update_form.fields.cli_symlink_name, "notes-custom");
}
