//! Tests that start processes. They have their own binary: until it execs, a
//! forked child shares every open file, and with them the session locks of
//! tests running beside it. Their children are `tests/worker.rs`, so no test
//! here needs a shell, or any other program, on the machine.
mod support;

use lh::{
    auth::command_key,
    cancel::Flag,
    clock::{self, Clock},
    conversation::Status,
    conversation::ToolResult,
    executor::{Argv, Input, ShellCall, Streams, execute, supervise},
};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::Read as _,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};
use support::tempdir;

/// The program the children are: `tests/worker.rs`, which `cargo test` builds
/// beside this binary, so it exists wherever these tests run.
fn worker() -> &'static Path {
    static WORKER: OnceLock<PathBuf> = OnceLock::new();
    WORKER.get_or_init(|| {
        let exe = std::env::current_exe().expect("this binary");
        let dir = exe.parent().expect("a directory");
        // A build leaves `worker-<hash>`, and its `.d`; the newest is this one.
        let (mut built, mut newest): (Option<PathBuf>, Option<SystemTime>) = (None, None);
        for entry in fs::read_dir(dir).expect("the tests' directory") {
            let path = entry.expect("an entry").path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !name.starts_with("worker-") || name.ends_with(".d") {
                continue;
            }
            let modified = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
            if modified > newest {
                (built, newest) = (Some(path), modified);
            }
        }
        built.unwrap_or_else(|| {
            panic!(
                "tests/worker.rs is not built in {}: run `cargo test`, or add `--test worker`",
                dir.display()
            )
        })
    })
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
    argv(worker(), steps)
}
/// A program that runs `steps`.
fn command(steps: &[&str]) -> Command {
    let mut command = Command::new(worker());
    command.args(steps);
    command
}
/// A call of `command`, run through `environment`.
fn shell_call(environment: &Argv, command: &str, timeout_s: u32) -> ShellCall {
    ShellCall {
        tool_call_id: "call".into(),
        command: command.into(),
        description: String::new(),
        cwd: std::env::temp_dir(),
        environment: environment.clone(),
        timeout_s,
        input: None,
        output: None,
        view: false,
    }
}
/// Runs `steps`, the last of them the command, and reports it as output 7,
/// with the output in memory.
fn run(steps: &[&str], timeout_s: u32, limit: usize, flag: &Flag) -> (ToolResult, String) {
    run_in(
        steps,
        &std::env::temp_dir(),
        timeout_s,
        (limit, 64 * 1024),
        flag,
    )
}
fn run_in(
    steps: &[&str],
    cwd: &Path,
    timeout_s: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let (command, steps) = steps.split_last().expect("a command");
    let call = ShellCall {
        cwd: cwd.into(),
        ..shell_call(&environment(steps), command, timeout_s)
    };
    run_call(&call, bounds, flag)
}
fn run_with(
    environment: &Argv,
    command: &str,
    cwd: &Path,
    timeout_s: u32,
    bounds: (usize, usize),
    flag: &Flag,
) -> (ToolResult, String) {
    let call = ShellCall {
        cwd: cwd.into(),
        ..shell_call(environment, command, timeout_s)
    };
    run_call(&call, bounds, flag)
}
fn run_call(call: &ShellCall, bounds: (usize, usize), flag: &Flag) -> (ToolResult, String) {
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
/// Runs `steps`, the last of them the command, with `input` as its stdin.
fn feed(steps: &[&str], timeout_s: u32, input: &[u8]) -> (ToolResult, String) {
    let (command, steps) = steps.split_last().expect("a command");
    let dir = tempdir();
    let path = dir.path().join("tool-3.bin");
    std::fs::write(&path, input).unwrap();
    let call = ShellCall {
        input: Some(Input {
            name: "3".into(),
            bytes: input.len() as u64,
            file: Arc::new(File::open(&path).unwrap()),
        }),
        ..shell_call(&environment(steps), command, timeout_s)
    };
    run_call(&call, (1 << 20, 64 * 1024), &Flag::new(false))
}

#[test]
fn output_exit_timeout_and_limit() {
    let flag = Flag::new(false);
    for (i, (steps, timeout, limit, expected)) in [
        (
            &["stdout=hello", "stderr=error", "exit=7"][..],
            1,
            1024,
            Status::Exited,
        ),
        (&["clock=1000", "spin"][..], 1, 1024, Status::Timeout),
        (&["flood"][..], 1, 32, Status::Limit),
        (&["orphan=30000"][..], 1, 1024, Status::Exited),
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
    // The words before the command are the environment's own, so the last
    // bracket is the command alone, unparsed: `;`, quotes, and `$` and all.
    let flag = Flag::new(false);
    let steps = ["args", "zero", "one", "two; 'three' $HOME"];
    let (_, text) = run(&steps, 5, 1024, &flag);
    assert_eq!(text, "exit 0\n\n[zero][one][two; 'three' $HOME]");
}
#[test]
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
    let (mut text, mut file) = (Vec::new(), Vec::new());
    // Worker discovery is fixture setup, not part of capture performance.
    let command = command(&["large=64:8"]);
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
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "capture took {elapsed:?}"
    );
}
#[test]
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
            &Clock::default(),
        )
        .unwrap();
        assert_eq!(run.status, Status::Exited);
        assert_eq!(String::from_utf8(text).unwrap().trim_end(), expected);
    }
}
#[test]
fn a_file_past_its_limit_stops_the_command() {
    let mut file = Vec::new();
    let run = supervise(
        (command(&["zeros=5000", "sleep=5000"]), None),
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
    // The pipes of a merged call, then the text of a view call: each ends
    // before the command does.
    for (view, steps) in [
        (false, &["close=1,2", "sleep=1000"][..]),
        (true, &["close=2", "sleep=1000"][..]),
    ] {
        let mut file = Vec::new();
        let streams = match view {
            true => Streams::Apart(&mut file, 1000),
            false => Streams::Merged,
        };
        // Worker discovery scans the build directory once; measure only supervision.
        let command = command(steps);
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
        assert!(spent < 300, "{steps:?}: {spent} ms of CPU for a 1 s sleep");
    }
}
#[test]
fn a_stopped_command_runs_to_its_limit_then_sees_the_term() {
    let flag = Flag::new(false);
    // Stopped is not exited; at the limit, CONT lets the TERM through.
    let (result, text) = run(&["stop"], 1, 1024, &flag);
    assert_eq!(result.status, Status::Timeout, "{text:?} {result:?}");
    assert!(text.ends_with("bye"), "{text:?}");
}
#[test]
fn a_missing_cwd_is_named() {
    let flag = Flag::new(false);
    let missing = std::env::temp_dir().join("lh-missing-cwd");
    let (result, text) = run_in(&["stdout=x"], &missing, 1, (1024, 1024), &flag);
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
    // A directory exists but cannot be executed, and the command never runs.
    let program = Path::new(cwd.to_str().unwrap());
    let (result, text) = run_with(&argv(program, &[]), "pwd", &cwd, 1, (1024, 1024), &flag);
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
    let run =
        |steps: &[&str], keep| run_in(steps, &std::env::temp_dir(), 5, (1 << 20, keep), &flag);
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
#[test]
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
#[test]
fn saved_output_tells_its_size_not_its_content() {
    let call = ShellCall {
        output: Some("listing".into()),
        ..shell_call(&environment(&[]), r"stdout=a\xff\nb\nc", 5)
    };
    let (result, text) = run_call(&call, (1 << 20, 1024), &Flag::new(false));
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
    let fixture = support::lh(dir);
    let mut command = Command::new(worker());
    command.current_dir(dir);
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
        support::until(|| child.0.try_wait().unwrap().is_some()),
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
        let peer = support::Peer::start(vec![
            support::response(&support::chat(Some(serde_json::json!([support::call(
                0, "fd-probe", "probe"
            )])))),
            support::response(&support::chat(None)),
        ]);
        support::write(
            &path.join("config"),
            support::config(serde_json::json!({
                "endpoint": peer.url,
                "model": "fixture",
                "wire": "chat_completions",
                "environment": [worker(), "fd-probe=closed"],
                "cwd": path,
                "policy": {"shell": "allow"},
            })),
        );
        let launcher = support::lh(path);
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
        command.arg(worker()).arg(format!("fd-probe={probe}"));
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

#[test]
fn inherited_files_and_connected_socket_are_usable_without_startup_protection() {
    for mode in ["inherit", "limited"] {
        inherited_fd_case(mode, "open");
    }
}

#[test]
fn binary_startup_protects_inherited_files_and_connected_socket() {
    inherited_fd_case("inherit", "closed");
}

#[test]
fn binary_startup_protects_descriptors_above_a_lowered_soft_limit() {
    inherited_fd_case("limited", "closed");
}

#[test]
fn binary_startup_also_works_with_a_clean_parent() {
    inherited_fd_case("clean", "closed");
}

#[test]
fn startup_protection_preserves_all_stdio_descriptor_flag_patterns() {
    let dir = tempdir();
    let output = fd_output(dir.path(), fd_worker(dir.path()).arg("fd-stdio"));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fd-stdio: unchanged\n");
    assert_eq!(output.stderr, b"fd-stdio: stderr\n");
}

#[test]
fn startup_protection_marks_but_does_not_close_inherited_descriptors() {
    for mode in ["inherit", "limited"] {
        inherited_fd_case(mode, "marked");
    }
}
