use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_path = "data/resources/looseleaf.gresource.xml";
    let window_ui_path = "data/resources/ui/window.ui";
    let install_dialog_ui_path = "data/resources/ui/install_dialog.ui";
    let style_css_path = "data/resources/style.css";

    println!("cargo:rerun-if-changed={manifest_path}");
    println!("cargo:rerun-if-changed={window_ui_path}");
    println!("cargo:rerun-if-changed={install_dialog_ui_path}");
    println!("cargo:rerun-if-changed={style_css_path}");

    let out_dir = PathBuf::from(
        env::var_os("OUT_DIR").expect("OUT_DIR must be set by Cargo during build script execution"),
    );
    let target_path = out_dir.join("looseleaf.gresource");

    let status = Command::new("glib-compile-resources")
        .arg("--sourcedir=data/resources")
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
