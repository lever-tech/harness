#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("lh currently targets Linux and macOS");

mod cli;

fn main() -> std::process::ExitCode {
    if let Err(error) = lh_host::executor::inherited::protect_inherited_fds() {
        eprintln!("lh: cannot protect inherited file descriptors: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(cli::main())
}
