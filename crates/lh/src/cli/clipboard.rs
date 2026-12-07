//! Best-effort local OS clipboard writer, complementing OSC 52 for terminals
//! and multiplexers that ignore or block terminal clipboard sequences.
use std::{
    env,
    io::Write,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// How long the TUI waits for a local clipboard helper to take the bytes and
/// exit before giving up and reaping it.
const WAIT: Duration = Duration::from_secs(1);

/// How long between non-blocking exit polls while waiting on the helper.
const POLL: Duration = Duration::from_millis(10);

/// Writes `text` to the local OS clipboard when not in an SSH session.
/// Returns `true` if a local clipboard helper accepted the bytes.
pub(super) fn copy(text: &str) -> bool {
    if in_ssh() {
        return false;
    }

    for (program, args) in candidates() {
        if run(program, args, text, WAIT) {
            return true;
        }
    }

    false
}

fn in_ssh() -> bool {
    ["SSH_TTY", "SSH_CONNECTION"]
        .into_iter()
        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
}

#[cfg(target_os = "macos")]
fn candidates() -> Vec<(&'static str, &'static [&'static str])> {
    vec![("pbcopy", &[])]
}

#[cfg(not(target_os = "macos"))]
fn candidates() -> Vec<(&'static str, &'static [&'static str])> {
    let mut list: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    let has = |name| env::var_os(name).is_some_and(|value| !value.is_empty());

    if has("WAYLAND_DISPLAY") {
        list.push(("wl-copy", &[]));
    }
    if has("DISPLAY") {
        list.push(("xclip", &["-selection", "clipboard"]));
        list.push(("xsel", &["--clipboard", "--input"]));
    }

    list
}

fn run(program: &str, args: &[&str], text: &str, limit: Duration) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());

    if !wrote {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }

    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => thread::sleep(POLL),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writes_utf8_bytes_to_helper_stdin_and_reports_status() {
        let dir = lh_testkit::tempdir();
        let out = dir.path().join("clip.txt");
        let script = format!("cat > '{}'", out.display());
        let sample = "hello 界\nsecond line";

        assert!(run("/bin/sh", &["-c", &script], sample, WAIT));
        assert_eq!(fs::read_to_string(&out).unwrap(), sample);

        assert!(!run("/bin/sh", &["-c", "exit 1"], sample, WAIT));
        assert!(!run("lh-nonexistent-clipboard-helper", &[], sample, WAIT));
    }
}
