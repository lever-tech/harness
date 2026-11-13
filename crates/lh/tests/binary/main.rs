//! The tests that run the built binary, as one test crate: one build and one
//! link for all of them. `spawn.rs` keeps its own binary, as it says why.
/// The `lh` binary this package built, run in `dir` on its test clock.
fn lh(dir: &std::path::Path) -> std::process::Command {
    lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir)
}

/// Spawns that fork this process, as a `pre_exec` hook makes them: between
/// fork and exec the child holds a copy of every descriptor here, even a
/// close-on-exec one. A test that closes its only reader of a child's output
/// takes this exclusively, so no copy of that reader outlives the close.
static FORKING: std::sync::RwLock<()> = std::sync::RwLock::new(());
/// `command` spawned, by fork, under [`FORKING`].
fn forked(command: &mut std::process::Command) -> std::process::Child {
    let _forking = FORKING
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    command.spawn().unwrap()
}

mod agent;
mod faults;
mod local;
mod phone;
mod scenario;
mod setup;
mod tui;

mod control;

mod spine;

mod daemon;

mod attach;
