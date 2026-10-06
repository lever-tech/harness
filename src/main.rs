#[cfg(not(unix))]
compile_error!("lh currently targets Linux and macOS");

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(lh::cli::main())
}
