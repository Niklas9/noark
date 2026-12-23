//! Binary entry point. Everything testable lives in the `noark` library.

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(noark::cli::main_entry(std::env::args_os()))
}
