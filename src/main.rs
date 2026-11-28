use gtk4::glib;

fn main() -> glib::ExitCode {
    looseleaf::app_info::register_resources();
    looseleaf::ui::run_application()
}
