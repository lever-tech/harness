//! Tests that start processes. They have their own binary: until it execs, a
//! forked child shares every open file, and with them the session locks of
//! tests running beside it. Their child is this binary again, given
//! [`WORKER`] and the words `tests/worker.rs` reads, so no test here needs
//! another program on the machine, except the API key command's, which runs
//! through `/bin/sh` and says so when it skips without one.
//!
//! The binary has its own `main` (`harness = false` in `Cargo.toml`): the test
//! harness would take the worker's words for its own. [`harness`] runs
//! [`TESTS`] as libtest does, each on a thread named after it, and prints the
//! same result line.
mod worker;

use lh_core::argv::Argv;
use lh_core::{conversation::Status, conversation::ToolResult};
use lh_host::{
    auth::command_key,
    cancel::Flag,
    clock::{self, Clock},
    executor::{ShellCall, Streams, execute, supervise},
};
use lh_testkit::tempdir;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::Read as _,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use worker::WORKER;

/// The `lh` binary this package built, run in `dir` on its test clock.
fn lh(dir: &std::path::Path) -> std::process::Command {
    lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((first, words)) if first == WORKER => worker::run(words),
        _ => std::process::exit(harness(&args)),
    }
}

/// Every test, by name. A test function left out is dead code, which Clippy
/// refuses.
const TESTS: &[(&str, fn())] = &[
    (
        "output_exit_timeout_and_limit",
        output_exit_timeout_and_limit,
    ),
    (
        "the_command_is_one_last_argument",
        the_command_is_one_last_argument,
    ),
    (
        "a_process_that_left_the_group_keeps_the_call_exited",
        a_process_that_left_the_group_keeps_the_call_exited,
    ),
    (
        "a_view_call_keeps_stdout_raw_and_reads_stderr",
        a_view_call_keeps_stdout_raw_and_reads_stderr,
    ),
    (
        "a_view_call_reads_a_large_file_and_its_stderr_at_once",
        a_view_call_reads_a_large_file_and_its_stderr_at_once,
    ),
    (
        "a_supervised_command_reads_its_input_or_nothing",
        a_supervised_command_reads_its_input_or_nothing,
    ),
    (
        "a_file_past_its_limit_stops_the_command",
        a_file_past_its_limit_stops_the_command,
    ),
    (
        "a_command_that_closes_its_pipes_is_waited_for",
        a_command_that_closes_its_pipes_is_waited_for,
    ),
    (
        "a_stopped_command_runs_to_its_limit_then_sees_the_term",
        a_stopped_command_runs_to_its_limit_then_sees_the_term,
    ),
    (
        "a_call_inherits_the_directory_lh_runs_in",
        a_call_inherits_the_directory_lh_runs_in,
    ),
    (
        "a_shell_that_cannot_start_says_why",
        a_shell_that_cannot_start_says_why,
    ),
    (
        "the_model_reads_whole_characters_and_is_told_what_was_cut",
        the_model_reads_whole_characters_and_is_told_what_was_cut,
    ),
    (
        "key_command_prints_one_valid_key_or_fails",
        key_command_prints_one_valid_key_or_fails,
    ),
    (
        "an_input_is_the_commands_stdin_and_none_is_empty",
        an_input_is_the_commands_stdin_and_none_is_empty,
    ),
    (
        "a_command_may_read_part_of_its_input_or_none",
        a_command_may_read_part_of_its_input_or_none,
    ),
    (
        "saved_output_tells_its_size_not_its_content",
        saved_output_tells_its_size_not_its_content,
    ),
    (
        "inherited_files_and_connected_socket_are_usable_without_startup_protection",
        inherited_files_and_connected_socket_are_usable_without_startup_protection,
    ),
    (
        "binary_startup_protects_inherited_files_and_connected_socket",
        binary_startup_protects_inherited_files_and_connected_socket,
    ),
    (
        "binary_startup_protects_descriptors_above_a_lowered_soft_limit",
        binary_startup_protects_descriptors_above_a_lowered_soft_limit,
    ),
    (
        "binary_startup_also_works_with_a_clean_parent",
        binary_startup_also_works_with_a_clean_parent,
    ),
    (
        "startup_protection_preserves_all_stdio_descriptor_flag_patterns",
        startup_protection_preserves_all_stdio_descriptor_flag_patterns,
    ),
    (
        "startup_protection_marks_but_does_not_close_inherited_descriptors",
        startup_protection_marks_but_does_not_close_inherited_descriptors,
    ),
];

/// Runs the tests `args` select, as `cargo test` does, and returns the exit
/// code: a name selects the tests whose names hold it, or with `--exact` the
/// one it names, and `--skip NAME` leaves those out. libtest's other flags
/// change nothing here.
fn harness(args: &[String]) -> i32 {
    let (mut names, mut skip, mut exact) = (Vec::new(), Vec::new(), false);
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--exact" => exact = true,
            "--skip" => skip.extend(args.next()),
            // libtest's flags that take the next word.
            "--test-threads" | "--color" | "--format" | "--logfile" | "-Z" => {
                args.next();
            }
            flag if flag.starts_with('-') => {}
            name => names.push(name),
        }
    }
    let matches = |name: &str, given: &str| match exact {
        true => name == given,
        false => name.contains(given),
    };
    let chosen: Vec<_> = (TESTS.iter())
        .filter(|(name, _)| names.is_empty() || names.iter().any(|given| matches(name, given)))
        .filter(|(name, _)| !skip.iter().any(|given| matches(name, given)))
        .collect();
    println!("\nrunning {} tests", chosen.len());
    let started = Instant::now();
    let (next, failed) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let threads = thread::available_parallelism().map_or(1, |count| count.get());
    thread::scope(|scope| {
        for _ in 0..threads.min(chosen.len()) {
            scope.spawn(|| {
                while let Some((name, test)) = chosen.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // A panic names its thread, and a seeded case's replay
                    // line names the test from it.
                    let run = thread::Builder::new().name((*name).into()).spawn(*test);
                    let passed = run.unwrap().join().is_ok();
                    println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
                    if !passed {
                        failed.lock().unwrap().push(*name);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    if !failed.is_empty() {
        println!("\nfailures:");
        for name in &failed {
            println!("    {name}");
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed; 0 ignored; 0 measured; {} filtered out; finished in {:.2}s\n",
        if failed.is_empty() { "ok" } else { "FAILED" },
        chosen.len() - failed.len(),
        failed.len(),
        TESTS.len() - chosen.len(),
        started.elapsed().as_secs_f64(),
    );
    if failed.is_empty() { 0 } else { 101 }
}

/// The program the children are: this binary, which runs as `tests/worker.rs`
/// once its first word is [`WORKER`].
fn worker() -> PathBuf {
    std::env::current_exe().expect("this binary")
}
/// A program and its arguments, as a config names an environment.
fn argv(program: &Path, args: &[&str]) -> Argv {
    let args = args.iter().map(|arg| (*arg).to_owned()).collect();
    Argv {
        program: program.to_owned(),
        args,
    }
}
/// The environment a call runs through: the worker, then `steps`.
fn environment(steps: &[&str]) -> Argv {
    argv(&worker(), &[&[WORKER], steps].concat())
}
/// A program that runs `steps`.
fn command(steps: &[&str]) -> Command {
    let mut command = Command::new(worker());
    command.arg(WORKER).args(steps);
    command
}
/// A call of `command`, run through `environment`.
fn shell_call(environment: &Argv, command: &str, timeout: u32) -> ShellCall {
    ShellCall {
        tool_call_id: "call".into(),
        command: command.into(),
        environment: environment.clone(),
        timeout,
        input: None,
        output: None,
        view: false,
    }
}
/// Runs `steps`, the last of them the command, and reports it as output 7,
/// with the output in memory.
fn run(steps: &[&str], timeout: u32, limit: usize, flag: &Flag) -> (ToolResult, String) {
    run_in(steps, timeout, (limit, 64 * 1024), flag)
}
fn run_in(
    steps: &[&str],
    timeout: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let (command, steps) = steps.split_last().expect("a command");
    let call = shell_call(&environment(steps), command, timeout);
    run_call((&call, None), bounds, flag)
}
fn run_with(
    environment: &Argv,
    command: &str,
    timeout: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let call = shell_call(environment, command, timeout);
    run_call((&call, None), bounds, flag)
}
fn run_call(
    (call, stdin): (&ShellCall, Option<&File>),
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let mut output = Vec::new();
    // A test clock the command moves through `LH_CLOCK`.
    let dir = tempdir();
    let file = dir.path().join("clock");
    // The executor clears the environment; the lh passes PATH in real runs.
    let environment = [
        ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
        (OsString::from(clock::VARIABLE), file.clone().into()),
    ];
    let clock = Clock::test(Some(file));
    let run = execute(
        (call, stdin),
        (&environment, None),
        &mut output,
        &mut Vec::new(),
        bounds,
        flag,
        &clock,
    )
    .unwrap();
    assert_eq!(output.len(), run.total);
    run.report((call.output.as_deref(), call.timeout), 7, None)
}
/// Runs `steps`, the last of them the command, with `input` as its stdin.
fn feed(steps: &[&str], timeout: u32, input: &[u8]) -> (ToolResult, String) {
    let (command, steps) = steps.split_last().expect("a command");
    let dir = tempdir();
    let path = dir.path().join("tool-3.bin");
    std::fs::write(&path, input).unwrap();
    let call = ShellCall {
        input: Some("3".into()),
        ..shell_call(&environment(steps), command, timeout)
    };
    let stdin = File::open(&path).unwrap();
    run_call(
        (&call, Some(&stdin)),
        (1 << 20, 64 * 1024),
        &Flag::new(false),
    )
}

fn output_exit_timeout_and_limit() {
    let flag = Flag::new(false);
    // A command that leaves a process behind: the group goes with the call.
    let dir = tempdir();
    let left = dir.path().join("left");
    let orphan = format!("orphan={}", left.display());
    for (i, (steps, timeout, limit, expected)) in [
        (
            &["stdout=hello", "stderr=error", "exit=7"][..],
            1,
            1024,
            Status::Exited,
        ),
        (&["clock=1000", "spin"][..], 1, 1024, Status::Timeout),
        (&["flood"][..], 1, 32, Status::Limit),
        (&[orphan.as_str()][..], 1, 1024, Status::Exited),
    ]
    .into_iter()
    .enumerate()
    {
        let (result, text) = run(steps, timeout, limit, &flag);
        assert_eq!(result.status, expected);
        assert!(result.output_bytes <= limit);
        if i == 0 {
            assert_eq!(text, "exit 7\n\nhelloerror");
            assert_eq!(result.exit_code, Some(7));
        }
        if i == 1 {
            assert_eq!(text, "timed out\ntime limit 1s; timeout can be up to 1800");
        }
        if i == 2 {
            assert_eq!(result.error.as_deref(), Some("OutputLimit"));
        }
    }
    let pid: libc::pid_t = fs::read_to_string(&left).unwrap().parse().unwrap();
    // SAFETY: signal 0 only asks whether the process exists.
    let gone = lh_testkit::until(|| unsafe { libc::kill(pid, 0) } != 0);
    assert!(
        gone,
        "the process the command left, {pid}, outlived the call"
    );
}
fn a_process_that_left_the_group_keeps_the_call_exited() {
    // Like `ssh -f`: the command exits 0, and a process in a group of its
    // own still holds the output. The wait for it is real time, a second.
    let dir = tempdir();
    let left = dir.path().join("left");
    let escape = format!("escape={}", left.display());
    let call = shell_call(&environment(&["stdout=up"]), &escape, 5);
    let mut output = Vec::new();
    let run = execute(
        (&call, None),
        (&[], None),
        &mut output,
        &mut Vec::new(),
        (1024, 1024),
        &Flag::new(false),
        &Clock::default(),
    );
    let pid: libc::pid_t = fs::read_to_string(&left).unwrap().parse().unwrap();
    // SAFETY: the PID file names the process this test left; it is ended.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let (result, text) = run.unwrap().report((None, 5), 7, None);
    assert_eq!(
        (result.status, result.exit_code, result.error.as_deref()),
        (Status::Exited, Some(0), None)
    );
    assert_eq!(
        text,
        "exit 0\na process that left the group still holds the output; it was left running\n\nup"
    );
}
fn the_command_is_one_last_argument() {
    // The words before the command are the environment's own, so the last
    // bracket is the command alone, unparsed: `;`, quotes, and `$` and all.
    let flag = Flag::new(false);
    let steps = ["args", "zero", "one", "two; 'three' $HOME"];
    let (_, text) = run(&steps, 5, 1024, &flag);
    assert_eq!(text, "exit 0\n\n[zero][one][two; 'three' $HOME]");
}
fn a_view_call_keeps_stdout_raw_and_reads_stderr() {
    // Directly, and through a wrapper: a process of its own in between.
    for steps in [
        &[r"stdout=\x89PNG\r\n\x1a\n\0", "stderr=noise"][..],
        &["wrap", r"stdout=\x89PNG\r\n\x1a\n\0", "stderr=noise"][..],
    ] {
        view_png(steps);
    }
}
fn view_png(steps: &[&str]) {
    let (command, steps) = steps.split_last().expect("a command");
    let call = ShellCall {
        view: true,
        ..shell_call(&environment(steps), command, 10)
    };
    let (mut text, mut file) = (Vec::new(), Vec::new());
    let clock = Clock::test(None);
    let run = execute(
        (&call, None),
        (&[], None),
        &mut text,
        &mut file,
        (1024, 1024),
        &Flag::new(false),
        &clock,
    )
    .unwrap();
    assert_eq!(
        (text, file),
        (b"noise".to_vec(), b"\x89PNG\r\n\x1a\n\0".to_vec())
    );
    let (result, text) = run.report((None, call.timeout), 0, Some("attached: x"));
    assert_eq!(
        (result.status, text.as_str()),
        (Status::Exited, "exit 0\nattached: x\n\nnoise")
    );
}
fn a_view_call_reads_a_large_file_and_its_stderr_at_once() {
    // 8 MiB of file and 1 MiB of text written together, each far past what a
    // pipe holds: a capture that read one pipe to its end before the other
    // would stall, and fail at the hang bound with nothing to show.
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let (mut text, mut file) = (Vec::new(), Vec::new());
        let run = supervise(
            (command(&["large=8:1"]), None),
            Streams::Apart(&mut file, 8 << 20),
            &mut text,
            (2 << 20, 1024),
            Duration::from_secs(20),
            &Flag::new(false),
            &Clock::test(None),
        );
        let _ = done.send((run.unwrap().status, file.len(), text.len()));
    });
    let captured = finished
        .recv_timeout(lh_testkit::HANG)
        .expect("the capture stalled");
    assert_eq!(captured, (Status::Exited, 8 << 20, 1 << 20));
}
fn a_supervised_command_reads_its_input_or_nothing() {
    let tmp = tempdir();
    let path = tmp.path().join("input");
    std::fs::write(&path, "given").unwrap();
    for (input, expected) in [(None, "null"), (Some(File::open(&path).unwrap()), "given")] {
        let mut text = Vec::new();
        let run = supervise(
            (command(&["input"]), input),
            Streams::Stdout,
            &mut text,
            (1024, 1024),
            Duration::from_secs(20),
            &Flag::new(false),
            &Clock::test(None),
        )
        .unwrap();
        assert_eq!(run.status, Status::Exited);
        assert_eq!(String::from_utf8(text).unwrap().trim_end(), expected);
    }
}
fn a_file_past_its_limit_stops_the_command() {
    let mut file = Vec::new();
    let run = supervise(
        (command(&["zeros=5000", "hang"]), None),
        Streams::Apart(&mut file, 1000),
        &mut Vec::new(),
        (1024, 1024),
        Duration::from_secs(20),
        &Flag::new(false),
        &Clock::test(None),
    )
    .unwrap();
    assert_eq!(
        (run.status, run.error, file.len()),
        (Status::Limit, Some("FileLimit"), 1000)
    );
}
fn a_command_that_closes_its_pipes_is_waited_for() {
    // The pipes of a merged call, then the text of a view call: each ends
    // before the command does, and the call still waits for the command, to
    // its time limit here. That an ended pipe is not spun on meanwhile is the
    // executor's own unit test.
    for (view, steps) in [
        (false, &["close=1,2", "clock=1000", "hang"][..]),
        (true, &["close=2", "clock=1000", "hang"][..]),
    ] {
        let dir = tempdir();
        let moved = dir.path().join("clock");
        let mut command = command(steps);
        command.env(clock::VARIABLE, &moved);
        let mut file = Vec::new();
        let streams = match view {
            true => Streams::Apart(&mut file, 1000),
            false => Streams::Merged,
        };
        let run = supervise(
            (command, None),
            streams,
            &mut Vec::new(),
            (1024, 1024),
            Duration::from_secs(1),
            &Flag::new(false),
            &Clock::test(Some(moved)),
        )
        .unwrap();
        assert_eq!(run.status, Status::Timeout, "{steps:?}");
    }
}
fn a_stopped_command_runs_to_its_limit_then_sees_the_term() {
    let flag = Flag::new(false);
    // Stopped is not exited; at the limit, CONT lets the TERM through.
    let (result, text) = run(&["stop"], 1, 1024, &flag);
    assert_eq!(result.status, Status::Timeout, "{text:?} {result:?}");
    assert!(text.ends_with("bye"), "{text:?}");
}
fn a_call_inherits_the_directory_lh_runs_in() {
    // Nothing sets a directory on the child: every OS gives it its parent's.
    let (result, text) = run(&["cwd"], 5, 1024, &Flag::new(false));
    assert_eq!(result.status, Status::Exited);
    let here = std::env::current_dir().expect("a directory");
    assert_eq!(text, format!("exit 0\n\n{}\n", here.display()));
}
fn a_shell_that_cannot_start_says_why() {
    let flag = Flag::new(false);
    let cwd = std::env::temp_dir();
    // A directory exists but cannot be executed, and the command never runs.
    let program = Path::new(cwd.to_str().unwrap());
    let (result, text) = run_with(&argv(program, &[]), "pwd", 1, (1024, 1024), &flag);
    assert_eq!(
        (result.status, result.error.as_deref()),
        (Status::Failed, Some("SpawnFailed"))
    );
    let (first, reason) = text.split_once('\n').unwrap();
    assert_eq!(first, "the shell failed to start");
    assert!(reason.contains("os error"), "{text:?}");
}
fn the_model_reads_whole_characters_and_is_told_what_was_cut() {
    let flag = Flag::new(false);
    let run = |steps: &[&str], keep| run_in(steps, 5, (1 << 20, keep), &flag);
    let (_, text) = run(&[r"stdout=a\xffb"], 1024);
    let full = "the whole output is input \"7\"";
    assert_eq!(
        text,
        "exit 0\nnot UTF-8: shown with U+FFFD; the exact bytes are input \"7\"\n\na\u{fffd}b"
    );
    // 3000 three-byte characters in one line: both cuts fall inside one.
    let (result, text) = run(&["euros=3000"], 4096);
    assert_eq!(result.output_bytes, 9000);
    let (head, tail) = ("€".repeat(1024 / 3), "€".repeat(3072 / 3));
    let omitted = 9000 - head.len() - tail.len();
    let gap = format!("\n[{omitted} bytes omitted; {full}]\n");
    assert_eq!(text, format!("exit 0\n\n{head}{gap}{tail}"));
    // 300 of them fit, though the head ends inside one.
    let (_, text) = run(&["euros=300"], 1024);
    assert_eq!(text, format!("exit 0\n\n{}", "€".repeat(300)));
    // Lines are cut at line ends, and counted.
    let (_, text) = run(&["lines=10000"], 1024);
    let (_, output) = text.split_once("\n\n").unwrap();
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[0], "1");
    assert_eq!(*lines.last().unwrap(), "10000");
    let gap = lines.iter().position(|line| line.starts_with('[')).unwrap();
    let (before, after): (usize, usize) = (
        lines[gap - 1].parse().unwrap(),
        lines[gap + 1].parse().unwrap(),
    );
    assert_eq!(
        lines[gap],
        format!("[{} lines omitted; {full}]", after - before - 1)
    );
    // Short output is whole.
    let (_, text) = run(&["lines=3"], 1024);
    assert_eq!(text, "exit 0\n\n1\n2\n3\n");
}
fn key_command_prints_one_valid_key_or_fails() {
    // A key command is shell text: this test needs `/bin/sh`, and uses its
    // built-ins and this binary, nothing else.
    if !Path::new("/bin/sh").is_file() {
        eprintln!("skipping: /bin/sh, which runs a key command, is not available");
        return;
    }
    let hang = format!("exec '{}' {WORKER} hang", worker().display());
    let dir = tempdir();
    let file = dir.path().join("clock");
    let clock = Clock::test(Some(file.clone()));
    let (cwd, minute) = (dir.path(), Duration::from_secs(60));
    let key = |command: &str| command_key(command, cwd, minute, &Flag::new(false), &clock);
    assert_eq!(
        key("printf 'synthetic-key\\n'; echo noise >&2").unwrap(),
        "synthetic-key"
    );
    for bad in [
        "printf ''",
        "printf 'a b'",
        "printf a; exit 1",
        // Past the most a key command may print.
        "printf '%9000s' a",
    ] {
        assert!(key(bad).is_err(), "{bad}");
    }
    // The limit given is the limit.
    let late = format!("echo 60000 > '{}'; {hang}", file.display());
    assert_eq!(key(&late).unwrap_err().name(), "ApiKeyCommandFailed");
    let cancelled = command_key(&hang, cwd, minute, &Flag::new(true), &clock);
    assert_eq!(cancelled.unwrap_err().name(), "Cancelled");
}
fn an_input_is_the_commands_stdin_and_none_is_empty() {
    // Directly, and through a wrapper.
    for steps in [&["cat"][..], &["wrap", "cat"][..]] {
        let (result, text) = feed(steps, 5, b"one\ntwo\n");
        assert_eq!(
            (result.status, text.as_str()),
            (Status::Exited, "exit 0\n\none\ntwo\n")
        );
    }
    let (_, text) = run(&["cat"], 5, 1024, &Flag::new(false));
    assert_eq!(text, "exit 0");
}
fn a_command_may_read_part_of_its_input_or_none() {
    let large = vec![b'x'; 8 << 20];
    // It stops reading early: nothing waits on the rest.
    let (result, text) = feed(&["cat=1"], 5, &large);
    assert_eq!(
        (result.status, text.as_str()),
        (Status::Exited, "exit 0\n\nx")
    );
    // It reads none and sleeps: the time limit still stops it.
    let (result, _) = feed(&["clock=1000", "hang"], 1, &large);
    assert_eq!(result.status, Status::Timeout);
}
fn saved_output_tells_its_size_not_its_content() {
    let call = ShellCall {
        output: Some("listing".into()),
        ..shell_call(&environment(&[]), r"stdout=a\xff\nb\nc", 5)
    };
    let (result, text) = run_call((&call, None), (1 << 20, 1024), &Flag::new(false));
    assert_eq!(result.output_bytes, 6);
    assert_eq!(
        text,
        "exit 0\noutput saved as \"listing\": 6 bytes, 2 lines"
    );
}

/// Reuse the binary fixture's HOME/config/state isolation for the bootstrap
/// too. Every descendant inherits these private directories, including the
/// worker that execute/supervise starts with its scrubbed environment.
fn fd_worker(dir: &Path) -> Command {
    let fixture = crate::lh(dir);
    let mut command = Command::new(worker());
    command.arg(WORKER).current_dir(dir);
    for (name, value) in fixture.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    for name in [
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_DIRS",
        "TMPDIR",
    ] {
        command.env(name, dir);
    }
    command
}

/// A panic or timeout still kills and reaps the bootstrap/exec'd binary.
struct FdChild(Child);
impl Drop for FdChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Files avoid pipe-reader threads or unbounded EOF waits on a leaked socket.
/// Output and waits are bounded; RAII cleans up even on an assertion failure.
fn fd_output(dir: &Path, command: &mut Command) -> Output {
    fs::write(dir.join("stdin"), "fd-hygiene prompt\n").unwrap();
    command
        .stdin(Stdio::from(File::open(dir.join("stdin")).unwrap()))
        .stdout(Stdio::from(File::create(dir.join("stdout")).unwrap()))
        .stderr(Stdio::from(File::create(dir.join("stderr")).unwrap()));
    let mut child = FdChild(command.spawn().unwrap());
    assert!(
        lh_testkit::until(|| child.0.try_wait().unwrap().is_some()),
        "FD fixture child timed out"
    );
    let status = child.0.wait().unwrap();
    let read = |name| {
        let mut bytes = Vec::new();
        File::open(dir.join(name))
            .unwrap()
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() <= 64 * 1024, "FD fixture output limit");
        bytes
    };
    Output {
        status,
        stdout: read("stdout"),
        stderr: read("stderr"),
    }
}

/// The closed probe uses real inheritable descriptors through the actual
/// built lh. Open is the unprotected positive control; marked also proves
/// the helper leaves descriptors usable in-process. Clean supplies CLOEXEC.
fn inherited_fd_case(mode: &str, probe: &str) {
    let protected = probe == "closed";
    let dir = tempdir();
    let path = dir.path();
    let socket = path.join("fd-socket");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let source = path.join("fd-source");
    fs::write(&source, b"Synthetic inherited descriptor\n").unwrap();
    let manifest = path.join("fd-manifest");
    let mut command = fd_worker(path);
    command
        .arg(format!("fd-bootstrap={mode}"))
        .arg(&source)
        .arg(&socket)
        .arg(&manifest);
    let peer = if protected {
        let peer = lh_testkit::Peer::start(vec![
            lh_testkit::response(&lh_testkit::chat(Some(serde_json::json!([
                lh_testkit::call(0, "fd-probe", "probe")
            ])))),
            lh_testkit::response(&lh_testkit::chat(None)),
        ]);
        lh_testkit::write(
            &path.join("config"),
            lh_testkit::config(serde_json::json!({
                "endpoint": peer.url,
                "model": "fixture",
                "wire": "chat_completions",
                "environment": [worker(), WORKER, "fd-probe=closed"],
                "policy": {"shell": "allow"},
            })),
        );
        let launcher = crate::lh(path);
        command.arg(launcher.get_program()).args([
            "run",
            "--config",
            "config",
            "--session",
            "./session",
            "--prompt-file",
            "-",
        ]);
        Some(peer)
    } else {
        command
            .arg(worker())
            .arg(WORKER)
            .arg(format!("fd-probe={probe}"));
        None
    };
    let output = fd_output(path, &mut command);
    assert!(
        output.status.success(),
        "{mode}, protected={protected}: {output:?}"
    );
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    let entries: Vec<(i32, i32)> = serde_json::from_value(manifest["fds"].clone()).unwrap();
    assert_eq!(entries.len(), 3);
    for ((fd, flags), minimum) in entries.iter().zip([8, 300, 400]) {
        assert!(*fd >= minimum);
        assert_eq!(
            flags & libc::FD_CLOEXEC,
            if mode == "clean" { libc::FD_CLOEXEC } else { 0 },
            "fd {fd} flags before exec"
        );
    }
    if mode == "limited" {
        assert_eq!(manifest["soft_limit"], 64);
        assert!(entries[2].0 >= 400);
    }
    // The bootstrap has already connected before it execs; after it exits,
    // accept and read cannot wait for a late connection or a living writer.
    let (stream, _) = listener.accept().expect("the bootstrap connected");
    // The writer has exited. A retained writer is a fixture failure, not a
    // reason to wait; this also avoids SO_RCVTIMEO on a disconnected Unix peer.
    stream.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    stream.take(2).read_to_end(&mut bytes).unwrap();
    if let Some(peer) = peer {
        assert!(bytes.is_empty(), "inherited socket received {bytes:?}");
        assert_eq!(output.stdout, b"finished\n");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(
            fs::read(path.join("session/tool-0.bin")).unwrap(),
            b"fd-probe: closed\nfd-probe: stderr\n"
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("fd-probe: closed"));
    } else {
        assert_eq!(bytes, b"X", "the in-process socket must remain writable");
        assert_eq!(output.stdout, format!("fd-probe: {probe}\n").as_bytes());
        assert_eq!(output.stderr, b"fd-probe: stderr\n");
    }
}

fn inherited_files_and_connected_socket_are_usable_without_startup_protection() {
    for mode in ["inherit", "limited"] {
        inherited_fd_case(mode, "open");
    }
}

fn binary_startup_protects_inherited_files_and_connected_socket() {
    inherited_fd_case("inherit", "closed");
}

fn binary_startup_protects_descriptors_above_a_lowered_soft_limit() {
    inherited_fd_case("limited", "closed");
}

fn binary_startup_also_works_with_a_clean_parent() {
    inherited_fd_case("clean", "closed");
}

fn startup_protection_preserves_all_stdio_descriptor_flag_patterns() {
    let dir = tempdir();
    let output = fd_output(dir.path(), fd_worker(dir.path()).arg("fd-stdio"));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fd-stdio: unchanged\n");
    assert_eq!(output.stderr, b"fd-stdio: stderr\n");
}

fn startup_protection_marks_but_does_not_close_inherited_descriptors() {
    for mode in ["inherit", "limited"] {
        inherited_fd_case(mode, "marked");
    }
}
