#[cfg(any(target_os = "macos", target_os = "linux"))]
mod process;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[cfg(not(feature = "extensions"))]
mod provider;
#[cfg(all(feature="extensions",any(target_os="linux",target_os="macos")))]
use waing_bots_host::runner::provider;
use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args_os().skip(1).eq(["--package-identity"]) {
        println!("waing-runner {}", waing_host::VERSION);
        return ExitCode::SUCCESS;
    }
    if std::env::args_os().skip(1).eq(["--identity"]) {
        println!(
            "{}-runner engine-v1 rust-v1 {}",
            waing_core::CLI,
            waing_bots_wire::MAX_BODY
        );
        return ExitCode::SUCCESS;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if process::serve().is_ok() {
        return ExitCode::SUCCESS;
    }
    ExitCode::FAILURE
}
