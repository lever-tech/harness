#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("lh currently targets Linux and macOS");

mod cli;

/// Protects inherited descriptors and raises capacity before opening runtime resources.
fn main() -> std::process::ExitCode {
    // No thread runs yet, and nothing lh starts may have it.
    cli::take_token();
    if let Err(error) = lh_host::executor::inherited::protect_inherited_fds() {
        eprintln!("lh: cannot protect inherited file descriptors: {error}");
        return std::process::ExitCode::FAILURE;
    }
    if let Err(error) = lh_host::descriptors::raise_limit() {
        eprintln!("lh: cannot raise the open-file limit: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(cli::main())
}
