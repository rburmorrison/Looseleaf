use std::process::ExitCode;

fn main() -> ExitCode {
    looseleaf::app_info::register_resources();
    let glib_code = looseleaf::ui::run_application();
    if glib_code == gtk4::glib::ExitCode::SUCCESS {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
