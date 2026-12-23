//! Binary entry point. Everything testable lives in the library.

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(noark_recovery::cli::main_entry(std::env::args_os()))
}
