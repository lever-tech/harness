//! Tests that start processes. They have their own binary: until it execs, a
//! forked child shares every open file, and with them the session locks of
//! tests running beside it.
mod support;

use lh::{
    auth::command_key,
    cancel::Flag,
    clock::{self, Clock},
    conversation::Status,
    conversation::ToolResult,
    executor::{Argv, Input, ShellCall, Streams, execute, supervise},
};
use std::{ffi::OsString, fs::File, path::Path, process::Command, sync::Arc, time::Duration};
use support::tempdir;

/// Runs `command` and reports it as output 7, with the output in memory.
fn run(command: &str, timeout_s: u32, limit: usize, flag: &Flag) -> (ToolResult, String) {
    run_in(
        command,
        &std::env::temp_dir(),
        timeout_s,
        (limit, 64 * 1024),
        flag,
    )
}
fn run_in(
    command: &str,
    cwd: &Path,
    timeout_s: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    run_with(&["/bin/sh", "-c"], command, cwd, timeout_s, bounds, flag)
}
/// The environment `argv`.
fn environment(argv: &[&str]) -> Argv {
    let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
    argv.try_into().unwrap()
}
/// A wrapper in front of `/bin/sh -c`, as `ssh` or `docker exec -i` would
/// be: a process of its own between lh and the command.
const WRAPPER: [&str; 4] = ["/bin/sh", "-c", "/bin/sh -c \"$1\"; exit $?", "wrapper"];
fn run_with(
    argv: &[&str],
    command: &str,
    cwd: &Path,
    timeout_s: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let call = ShellCall {
        tool_call_id: "call".into(),
        command: command.into(),
        description: String::new(),
        cwd: cwd.into(),
        environment: environment(argv),
        timeout_s,
        input: None,
        output: None,
        view: false,
    };
    run_call(&call, bounds, flag)
}
fn run_call(call: &ShellCall, bounds: (usize, usize), flag: &Flag) -> (ToolResult, String) {
    let mut output = Vec::new();
    // A test clock the command moves through `LH_CLOCK`.
    let dir = tempdir();
    let file = dir.path().join("clock");
    // The executor clears the environment; awk and sleep need PATH, which the
    // lh passes in real runs.
    let environment = [
        ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
        (OsString::from(clock::VARIABLE), file.clone().into()),
    ];
    let clock = Clock::test(Some(file));
    let run = execute(
        call,
        &environment,
        &mut output,
        &mut Vec::new(),
        bounds,
        flag,
        &clock,
    )
    .unwrap();
    assert_eq!(output.len(), run.total);
    run.report((call.output.as_deref(), call.timeout_s), 7, None)
}
/// Runs `command` with `input` as its stdin, through `argv`.
fn feed(argv: &[&str], command: &str, timeout_s: u32, input: &[u8]) -> (ToolResult, String) {
    let dir = tempdir();
    let path = dir.path().join("tool-3.bin");
    std::fs::write(&path, input).unwrap();
    let call = ShellCall {
        input: Some(Input {
            name: "3".into(),
            bytes: input.len() as u64,
            file: Arc::new(File::open(&path).unwrap()),
        }),
        environment: environment(argv),
        ..shell_call(command, timeout_s)
    };
    run_call(&call, (1 << 20, 64 * 1024), &Flag::new(false))
}
fn shell_call(command: &str, timeout_s: u32) -> ShellCall {
    ShellCall {
        tool_call_id: "call".into(),
        command: command.into(),
        description: String::new(),
        cwd: std::env::temp_dir(),
        environment: environment(&["/bin/sh", "-c"]),
        timeout_s,
        input: None,
        output: None,
        view: false,
    }
}

#[test]
fn output_exit_timeout_and_limit() {
    let flag = Flag::new(false);
    for (i, (command, timeout, limit, expected)) in [
        (
            "printf hello; printf error >&2; exit 7",
            1,
            1024,
            Status::Exited,
        ),
        (
            "echo 1000 > \"$LH_CLOCK\"; while :; do :; done",
            1,
            1024,
            Status::Timeout,
        ),
        ("while :; do printf 0123456789; done", 1, 32, Status::Limit),
        ("sleep 30 & exit 0", 1, 1024, Status::Exited),
    ]
    .into_iter()
    .enumerate()
    {
        let (result, text) = run(command, timeout, limit, &flag);
        assert_eq!(result.status, expected);
        assert!(result.output_bytes <= limit);
        if i == 0 {
            assert_eq!(text, "exit 7\n\nhelloerror");
            assert_eq!(result.exit_code, Some(7));
        }
        if i == 1 {
            assert_eq!(
                text,
                "timed out\ntime limit 1s; timeout_s can be up to 1800"
            );
        }
        if i == 2 {
            assert_eq!(result.error.as_deref(), Some("OutputLimit"));
        }
    }
}
#[test]
fn the_command_is_one_last_argument() {
    let argv = [
        "/bin/sh",
        "-c",
        "printf '[%s]' \"$0\" \"$@\"",
        "zero",
        "one",
    ];
    let cwd = std::env::temp_dir();
    let flag = Flag::new(false);
    let (_, text) = run_with(&argv, "two; 'three' $HOME", &cwd, 5, (1024, 1024), &flag);
    assert_eq!(text, "exit 0\n\n[zero][one][two; 'three' $HOME]");
}
#[test]
fn a_view_call_keeps_stdout_raw_and_reads_stderr() {
    // Directly, and through a wrapper.
    for argv in [&["/bin/sh", "-c"][..], &WRAPPER] {
        view_png(argv);
    }
}
fn view_png(argv: &[&str]) {
    let call = ShellCall {
        command: r"printf '\211PNG\r\n\032\n\000'; printf noise >&2".into(),
        environment: environment(argv),
        view: true,
        ..shell_call("", 10)
    };
    let (mut text, mut file) = (Vec::new(), Vec::new());
    let clock = Clock::test(None);
    let run = execute(
        &call,
        &[],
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
    let (result, text) = run.report((None, call.timeout_s), 0, Some("attached: x"));
    assert_eq!(
        (result.status, text.as_str()),
        (Status::Exited, "exit 0\nattached: x\n\nnoise")
    );
}
#[test]
fn a_view_call_reads_a_large_file_and_its_stderr_at_once() {
    // 64 MiB of file and 8 MiB of text together, on the system's clock: a
    // slow capture times out, a stuck one never ends.
    let mut command = Command::new("/bin/sh");
    let script = "head -c 8388608 /dev/zero >&2 & head -c 67108864 /dev/zero; wait";
    command.arg("-c").arg(script);
    let (mut text, mut file) = (Vec::new(), Vec::new());
    let started = std::time::Instant::now();
    let run = supervise(
        (command, None),
        Streams::Apart(&mut file, 64 << 20),
        &mut text,
        (16 << 20, 1024),
        Duration::from_secs(20),
        &Flag::new(false),
        &Clock::default(),
    )
    .unwrap();
    assert_eq!(run.status, Status::Exited);
    assert_eq!((file.len(), text.len()), (64 << 20, 8 << 20));
    assert!(started.elapsed() < Duration::from_secs(10));
}
#[test]
fn a_supervised_command_reads_its_input_or_nothing() {
    let tmp = tempdir();
    let path = tmp.path().join("input");
    std::fs::write(&path, "given").unwrap();
    for (input, expected) in [(None, "null"), (Some(File::open(&path).unwrap()), "given")] {
        let mut command = Command::new("/bin/sh");
        let script = "if [ /dev/stdin -ef /dev/null ]; then echo null; else cat; fi";
        command.arg("-c").arg(script);
        let mut text = Vec::new();
        let run = supervise(
            (command, input),
            Streams::Stdout,
            &mut text,
            (1024, 1024),
            Duration::from_secs(20),
            &Flag::new(false),
            &Clock::default(),
        )
        .unwrap();
        assert_eq!(run.status, Status::Exited);
        assert_eq!(String::from_utf8(text).unwrap().trim_end(), expected);
    }
}
#[test]
fn a_file_past_its_limit_stops_the_command() {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg("head -c 5000 /dev/zero; sleep 5");
    let mut file = Vec::new();
    let run = supervise(
        (command, None),
        Streams::Apart(&mut file, 1000),
        &mut Vec::new(),
        (1024, 1024),
        Duration::from_secs(20),
        &Flag::new(false),
        &Clock::default(),
    )
    .unwrap();
    assert_eq!(
        (run.status, run.error, file.len()),
        (Status::Limit, Some("FileLimit"), 1000)
    );
}
#[test]
fn a_command_that_closes_its_pipes_is_waited_for_not_spun_on() {
    // This thread's CPU time, in ms.
    fn cpu_ms() -> i64 {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `t` is a live timespec for the call.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
        t.tv_sec * 1000 + t.tv_nsec / 1_000_000
    }
    for (view, script) in [
        (false, "exec >/dev/null 2>&1; sleep 1"),
        (true, "exec 2>&-; sleep 1"),
    ] {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        let mut file = Vec::new();
        let streams = match view {
            true => Streams::Apart(&mut file, 1000),
            false => Streams::Merged,
        };
        let before = cpu_ms();
        let run = supervise(
            (command, None),
            streams,
            &mut Vec::new(),
            (1024, 1024),
            Duration::from_secs(20),
            &Flag::new(false),
            &Clock::default(),
        )
        .unwrap();
        assert_eq!(run.status, Status::Exited);
        let spent = cpu_ms() - before;
        assert!(spent < 300, "{script}: {spent} ms of CPU for a 1 s sleep");
    }
}
#[test]
fn a_stopped_command_runs_to_its_limit_then_sees_the_term() {
    let flag = Flag::new(false);
    // Stopped is not exited; at the limit, CONT lets the TERM through.
    let (result, text) = run(
        "trap 'printf bye; exit 0' TERM; echo 1000 > \"$LH_CLOCK\"; kill -STOP $$",
        1,
        1024,
        &flag,
    );
    assert_eq!(result.status, Status::Timeout, "{text:?} {result:?}");
    assert!(text.ends_with("bye"), "{text:?}");
}
#[test]
fn a_missing_cwd_is_named() {
    let flag = Flag::new(false);
    let missing = std::env::temp_dir().join("lh-missing-cwd");
    let (result, text) = run_in("pwd", &missing, 1, (1024, 1024), &flag);
    assert_eq!(
        (result.status, result.error.as_deref()),
        (Status::Failed, Some("SpawnFailed"))
    );
    let note = format!("\ncwd {} is not a directory", missing.display());
    assert_eq!(text, "the shell failed to start".to_owned() + &note);
}
#[test]
fn a_shell_that_cannot_start_says_why() {
    let flag = Flag::new(false);
    let cwd = std::env::temp_dir();
    // A directory exists but cannot be executed.
    let program = cwd.to_str().unwrap();
    let (result, text) = run_with(&[program], "pwd", &cwd, 1, (1024, 1024), &flag);
    assert_eq!(
        (result.status, result.error.as_deref()),
        (Status::Failed, Some("SpawnFailed"))
    );
    let (first, reason) = text.split_once('\n').unwrap();
    assert_eq!(first, "the shell failed to start");
    assert!(reason.contains("os error"), "{text:?}");
}
#[test]
fn the_model_reads_whole_characters_and_is_told_what_was_cut() {
    let flag = Flag::new(false);
    let run = |command, keep| run_in(command, &std::env::temp_dir(), 5, (1 << 20, keep), &flag);
    let (_, text) = run("printf 'a\\377b'", 1024);
    let full = "the whole output is input \"7\"";
    assert_eq!(
        text,
        "exit 0\nnot UTF-8: shown with U+FFFD; the exact bytes are input \"7\"\n\na\u{fffd}b"
    );
    // 3000 three-byte characters in one line: both cuts fall inside one.
    let euros = r#"awk 'BEGIN { for (i = 0; i < 3000; i++) printf "\342\202\254" }'"#;
    let (result, text) = run(euros, 4096);
    assert_eq!(result.output_bytes, 9000);
    let (head, tail) = ("€".repeat(1024 / 3), "€".repeat(3072 / 3));
    let omitted = 9000 - head.len() - tail.len();
    let gap = format!("\n[{omitted} bytes omitted; {full}]\n");
    assert_eq!(text, format!("exit 0\n\n{head}{gap}{tail}"));
    // 300 of them fit, though the head ends inside one.
    let fits = r#"awk 'BEGIN { for (i = 0; i < 300; i++) printf "\342\202\254" }'"#;
    let (_, text) = run(fits, 1024);
    assert_eq!(text, format!("exit 0\n\n{}", "€".repeat(300)));
    // Lines are cut at line ends, and counted.
    let (_, text) = run("seq 1 10000", 1024);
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
    let (_, text) = run("seq 1 3", 1024);
    assert_eq!(text, "exit 0\n\n1\n2\n3\n");
}
#[test]
fn key_command_prints_one_valid_key_or_fails() {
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
        "head -c 9000 /dev/zero | tr '\\0' a",
    ] {
        assert!(key(bad).is_err(), "{bad}");
    }
    // The limit given is the limit.
    let late = format!("echo 60000 > '{}'; exec sleep 600", file.display());
    assert_eq!(key(&late).unwrap_err().name(), "ApiKeyCommandFailed");
    let cancelled = command_key("sleep 600", cwd, minute, &Flag::new(true), &clock);
    assert_eq!(cancelled.unwrap_err().name(), "Cancelled");
}
#[test]
fn an_input_is_the_commands_stdin_and_none_is_empty() {
    // Directly, and through a wrapper.
    for argv in [&["/bin/sh", "-c"][..], &WRAPPER] {
        let (result, text) = feed(argv, "tr a-z A-Z", 5, b"one\ntwo\n");
        assert_eq!(
            (result.status, text.as_str()),
            (Status::Exited, "exit 0\n\nONE\nTWO\n")
        );
    }
    let (_, text) = run("wc -c", 5, 1024, &Flag::new(false));
    assert_eq!(text.split_once("\n\n").unwrap().1.trim(), "0");
}
#[test]
fn a_command_may_read_part_of_its_input_or_none() {
    let large = vec![b'x'; 8 << 20];
    // It stops reading early: nothing waits on the rest.
    let (result, text) = feed(&["/bin/sh", "-c"], "head -c1", 5, &large);
    assert_eq!(
        (result.status, text.as_str()),
        (Status::Exited, "exit 0\n\nx")
    );
    // It reads none and sleeps: the time limit still stops it.
    let (result, _) = feed(
        &["/bin/sh", "-c"],
        "echo 1000 > \"$LH_CLOCK\"; exec sleep 600",
        1,
        &large,
    );
    assert_eq!(result.status, Status::Timeout);
}
#[test]
fn saved_output_tells_its_size_not_its_content() {
    let call = ShellCall {
        output: Some("listing".into()),
        ..shell_call("printf 'a\\377\\nb\\nc'", 5)
    };
    let (result, text) = run_call(&call, (1 << 20, 1024), &Flag::new(false));
    assert_eq!(result.output_bytes, 6);
    assert_eq!(
        text,
        "exit 0\noutput saved as \"listing\": 6 bytes, 2 lines"
    );
}
