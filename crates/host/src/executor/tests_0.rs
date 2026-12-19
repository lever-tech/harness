use super::*;
use lh_core::tool::Timeout;
use lh_core::conversation::Status;
use lh_testkit::{Rng, fuzz, until};

/// What stopped a run, by the name a log writes it under.
fn cause(end: &End) -> Option<&str> {
    match end {
        End::Limit { limit, .. } => Some(limit.name()),
        End::Failed { error, .. } => Some(error),
        _ => None,
    }
}

#[test]
fn direct_reads_bound_actual_bytes_and_share_the_capture_report() {
    let flag = Flag::new(false);
    for view in [false, true] {
        for size in [31, 32, 33] {
            let bytes = vec![b'x'; size];
            let (mut sink, mut stdout) = (Vec::new(), Vec::new());
            let run = read_output(
                bytes.as_slice(),
                &mut sink,
                &mut stdout,
                view,
                ([32, 32], 16),
                &flag,
            )
            .unwrap();
            let exit = Some(Exit::Code(0));
            let ended = match (size > 32, view) {
                (false, _) => End::exited(0),
                (true, true) => End::Limit {
                    limit: Limit::File,
                    exit,
                },
                (true, false) => End::Limit {
                    limit: Limit::Output,
                    exit,
                },
            };
            assert_eq!(run.end, ended);
            assert_eq!(if view { stdout.len() } else { sink.len() }, size.min(32));
            assert!(if view {
                sink.is_empty()
            } else {
                stdout.is_empty()
            });
            let (_, text) = run.report((None, 60.into()), 0, None);
            if !view {
                assert!(text.contains("omitted; ") && text.contains("in \"0\""));
            }
        }
    }
    let stopped = Flag::new(true);
    assert_eq!(
        read_output(
            &b"x"[..],
            &mut Vec::new(),
            &mut Vec::new(),
            false,
            ([32, 32], 16),
            &stopped
        )
        .err()
        .unwrap()
        .name(),
        "Cancelled"
    );
}

#[test]
fn direct_read_selects_text_or_media_bound_before_capture() {
    let flag = Flag::new(false);
    for view in [false, true] {
        let (mut sink, mut stdout) = (Vec::new(), Vec::new());
        // The public read path supplies the real limits; this same helper
        // selects between smaller limits without a multi-MiB allocation.
        let run = read_output(
            &[b'x'; 24][..],
            &mut sink,
            &mut stdout,
            view,
            ([16, 32], 8),
            &flag,
        )
        .unwrap();
        if view {
            assert_eq!(run.end, End::exited(0));
            assert_eq!(stdout.len(), 24);
            assert!(sink.is_empty());
        } else {
            assert_eq!(cause(&run.end), Some("OutputLimit"));
            assert_eq!(sink.len(), 16);
            assert!(stdout.is_empty());
        }
    }
}

/// A call running `true` through `program -c`.
fn shell_call(program: &str) -> ShellCall {
    ShellCall {
        tool_call_id: "c".into(),
        name: "shell".into(),
        command: Some("true".into()),
        shell: vec![program.into(), "-c".into()].try_into().unwrap(),
        cwd: None,
        input: InputMode::Arg,
        env: std::collections::BTreeMap::new(),
        timeout: 1.into(),
        max_timeout: 86_400.into(),
        view: false,
        load: Vec::new(),
        store: None,
        output_bytes: 1024,
    }
}

/// A call of `command` through the words `argv`, in Arg mode unless `input`
/// says its stdin.
fn argv_call(argv: &[&str], command: &str, input: InputMode) -> ShellCall {
    let words = argv
        .iter()
        .map(|word| (*word).to_owned())
        .collect::<Vec<_>>();

    ShellCall {
        shell: words.try_into().unwrap(),
        command: Some(command.into()),
        input,
        ..shell_call("/bin/sh")
    }
}

/// What `call` wrote, as its text, with `variables` as lh's own.
fn written(call: &ShellCall, variables: &[(OsString, OsString)]) -> (Option<String>, String) {
    let flag = Flag::new(false);
    let clock = Clock::test(None);
    let mut sink = Vec::new();
    let run = execute(
        (call, None),
        variables,
        &mut sink,
        &mut Vec::new(),
        (64 * 1024, 64 * 1024),
        &flag,
        &clock,
    )
    .unwrap();

    let stopped = cause(&run.end).map(str::to_owned);

    (stopped, String::from_utf8(sink).unwrap())
}

#[test]
fn a_call_runs_where_it_says_with_its_own_variables_beside_lhs() {
    let tmp = lh_testkit::tempdir();
    let root = tmp.path().canonicalize().unwrap();
    let variables = [("LH_TEST_KEPT".into(), "lh".into())];
    let command = "printf '%s|%s|%s' \"$(pwd)\" \"$LH_TEST_OWN\" \"$LH_TEST_KEPT\"";
    let mut call = argv_call(&["/bin/sh", "-c"], command, InputMode::Arg);
    call.cwd = Some(root.clone());
    let mut env = std::collections::BTreeMap::new();
    env.insert("LH_TEST_OWN".to_owned(), "own".to_owned());
    env.insert("LH_TEST_KEPT".to_owned(), "call".to_owned());
    call.env = env;

    let (error, text) = written(&call, &variables);
    assert_eq!(error, None);
    assert_eq!(text, format!("{}|own|call", root.display()));
    // Without a directory of its own a call runs in `/`, whatever lh's own
    // directory is.
    let plain = argv_call(&["/bin/sh", "-c"], "pwd", InputMode::Arg);
    assert_eq!(written(&plain, &[]), (None, "/\n".into()));
}

#[test]
fn a_command_goes_where_the_launcher_takes_it_and_stdin_is_no_pipe() {
    // Mid-argv, a launcher may name where its command goes.
    let mid = argv_call(
        &["/bin/sh", "-c", "{input}", "zero", "one"],
        "printf '%s:%s' \"$0\" \"$1\"",
        InputMode::Arg,
    );
    assert_eq!(written(&mid, &[]), (None, "zero:one".into()));
    // Without `{input}` the command is the last word, as `-c` reads it.
    let last = argv_call(&["/bin/sh", "-c"], "printf '%s' last", InputMode::Arg);
    assert_eq!(written(&last, &[]), (None, "last".into()));
    // A shell that reads its command on stdin takes no command word.
    let piped = argv_call(&["/bin/sh"], "printf '%s' from-stdin", InputMode::Stdin);
    assert_eq!(written(&piped, &[]), (None, "from-stdin".into()));
    let words = argv_call(
        &["/bin/sh", "-c", "printf '%s' args"],
        "ignored",
        InputMode::Stdin,
    );
    assert_eq!(written(&words, &[]), (None, "args".into()));
    // A command longer than a pipe holds is read whole.
    let long = "# comment\n".repeat(16 * 1024) + "printf '%s' long";
    assert!(long.len() > 64 * 1024, "{}", long.len());
    let whole = argv_call(&["/bin/sh"], &long, InputMode::Stdin);
    assert_eq!(written(&whole, &[]), (None, "long".into()));
    // A command that reads none of its stdin ends without waiting on it: the
    // text is a file, not a pipe that fills.
    let deaf = argv_call(&["/bin/sh", "-c", "true"], &long, InputMode::Stdin);
    assert_eq!(written(&deaf, &[]), (None, String::new()));
}

/// A command may close its pipes and run on: the ended pipe is news once,
/// then moves nothing and is not waited on, so the capture waits on the
/// open one, or on its 5 ms tick, instead of spinning.
#[test]
fn an_ended_pipe_is_neither_moved_nor_waited_on() {
    let (open, _writer) = UnixStream::pair().unwrap();
    let (ended, closed) = UnixStream::pair().unwrap();
    // Shut down, not dropped: a child another test forks meanwhile may
    // inherit the descriptor, but never the socket's ended state.
    closed.shutdown(std::net::Shutdown::Write).unwrap();
    for pipe in [&open, &ended] {
        pipe.set_nonblocking(true).unwrap();
    }
    let open_fd = open.as_raw_fd();
    let (mut text, mut file) = (Vec::new(), Vec::new());
    let clock = Clock::test(None);
    let mut capture = Capture {
        text: Stream::new(open, &mut text, Output::new(64, 64), "OutputLimit"),
        file: Some(Stream::new(
            ended,
            &mut file,
            Output::new(64, 64),
            "FileLimit",
        )),
        exit: ExitWatch::Disarmed,
        clock: &clock,
    };
    let ended = capture.file.as_mut().unwrap();
    assert!(ended.tick().unwrap(), "its end is news once");
    assert!(!ended.tick().unwrap(), "then it moves nothing");
    assert!(
        !capture.text.tick().unwrap(),
        "the open pipe has nothing yet"
    );
    let waiting: Vec<_> = capture.waiting().iter().map(|fd| fd.fd).collect();
    assert_eq!(waiting, [open_fd]);
}

/// Random output: lines of text in several scripts, some long, and with
/// `damaged`, stray bytes.
fn output(rng: &mut Rng, damaged: bool) -> Vec<u8> {
    let long = "a".repeat(1500);
    let pieces = ["a", "xy z", "é", "€", "😀", "\n", "\n\n", &long];
    let most = *rng.pick(&[0, 3, 50, 400]);
    let mut bytes = Vec::new();
    for _ in 0..rng.range(0..=most) {
        bytes.extend_from_slice(rng.pick(&pieces).as_bytes());
    }
    if damaged { rng.mutate(&bytes) } else { bytes }
}
fn keep(rng: &mut Rng) -> usize {
    *rng.pick(&[0, 1, 2, 5, 9, 40, 400, 6000]) + rng.below(4)
}
fn newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

#[test]
fn persisted_argv_is_an_array_and_never_changes_program_bytes() {
    use std::{os::unix::ffi::OsStringExt, path::PathBuf};
    for words in [vec!["ssh", "-T", "box", "--"], vec!["/bin/sh", "-c", ""]] {
        let argv: Argv = words
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let encoded = serde_json::to_value(&argv).unwrap();
        assert_eq!(encoded, serde_json::json!(words));
        assert_eq!(serde_json::from_value::<Argv>(encoded).unwrap(), argv);
    }
    let argv = |program: PathBuf, args: &[&str]| {
        let args = args.iter().map(|arg| arg.to_string()).collect();
        Argv::new(program, args)
    };
    for refused in [
        argv(PathBuf::new(), &[]),
        argv("bad\0program".into(), &[]),
        argv("sh".into(), &["bad\0arg"]),
        argv(OsString::from_vec(b"/bad/\xff".to_vec()).into(), &[]),
    ] {
        assert_eq!(refused.unwrap_err().name(), "InvalidArgv");
    }
}

#[test]
fn output_keeps_its_start_and_end_and_stops_at_the_limit() {
    fuzz!(1000, |rng| {
        let damaged = rng.chance(30);
        let bytes = output(rng, damaged);
        let keep = keep(rng);
        let limit = match rng.chance(30) {
            true => rng.below(bytes.len() + 1),
            false => usize::MAX,
        };
        let mut output = Output::new(limit, keep);
        let mut seen = 0;
        for piece in rng.split(&bytes, 8192) {
            let fits = piece.len().min(output.room());
            output.add(&piece[..fits]);
            seen += fits;
            let all = &bytes[..seen];
            let head = seen.min(keep / 4);
            let tail = (seen - head).min(keep - keep / 4);
            assert_eq!(output.head, &all[..head]);
            assert!(output.tail.iter().eq(&all[seen - tail..]));
            assert_eq!((output.total, output.lines), (seen, newlines(all)));
            if fits < piece.len() {
                break;
            }
        }
        assert_eq!(seen, bytes.len().min(limit));
    });
}

#[test]
fn another_terminal_with_the_same_variables_is_served_by_the_same_processes() {
    let terminal = |pwd: &str, session: &str, path: &str| {
        let values = [("PWD", pwd), ("TERM_SESSION_ID", session), ("SHLVL", "2")]
            .into_iter()
            .chain([("_", "/usr/bin/lh"), ("OLDPWD", pwd), ("PATH", path)]);
        let values = values
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        Variables::new(values)
    };
    let first = terminal("/work", "w1", "/bin");
    assert!(first.serves(&terminal("/other", "w2", "/bin")));
    assert!(!first.serves(&terminal("/work", "w1", "/usr/bin")));
}

#[test]
fn past_the_limit_the_gap_says_only_the_first_bytes_are_stored() {
    let report = |bytes: &[u8], limit| {
        let run = Run::of(End::exited(0), bytes, (limit, 1024));
        assert_eq!(run.end.status(), Status::Limit);
        run.report((None, 1.into()), 4, None).1
    };
    for (bytes, limit, saved) in [(3 << 20, 2 << 20, "2 MiB"), (5000, 4000, "4000 bytes")] {
        let text = report(&vec![b'x'; bytes], limit);
        let gap = format!("omitted; first {saved} in \"4\"");
        assert!(text.contains(&gap), "{text}");
    }
}

#[test]
fn a_shell_the_system_lacks_fails_the_call_and_names_the_setting() {
    let flag = Flag::new(false);
    let clock = Clock::test(None);
    let run = |call: &ShellCall| {
        let mut file = Vec::new();
        execute(
            (call, None),
            &[],
            &mut std::io::sink(),
            &mut file,
            (64 * 1024, 64 * 1024),
            &flag,
            &clock,
        )
        .unwrap()
    };
    // A program no system has fails here, not as the config loads: the
    // call that needed it is the one that reports it.
    let missing = run(&shell_call("/nonexistent/bash"));
    assert_eq!(cause(&missing.end), Some(SPAWN_FAILED));
    let (result, text) = missing.report((None, 1.into()), 0, None);
    assert_eq!(result.end.status(), Status::Failed);
    assert!(text.contains("/nonexistent/bash"), "{text}");
    assert!(
        text.contains("(the program that runs this tool's commands)"),
        "{text}"
    );
    // A shell that is there, in a directory that is gone, names the directory.
    let gone = ShellCall {
        cwd: Some("/nonexistent/worktree".into()),
        ..shell_call("/bin/sh")
    };
    let gone = run(&gone);
    assert_eq!(cause(&gone.end), Some(SPAWN_FAILED));
    let (_, text) = gone.report((None, 1.into()), 0, None);
    assert!(
        text.contains("/nonexistent/worktree: no such directory"),
        "{text}"
    );
    assert!(!text.contains("/bin/sh"), "{text}");
    // A shell that is there runs, in `/` whatever lh's own directory.
    let there = run(&shell_call("/bin/sh"));
    assert_eq!(cause(&there.end), None);
    let mut sink = Vec::new();
    let pwd = ShellCall {
        command: Some("pwd".into()),
        ..shell_call("/bin/sh")
    };
    let ran = execute(
        (&pwd, None),
        &[],
        &mut sink,
        &mut Vec::new(),
        (1024, 1024),
        &flag,
        &clock,
    );
    assert_eq!(cause(&ran.unwrap().end), None);
    assert_eq!(sink, b"/\n");
}

#[test]
fn reports_cut_near_line_ends_never_inside_a_character_and_count_the_gap() {
    let call = shell_call("/bin/sh");
    fuzz!(1000, |rng| {
        let damaged = rng.chance(30);
        let bytes = output(rng, damaged);
        let keep = keep(rng);
        let mut output = Output::new(usize::MAX, keep);
        for piece in rng.split(&bytes, 8192) {
            output.add(piece);
        }
        let first = output.head.clone();
        let run = Run {
            end: End::exited(0),
            total: output.total,
            lines: output.lines,
            elapsed_ms: 0,
            head: output.head,
            tail: output.tail.into(),
            spawn_error: None,
            escaped: false,
            max_timeout: 86_400.into(),
        };
        let (result, text) = run.report((call.store.as_deref(), call.timeout), 0, None);
        assert_eq!(result.output_bytes, bytes.len());
        let valid = std::str::from_utf8(&bytes).is_ok();
        assert!(!valid || !text.contains("\nnot UTF-8"));
        let Some((_, shown)) = text.split_once("\n\n") else {
            return assert!(bytes.is_empty());
        };
        if bytes.len() <= keep {
            return assert_eq!(shown, String::from_utf8_lossy(&bytes));
        }
        let gap = " omitted; full output in \"0\"]\n";

        let (before, tail) = shown.split_once(gap).unwrap();
        let (head, omitted) = before.split_at(before.rfind('[').unwrap());
        if !valid {
            return;
        }
        // The gap starts its own line; the head may end in a cut line.
        assert!(head.is_empty() || head.ends_with('\n'));
        let near = first.len().saturating_sub(CUT_SEARCH);
        let at_line = first[near..].contains(&b'\n');
        let fits = |head: &str| {
            if !bytes.starts_with(head.as_bytes()) {
                return false;
            }
            let rest = bytes.len() - head.len() - tail.len();
            let lines = newlines(&bytes) - newlines(head.as_bytes()) - newlines(tail.as_bytes());
            let named = match lines {
                0 => format!("[{rest} bytes"),
                1 => "[1 line".into(),
                _ => format!("[{lines} lines"),
            };
            omitted == named
                && head.ends_with('\n') == at_line
                && head.len() <= keep / 4
                && head.len() + CUT_SEARCH >= keep / 4
        };
        let cut = head.strip_suffix('\n').filter(|_| !at_line);
        assert!(fits(head) || cut.is_some_and(fits), "{head:?} {omitted:?}");
        assert!(bytes.ends_with(tail.as_bytes()));
        let most = keep - keep / 4;
        assert!(tail.len() <= most && tail.len() + CUT_SEARCH >= most);
    });
}

/// A sink whose first write spends a drain's whole budget on a test clock,
/// so the drain goes straight to its last look.
struct MovingSink {
    bytes: Vec<u8>,
    clock: Clock,
}

impl Write for MovingSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        self.clock.advance(Duration::from_secs(1));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_spawning_siblings_descriptor_copy_does_not_escape_or_lose_output() {
    for separate in [false, true] {
        let clock = Clock::test(None);
        let mut sink = MovingSink {
            bytes: Vec::new(),
            clock: clock.clone(),
        };
        let mut unused = Vec::new();
        let (input, output) = UnixStream::pair().unwrap();
        input.set_nonblocking(true).unwrap();
        let mut copy = output.try_clone().unwrap();
        drop(output);
        copy.write_all(b"before").unwrap();

        let stream = Stream::new(input, &mut sink, Output::new(64, 64), "OutputLimit");
        let (closed, other) = UnixStream::pair().unwrap();
        closed.set_nonblocking(true).unwrap();
        drop(other);
        let mut capture = if separate {
            Capture {
                text: Stream::new(closed, &mut unused, Output::new(64, 64), "OutputLimit"),
                file: Some(stream),
                exit: ExitWatch::Disarmed,
                clock: &clock,
            }
        } else {
            Capture {
                text: stream,
                file: None,
                exit: ExitWatch::Disarmed,
                clock: &clock,
            }
        };

        // The first read spends the drain's whole test-clock budget. The
        // clone stands in for a sibling's descriptor before exec finishes.
        // Completing that spawn makes its final bytes and close visible.
        let mut end = EXITED;
        let escaped = capture.drain_after(&mut end, || {
            copy.write_all(b"after").unwrap();
            drop(copy);
        });
        let mut run = capture.end(end, ExitStatus::from_raw(0));
        run.escaped = escaped;
        let (_, report) = run.report((None, 1.into()), 0, None);

        assert!(!escaped, "{report}");
        assert_eq!(end, EXITED);
        assert_eq!(sink.bytes, b"beforeafter");
    }
}

/// A start that fails has made a child all the same, and one macOS is left
/// to end on its own time holds its copies past the call that reported the
/// failure.
#[test]
fn a_failed_starts_descriptor_copy_does_not_escape() {
    let escaped = (0..16).any(|_| {
        let clock = Clock::test(None);
        let mut sink = MovingSink {
            bytes: Vec::new(),
            clock: clock.clone(),
        };
        let (input, output) = UnixStream::pair().unwrap();
        input.set_nonblocking(true).unwrap();
        let mut copy = output.try_clone().unwrap();
        drop(output);
        copy.write_all(b"before").unwrap();
        let mut capture = Capture {
            text: Stream::new(input, &mut sink, Output::new(64, 64), "OutputLimit"),
            file: None,
            exit: ExitWatch::Disarmed,
            clock: &clock,
        };

        // The last look comes right behind the failure, as it does when
        // another thread's start has just let the lock go.
        capture.drain_after(&mut EXITED.clone(), || {
            let mut command = Command::new("/nonexistent/lh-no-such-program");
            assert!(spawn(&mut command).is_err());
            drop(copy);
        })
    });

    assert!(!escaped, "a failed start's copy was taken for a process");
}

/// What macOS leaves open to a child for a moment, between making a socket
/// and marking it, this descriptor is for good: the child must not have it.
#[test]
#[cfg(target_os = "macos")]
fn a_child_has_no_descriptor_it_was_not_given() {
    let (mut input, output) = UnixStream::pair().unwrap();
    input.set_nonblocking(true).unwrap();
    // SAFETY: clears the flags of a descriptor this test holds open.
    assert_eq!(unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFD, 0) }, 0);

    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exec sleep 30"]).stdin(Stdio::null());
    let mut child = spawn(&mut command).unwrap();
    drop(output);
    let ended = until(|| input.read(&mut [0u8; 1]).ok() == Some(0));
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(ended, "a child holds a descriptor it was not given");
}

/// More descriptors than the list has room for are marked all the same.
#[test]
#[cfg(target_os = "macos")]
fn descriptors_a_full_list_left_out_are_marked_too() {
    let flags = |fd: &UnixStream| {
        // SAFETY: reads, or sets, the flags of a descriptor this test holds.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }
    };
    for room in [1, 1024] {
        let (_input, output) = UnixStream::pair().unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFD, 0) }, 0);

        // Every descriptor of this process is to be close-on-exec already,
        // so marking them here changes nothing for another test.
        close_on_exec(&mut vec![UNLISTED; room]);

        assert_eq!(flags(&output), libc::FD_CLOEXEC, "room for {room}");
    }
}

#[test]
fn a_pair_made_beside_spawns_is_in_no_child() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let done = AtomicBool::new(false);

    thread::scope(|scope| {
        // Children that live on, started as fast as four threads can.
        for _ in 0..4 {
            scope.spawn(|| {
                let mut children: Vec<Child> = Vec::new();

                while !done.load(Ordering::Relaxed) {
                    // `/bin/sleep` is not there on every UNIX (NixOS has
                    // only `/bin/sh`); the shell finds sleep in every
                    // environment this test runs in.
                    let mut command = Command::new("/bin/sh");
                    command.args(["-c", "sleep 30"]).stdin(Stdio::null());
                    children.push(spawn(&mut command).unwrap());

                    if children.len() == 16 || done.load(Ordering::Relaxed) {
                        for mut child in children.drain(..) {
                            child.kill().unwrap();
                            child.wait().unwrap();
                        }
                    }
                }
                for mut child in children {
                    child.kill().unwrap();
                    child.wait().unwrap();
                }
            });
        }

        // An end that is dropped ends the other, unless a child holds a
        // copy of it. A child that is being started may, until its exec:
        // with no start in flight, only one that keeps it does, and a copy
        // a start still holds is let go at its exec. So the pair is looked
        // at again, within the bound a start has to reach exec.
        let leaked = (0..400).any(|_| {
            let (mut input, output) = UnixStream::pair().unwrap();
            input.set_nonblocking(true).unwrap();
            drop(output);

            let _idle = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
            !until(|| input.read(&mut [0u8; 1]).ok() == Some(0))
        });
        done.store(true, Ordering::Relaxed);

        assert!(!leaked, "a child holds the other end of a pair");
    });
}

#[test]
fn fast_exit_child_esrch_and_live_exit_wake_without_waiting_for_deadline() {
    let clock = Clock::default();
    let flag = Flag::new(false);

    // 1. Fast-exit race: child exits into a zombie before `ExitWatch::new` runs.
    // On macOS, `kevent(EVFILT_PROC | NOTE_EXIT)` returns `ESRCH`, which must
    // be treated as immediate child-exited ready (never sleeping until deadline).
    let mut fast = Command::new("/bin/sh");
    fast.args(["-c", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let fast_child = OwnedChild(Some(spawn(&mut fast).unwrap()));
    let fast_pid = fast_child.pid();
    assert!(
        lh_testkit::until(|| exited(fast_pid).unwrap()),
        "fast child did not exit"
    );
    let watch = ExitWatch::new(fast_pid);
    #[cfg(target_os = "macos")]
    assert!(
        matches!(watch, ExitWatch::Exited),
        "already-exited child must hit ESRCH -> ExitWatch::Exited on macOS"
    );

    let (open, _writer) = UnixStream::pair().unwrap();
    open.set_nonblocking(true).unwrap();
    let mut sink = Vec::new();
    let mut capture = Capture {
        text: Stream::new(open, &mut sink, Output::new(64, 64), "OutputLimit"),
        file: None,
        exit: watch,
        clock: &clock,
    };
    let started = clock.now();
    let end = capture.watch(fast_pid, Some(started + Duration::from_secs(60)), &flag);
    assert_eq!(end, EXITED);
    assert!(
        clock.since(started) < Duration::from_secs(5),
        "ESRCH fast-exit slept instead of returning immediately"
    );
    drop(fast_child);

    // 2. Live child: `ExitWatch::Fd` attaches while running and wakes `watch`
    // immediately when the child exits, even while stdout stays open and the
    // deadline is 60s away.
    let (stdin_read, stdin_write) = UnixStream::pair().unwrap();
    let mut live = Command::new("/bin/sh");
    live.args(["-c", "read _"])
        .stdin(Stdio::from(OwnedFd::from(stdin_read)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let live_child = OwnedChild(Some(spawn(&mut live).unwrap()));
    let live_pid = live_child.pid();
    let watch = ExitWatch::new(live_pid);
    assert!(
        matches!(watch, ExitWatch::Fd(_)),
        "live child should attach an OS exit fd"
    );

    let (open, _writer) = UnixStream::pair().unwrap();
    open.set_nonblocking(true).unwrap();
    let mut sink = Vec::new();
    let mut capture = Capture {
        text: Stream::new(open, &mut sink, Output::new(64, 64), "OutputLimit"),
        file: None,
        exit: watch,
        clock: &clock,
    };
    let started = clock.now();
    let end = thread::scope(|scope| {
        let (entered, ready) = std::sync::mpsc::sync_channel(1);
        let releaser = scope.spawn(move || {
            ready.recv_timeout(lh_testkit::HANG).unwrap();
            drop(stdin_write);
        });
        entered.send(()).unwrap();
        let end = capture.watch(live_pid, Some(started + Duration::from_secs(60)), &flag);
        releaser.join().unwrap();
        end
    });
    assert_eq!(end, EXITED);
    assert!(
        clock.since(started) < Duration::from_secs(5),
        "live child exit did not wake Capture::watch immediately"
    );
    drop(live_child);
}

#[test]
fn capture_poll_uses_deadline_on_real_clock_short_slice_on_test_clock_and_wakes_on_cancel() {
    use std::sync::atomic::Ordering;

    let (open, _writer) = UnixStream::pair().unwrap();
    open.set_nonblocking(true).unwrap();
    let mut sink = Vec::new();

    // Real clock: computes exact remaining timeout until deadline (not 50ms).
    let real_clock = Clock::default();
    let capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Disarmed,
        clock: &real_clock,
    };
    let now = real_clock.now();
    let timeout = capture
        .poll_timeout_ms(Some(now + Duration::from_secs(10)))
        .unwrap();
    assert!(
        (9_000..=10_000).contains(&timeout),
        "expected ~10_000ms timeout under real clock, got {timeout}ms"
    );
    assert_eq!(capture.poll_timeout_ms(Some(now)), None);

    // Unavailable exit watch: falls back to `TICK`-bounded slices.
    let mut sink = Vec::new();
    let unavailable = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Unavailable,
        clock: &real_clock,
    };
    assert_eq!(
        unavailable.poll_timeout_ms(Some(real_clock.now() + Duration::from_secs(10))),
        Some(TICK.as_millis() as libc::c_int)
    );

    // Synthetic test clock: keeps a short `TICK` slice so manual advances never hang.
    let test_clock = Clock::test(None);
    let mut sink = Vec::new();
    let test_capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Disarmed,
        clock: &test_clock,
    };
    assert_eq!(
        test_capture.poll_timeout_ms(Some(test_clock.now() + Duration::from_secs(60))),
        Some(TICK.as_millis() as libc::c_int)
    );

    // Instant cancellation wakeup under real clock with a 60s deadline.
    let flag = Flag::new(false);
    let wake = flag.wake_fd().unwrap();
    let (entered, ready) = std::sync::mpsc::sync_channel(1);
    let (finished, done) = std::sync::mpsc::sync_channel(1);
    thread::scope(|scope| {
        let clock = &real_clock;
        scope.spawn(move || {
            let mut sink = Vec::new();
            let mut cancel_capture = Capture {
                text: Stream::new(open, &mut sink, Output::new(64, 64), "OutputLimit"),
                file: None,
                exit: ExitWatch::Disarmed,
                clock,
            };
            let deadline = clock.now() + Duration::from_secs(60);
            entered.send(()).unwrap();
            let moved = cancel_capture.poll(Some(deadline), Some(wake)).unwrap();
            assert!(!moved);
            finished.send(()).unwrap();
        });
        ready.recv_timeout(lh_testkit::HANG).unwrap();
        let cancelled_at = real_clock.now();
        flag.store(true, Ordering::Release);
        done.recv_timeout(lh_testkit::HANG).unwrap();
        assert!(
            real_clock.since(cancelled_at) < Duration::from_secs(1),
            "cancellation did not wake Capture::poll immediately"
        );
    });
}

#[test]
fn poll_timeout_edges_pre_cancelled_watch_and_exiting_state_stay_bounded() {
    let (open, _writer) = UnixStream::pair().unwrap();
    open.set_nonblocking(true).unwrap();

    // Sub-millisecond remaining rounds up to 1ms instead of spinning at 0ms.
    let test_clock = Clock::test(None);
    let mut sink = Vec::new();
    let test_capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Disarmed,
        clock: &test_clock,
    };
    assert_eq!(
        test_capture.poll_timeout_ms(Some(test_clock.now() + Duration::from_nanos(1))),
        Some(1)
    );

    // Very distant deadlines clamp to `i32::MAX` instead of overflowing or wrapping negative.
    let real_clock = Clock::default();
    let mut sink = Vec::new();
    let real_capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Disarmed,
        clock: &real_clock,
    };
    assert_eq!(
        real_capture.poll_timeout_ms(Some(
            real_clock.now() + Duration::from_secs(i32::MAX as u64)
        )),
        Some(libc::c_int::MAX)
    );

    // Pre-cancelled flag returns `Cancelled` from `watch` immediately and wakes `poll`.
    let cancelled = Flag::new(true);
    let mut sink = Vec::new();
    let mut pre_capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Disarmed,
        clock: &real_clock,
    };
    let started = real_clock.now();
    assert_eq!(
        pre_capture.watch(0, Some(started + Duration::from_secs(60)), &cancelled),
        Some(Stopped::Cancelled)
    );
    assert!(real_clock.since(started) < Duration::from_secs(1));
    let wake = cancelled.wake_fd().unwrap();
    let started = real_clock.now();
    assert!(
        !pre_capture
            .poll(Some(started + Duration::from_secs(60)), Some(wake))
            .unwrap()
    );
    assert!(real_clock.since(started) < Duration::from_secs(1));

    // Consuming `ExitWatch::Exited` or a fired `ExitWatch::Fd` before `exited(pid)`
    // confirms zombie state must fall back to `ExitWatch::Unavailable` (`TICK` slice),
    // never `Disarmed` (which would sleep until the full command deadline).
    let mut sink = Vec::new();
    let mut esrch_capture = Capture {
        text: Stream::new(
            open.try_clone().unwrap(),
            &mut sink,
            Output::new(64, 64),
            "OutputLimit",
        ),
        file: None,
        exit: ExitWatch::Exited,
        clock: &real_clock,
    };
    let started = real_clock.now();
    assert!(
        !esrch_capture
            .poll(Some(started + Duration::from_secs(60)), None)
            .unwrap()
    );
    assert!(matches!(esrch_capture.exit, ExitWatch::Unavailable));
    assert_eq!(
        esrch_capture.poll_timeout_ms(Some(real_clock.now() + Duration::from_secs(60))),
        Some(TICK.as_millis() as libc::c_int)
    );

    let (ready_exit, closed_peer) = UnixStream::pair().unwrap();
    drop(closed_peer);
    let mut sink = Vec::new();
    let mut fired_capture = Capture {
        text: Stream::new(open, &mut sink, Output::new(64, 64), "OutputLimit"),
        file: None,
        exit: ExitWatch::Fd(OwnedFd::from(ready_exit)),
        clock: &real_clock,
    };
    let started = real_clock.now();
    assert!(
        !fired_capture
            .poll(Some(started + Duration::from_secs(60)), None)
            .unwrap()
    );
    assert!(matches!(fired_capture.exit, ExitWatch::Unavailable));
    assert_eq!(
        fired_capture.poll_timeout_ms(Some(real_clock.now() + Duration::from_secs(60))),
        Some(TICK.as_millis() as libc::c_int)
    );
}

#[test]
fn a_timeout_says_how_much_more_time_a_call_may_ask_for() {
    let said = |most: Timeout| {
        let end = End::Timeout { exit: None };
        let mut run = Run::of(end, b"", (64, 64));

        run.max_timeout = most;
        run.report((None, 5.into()), 0, None).1
    };

    assert!(said(60.into()).contains("\ntime limit 5s; timeout can be up to 60"));
    assert!(said(Timeout::Unlimited).contains("\ntime limit 5s; pass timeout 0 for no limit"));
}

#[test]
fn timeout_zero_runs_without_a_deadline() {
    let mut call = argv_call(&["/bin/sh", "-c"], "printf ok", InputMode::Arg);
    call.timeout = Timeout::Unlimited;
    call.max_timeout = Timeout::Unlimited;
    let mut sink = Vec::new();
    let mut file = Vec::new();
    let flag = Flag::new(false);
    let clock = Clock::default();
    let run = execute(
        (&call, None),
        &[],
        &mut sink,
        &mut file,
        (65536, 65536),
        &flag,
        &clock,
    )
    .unwrap();
    assert_eq!(run.end, End::exited(0));
    assert_eq!(sink, b"ok");
}
