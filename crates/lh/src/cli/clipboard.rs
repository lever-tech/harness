//! Best-effort OS clipboard writer and reader, complementing OSC 52 for
//! terminals and multiplexers that ignore or block terminal clipboard sequences.
//!
//! Inside tmux, writes go through `tmux load-buffer -w -` first. With tmux's
//! `set-clipboard external` (the default) tmux drops the OSC 52 that
//! applications send, and `load-buffer -w` is the path tmux still honors. tmux
//! runs on this host, so that path is valid even when SSH variables are set.
//! Local helpers run only outside SSH.
use lh_client::protocol::UPLOAD_LIMIT;
use lh_host::{cancel::Flag, clock::Clock};
use std::{
    env,
    ffi::OsString,
    io::{Read as _, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// How long the TUI waits for a local clipboard write helper to take the bytes
/// and exit before giving up and reaping it.
const WAIT: Duration = Duration::from_secs(1);

/// How long the TUI waits for a local clipboard read helper (including macOS
/// TIFF-to-PNG conversion on Retina screenshots) before killing and reaping it.
const READ_WAIT: Duration = Duration::from_secs(3);

/// How long between non-blocking exit polls while waiting on the helper.
const POLL: Duration = Duration::from_millis(10);

/// Maximum bytes read from a MIME-type listing helper (`wl-paste --list-types`
/// / `xclip -t TARGETS`).
#[cfg(not(target_os = "macos"))]
const LIST_LIMIT: usize = 64 * 1024;

/// What was read from the local OS clipboard.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Clip {
    /// Raw media bytes (PNG, JPEG, WebP, GIF, PDF) and their canonical extension.
    Media { ext: &'static str, bytes: Vec<u8> },
    /// A single local file copied in Finder / a desktop file manager.
    File(PathBuf),
    /// Plain UTF-8 text.
    Text(String),
    /// Clipboard is empty or contains no supported media or text.
    Empty,
}

/// Writes `text` to the OS clipboard through the first helper that accepts it.
/// Returns `true` if a helper accepted the bytes. After its stdin is written,
/// each helper has `WAIT` to exit; one that misses it is killed and skipped.
pub(super) fn copy(text: &str) -> bool {
    for (program, args) in copy_helpers(|name| env::var_os(name)) {
        if run(program, args, text, WAIT) {
            return true;
        }
    }

    false
}

/// Reads an image, single copied file, or plain text from the local OS
/// clipboard when not in an SSH session.
///
/// Always bounded by `UPLOAD_LIMIT` bytes and `READ_WAIT` wall time.
pub(super) fn read() -> Result<Clip, String> {
    if in_ssh(|name| non_empty(env::var_os(name))) {
        return Err("local clipboard is unavailable over SSH".into());
    }

    read_local(UPLOAD_LIMIT, READ_WAIT)
}

/// A helper program and the fixed arguments it runs with.
type Helper = (&'static str, &'static [&'static str]);

/// Sends stdin to the attached client's clipboard through tmux itself.
const TMUX_LOAD_BUFFER: Helper = ("tmux", &["load-buffer", "-w", "-"]);

/// The helpers `copy` tries, in order, for the environment `var` reads.
///
/// Inside tmux the tmux helper comes first. Over SSH the local helpers would
/// write to the remote host's clipboard, so none is offered.
fn copy_helpers(var: impl Fn(&str) -> Option<OsString>) -> Vec<Helper> {
    let set = |name: &str| non_empty(var(name));

    let mut list: Vec<Helper> = Vec::new();
    if set("TMUX") {
        list.push(TMUX_LOAD_BUFFER);
    }
    if !in_ssh(set) {
        list.extend(local_helpers(set));
    }

    list
}

fn non_empty(value: Option<OsString>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn in_ssh(set: impl Fn(&str) -> bool) -> bool {
    ["SSH_TTY", "SSH_CONNECTION"].into_iter().any(set)
}

#[cfg(target_os = "macos")]
fn local_helpers(_set: impl Fn(&str) -> bool) -> Vec<Helper> {
    vec![("pbcopy", &[])]
}

#[cfg(not(target_os = "macos"))]
fn local_helpers(set: impl Fn(&str) -> bool) -> Vec<Helper> {
    let mut list: Vec<Helper> = Vec::new();

    if set("WAYLAND_DISPLAY") {
        list.push(("wl-copy", &[]));
    }
    if set("DISPLAY") {
        list.push(("xclip", &["-selection", "clipboard"]));
        list.push(("xsel", &["--clipboard", "--input"]));
    }

    list
}

/// Outcome of running a bounded stdout-capturing helper process.
#[derive(Debug, PartialEq, Eq)]
enum Capture {
    Ok(Vec<u8>),
    TooLarge,
    Timeout,
    NotFound,
    Failed,
}

fn run_capture(program: &str, args: &[&str], max_bytes: usize, limit: Duration) -> Capture {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Capture::NotFound,
        Err(_) => return Capture::Failed,
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Capture::Failed;
    };

    let cap = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let (tx, rx) = mpsc::channel();
    let reader = thread::Builder::new()
        .name("lh-clip-read".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let res = stdout.take(cap).read_to_end(&mut buf).map(|_| buf);
            let _ = tx.send(res);
        });
    if reader.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Capture::Failed;
    }

    let clock = Clock::from_env();
    let cancel = Flag::new(false);
    let started = clock.now();
    let bytes = loop {
        let elapsed = clock.since(started);
        let remaining = limit.saturating_sub(elapsed);
        if remaining.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return Capture::Timeout;
        }
        match rx.recv_timeout(remaining.min(POLL)) {
            Ok(Ok(bytes)) => break bytes,
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                let _ = child.wait();
                return Capture::Failed;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };

    if bytes.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Capture::TooLarge;
    }

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Capture::Ok(bytes)
                } else {
                    Capture::Failed
                };
            }
            Ok(None) if clock.since(started) >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Capture::Timeout;
            }
            Ok(None) => {
                let _ = clock.sleep(&cancel, POLL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Capture::Failed;
            }
        }
    }
}

#[cfg(target_os = "macos")]
const JXA_READ: &str = r#"
ObjC.import("AppKit");
ObjC.import("Foundation");

function ok(obj) {
  if (!obj) { return false; }
  if (typeof obj.isNil === "function") { return !obj.isNil(); }
  return true;
}

function readPasteboard(pb, maxBytes) {
  var out = $.NSFileHandle.fileHandleWithStandardOutput;
  function writeStr(s) {
    out.writeData($.NSString.stringWithString(s).dataUsingEncoding($.NSUTF8StringEncoding));
  }
  function writeMedia(ext, data) {
    if (!ok(data)) { return false; }
    var len = Number(data.length);
    if (!(len > 0)) { return false; }
    if (len > maxBytes) {
      writeStr("TOO_LARGE " + len + "\n");
      return true;
    }
    writeStr("MEDIA " + ext + "\n");
    out.writeData(data);
    return true;
  }

  // Check single copied local file URL first: Finder places a TIFF icon preview
  // alongside `public.file-url`, and checking file-url first preserves the real
  // file bytes and filename instead of attaching Finder's icon.
  var items = pb.pasteboardItems;
  if (ok(items) && Number(items.count) === 1) {
    var urlStr = items.objectAtIndex(0).stringForType("public.file-url");
    if (ok(urlStr)) {
      var url = $.NSURL.URLWithString(urlStr);
      if (ok(url) && url.isFileURL && ok(url.path)) {
        var path = ObjC.unwrap(url.path);
        if (path && path.length > 0) {
          writeStr("FILE\n" + path);
          return undefined;
        }
      }
    }
  }

  var direct = [
    ["public.png", "png"],
    ["public.jpeg", "jpg"],
    ["org.webmproject.webp", "webp"],
    ["public.webp", "webp"],
    ["com.compuserve.gif", "gif"],
    ["com.adobe.pdf", "pdf"]
  ];
  for (var i = 0; i < direct.length; i++) {
    var d = pb.dataForType(direct[i][0]);
    if (writeMedia(direct[i][1], d)) {
      return undefined;
    }
  }

  var tiff = pb.dataForType("public.tiff");
  if (ok(tiff) && Number(tiff.length) > 0) {
    var rep = $.NSBitmapImageRep.imageRepWithData(tiff);
    if (ok(rep)) {
      var png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
      if (writeMedia("png", png)) {
        return undefined;
      }
    }
  }

  var text = pb.stringForType("public.utf8-plain-text");
  if (ok(text)) {
    var s = ObjC.unwrap(text);
    if (s && s.length > 0) {
      var bytes = $.NSString.stringWithString(s).dataUsingEncoding($.NSUTF8StringEncoding);
      if (ok(bytes) && Number(bytes.length) > maxBytes) {
        writeStr("TOO_LARGE " + Number(bytes.length) + "\n");
      } else {
        writeStr("TEXT\n" + s);
      }
      return undefined;
    }
  }

  writeStr("EMPTY\n");
  return undefined;
}

function run(argv) {
  var maxBytes = parseInt(argv[0], 10);
  return readPasteboard($.NSPasteboard.generalPasteboard, maxBytes);
}
"#;

#[cfg(target_os = "macos")]
fn read_local(max_bytes: usize, limit: Duration) -> Result<Clip, String> {
    let limit_arg = max_bytes.to_string();
    // Header line is at most 64 bytes (`MEDIA webp\n` / `TOO_LARGE <digits>\n`).
    let capture_cap = max_bytes.saturating_add(64);
    match run_capture(
        "osascript",
        &["-l", "JavaScript", "-e", JXA_READ, &limit_arg],
        capture_cap,
        limit,
    ) {
        Capture::Ok(bytes) => parse_jxa_output(&bytes, max_bytes),
        Capture::TooLarge => Err(over_limit(None, max_bytes)),
        Capture::Timeout => Err("reading the clipboard timed out".into()),
        Capture::NotFound => Err("osascript is not available to read the clipboard".into()),
        Capture::Failed => Err("could not read the local clipboard".into()),
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_jxa_output(raw: &[u8], max_bytes: usize) -> Result<Clip, String> {
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Ok(Clip::Empty);
    };
    let header = std::str::from_utf8(&raw[..nl]).map_err(|_| "invalid clipboard header")?;
    let body = &raw[nl + 1..];

    if let Some(size) = header.strip_prefix("TOO_LARGE ") {
        let actual = size.trim().parse::<usize>().ok();
        return Err(over_limit(actual, max_bytes));
    }
    if let Some(ext) = header.strip_prefix("MEDIA ") {
        if body.len() > max_bytes {
            return Err(over_limit(Some(body.len()), max_bytes));
        }
        let ext = match ext.trim() {
            "png" => "png",
            "jpg" => "jpg",
            "webp" => "webp",
            "gif" => "gif",
            "pdf" => "pdf",
            other => return Err(format!("unsupported clipboard media type {other}")),
        };
        return Ok(Clip::Media {
            ext,
            bytes: body.to_vec(),
        });
    }
    if header == "FILE" {
        let path = std::str::from_utf8(body).map_err(|_| "copied file path is not UTF-8")?;
        if path.is_empty() {
            return Ok(Clip::Empty);
        }
        return Ok(Clip::File(PathBuf::from(path)));
    }
    if header == "TEXT" {
        let text =
            String::from_utf8(body.to_vec()).map_err(|_| "clipboard text is not valid UTF-8")?;
        return Ok(if text.is_empty() {
            Clip::Empty
        } else {
            Clip::Text(text)
        });
    }

    Ok(Clip::Empty)
}

#[cfg(not(target_os = "macos"))]
fn read_local(max_bytes: usize, limit: Duration) -> Result<Clip, String> {
    let has = |name| env::var_os(name).is_some_and(|value| !value.is_empty());

    if has("WAYLAND_DISPLAY") {
        match read_wayland(max_bytes, limit) {
            Err(LinuxMiss::NotFound) => {}
            Err(LinuxMiss::Error(msg)) => return Err(msg),
            Ok(clip) => return Ok(clip),
        }
    }
    if has("DISPLAY") {
        match read_x11(max_bytes, limit) {
            Err(LinuxMiss::NotFound) => {}
            Err(LinuxMiss::Error(msg)) => return Err(msg),
            Ok(clip) => return Ok(clip),
        }
    }

    Err("no local clipboard tool available (install wl-paste or xclip)".into())
}

#[cfg(not(target_os = "macos"))]
enum LinuxMiss {
    NotFound,
    Error(String),
}

#[cfg(any(not(target_os = "macos"), test))]
const MEDIA_MIMES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
    ("application/pdf", "pdf"),
];

#[cfg(any(not(target_os = "macos"), test))]
fn pick_media_mime(types: &str) -> Option<(&'static str, &'static str)> {
    let offered: Vec<&str> = types.lines().map(str::trim).collect();
    MEDIA_MIMES
        .iter()
        .copied()
        .find(|(mime, _)| offered.contains(mime))
}

#[cfg(not(target_os = "macos"))]
fn remaining_budget(
    clock: &Clock,
    started: std::time::Instant,
    limit: Duration,
) -> Result<Duration, LinuxMiss> {
    let left = limit.saturating_sub(clock.since(started));
    if left.is_zero() {
        Err(LinuxMiss::Error("reading the clipboard timed out".into()))
    } else {
        Ok(left)
    }
}

#[cfg(not(target_os = "macos"))]
fn read_wayland(max_bytes: usize, limit: Duration) -> Result<Clip, LinuxMiss> {
    let clock = Clock::from_env();
    let started = clock.now();
    let types = match run_capture(
        "wl-paste",
        &["--list-types"],
        LIST_LIMIT,
        remaining_budget(&clock, started, limit)?,
    ) {
        Capture::Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Capture::NotFound => return Err(LinuxMiss::NotFound),
        Capture::Timeout => return Err(LinuxMiss::Error("reading the clipboard timed out".into())),
        Capture::TooLarge => {
            return Err(LinuxMiss::Error("clipboard type list is too large".into()));
        }
        Capture::Failed => return Ok(Clip::Empty),
    };

    if let Some((mime, ext)) = pick_media_mime(&types) {
        return match run_capture(
            "wl-paste",
            &["--no-newline", "--type", mime],
            max_bytes,
            remaining_budget(&clock, started, limit)?,
        ) {
            Capture::Ok(bytes) if !bytes.is_empty() => Ok(Clip::Media { ext, bytes }),
            Capture::Ok(_) | Capture::Failed => Ok(Clip::Empty),
            Capture::TooLarge => Err(LinuxMiss::Error(over_limit(None, max_bytes))),
            Capture::Timeout => Err(LinuxMiss::Error("reading the clipboard timed out".into())),
            Capture::NotFound => Err(LinuxMiss::NotFound),
        };
    }

    if types.lines().any(|t| t.trim() == "text/uri-list")
        && let Capture::Ok(bytes) = run_capture(
            "wl-paste",
            &["--no-newline", "--type", "text/uri-list"],
            LIST_LIMIT,
            remaining_budget(&clock, started, limit)?,
        )
        && let Some(path) = parse_single_file_uri(&String::from_utf8_lossy(&bytes))
    {
        return Ok(Clip::File(path));
    }

    match run_capture(
        "wl-paste",
        &["--no-newline"],
        max_bytes,
        remaining_budget(&clock, started, limit)?,
    ) {
        Capture::Ok(bytes) => {
            let text = String::from_utf8(bytes)
                .map_err(|_| LinuxMiss::Error("clipboard text is not valid UTF-8".into()))?;
            Ok(if text.is_empty() {
                Clip::Empty
            } else {
                Clip::Text(text)
            })
        }
        Capture::TooLarge => Err(LinuxMiss::Error(over_limit(None, max_bytes))),
        Capture::Timeout => Err(LinuxMiss::Error("reading the clipboard timed out".into())),
        Capture::NotFound => Err(LinuxMiss::NotFound),
        Capture::Failed => Ok(Clip::Empty),
    }
}

#[cfg(not(target_os = "macos"))]
fn read_x11(max_bytes: usize, limit: Duration) -> Result<Clip, LinuxMiss> {
    let clock = Clock::from_env();
    let started = clock.now();
    let types = match run_capture(
        "xclip",
        &["-selection", "clipboard", "-t", "TARGETS", "-o"],
        LIST_LIMIT,
        remaining_budget(&clock, started, limit)?,
    ) {
        Capture::Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Capture::NotFound => return Err(LinuxMiss::NotFound),
        Capture::Timeout => return Err(LinuxMiss::Error("reading the clipboard timed out".into())),
        Capture::TooLarge => {
            return Err(LinuxMiss::Error("clipboard type list is too large".into()));
        }
        Capture::Failed => return Ok(Clip::Empty),
    };

    if let Some((mime, ext)) = pick_media_mime(&types) {
        return match run_capture(
            "xclip",
            &["-selection", "clipboard", "-t", mime, "-o"],
            max_bytes,
            remaining_budget(&clock, started, limit)?,
        ) {
            Capture::Ok(bytes) if !bytes.is_empty() => Ok(Clip::Media { ext, bytes }),
            Capture::Ok(_) | Capture::Failed => Ok(Clip::Empty),
            Capture::TooLarge => Err(LinuxMiss::Error(over_limit(None, max_bytes))),
            Capture::Timeout => Err(LinuxMiss::Error("reading the clipboard timed out".into())),
            Capture::NotFound => Err(LinuxMiss::NotFound),
        };
    }

    if types.lines().any(|t| t.trim() == "text/uri-list")
        && let Capture::Ok(bytes) = run_capture(
            "xclip",
            &["-selection", "clipboard", "-t", "text/uri-list", "-o"],
            LIST_LIMIT,
            remaining_budget(&clock, started, limit)?,
        )
        && let Some(path) = parse_single_file_uri(&String::from_utf8_lossy(&bytes))
    {
        return Ok(Clip::File(path));
    }

    for args in [
        &["-selection", "clipboard", "-t", "UTF8_STRING", "-o"][..],
        &["-selection", "clipboard", "-o"][..],
    ] {
        match run_capture(
            "xclip",
            args,
            max_bytes,
            remaining_budget(&clock, started, limit)?,
        ) {
            Capture::Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| LinuxMiss::Error("clipboard text is not valid UTF-8".into()))?;
                return Ok(if text.is_empty() {
                    Clip::Empty
                } else {
                    Clip::Text(text)
                });
            }
            Capture::TooLarge => return Err(LinuxMiss::Error(over_limit(None, max_bytes))),
            Capture::Timeout => {
                return Err(LinuxMiss::Error("reading the clipboard timed out".into()));
            }
            Capture::NotFound => return Err(LinuxMiss::NotFound),
            Capture::Failed => {}
        }
    }

    Ok(Clip::Empty)
}

#[cfg(any(not(target_os = "macos"), test))]
fn parse_single_file_uri(list: &str) -> Option<PathBuf> {
    let mut uris = list
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let first = uris.next()?;
    if uris.next().is_some() {
        return None;
    }
    let rest = first
        .strip_prefix("file://localhost")
        .or_else(|| first.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    lh_core::percent::decode(rest).map(PathBuf::from)
}

fn over_limit(actual: Option<usize>, max_bytes: usize) -> String {
    let limit_mib = max_bytes / (1024 * 1024);
    match actual {
        Some(bytes) => {
            let mib = bytes as f64 / (1024.0 * 1024.0);
            format!("clipboard image is {mib:.1} MiB (limit is {limit_mib} MiB)")
        }
        None => format!("clipboard content is over {limit_mib} MiB"),
    }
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

    let clock = Clock::from_env();
    let cancel = Flag::new(false);
    let started = clock.now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if clock.since(started) >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => {
                let _ = clock.sleep(&cancel, POLL);
            }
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

    #[test]
    fn run_capture_bounds_size_timeout_and_exit_status() {
        assert_eq!(
            run_capture("/bin/sh", &["-c", "printf 'abc'"], 8, WAIT),
            Capture::Ok(b"abc".to_vec())
        );
        assert_eq!(
            run_capture("/bin/sh", &["-c", "printf '123456789'"], 8, WAIT),
            Capture::TooLarge
        );
        assert_eq!(
            run_capture("/bin/sh", &["-c", "sleep 2"], 8, Duration::from_millis(80)),
            Capture::Timeout
        );
        assert_eq!(
            run_capture("/bin/sh", &["-c", "exit 2"], 8, WAIT),
            Capture::Failed
        );
        assert_eq!(
            run_capture("lh-nonexistent-clipboard-helper", &[], 8, WAIT),
            Capture::NotFound
        );
    }

    #[test]
    fn parses_jxa_media_file_text_empty_and_too_large_outputs() {
        let mut raw = b"MEDIA png\n".to_vec();
        raw.extend_from_slice(&[0x89, b'P', b'N', b'G']);
        assert_eq!(
            parse_jxa_output(&raw, UPLOAD_LIMIT).unwrap(),
            Clip::Media {
                ext: "png",
                bytes: vec![0x89, b'P', b'N', b'G'],
            }
        );

        assert_eq!(
            parse_jxa_output(b"FILE\n/tmp/my shot.png", UPLOAD_LIMIT).unwrap(),
            Clip::File(PathBuf::from("/tmp/my shot.png"))
        );
        assert_eq!(
            parse_jxa_output(b"TEXT\nhello world", UPLOAD_LIMIT).unwrap(),
            Clip::Text("hello world".into())
        );
        assert_eq!(
            parse_jxa_output(b"EMPTY\n", UPLOAD_LIMIT).unwrap(),
            Clip::Empty
        );

        let err = parse_jxa_output(b"TOO_LARGE 10485760\n", UPLOAD_LIMIT).unwrap_err();
        assert!(err.contains("10.0 MiB") && err.contains("8 MiB"), "{err}");
    }

    #[test]
    fn linux_mime_selection_and_file_uri_parsing() {
        assert_eq!(
            pick_media_mime("text/plain\nimage/jpeg\nimage/png\n"),
            Some(("image/png", "png"))
        );
        assert_eq!(
            pick_media_mime("application/pdf\ntext/plain\n"),
            Some(("application/pdf", "pdf"))
        );
        assert_eq!(pick_media_mime("text/plain\nUTF8_STRING\n"), None);

        assert_eq!(
            parse_single_file_uri("# comment\nfile:///tmp/my%20shot.png\n"),
            Some(PathBuf::from("/tmp/my shot.png"))
        );
        assert_eq!(
            parse_single_file_uri("file:///tmp/a.png\nfile:///tmp/b.png\n"),
            None
        );
        assert_eq!(parse_single_file_uri("https://example.com/a.png"), None);
    }

    /// The environment `copy_helpers` reads: exactly `pairs` are set.
    fn vars(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    #[test]
    fn over_ssh_without_tmux_offers_no_helper() {
        let var = vars(&[
            ("SSH_CONNECTION", "10.0.0.2 40022 10.0.0.1 22"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
        ]);

        assert_eq!(copy_helpers(var), Vec::<Helper>::new());
    }

    #[test]
    fn inside_tmux_over_ssh_tries_tmux_and_no_local_helper() {
        let var = vars(&[
            ("TMUX", "/tmp/tmux-1000/default,4242,0"),
            ("SSH_CONNECTION", "10.0.0.2 40022 10.0.0.1 22"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
        ]);

        let helpers = copy_helpers(var);

        let expected: Vec<Helper> = vec![("tmux", &["load-buffer", "-w", "-"])];
        assert_eq!(helpers, expected);
        assert!(helpers.iter().all(|(program, _)| *program != "wl-copy"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn inside_tmux_locally_tries_tmux_before_local_helpers() {
        let var = vars(&[
            ("TMUX", "/tmp/tmux-1000/default,4242,0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ]);

        let expected: Vec<Helper> = vec![("tmux", &["load-buffer", "-w", "-"]), ("wl-copy", &[])];
        assert_eq!(copy_helpers(var), expected);
    }

    #[test]
    fn empty_tmux_variable_is_unset() {
        let var = vars(&[
            ("TMUX", ""),
            ("SSH_CONNECTION", "10.0.0.2 40022 10.0.0.1 22"),
        ]);

        assert_eq!(copy_helpers(var), Vec::<Helper>::new());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn empty_ssh_variables_are_unset_and_local_helpers_keep_their_order() {
        let var = vars(&[
            ("SSH_CONNECTION", ""),
            ("SSH_TTY", ""),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
        ]);

        let expected: Vec<Helper> = vec![
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        assert_eq!(copy_helpers(var), expected);
    }
}
