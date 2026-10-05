//! Tests that start processes. They have their own binary: until it execs, a
//! forked child shares every open file, and with them the session locks of
//! tests running beside it.
use harness::{
    auth::command_key,
    cancel::Flag,
    conversation::Status,
    conversation::ToolResult,
    executor::{ShellCall, execute},
};
use std::{ffi::OsString, path::Path, time::Duration};

/// Runs `command` and reports it as tool-N.bin, with the output in memory.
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
    let call = ShellCall {
        tool_call_id: "call".into(),
        command: command.into(),
        description: String::new(),
        cwd: cwd.into(),
        shell: Path::new("/bin/sh").into(),
        timeout_s,
    };
    let mut output = Vec::new();
    // The executor clears the environment; awk and sleep need PATH, which the
    // harness passes in real runs.
    let environment = [(
        OsString::from("PATH"),
        std::env::var_os("PATH").unwrap_or_default(),
    )];
    let run = execute(&call, &environment, &mut output, bounds, flag).unwrap();
    assert_eq!(output.len(), run.total);
    run.report(&call, "tool-N.bin")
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
        ("while :; do :; done", 1, 1024, Status::Timeout),
        (
            "while :; do printf 0123456789; done",
            1,
            32,
            Status::OutputLimit,
        ),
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
    }
}
#[test]
fn a_missing_cwd_is_named() {
    let flag = Flag::new(false);
    let missing = std::env::temp_dir().join("harness-missing-cwd");
    let (result, text) = run_in("pwd", &missing, 1, (1024, 1024), &flag);
    assert_eq!(result.status, Status::SpawnFailed);
    let note = format!("\ncwd {} is not a directory", missing.display());
    assert_eq!(text, "the shell failed to start".to_owned() + &note);
}
#[test]
fn the_model_reads_whole_characters_and_is_told_what_was_cut() {
    let flag = Flag::new(false);
    let run = |command, keep| run_in(command, &std::env::temp_dir(), 5, (1 << 20, keep), &flag);
    let (_, text) = run("printf 'a\\377b'", 1024);
    let full = "$HARNESS_SESSION_DIR/tool-N.bin";
    assert_eq!(
        text,
        format!("exit 0\nnot UTF-8: shown with U+FFFD; exact bytes in {full}\n\na\u{fffd}b")
    );
    // 3000 three-byte characters in one line: both cuts fall inside one.
    let euros = r#"awk 'BEGIN { for (i = 0; i < 3000; i++) printf "\342\202\254" }'"#;
    let (result, text) = run(euros, 4096);
    assert_eq!(result.output_bytes, 9000);
    let (head, tail) = ("€".repeat(1024 / 3), "€".repeat(3072 / 3));
    let omitted = 9000 - head.len() - tail.len();
    let gap = format!("\n[{omitted} bytes omitted; full output in {full}]\n");
    assert_eq!(text, format!("exit 0\n\n{head}{gap}{tail}"));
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
        format!(
            "[{} lines omitted; full output in {full}]",
            after - before - 1
        )
    );
    // Short output is whole.
    let (_, text) = run("seq 1 3", 1024);
    assert_eq!(text, "exit 0\n\n1\n2\n3\n");
}
#[test]
fn key_command_prints_one_valid_key_or_fails() {
    let key = |command: &str| command_key(command, &Flag::new(false));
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
    let started = std::time::Instant::now();
    assert_eq!(
        command_key("sleep 5", &Flag::new(true)).unwrap_err().name(),
        "Cancelled"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}
