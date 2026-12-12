//! The child the spawn tests run: their own binary, given [`WORKER`] and
//! words that say what to do, so none of those tests needs a shell or another
//! program on the machine.
//!
//! A call passes its steps as arguments, the command last, as it does for any
//! environment, and each step does its part in order. Text steps read `\xNN`,
//! `\n`, `\r`, `\t`, `\0`, and `\\`:
//!
//! - `stdout=TEXT`, `stderr=TEXT`: write the text there.
//! - `zeros=N`, `euros=N`, `lines=N`: write N zero bytes, N euro signs, and
//!   the numbers 1 to N.
//! - `cat`, `cat=N`: copy stdin, at most N bytes.
//! - `input`: copy stdin, or write `null` when stdin is not a file.
//! - `args`: write `[word]` for each word after it.
//! - `exit=N`, `clock=MS`: end there; move the test clock.
//! - `close=FD,...`: close the descriptors named.
//! - `stop`: write `bye` and end on TERM, move the clock a second, and stop.
//! - `hang`: end after [`LIFETIME`]; `spin`, `flood`: never end; busy; write
//!   forever.
//! - `orphan=FILE`: leave a process that outlives the call behind, its PID in
//!   FILE, and end at once.
//! - `escape=FILE`: leave one in a group of its own, holding the output, its
//!   PID in FILE, and end at once.
//! - `large=OUT:ERR`: write both, in MiB, at once.
//! - `wrap`: run the worker again with the words after it, a process
//!   between lh and the command.
//! - `fd-bootstrap=inherit|limited|clean FILE SOCKET MANIFEST PROGRAM ...`:
//!   supply inheritable files and a connected socket, then exec PROGRAM.
//! - `fd-probe=open|closed|marked`: check the bootstrap descriptors in `fd-manifest`.
//! - `fd-stdio`: check startup protection preserves every stdio flag pattern.
use lh_host::clock::VARIABLE;
use std::{
    fs::{self, File},
    io::{Read as _, Write as _},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{self, Command},
    thread,
    time::Duration,
};

pub const WORKER: &str = "--worker";
/// How long a `hang` step stays: four times the bound every wait in a test has,
/// so a call that must be timed out still is, and a process a killed run left
/// behind still ends rather than sleeping for the life of the machine.
const LIFETIME: Duration = Duration::from_secs(4 * lh_testkit::HANG.as_secs());

pub fn run(words: &[String]) {
    let mut rest = words;
    while let Some((step, after)) = rest.split_first() {
        rest = after;
        let (name, value) = step.split_once('=').unwrap_or((step, ""));
        match name {
            "fd-bootstrap" => {
                fd_bootstrap(value, rest);
                return;
            }
            "fd-probe" => {
                fd_probe(value);
                return;
            }
            "fd-stdio" => fd_stdio(),
            "stdout" => {
                say(1, &unescape(value));
            }
            "stderr" => {
                say(2, &unescape(value));
            }
            "zeros" => zeros(1, number(value)),
            "euros" => {
                say(1, "€".repeat(number(value) as usize).as_bytes());
            }
            "lines" => {
                for line in 1..=number(value) {
                    say(1, format!("{line}\n").as_bytes());
                }
            }
            "cat" => cat(match value.is_empty() {
                true => u64::MAX,
                false => number(value),
            }),
            "input" => match regular(0) {
                true => cat(u64::MAX),
                false => {
                    say(1, b"null\n");
                }
            },
            // Where it runs: a call inherits lh's own directory.
            "cwd" => {
                let dir = std::env::current_dir().expect("a directory");
                say(1, format!("{}\n", dir.display()).as_bytes());
            }
            "args" => {
                for word in rest {
                    say(1, format!("[{word}]").as_bytes());
                }
                rest = &[];
            }
            "exit" => process::exit(number(value) as i32),
            "clock" => clock(value),
            "close" => value.split(',').for_each(|fd| close(number(fd) as i32)),
            "stop" => stop(),
            "hang" => thread::sleep(LIFETIME),
            "spin" => loop {
                std::hint::spin_loop();
            },
            "flood" => while say(1, b"0123456789") {},
            // The supervisor kills this process's group when the call ends,
            // and the test checks the process it left is gone.
            #[allow(clippy::zombie_processes)]
            "orphan" => {
                let left = Command::new(exe()).args([WORKER, "hang"]).spawn();
                let left = left.expect("a process to leave behind");
                fs::write(value, left.id().to_string()).expect("the PID file");
            }
            // The worker exits at once; the test ends this process.
            #[allow(clippy::zombie_processes)]
            "escape" => {
                let left = Command::new(exe())
                    .args([WORKER, "hang"])
                    .process_group(0)
                    .spawn();
                let left = left.expect("a process to leave behind");
                fs::write(value, left.id().to_string()).expect("the PID file");
            }
            "large" => large(value),
            "wrap" => {
                let status = Command::new(exe())
                    .arg(WORKER)
                    .args(rest)
                    .status()
                    .expect("the wrapped command");
                process::exit(status.code().unwrap_or(1));
            }
            _ => panic!("no step {step:?}"),
        }
    }
}

fn exe() -> PathBuf {
    std::env::current_exe().expect("this binary")
}

fn number(text: &str) -> u64 {
    text.parse()
        .unwrap_or_else(|_| panic!("{text:?} is no number"))
}

fn say(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a live slice for the call, and `fd` a descriptor
        // this process holds.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        match written {
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            -1 => return false,
            written => bytes = &bytes[written as usize..],
        }
    }
    true
}

fn zeros(fd: i32, count: u64) {
    let chunk = [0u8; 65536];
    let mut left = count;
    while left > 0 {
        let most = left.min(chunk.len() as u64) as usize;
        if !say(fd, &chunk[..most]) {
            return;
        }
        left -= most as u64;
    }
}

fn cat(most: u64) {
    let mut input = std::io::stdin().take(most);
    let mut output = std::io::stdout();
    let _ = std::io::copy(&mut input, &mut output);
    let _ = output.flush();
}

/// Whether `fd` is a regular file, as a call's saved input is: stdin without
/// one is the null device, which is a character device.
fn regular(fd: i32) -> bool {
    // SAFETY: `stat` is plain data that the call fills.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a descriptor this process holds, and `stat` is writable.
    let read = unsafe { libc::fstat(fd, &mut stat) };
    read == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFREG
}

fn clock(ms: &str) {
    if let Some(path) = std::env::var_os(VARIABLE) {
        fs::write(path, ms).expect("the test clock");
    }
}

fn close(fd: i32) {
    // SAFETY: the descriptor is this process's own.
    unsafe { libc::close(fd) };
}

/// Writes `bye` and ends on TERM, moves the test clock a second, and stops
/// this process: a stopped command is not an exited one.
fn stop() {
    extern "C" fn bye(_: libc::c_int) {
        // SAFETY: writing to a descriptor and `_exit` are async-signal-safe.
        unsafe {
            libc::write(1, b"bye".as_ptr().cast(), 3);
            libc::_exit(0);
        }
    }
    let handler = bye as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler writes one descriptor and exits; both are safe in a
    // signal handler.
    unsafe { libc::signal(libc::SIGTERM, handler) };
    clock("1000");
    // SAFETY: stopping this process touches nothing else.
    unsafe { libc::raise(libc::SIGSTOP) };
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

fn large(sizes: &str) {
    let (out, err) = sizes.split_once(':').expect("large=OUT:ERR");
    let (out, err) = (number(out) << 20, number(err) << 20);
    let thread = thread::spawn(move || zeros(2, err));
    zeros(1, out);
    thread.join().expect("the stderr writer");
}

/// `text` with its escapes decoded, so a step can carry bytes no shell would
/// pass through.
fn unescape(text: &str) -> Vec<u8> {
    let (mut bytes, mut rest) = (Vec::new(), text.as_bytes());
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        if first != b'\\' {
            bytes.push(first);
            continue;
        }
        let (escape, after) = rest.split_first().expect("an escape");
        rest = after;
        match escape {
            b'n' => bytes.push(b'\n'),
            b'r' => bytes.push(b'\r'),
            b't' => bytes.push(b'\t'),
            b'0' => bytes.push(0),
            b'\\' => bytes.push(b'\\'),
            b'x' => {
                let (hex, after) = rest.split_at(2);
                rest = after;
                let hex = std::str::from_utf8(hex).expect("two hex digits");
                bytes.push(u8::from_str_radix(hex, 16).expect("two hex digits"));
            }
            other => panic!("no escape \\{}", *other as char),
        }
    }
    bytes
}

/// Duplicate into the requested range, deliberately without CLOEXEC. Only
/// this worker changes descriptor flags or its soft descriptor limit.
fn inheritable(fd: &impl AsRawFd, minimum: i32) -> OwnedFd {
    // SAFETY: F_DUPFD returns a new descriptor owned by this process.
    let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD, minimum) };
    assert!(
        copy >= minimum,
        "duplicate descriptor: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: F_DUPFD succeeded and ownership has not been given elsewhere.
    unsafe { OwnedFd::from_raw_fd(copy) }
}

fn fd_flags(fd: i32) -> i32 {
    // SAFETY: F_GETFD reads only this process's descriptor flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert_ne!(flags, -1, "flags for fd {fd}");
    flags
}

fn fd_set_flags(fd: i32, flags: i32) {
    // SAFETY: F_SETFD changes only this process's descriptor flags.
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, flags) }, 0);
}

fn fd_limit() -> libc::rlimit {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        // SAFETY: `limit` is writable storage for the resource limit.
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    limit
}

/// A real exec boundary: no pre_exec hook and no test-only production switch.
/// Sources and duplicates are RAII-owned until exec replaces this process.
fn fd_bootstrap(mode: &str, rest: &[String]) {
    assert!(matches!(mode, "inherit" | "limited" | "clean"));
    assert!(rest.len() >= 4, "FILE SOCKET MANIFEST PROGRAM ...");
    // macOS commonly starts with a soft limit below the requested socket
    // number. Raise only this worker's soft limit, never the hard limit.
    if fd_limit().rlim_cur < 512 {
        let mut limit = fd_limit();
        assert!(
            limit.rlim_max > 400,
            "FD fixture needs a hard limit above 400"
        );
        limit.rlim_cur = limit.rlim_max.min(512);
        // SAFETY: the limit belongs only to this bootstrap process.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    }
    let low = inheritable(&File::open(&rest[0]).unwrap(), 8);
    let high = inheritable(&File::open(&rest[0]).unwrap(), 300);
    let stream = UnixStream::connect(&rest[1]).unwrap();
    stream.set_nonblocking(true).unwrap();
    let socket = inheritable(&stream, 400);
    drop(stream);
    let fds = [low.as_raw_fd(), high.as_raw_fd(), socket.as_raw_fd()];
    for fd in fds {
        assert_eq!(fd_flags(fd) & libc::FD_CLOEXEC, 0);
        if mode == "clean" {
            fd_set_flags(fd, fd_flags(fd) | libc::FD_CLOEXEC);
        }
    }
    if mode == "limited" {
        let mut limit = fd_limit();
        assert!(limit.rlim_cur >= 64);
        limit.rlim_cur = 64;
        // SAFETY: changes only this worker's soft limit, after creating the
        // high descriptors, and preserves its existing hard limit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    }
    let expected = if mode == "clean" { libc::FD_CLOEXEC } else { 0 };
    let flags = fds.map(|fd| (fd, fd_flags(fd)));
    fs::write(
        &rest[2],
        serde_json::to_vec(&serde_json::json!({
            "fds": flags,
            "soft_limit": fd_limit().rlim_cur,
            "hard_limit": fd_limit().rlim_max,
        }))
        .unwrap(),
    )
    .unwrap();
    let mut command = Command::new(&rest[3]);
    command.args(&rest[4..]);
    for fd in fds {
        assert_eq!(
            fd_flags(fd) & libc::FD_CLOEXEC,
            expected,
            "fd {fd} before exec"
        );
    }
    let error = command.exec();
    panic!("bootstrap exec failed: {error}");
}

/// The same probe is used directly as a positive control and as the actual
/// saved environment executed by `lh run` through execute/supervise.
fn fd_probe(mode: &str) {
    assert!(matches!(mode, "open" | "closed" | "marked"));
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read("fd-manifest").unwrap()).unwrap();
    let entries: Vec<(i32, i32)> = serde_json::from_value(manifest["fds"].clone()).unwrap();
    assert_eq!(entries.len(), 3);
    assert!(entries[0].0 >= 8 && entries[1].0 >= 300 && entries[2].0 >= 400);
    let before = manifest["soft_limit"].as_u64().unwrap();
    let hard = manifest["hard_limit"].as_u64().unwrap();
    let cap = if cfg!(target_os = "macos") {
        10_240
    } else {
        u64::MAX
    };
    let expected = if mode == "closed" {
        before.max(hard.min(cap))
    } else {
        before
    };
    let limit = fd_limit();
    assert_eq!(
        serde_json::json!(limit.rlim_cur),
        serde_json::json!(expected)
    );
    assert_eq!(serde_json::json!(limit.rlim_max), manifest["hard_limit"]);
    if mode == "marked" {
        for &(fd, _) in &entries {
            assert_eq!(fd_flags(fd) & libc::FD_CLOEXEC, 0);
        }
        lh_host::executor::inherited::protect_inherited_fds().unwrap();
    }
    let mut failures = Vec::new();
    for (index, &(fd, _)) in entries.iter().enumerate() {
        // SAFETY: F_GETFD takes only an integer; an absent descriptor is an
        // expected result, not an invalid memory access.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if mode == "closed" {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if flags != -1 || errno != Some(libc::EBADF) {
                failures.push(format!("fd {fd} flags={flags}, errno={errno:?}"));
            }
        } else {
            assert_ne!(flags, -1, "positive-control fd {fd} missing");
            let expected = if mode == "marked" {
                libc::FD_CLOEXEC
            } else {
                0
            };
            assert_eq!(flags & libc::FD_CLOEXEC, expected);
        }
        let mut byte = [0];
        // SAFETY: the one-byte buffer is live; the socket is nonblocking,
        // and the files are regular files containing a fixed synthetic byte.
        let count = unsafe {
            if index == 2 {
                libc::write(fd, b"X".as_ptr().cast(), 1)
            } else {
                libc::read(fd, byte.as_mut_ptr().cast(), 1)
            }
        };
        if mode == "closed" {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if count != -1 || errno != Some(libc::EBADF) {
                failures.push(format!("fd {fd} I/O={count}, errno={errno:?}"));
            }
        } else {
            assert_eq!(count, 1, "positive-control I/O on fd {fd}");
            if index != 2 {
                assert_eq!(byte, *b"S");
            }
        }
    }
    assert!(
        failures.is_empty(),
        "inherited descriptor failures: {failures:?}"
    );
    assert!(say(1, format!("fd-probe: {mode}\n").as_bytes()));
    assert!(say(2, b"fd-probe: stderr\n"));
}

/// Changing 0-2 is confined to this subprocess, never the test runner. Check
/// both set and clear CLOEXEC on every descriptor, then restore the flags.
fn fd_stdio() {
    let original = [fd_flags(0), fd_flags(1), fd_flags(2)];
    for mask in 0..8 {
        for fd in 0..3 {
            let flags = (original[fd as usize] & !libc::FD_CLOEXEC)
                | if mask & (1 << fd) == 0 {
                    0
                } else {
                    libc::FD_CLOEXEC
                };
            fd_set_flags(fd, flags);
        }
        let before = [fd_flags(0), fd_flags(1), fd_flags(2)];
        lh_host::executor::inherited::protect_inherited_fds().unwrap();
        assert_eq!([fd_flags(0), fd_flags(1), fd_flags(2)], before);
    }
    for (fd, flags) in original.into_iter().enumerate() {
        fd_set_flags(fd as i32, flags);
    }
    assert!(say(1, b"fd-stdio: unchanged\n"));
    assert!(say(2, b"fd-stdio: stderr\n"));
}
