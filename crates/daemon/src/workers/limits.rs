//! The declared `limits` command: a provider's rate windows as JSON, read
//! with no shell, at most once an interval, and never in a turn's way.
//!
//! A run is a thread of its own, bounded by its deadline and by the bytes it
//! may print, whose reading reaches the session as mail when it ends. A run
//! that fails, times out, prints too much, or prints anything but the JSON
//! says nothing at all: the border keeps what it last had. What it wrote to
//! stderr is captured, bounded, and dropped: neither a border, a model nor a
//! log hears it.
use super::Settings;
use crate::actor::{Handle, Mail};
use lh_core::{conversation::Status, limits, limits::Limits};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    executor::{self, Streams},
};
use std::{
    ffi::OsString,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

/// The most stderr bytes a run's diagnostic keeps: the rest is drained and
/// dropped.
const ERROR_LIMIT: usize = 4096;

/// When the declared command last began, by the wall: its interval counts
/// from there, so two runs never overlap.
#[derive(Default)]
pub(super) struct Runs(Mutex<Option<u64>>);
impl Runs {
    /// Whether a run may begin at `now_ms`, which it marks as begun. The
    /// first is always due.
    fn due(&self, now_ms: u64, interval_s: u32) -> bool {
        let mut last = lh_core::lock(&self.0);
        let interval = u64::from(interval_s).saturating_mul(1000);
        if last.is_some_and(|last| now_ms < last.saturating_add(interval)) {
            return false;
        }
        *last = Some(now_ms);

        true
    }
}

/// Begins a run of the declared command, where the file declares one and its
/// interval has passed. It returns at once: what it reads arrives as mail.
pub(super) fn start(settings: &Arc<Settings>, endpoint: &str, back: &Handle) {
    let Some(spec) = &settings.config.profile.limits else {
        return;
    };
    let Some(command) = &spec.command else {
        return;
    };
    if !settings
        .limits
        .due(settings.clock.wall_ms(), command.interval_s)
    {
        return;
    }

    let settings = Arc::clone(settings);
    let endpoint = endpoint.to_owned();
    let back = back.clone();
    // A run that cannot begin is no reading: a thread is a host's to refuse,
    // and the border says nothing rather than wait for what it would have
    // said.
    let _ = std::thread::Builder::new()
        .name("limits".into())
        .spawn(move || {
            let Some(reading) = read(
                settings.config.profile.limits.as_ref(),
                settings.config.variables.as_slice(),
                &settings.clock,
            ) else {
                return;
            };

            let _ = back.mail(Mail::Limits {
                endpoint,
                reading: Box::new(reading),
            });
        });
}

/// What the declared command prints, read as a reading, or nothing: a status
/// that is not a clean exit, a timeout, or stdout past its bound.
fn read(
    spec: Option<&limits::Spec>,
    variables: &[(OsString, OsString)],
    clock: &Clock,
) -> Option<Limits> {
    let command = spec?.command.as_ref()?;
    let mut started = Command::new(&command.argv.program);
    started
        .args(&command.argv.args)
        .current_dir(Path::new("/"))
        .env_clear()
        .envs(variables.iter().cloned());

    let mut out = Vec::new();
    let mut stderr = Vec::new();
    let mut dropped = false;
    let run = executor::supervise(
        (started, None),
        Streams::Separate(&mut stderr, ERROR_LIMIT, &mut dropped),
        &mut out,
        (command.max_bytes, 0),
        Duration::from_secs(u64::from(command.timeout_s)),
        &Flag::new(false),
        clock,
    )
    .ok()?;
    let clean = run.status == Status::Exited && run.exit.is_some_and(|exit| exit.success());
    if !clean {
        return None;
    }

    limits::decode(&out, clock.wall_ms()).ok()
}

#[cfg(test)]
mod tests;
