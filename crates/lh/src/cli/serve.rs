//! The page, and the owner's lines over plain HTTP, for a browser.
//!
//! `lh serve` is a pipe that knows no message, as `lh pipe` is: a stream
//! of events down and requests up are joined to one connection to the
//! owner's socket, and the page it gives greets the owner for itself. So a
//! change of the protocol never touches it.
//!
//! It listens where only this person's programs reach: a socket file,
//! whose mode is the admission as the owner's own is, or a loopback port,
//! where a key in the address keeps the machine's other users and the
//! browser's other pages out. Reaching it from another machine and being
//! let in there are the carrier's: a proxy, a tunnel, `ssh -L`.
mod http;

use super::{Invocation, attach, launch, state_dir};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Launch};
use lh_front::{
    border::Part,
    line::Style,
    theme::{Color, Theme},
};
use lh_host::file;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

const INDEX: &str = include_str!("../../../page/web/index.html");
const SCRIPT: &str = include_str!("../../../page/web/lh.js");
const MODULE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lh_page.wasm"));

/// Where it listens when not told: a port of this machine only.
const LISTEN: &str = "127.0.0.1:10804";

/// How long a stream says nothing before a line that means nothing goes
/// down it: a tunnel then keeps it, and a page can tell a dead one.
const QUIET: Duration = Duration::from_secs(15);

/// How long a peer may send nothing between requests, or take nothing of
/// an answer, before it is let go.
const IDLE: Duration = Duration::from_secs(120);
const STALLED: Duration = Duration::from_secs(30);

/// The most peers at once: a thread each.
const PEERS: usize = 64;

struct Served {
    /// What every path begins with: the key on a port, nothing on a file.
    prefix: String,
    /// The page, in the looks the owner's configuration states.
    index: String,
    state: PathBuf,
    launch: Launch,
    /// The way up of each open stream, by the name its page gave it.
    streams: Mutex<BTreeMap<String, UnixStream>>,
    peers: AtomicUsize,
}

enum Listener {
    Port(TcpListener),
    File(UnixListener),
}

type Peer = (Box<dyn Read + Send>, Box<dyn Write + Send>);

impl Listener {
    /// The next peer, as a way to read it and a way to write to it.
    fn accept(&self) -> io::Result<Peer> {
        match self {
            Self::Port(listener) => {
                let (peer, _) = listener.accept()?;

                peer.set_nodelay(true)?;
                peer.set_read_timeout(Some(IDLE))?;
                peer.set_write_timeout(Some(STALLED))?;
                Ok((Box::new(peer.try_clone()?), Box::new(peer)))
            }

            Self::File(listener) => {
                let (peer, _) = listener.accept()?;

                peer.set_read_timeout(Some(IDLE))?;
                peer.set_write_timeout(Some(STALLED))?;
                Ok((Box::new(peer.try_clone()?), Box::new(peer)))
            }
        }
    }
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let (state, launch) = (state_dir(invocation)?, launch(invocation)?);

    // There is an owner, or one is started: one that cannot be says so
    // now, not to a page.
    drop(client::socket(&state, &launch)?);

    let looks = attach::looks(invocation)?;
    let (listener, prefix, address) = listen(invocation.get("listen").unwrap_or(LISTEN), &state)?;

    let served = Arc::new(Served {
        prefix,
        index: index(&looks.theme, &looks.border),
        state,
        launch,
        streams: Mutex::default(),
        peers: AtomicUsize::new(0),
    });

    writeln!(out, "{address}")?;
    out.flush()?;

    loop {
        let (reader, writer) = match listener.accept() {
            Ok(peer) => peer,

            // A peer that left before it was taken is nobody's fault.
            Err(error) if error.kind() == ErrorKind::ConnectionAborted => continue,

            // A listener that cannot take anyone says so and ends.
            Err(error) => return Err(error.into()),
        };

        // One more than there is room for is let go unanswered.
        if served.peers.fetch_add(1, Ordering::SeqCst) >= PEERS {
            served.peers.fetch_sub(1, Ordering::SeqCst);
            continue;
        }

        let served = served.clone();
        let peer = thread::Builder::new().name("serve-peer".into());

        peer.spawn(move || {
            served.peer(reader, writer);
            served.peers.fetch_sub(1, Ordering::SeqCst);
        })?;
    }
}

/// Listens at `address`: a path is a socket file, anything else a port of
/// this machine. With it, what every path begins with and what to tell
/// the person to open.
fn listen(address: &str, state: &Path) -> Result<(Listener, String, String)> {
    let refused = |why: &str| Error::new("ListenRefused").with(Fact::Reason(why.into()));

    if address.contains('/') {
        let path = Path::new(address);
        let stale = fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket());

        // A socket nobody listens at is what the last one left.
        if stale && UnixStream::connect(path).is_err() {
            fs::remove_file(path)?;
        }

        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;

        return Ok((Listener::File(listener), String::new(), address.to_owned()));
    }

    let wanted: SocketAddr = (address.parse()).map_err(|_| refused("not an address and a port"))?;

    if !wanted.ip().is_loopback() {
        let only = "a port is this machine's only: what reaches others goes in front";

        return Err(refused(only));
    }

    let listener = TcpListener::bind(wanted)?;
    let (key, bound) = (key(state)?, listener.local_addr()?);

    Ok((
        Listener::Port(listener),
        format!("/{key}"),
        format!("http://{bound}/{key}/"),
    ))
}

/// The key of this state directory's page: made once, so an address a
/// person kept goes on working. Removing the file makes another.
fn key(state: &Path) -> Result<String> {
    let path = state.join("serve.key");

    if let Some(kept) = file::missing(file::read(&path, 256))? {
        let key = kept.trim();
        let whole = key.len() >= 32
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));

        return match whole {
            true => Ok(key.to_owned()),
            false => Err(Error::new("InvalidKey").with(Fact::Reason(path.display().to_string()))),
        };
    }

    let key = file::random()?;
    file::create_file(&path, key.as_bytes())?;

    Ok(key)
}

/// The page with the looks of `theme` in the place of its own, when the
/// configuration states any, and the parts of the border by name.
fn index(theme: &Theme, border: &[Part]) -> String {
    let named = |part: &Part| Part::ALL.iter().find(|(known, _)| known == part);
    let border: Vec<&str> = border
        .iter()
        .filter_map(named)
        .map(|(_, name)| *name)
        .collect();

    let page = INDEX.replace("/*border*/", &border.join(" "));
    let own = (page.find("/*theme*/")).zip(page.find("/*end*/"));

    match own {
        Some((from, to)) if *theme != Theme::default() => {
            format!("{}{}{}", &page[..from], css(theme), &page[to..])
        }
        _ => page,
    }
}

/// A rule for every role, by the name a theme has for it. A color the
/// theme takes from the terminal's palette is no color here: the page's
/// text color stands.
fn css(theme: &Theme) -> String {
    let hex = |color: Option<Color>| match color {
        Some(Color::Rgb(r, g, b)) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        _ => None,
    };
    let mut css = String::new();

    for (style, name) in Style::ROLES {
        let look = theme.stated(style);
        let whom = match style {
            Style::Text => "body, .text".to_owned(),
            _ => format!(".{name}"),
        };
        let mut rule = String::new();

        if let Some(color) = hex(look.fg) {
            let _ = write!(rule, " color: {color};");
        }
        if let Some(color) = hex(look.bg) {
            let _ = write!(rule, " background: {color};");
        }
        for (on, how) in [
            (look.bold, " font-weight: bold;"),
            (look.italic, " font-style: italic;"),
            (look.underline, " text-decoration: underline;"),
            (look.dim, " opacity: .6;"),
        ] {
            if on {
                rule.push_str(how);
            }
        }

        let _ = writeln!(css, "{whom} {{{rule} }}");
    }
    css
}

/// A stream's name is its page's to make up: short, and nothing that
/// means something in a path.
fn named(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Served {
    /// Answers a peer's requests, one after another, until it leaves or
    /// asks for a stream, which is the rest of its connection.
    fn peer(&self, reader: Box<dyn Read + Send>, mut writer: Box<dyn Write + Send>) {
        let mut reader = BufReader::new(reader);

        while let Ok(Some(request)) = http::read(&mut reader) {
            let path = request.path.strip_prefix(&self.prefix).unwrap_or("");
            let text = "text/plain; charset=utf-8";

            // Only the page itself opens a stream or sends on one.
            let streams = path.starts_with("/down/") || path.starts_with("/up/");

            let answered = match (request.method.as_str(), path) {
                _ if streams && request.foreign => {
                    http::answer(&mut writer, "403 Forbidden", text, b"not from this page")
                }

                ("GET", "/") => http::answer(
                    &mut writer,
                    "200 OK",
                    "text/html; charset=utf-8",
                    self.index.as_bytes(),
                ),
                ("GET", "/lh.js") => http::answer(
                    &mut writer,
                    "200 OK",
                    "text/javascript; charset=utf-8",
                    SCRIPT.as_bytes(),
                ),
                ("GET", "/lh.wasm") => {
                    http::answer(&mut writer, "200 OK", "application/wasm", MODULE)
                }

                ("GET", path) if path.strip_prefix("/down/").is_some_and(named) => {
                    return self.stream(&path[6..], writer);
                }

                ("POST", path) if path.strip_prefix("/up/").is_some_and(named) => {
                    match self.up(&path[4..], &request.body) {
                        true => http::answer(&mut writer, "204 No Content", text, b""),
                        false => http::answer(&mut writer, "410 Gone", text, b"no such stream"),
                    }
                }

                _ => http::answer(&mut writer, "404 Not Found", text, b"nothing here"),
            };

            if answered.is_err() {
                return;
            }
        }
    }

    /// Lines for the owner, onto the stream `name`: whether there is one.
    /// A line is ended if its sender did not end it, so two requests
    /// never run together.
    fn up(&self, name: &str, lines: &[u8]) -> bool {
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(owner) = streams.get_mut(name) else {
            return false;
        };
        let end: &[u8] = if lines.ends_with(b"\n") { b"" } else { b"\n" };

        owner
            .write_all(lines)
            .and_then(|()| owner.write_all(end))
            .is_ok()
    }

    /// The stream `name`: a connection to the owner, each of its lines an
    /// event, until either end is gone.
    fn stream(&self, name: &str, mut writer: Box<dyn Write + Send>) {
        let owner = client::socket(&self.state, &self.launch).and_then(|owner| {
            owner.set_read_timeout(Some(QUIET))?;

            Ok((owner.try_clone()?, owner))
        });
        let (up, down) = match owner {
            Ok(owner) => owner,
            Err(error) => {
                let why = error.report(false);
                let _ = http::answer(
                    &mut writer,
                    "503 Service Unavailable",
                    "text/plain; charset=utf-8",
                    why.as_bytes(),
                );
                return;
            }
        };

        let held = |streams: &Mutex<BTreeMap<String, UnixStream>>, up: Option<UnixStream>| {
            let mut streams = streams.lock().unwrap_or_else(PoisonError::into_inner);

            match up {
                Some(up) => streams.insert(name.to_owned(), up),
                None => streams.remove(name),
            }
        };

        // A name is one stream: whoever had it is let go.
        if let Some(before) = held(&self.streams, Some(up)) {
            let _ = before.shutdown(Shutdown::Both);
        }

        let _ = http::events(&mut writer).and_then(|()| relay(&down, &mut writer));

        held(&self.streams, None);
        let _ = down.shutdown(Shutdown::Both);
    }
}

/// Every line the owner says, as an event, until the owner or the reader
/// is gone; and a line that means nothing whenever the owner was quiet.
fn relay(down: &UnixStream, writer: &mut impl Write) -> io::Result<()> {
    let mut reader = BufReader::new(down);
    let mut line = Vec::new();

    loop {
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return Ok(()),

            Ok(_) if line.ends_with(b"\n") => {
                writer.write_all(b"data: ")?;
                writer.write_all(&line)?;
                writer.write_all(b"\n")?;
                line.clear();
            }

            // The owner left in the middle of a line.
            Ok(_) => return Ok(()),

            // Quiet: what was read of a line stays for its rest.
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                writer.write_all(b":\n\n")?;
            }

            Err(error) => return Err(error),
        }

        writer.flush()?;
    }
}
