//! The tests that run the built binary, as one test crate: one build and one
//! link for all of them. `spawn.rs` keeps its own binary, as it says why.
/// The `lh` binary this package built, run in `dir` on its test clock.
fn lh(dir: &std::path::Path) -> command::Command {
    command::Command::new(lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir), dir)
}

/// The command a client's `--host` takes to reach the daemon of `state`, as
/// `ssh` would one elsewhere: the same lh, as the socket's other end.
fn reach(state: &std::path::Path) -> String {
    let binary = std::env::var("LH_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_lh").into());

    format!("'{binary}' pipe --state-dir '{}'", state.display())
}

/// Spawns that fork this process, as a `pre_exec` hook makes them: between
/// fork and exec the child holds a copy of every descriptor here, even a
/// close-on-exec one. A test that closes its only reader of a child's output
/// takes this exclusively, so no copy of that reader outlives the close.
static FORKING: std::sync::RwLock<()> = std::sync::RwLock::new(());
/// `command` spawned, by fork, under [`FORKING`].
fn forked(command: &mut command::Command) -> std::process::Child {
    let _forking = FORKING
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    command.spawn().unwrap()
}

mod agent;
mod faults;
mod gated_provider;
mod scenario;
mod scripted;
mod setup;
mod terminal_frames;

mod rest;
mod spine;

mod daemon;

mod attach;

mod clock;

mod command;

mod config_output;

mod sessions;

mod stats;

mod serve;

mod rewind;

mod go_on;

mod set;

mod shells;

mod onboarding;

mod load;

mod warm;

mod resume;

mod stopping;
