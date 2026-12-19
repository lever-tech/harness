//! The declared command's bounds: what it prints, how much it may print, how
//! long it may run, and how often.
use super::*;
use lh_core::argv::Argv;
use lh_testkit::{HANG, tempdir};
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    time::Duration,
};

/// How often a test looks at a run, in real time: only the look is real.
const POLL: Duration = Duration::from_millis(5);

/// A command running `script` through `/bin/sh -c`.
fn shell(script: &str, timeout_s: u32, max_bytes: usize) -> limits::Command {
    let argv = Argv::try_from(vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
    ])
    .unwrap();

    limits::Command {
        argv,
        timeout_s,
        max_bytes,
        interval_s: limits::INTERVAL_S,
    }
}

/// The spec of one command, as a file would declare it.
fn spec(command: limits::Command) -> limits::Spec {
    limits::Spec {
        headers: Vec::new(),
        command: Some(command),
    }
}

fn read(spec: &limits::Spec, clock: &Clock) -> Option<Limits> {
    super::read(Some(spec), &[], clock)
}

#[test]
fn what_the_command_prints_on_stdout_is_the_reading() {
    let clock = Clock::test(None);
    let body = r#"{"windows": [{"label": "5h", "used": 0.37}, {"label": "7d", "used": 0.12}]}"#;
    let command = shell(&format!("printf %s '{body}'"), 5, 16384);
    let reading = read(&spec(command), &clock).expect("a reading");

    assert_eq!(reading.windows.len(), 2);
    assert_eq!(
        reading.line(clock.wall()).as_deref(),
        Some("5h 37% · 7d 12%")
    );

    // Prose is not the documented JSON, and neither is a failed status.
    let prose = shell("printf 'the plan is fine'", 5, 16384);
    assert!(read(&spec(prose), &clock).is_none());
    let failing = shell("printf '{}'; exit 3", 5, 16384);
    assert!(read(&spec(failing), &clock).is_none());
    // What it wrote to stderr never reaches the reading.
    let noisy = shell(
        r#"printf 'warning: off the plan' >&2; printf '{"windows":[{"label":"5h","used":0.37}]}'"#,
        5,
        16384,
    );
    let reading = read(&spec(noisy), &clock).expect("a reading");
    let line = reading.line(clock.wall()).unwrap();

    assert_eq!(line, "5h 37%");
}

#[test]
fn a_run_is_bounded_by_the_bytes_it_may_print() {
    let clock = Clock::test(None);
    // A JSON far past the bound is cut where the bound says, so it is no
    // reading: the first bytes of an object are not one.
    let loud = shell(
        r#"printf '{"windows":['; head -c 200000 /dev/zero | tr '\0' ' '"#,
        5,
        512,
    );

    assert!(read(&spec(loud), &clock).is_none());
}

#[test]
fn a_run_is_bounded_by_its_deadline() {
    let clock = Clock::test(None);
    let marker = tempdir();
    let ready = marker.path().join("ready");
    // It says it started, then outlasts any deadline the test waits for.
    let slow = format!("printf ready > '{}'; exec sleep 100", ready.display());
    let spec = spec(shell(&slow, 5, 16384));
    let (sender, reading) = mpsc::channel();
    let moving = clock.clone();
    let running = std::thread::spawn(move || {
        sender.send(super::read(Some(&spec), &[], &moving)).unwrap();
    });

    // The clock only moves once the run has begun: a deadline before it would
    // race a command that had not started.
    let mut waited = Duration::ZERO;
    while !ready.exists() {
        assert!(waited < HANG, "the command never started");
        std::thread::sleep(POLL);
        waited += POLL;
    }
    clock.advance(Duration::from_secs(6));

    let mut waited = Duration::ZERO;
    let mut ended = None;
    while ended.is_none() {
        assert!(waited < HANG, "the run never ended");
        match reading.recv_timeout(POLL) {
            Ok(none) => ended = Some(none),
            Err(RecvTimeoutError::Timeout) => waited += POLL,
            Err(error) => panic!("the run never answered: {error}"),
        }
    }
    running.join().unwrap();
    // Past its deadline it said nothing, and the process is gone.
    assert!(ended.unwrap().is_none());
}

#[test]
fn the_interval_counts_from_the_run_that_began() {
    let runs = Runs::default();

    assert!(
        runs.due(Wall::from_millis(1_000), 60),
        "the first run is always due"
    );
    assert!(
        !runs.due(Wall::from_millis(1_000 + 59_999), 60),
        "the interval has not passed"
    );
    assert!(
        runs.due(Wall::from_millis(1_000 + 60_000), 60),
        "the interval has passed"
    );
    // Two requests at once say one run: the mark is taken as it begins.
    assert!(!runs.due(Wall::from_millis(1_000 + 60_000), 60));
}

#[test]
fn a_provider_that_declares_no_command_runs_nothing() {
    let clock = Clock::test(None);
    let headers_only = limits::Spec {
        headers: vec![limits::WindowSpec {
            label: "5h".into(),
            used: "x-used".into(),
            scale: limits::Scale::Percent,
            reset: None,
        }],
        command: None,
    };

    assert!(read(&headers_only, &clock).is_none());
}
