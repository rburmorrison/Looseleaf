use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_path = "data/resources/looseleaf.gresource.xml";
    for path in [
        manifest_path,
        "data/resources/ui/window.ui",
        "data/resources/ui/install_dialog.ui",
        "data/resources/ui/preferences_dialog.ui",
        "data/resources/style.css",
        "data/icons/hicolor/scalable/apps/io.github.rburmorrison.Looseleaf.svg",
        "data/icons/hicolor/symbolic/apps/io.github.rburmorrison.Looseleaf-symbolic.svg",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }

    let out_dir = PathBuf::from(
        env::var_os("OUT_DIR").expect("OUT_DIR must be set by Cargo during build script execution"),
    );
    let target_path = out_dir.join("looseleaf.gresource");

    let status = Command::new("glib-compile-resources")
        .arg("--sourcedir=data/resources")
        .arg("--sourcedir=data")
        .arg("--target")
        .arg(&target_path)
        .arg(manifest_path)
        .status()
        .expect(
            "Failed to execute glib-compile-resources. Ensure GLib development tools are installed",
        );

    assert!(
        status.success(),
        "Failed to compile resources with glib-compile-resources: {status}"
    );
}
