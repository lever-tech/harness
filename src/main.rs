#[cfg(not(unix))]
compile_error!("harness currently targets Linux and macOS");

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(harness::cli::main())
}
