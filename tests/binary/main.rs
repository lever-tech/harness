//! The tests that run the built binary, as one test crate: one build and one
//! link for all of them. `spawn.rs` keeps its own binary, as it says why.
/// The `lh` binary this package built, run in `dir` on its test clock.
fn lh(dir: &std::path::Path) -> std::process::Command {
    lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir)
}

mod agent;
mod faults;
mod local;
mod phone;
mod scenario;
mod setup;
mod tui;
