//! The child the spawn tests run: this binary, with words that say what to
//! do, so none of those tests needs a shell or another program on the
//! machine. `cargo test` builds it beside `tests/spawn.rs` and runs it once
//! with no words, which does nothing.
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
//! - `exit=N`, `sleep=MS`, `clock=MS`: end there, wait, move the test clock.
//! - `close=FD,...`: close the descriptors named.
//! - `stop`: write `bye` and end on TERM, move the clock a second, and stop.
//! - `hang`, `spin`, `flood`: never end; busy; write forever.
//! - `orphan=MS`: leave a sleeper behind and end at once.
//! - `large=OUT:ERR`: write both, in MiB, at once.
//! - `wrap`: run this binary again with the words after it, a process
//!   between lh and the command.
use lh::clock::VARIABLE;
use std::{
    fs,
    io::{Read as _, Write as _},
    path::PathBuf,
    process::{self, Command},
    thread,
    time::Duration,
};

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    // `cargo test` runs this binary too, with the harness's own arguments.
    if words.first().is_none_or(|word| word.starts_with('-')) {
        return;
    }
    let mut rest = &words[..];
    while let Some((step, after)) = rest.split_first() {
        rest = after;
        let (name, value) = step.split_once('=').unwrap_or((step, ""));
        match name {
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
            "args" => {
                for word in rest {
                    say(1, format!("[{word}]").as_bytes());
                }
                rest = &[];
            }
            "exit" => process::exit(number(value) as i32),
            "sleep" => thread::sleep(Duration::from_millis(number(value))),
            "clock" => clock(value),
            "close" => value.split(',').for_each(|fd| close(number(fd) as i32)),
            "stop" => stop(),
            "hang" => loop {
                thread::sleep(Duration::from_secs(3600));
            },
            "spin" => loop {
                std::hint::spin_loop();
            },
            "flood" => while say(1, b"0123456789") {},
            // The supervisor kills this process's group when the call ends,
            // and a test that leaves the sleeper behind is one that fails.
            #[allow(clippy::zombie_processes)]
            "orphan" => {
                let sleeper = format!("sleep={}", number(value));
                Command::new(exe()).arg(sleeper).spawn().expect("a sleeper");
            }
            "large" => large(value),
            "wrap" => {
                let status = Command::new(exe())
                    .args(rest)
                    .status()
                    .expect("the wrapped command");
                process::exit(status.code().unwrap_or(1));
            }
            _ => panic!("no step {step:?}"),
        }
    }
}

/// This binary again, as `wrap` and `orphan` run it.
fn exe() -> PathBuf {
    std::env::current_exe().expect("this binary")
}

/// A number a step carries.
fn number(text: &str) -> u64 {
    text.parse()
        .unwrap_or_else(|_| panic!("{text:?} is no number"))
}

/// Writes all of `bytes` to `fd`; false once the other end is gone.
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

/// Writes `count` zero bytes to `fd`, a chunk at a time.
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

/// Copies stdin to stdout, at most `most` bytes.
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

/// Moves the test clock a program reads, in the file `LH_CLOCK` names.
fn clock(ms: &str) {
    if let Some(path) = std::env::var_os(VARIABLE) {
        fs::write(path, ms).expect("the test clock");
    }
}

/// Closes `fd`, which a command's pipe may be.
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

/// Writes `OUT:ERR` MiB of zeros to stdout and stderr at once.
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
