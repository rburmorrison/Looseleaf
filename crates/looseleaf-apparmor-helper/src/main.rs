use std::process::ExitCode;

fn main() -> ExitCode {
    looseleaf_apparmor_helper::run_helper_from_env()
}
