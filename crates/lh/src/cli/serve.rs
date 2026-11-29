//! The owner's lines over plain HTTP, for a client a proxy or a tunnel
//! brings.
//!
//! `lh serve` is a pipe that knows no message, as `lh pipe` is: a stream
//! of events down and requests up are joined to one connection to the
//! owner's socket. So a change of the protocol never touches it.
//!
//! A web build also serves the bundled client at that same origin.
//!
//! It listens where only this person's programs reach: a socket file,
//! whose mode is the admission as the owner's own is, or a loopback port,
//! where a key in the address keeps the machine's other users and the
//! browser's other pages out. Reaching it from another machine and being
//! let in there are the carrier's: a proxy, a tunnel, `ssh -L`.
mod assets;
mod http;

use super::{Invocation, launch, state_dir};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::Launch;
use lh_host::file;
use lh_session::protocol::Up;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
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

/// Where it listens when not told: a port of this machine only.
const LISTEN: &str = "127.0.0.1:10804";

/// How long a stream says nothing before a line that means nothing goes
/// down it: a tunnel then keeps it, and a client can tell a dead one.
const QUIET: Duration = Duration::from_secs(15);

/// How long an HTTP peer may send nothing between requests.
const IDLE: Duration = Duration::from_secs(30);

/// How long a socket write may stall, toward the HTTP peer or the owner.
const STALLED: Duration = Duration::from_secs(30);

/// How long a 503 to a turned-away peer may stall before `accept` moves on.
const OVERLOAD_WRITE: Duration = Duration::from_millis(100);

/// The most peers at once: a thread each.
const PEERS: usize = 64;

/// The most one of the owner's lines is: the bound the owner's own socket
/// keeps a line to, so a line reaches a client whole or the stream ends.
/// The framing of an event is on top of it.
const LINE_LIMIT: usize = lh_daemon::socket::LINE_LIMIT;

/// Each open stream's way up, by the name its client gave it. One is held
/// only to be found, replaced or taken back, and never across a write.
type Streams = Mutex<BTreeMap<String, Arc<Way>>>;

/// The way up of one open stream: the owner's socket, and the turn that
/// keeps one request's lines from running into another's.
struct Way {
    socket: UnixStream,
    turn: Mutex<()>,
}

struct Served {
    /// What every path begins with: the key on a port, nothing on a file.
    prefix: String,
    state: PathBuf,
    launch: Launch,
    /// The way up of each open stream, by the name its client gave it.
    streams: Streams,
    peers: AtomicUsize,
}

enum Listener {
    Port(TcpListener),
    File(UnixListener),
}

type Peer = (Box<dyn Read + Send>, Box<dyn Write + Send>);

enum Accepted {
    Port(TcpStream),
    File(UnixStream),
}

impl Accepted {
    fn into_peer(self) -> io::Result<Peer> {
        match self {
            Self::Port(peer) => {
                peer.set_nodelay(true)?;
                peer.set_read_timeout(Some(IDLE))?;
                peer.set_write_timeout(Some(STALLED))?;
                Ok((Box::new(peer.try_clone()?), Box::new(peer)))
            }

            Self::File(peer) => {
                peer.set_read_timeout(Some(IDLE))?;
                peer.set_write_timeout(Some(STALLED))?;
                Ok((Box::new(peer.try_clone()?), Box::new(peer)))
            }
        }
    }

    fn reject(self) {
        match self {
            Self::Port(mut peer) => {
                let _ = peer
                    .set_write_timeout(Some(OVERLOAD_WRITE))
                    .and_then(|()| http::busy(&mut peer))
                    .and_then(|()| peer.shutdown(Shutdown::Write));

                // Drain already-buffered request bytes without blocking so
                // close() does not send a TCP RST that discards the 503.
                if peer.set_nonblocking(true).is_ok() {
                    let mut sink = [0u8; 4096];
                    let _ = peer.read(&mut sink);
                }
            }

            Self::File(mut peer) => {
                let _ = peer
                    .set_write_timeout(Some(OVERLOAD_WRITE))
                    .and_then(|()| http::busy(&mut peer))
                    .and_then(|()| peer.shutdown(Shutdown::Write));
            }
        }
    }
}

/// One occupied slot of `PEERS`, released on drop even if the peer thread panics.
struct PeerSlot(Arc<Served>);

impl PeerSlot {
    fn acquire(served: &Arc<Served>) -> Option<Self> {
        if served.peers.fetch_add(1, Ordering::SeqCst) >= PEERS {
            served.peers.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(Arc::clone(served)))
    }
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        self.0.peers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Listener {
    /// The next peer, before its thread slot is decided.
    fn accept(&self) -> io::Result<Accepted> {
        match self {
            Self::Port(listener) => listener.accept().map(|(peer, _)| Accepted::Port(peer)),
            Self::File(listener) => listener.accept().map(|(peer, _)| Accepted::File(peer)),
        }
    }
}

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let (state, launch) = (state_dir(invocation)?, launch(invocation)?);

    // There is an owner, or one is started: one that cannot be says so
    // now.
    drop(super::setup::socket(&state, &launch)?);

    let (listener, prefix, address) = listen(invocation.get("listen").unwrap_or(LISTEN), &state)?;

    let served = Arc::new(Served {
        prefix,
        state,
        launch,
        streams: Mutex::default(),
        peers: AtomicUsize::new(0),
    });

    writeln!(out, "{address}")?;
    out.flush()?;

    loop {
        let accepted = match listener.accept() {
            Ok(peer) => peer,

            // A peer that left before it was taken is nobody's fault.
            Err(error) if error.kind() == ErrorKind::ConnectionAborted => continue,

            // A listener that cannot take anyone says so and ends.
            Err(error) => return Err(error.into()),
        };

        // One more than there is room for is turned away with 503 under a
        // short write deadline so a stalled peer cannot freeze accept().
        let Some(slot) = PeerSlot::acquire(&served) else {
            accepted.reject();
            continue;
        };

        let Ok((reader, writer)) = accepted.into_peer() else {
            continue;
        };

        let peer = thread::Builder::new().name("serve-peer".into());

        peer.spawn(move || {
            let slot = slot;
            slot.0.peer(reader, writer);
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

/// The key in this state directory's address: made once, so an address a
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

/// A stream's name is its client's to make up: short, and nothing that
/// means something in a path.
fn named(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Holds `way` as the stream `name`, and gives back the one it replaces: a
/// name is one stream, and whoever had it is let go.
fn hold(streams: &Streams, name: &str, way: Arc<Way>) -> Option<Arc<Way>> {
    let mut held = streams.lock().unwrap_or_else(PoisonError::into_inner);

    held.insert(name.to_owned(), way)
}

/// Takes the stream `name` back, if it is still `way`: one that took the
/// name after it is another's, and stays.
fn release(streams: &Streams, name: &str, way: &Arc<Way>) {
    let mut held = streams.lock().unwrap_or_else(PoisonError::into_inner);

    if held.get(name).is_some_and(|owner| Arc::ptr_eq(owner, way)) {
        held.remove(name);
    }
}

/// The way up of the stream `name`, if there is one.
fn way(streams: &Streams, name: &str) -> Option<Arc<Way>> {
    let held = streams.lock().unwrap_or_else(PoisonError::into_inner);

    held.get(name).cloned()
}

impl Served {
    /// Answers a peer's requests, one after another, until it leaves or
    /// asks for a stream, which is the rest of its connection.
    fn peer(&self, reader: Box<dyn Read + Send>, mut writer: Box<dyn Write + Send>) {
        let mut reader = BufReader::new(reader);

        loop {
            let request = match http::read(&mut reader) {
                Ok(Some(request)) => request,

                // What was not read of an oversized body stays on the
                // connection: it is answered once and closed.
                Err(error) if http::too_long(&error) => {
                    let said = b"body is too long";

                    let _ = http::answer(&mut writer, "413 Payload Too Large", TEXT, said);
                    return;
                }

                Ok(None) | Err(_) => return,
            };

            if !self.prefix.is_empty()
                && request.path == self.prefix
                && matches!(request.method.as_str(), "GET" | "HEAD")
            {
                let location = format!("{}/", self.prefix);

                if http::redirect(&mut writer, &location).is_err() {
                    return;
                }
                continue;
            }

            let path = request.path.strip_prefix(&self.prefix).unwrap_or("");

            // Refuse another site before opening a stream, sending on one,
            // or storing what it uploads.
            let streams = path.starts_with("/down/")
                || path.starts_with("/up/")
                || path.starts_with("/upload/");
            let foreign = streams && request.foreign;

            // A stream is the rest of this connection: nothing of it is
            // counted, and another site's request never opens one.
            let opens = request.method == "GET" && path.strip_prefix("/down/").is_some_and(named);

            if opens && !foreign {
                return self.stream(&path[6..], writer);
            }

            // A HEAD asks what a GET would answer, and is sent that answer's
            // head alone.
            let only = request.method == "HEAD";

            let answered = match (request.method.as_str(), path) {
                _ if foreign => answering(
                    &mut writer,
                    only,
                    &Answered::Plain("403 Forbidden", b"not from this page"),
                ),

                ("POST", path) if path.strip_prefix("/up/").is_some_and(named) => {
                    match self.up(&path[4..], &request.body) {
                        true => {
                            answering(&mut writer, only, &Answered::Plain("204 No Content", b""))
                        }
                        false => answering(
                            &mut writer,
                            only,
                            &Answered::Plain("410 Gone", b"no such stream"),
                        ),
                    }
                }

                ("POST", path) if path.strip_prefix("/upload/").is_some_and(named) => {
                    let answered = match Self::upload(&request) {
                        Some(up) => match serde_json::to_vec(&up) {
                            Ok(line) if self.up(&path[8..], &line) => {
                                Answered::Plain("204 No Content", b"")
                            }
                            Ok(_) => Answered::Plain("410 Gone", b"no such stream"),

                            // `Up` is what it is, so its line is never what
                            // cannot be made of it.
                            Err(_) => Answered::Plain("400 Bad Request", b"not an upload"),
                        },
                        None => Answered::Plain("400 Bad Request", b"not an upload"),
                    };

                    answering(&mut writer, only, &answered)
                }

                ("GET" | "HEAD", path) => answering(&mut writer, only, &Answered::Asset(path)),

                _ => answering(
                    &mut writer,
                    only,
                    &Answered::Plain("404 Not Found", b"nothing here"),
                ),
            };

            if answered.is_err() {
                return;
            }
        }
    }

    /// The `Up::Upload` a `POST /upload/<client>` carries: the body, base64,
    /// for the session, the tag, and the file its headers name. `None` for
    /// headers that name no stream, no tag, or no file a prompt could carry.
    fn upload(request: &http::Request) -> Option<Up> {
        let session = request.session.as_deref()?;
        let tag: u64 = request.tag.as_deref()?.parse().ok()?;
        let name = Self::file_name(request.name.as_deref()?)?;

        // A session is a stream's name, and no line of the owner's is
        // longer than the record a session's is.
        if session.is_empty() || session.len() > 256 {
            return None;
        }

        Some(Up::Upload {
            tag,
            session: session.to_owned(),
            name,
            data: lh_core::base64::standard(&request.body),
        })
    }

    /// The name `given`, percent-decoded as a page escapes what it gives:
    /// `None` for one that is no UTF-8, and for one that is no name of a
    /// file a prompt could carry.
    fn file_name(given: &str) -> Option<String> {
        let name = http::percent(given)?;

        // `.` and `..` are the entries a directory is, and are names
        // `lh_core::media::name` takes: what a prompt carries is a file.
        Some(name).filter(|name| lh_core::media::name(name) && name != "." && name != "..")
    }

    /// Lines for the owner, onto the stream `name`: whether there is one.
    /// A line is ended if its sender did not end it, so two requests never
    /// run together: the stream's turn is theirs in turn, and the map is
    /// held only to find the stream.
    fn up(&self, name: &str, lines: &[u8]) -> bool {
        let Some(up) = way(&self.streams, name) else {
            return false;
        };
        let _turn = up.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let end: &[u8] = if lines.ends_with(b"\n") { b"" } else { b"\n" };
        let mut socket = &up.socket;

        if socket
            .write_all(lines)
            .and_then(|()| socket.write_all(end))
            .is_err()
        {
            // The owner may have part of a line. No later POST can finish it.
            let _ = socket.shutdown(Shutdown::Both);
            return false;
        }

        true
    }

    /// The stream `name`: a connection to the owner, each of its lines an
    /// event, until either end is gone.
    fn stream(&self, name: &str, mut writer: Box<dyn Write + Send>) {
        let owner = super::setup::socket(&self.state, &self.launch).and_then(|owner| {
            owner.set_read_timeout(Some(QUIET))?;

            let up = owner.try_clone()?;

            // A line the owner takes nothing of waits no longer than a
            // peer's answer does: the stream is let go.
            up.set_write_timeout(Some(STALLED))?;

            Ok((up, owner))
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

        let mine = Arc::new(Way {
            socket: up,
            turn: Mutex::default(),
        });

        // A name is one stream: whoever had it is let go.
        if let Some(before) = hold(&self.streams, name, mine.clone()) {
            let _ = before.socket.shutdown(Shutdown::Both);
        }

        let _ = http::events(&mut writer).and_then(|()| relay(&down, &mut writer));

        // This stream's entry is its own to take back: one that took the
        // name after it is another's.
        release(&self.streams, name, &mine);
        let _ = down.shutdown(Shutdown::Both);
    }
}

/// What every answer of this server's own words says it is.
const TEXT: &str = "text/plain; charset=utf-8";

/// What one request is answered with, whichever writer it goes to: the
/// answer a `HEAD` sends the head of is the answer its `GET` sends whole.
enum Answered<'a> {
    /// Words of this server's, under the status they are said with.
    Plain(&'a str, &'a [u8]),
    /// The bundled client's own answer for `path`.
    Asset(&'a str),
}

impl Answered<'_> {
    fn write<W: Write>(&self, out: &mut W) -> io::Result<()> {
        match *self {
            Self::Plain(status, body) => http::answer(out, status, TEXT, body),
            Self::Asset(path) => assets::answer(out, path, assets::BUNDLED),
        }
    }
}

/// `answered`, as the request asks for it: a `HEAD` is sent the head of the
/// answer its `GET` would be sent, and none of the body, so that a proxy
/// counts what it was not given and the connection stays in step.
fn answering<W: Write>(out: &mut W, head: bool, answered: &Answered<'_>) -> io::Result<()> {
    if !head {
        return answered.write(out);
    }

    let mut only = http::HeadOnly::new(out);

    answered.write(&mut only)?;
    only.done()
}

/// Every line the owner says, as an event, until the owner or the reader
/// is gone; and a line that means nothing whenever the owner was quiet.
fn relay(down: &UnixStream, writer: &mut impl Write) -> io::Result<()> {
    let mut reader = BufReader::new(down);
    let mut line = Vec::new();

    relayed(&mut reader, writer, &mut line, LINE_LIMIT)
}

/// What the rest of one line of the owner's came to.
enum Said {
    /// A whole line, in the buffer, without its end.
    Line,
    /// The owner is gone, at a line's start or in the middle of one.
    Gone,
}

/// The rest of one line of the owner's, at most `limit` bytes of it, and
/// no more of it than that ever in the buffer. A quiet moment leaves what
/// came of it there for its rest, so a timeout never cuts or folds an
/// event; a longer line is refused rather than cut.
fn take_line(reader: &mut impl BufRead, line: &mut Vec<u8>, limit: usize) -> io::Result<Said> {
    loop {
        let bytes = reader.fill_buf()?;

        if bytes.is_empty() {
            return Ok(Said::Gone);
        }

        let end = bytes.iter().position(|byte| *byte == b'\n');
        let count = end.unwrap_or(bytes.len());

        if line.len() + count > limit {
            let too_long = "a line of the owner's past its bound";

            return Err(io::Error::new(ErrorKind::InvalidData, too_long));
        }

        line.extend_from_slice(&bytes[..count]);
        reader.consume(count + usize::from(end.is_some()));

        if end.is_some() {
            return Ok(Said::Line);
        }
    }
}

/// Every line `reader` gives, as an event, until it is gone. A quiet
/// moment brings a line that means nothing and keeps what came of a line
/// for its rest; a line past `limit` ends the relay, whole or not at all.
fn relayed(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    line: &mut Vec<u8>,
    limit: usize,
) -> io::Result<()> {
    loop {
        match take_line(reader, line, limit) {
            Ok(Said::Line) => {
                writer.write_all(b"data: ")?;
                writer.write_all(line)?;
                writer.write_all(b"\n\n")?;
                line.clear();
            }

            // What is not a whole line is not an event.
            Ok(Said::Gone) => return Ok(()),

            // Quiet: what was read of a line stays for its rest.
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                writer.write_all(b":\n\n")?;
            }

            Err(error) => return Err(error),
        }

        writer.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, io::Cursor};

    /// A peer's side of one connection, kept where a test can read it.
    #[derive(Clone, Default)]
    struct Echo(Arc<Mutex<Vec<u8>>>);

    impl Write for Echo {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut wrote = self.0.lock().unwrap_or_else(PoisonError::into_inner);

            wrote.extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A server of `prefix` that serves nothing of its own, and what it
    /// answered the `requests` one peer sent, in the order it wrote them.
    fn answered(prefix: &str, requests: &str) -> Vec<u8> {
        let served = Arc::new(Served {
            prefix: prefix.into(),
            state: PathBuf::new(),
            launch: Launch {
                program: PathBuf::new(),
                config: None,
                wait: Duration::ZERO,
                attended: false,
                client: None,
                build: String::new(),
            },
            streams: Mutex::default(),
            peers: AtomicUsize::new(0),
        });
        let wrote = Echo::default();
        let reader: Box<dyn Read + Send> = Box::new(Cursor::new(requests.as_bytes().to_vec()));

        served.peer(reader, Box::new(wrote.clone()));

        let bytes = wrote.0.lock().unwrap_or_else(PoisonError::into_inner);

        bytes.clone()
    }

    /// A server of no prefix with its stream `a` open to `owner`'s end, and
    /// what it answered `requests` and sent the owner.
    fn uploaded(requests: &str, open: bool) -> (String, String) {
        let served = Arc::new(Served {
            prefix: String::new(),
            state: PathBuf::new(),
            launch: Launch {
                program: PathBuf::new(),
                config: None,
                wait: Duration::ZERO,
                attended: false,
                client: None,
                build: String::new(),
            },
            streams: Mutex::default(),
            peers: AtomicUsize::new(0),
        });
        let (up, mut owner) = UnixStream::pair().unwrap();
        if open {
            let way = Arc::new(Way {
                socket: up,
                turn: Mutex::default(),
            });

            hold(&served.streams, "a", way.clone());
        }

        let wrote = Echo::default();
        let reader: Box<dyn Read + Send> = Box::new(Cursor::new(requests.as_bytes().to_vec()));

        served.peer(reader, Box::new(wrote.clone()));

        // The server's end of the stream goes with it: what the owner was
        // sent is all there is to read.
        drop(served);

        let mut sent = String::new();
        if open {
            owner.read_to_string(&mut sent).unwrap();
        }
        let answered = wrote.0.lock().unwrap_or_else(PoisonError::into_inner);

        (String::from_utf8(answered.clone()).unwrap(), sent)
    }

    /// One `POST /upload/a` with `headers` before its body.
    fn post(headers: &str, body: &str) -> String {
        format!(
            "POST /upload/a HTTP/1.1\r\nHost: h\r\nSec-Fetch-Site: same-origin\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// The head of one answer, and the bytes after it.
    fn split(bytes: &[u8]) -> (&[u8], &[u8]) {
        let end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a head")
            + 4;

        bytes.split_at(end)
    }

    /// What an owner's socket says: some of a line, nothing for a while as
    /// its read deadline passes, then the rest, then its end.
    enum Step {
        Says(&'static [u8]),
        Quiet(ErrorKind),
        Gone,
    }

    struct Script(VecDeque<Step>);

    impl Read for Script {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            let Some(step) = self.0.pop_front() else {
                return Ok(0);
            };

            match step {
                Step::Gone => Ok(0),

                Step::Quiet(kind) => Err(kind.into()),

                Step::Says(bytes) => {
                    let count = bytes.len().min(into.len());

                    into[..count].copy_from_slice(&bytes[..count]);

                    if count < bytes.len() {
                        self.0.push_front(Step::Says(&bytes[count..]));
                    }

                    Ok(count)
                }
            }
        }
    }

    /// What a stream came to, and every byte it wrote.
    fn streamed(script: Vec<Step>, limit: usize) -> (Vec<u8>, io::Result<()>) {
        let mut wrote = Vec::new();
        let mut line = Vec::new();
        let mut reader = BufReader::new(Script(script.into()));

        let result = super::relayed(&mut reader, &mut wrote, &mut line, limit);

        (wrote, result)
    }

    #[test]
    fn a_line_at_the_bound_is_one_event_and_one_byte_more_ends_the_stream() {
        // The bound is the one given, not the owner's: four bytes here.
        let (wrote, result) = streamed(vec![Step::Says(b"abcd\n")], 4);

        assert!(result.is_ok());
        assert_eq!(wrote.as_slice(), b"data: abcd\n\n".as_slice());

        let (wrote, result) = streamed(vec![Step::Says(b"abcde\n")], 4);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        assert!(wrote.is_empty(), "{wrote:?}");
    }

    #[test]
    fn a_quiet_moment_keeps_what_came_of_a_line_for_the_rest_of_it() {
        let (wrote, result) = streamed(
            vec![
                Step::Says(b"ab"),
                Step::Quiet(ErrorKind::WouldBlock),
                Step::Says(b"cd\n"),
                Step::Gone,
            ],
            4,
        );

        assert!(result.is_ok());
        // A comment for the client, then one line of what came of it.
        assert_eq!(wrote.as_slice(), b":\n\ndata: abcd\n\n".as_slice());
    }

    #[test]
    fn what_came_of_a_line_before_a_quiet_moment_counts_against_the_bound() {
        // The other kind a read deadline gives, after a line has begun.
        let (wrote, result) = streamed(
            vec![
                Step::Says(b"abc"),
                Step::Quiet(ErrorKind::TimedOut),
                Step::Says(b"de\n"),
            ],
            4,
        );

        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(wrote.as_slice(), b":\n\n".as_slice());
    }

    #[test]
    fn a_line_the_owner_cut_short_is_not_an_event() {
        let (wrote, result) = streamed(vec![Step::Says(b"half")], 4);

        assert!(result.is_ok());
        assert!(wrote.is_empty(), "{wrote:?}");

        // A stream the owner never says anything on, at the bound it keeps.
        let (wrote, result) = streamed(Vec::new(), LINE_LIMIT);

        assert!(result.is_ok());
        assert!(wrote.is_empty(), "{wrote:?}");
    }

    #[test]
    fn the_stream_that_had_the_name_is_removed_and_the_one_that_took_it_stays() {
        let streams: Streams = Mutex::default();
        let opened = |socket: UnixStream| Way {
            socket,
            turn: Mutex::default(),
        };

        let (one, _kept_one) = UnixStream::pair().unwrap();
        let (two, _kept_two) = UnixStream::pair().unwrap();

        let first = Arc::new(opened(one));
        assert!(hold(&streams, "s", first.clone()).is_none());

        // The same name again: the stream that had it is given back.
        let second = Arc::new(opened(two));
        let replaced = hold(&streams, "s", second.clone()).unwrap();

        assert!(Arc::ptr_eq(&replaced, &first));

        // Cleaning up after the stream that was replaced finds another's
        // entry, and leaves it.
        release(&streams, "s", &replaced);
        assert!(Arc::ptr_eq(&way(&streams, "s").unwrap(), &second));

        release(&streams, "s", &second);
        assert!(way(&streams, "s").is_none());
    }

    #[test]
    fn a_whole_line_is_said_without_its_end_and_a_cut_one_leaves_what_came() {
        let mut reader = BufReader::new(Cursor::new(b"a\nb".to_vec()));
        let mut line = Vec::new();

        assert!(matches!(
            take_line(&mut reader, &mut line, 4),
            Ok(Said::Line)
        ));
        assert_eq!(line.as_slice(), b"a".as_slice());

        // The caller that said a line clears it; the next one is cut.
        line.clear();
        assert!(matches!(
            take_line(&mut reader, &mut line, 4),
            Ok(Said::Gone)
        ));
        assert_eq!(line.as_slice(), b"b".as_slice());
    }

    #[test]
    fn a_rejected_peer_receives_service_unavailable_on_unix_and_tcp() {
        assert_eq!(IDLE, Duration::from_secs(30));
        assert_eq!(OVERLOAD_WRITE, Duration::from_millis(100));

        // Unix socket rejection.
        let (server, mut client) = UnixStream::pair().unwrap();
        Accepted::File(server).reject();

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(response.contains("connection: close\r\n"));
        assert!(response.ends_with("\r\n\r\ntoo many connections"));

        // TCP rejection even with an unread client request in the receive buffer.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        Accepted::Port(server).reject();

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(response.contains("connection: close\r\n"));
        assert!(response.ends_with("\r\n\r\ntoo many connections"));
    }

    #[test]
    fn a_head_is_answered_with_the_head_of_its_get_and_no_body_bytes() {
        let got = answered("", "GET /nope HTTP/1.1\r\nHost: h\r\n\r\n");
        let (get_head, get_body) = split(&got);

        assert!(get_head.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert_eq!(get_body, b"nothing here", "the GET is answered with words");

        let got = answered("", "HEAD /nope HTTP/1.1\r\nHost: h\r\n\r\n");
        let (head, rest) = split(&got);

        assert_eq!(head, get_head, "the same head, header for header");
        assert!(rest.is_empty(), "and none of the body");

        // Another site's request, which is refused before any stream opens.
        let asked = "Host: h\r\nSec-Fetch-Site: cross-site\r\n\r\n";
        let got = answered("", &format!("GET /down/a HTTP/1.1\r\n{asked}"));
        let (get_head, get_body) = split(&got);
        assert!(get_head.starts_with(b"HTTP/1.1 403 Forbidden\r\n"));

        let got = answered("", &format!("HEAD /down/a HTTP/1.1\r\n{asked}"));
        let (head, rest) = split(&got);

        assert_eq!(head, get_head);
        assert_eq!(rest, b"", "the 403's words are the GET's alone");
        assert_eq!(get_body, b"not from this page");
    }

    #[test]
    fn a_head_leaves_the_connection_in_step_for_the_get_after_it() {
        let got = answered(
            "",
            "HEAD /nope HTTP/1.1\r\nHost: h\r\n\r\nGET /nope HTTP/1.1\r\nHost: h\r\n\r\n",
        );
        let (head, rest) = split(&got);

        assert!(head.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(
            rest.starts_with(b"HTTP/1.1 "),
            "the HEAD answer is its head alone: {:?}",
            String::from_utf8_lossy(&rest[..rest.len().min(40)])
        );

        let (get_head, get_body) = split(rest);

        assert_eq!(get_head, head, "the GET's head is the HEAD's");
        assert_eq!(get_body, b"nothing here", "and its body is its own");
    }

    #[test]
    fn a_head_of_the_prefix_is_the_redirect_its_get_is_answered_with() {
        let got = answered("/k", "GET /k HTTP/1.1\r\nHost: h\r\n\r\n");
        let (get_head, get_body) = split(&got);

        assert!(get_head.starts_with(b"HTTP/1.1 307 Temporary Redirect\r\n"));
        assert!(get_body.is_empty());

        let got = answered("/k", "HEAD /k HTTP/1.1\r\nHost: h\r\n\r\n");
        let (head, rest) = split(&got);

        assert_eq!(head, get_head);
        assert!(rest.is_empty(), "a redirect carries no body either way");
    }

    #[test]
    fn an_upload_is_forwarded_as_the_message_a_prompt_names_it_by() {
        let (answered, sent) = uploaded(
            &post(
                "x-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\n",
                "abc",
            ),
            true,
        );

        assert!(
            answered.starts_with("HTTP/1.1 204 No Content\r\n"),
            "{answered}"
        );

        let line: Up = serde_json::from_str(sent.trim_end()).unwrap();
        assert_eq!(
            line,
            Up::Upload {
                tag: 7,
                session: "s1".into(),
                name: "shot.png".into(),
                data: lh_core::base64::standard(b"abc"),
            }
        );
    }

    #[test]
    fn an_upload_from_another_site_is_refused_before_any_stream_hears_of_it() {
        let (answered, sent) = uploaded(
            &post(
                "Sec-Fetch-Site: cross-site\r\nx-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\n",
                "abc",
            ),
            true,
        );

        assert!(
            answered.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "{answered}"
        );
        assert!(sent.is_empty(), "nothing reaches the owner: {sent:?}");
    }

    #[test]
    fn an_upload_names_a_file_a_prompt_could_carry() {
        let refused = |name: &str| {
            let (answered, sent) = uploaded(
                &post(
                    &format!("x-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: {name}\r\n"),
                    "abc",
                ),
                true,
            );

            assert!(
                answered.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{name}: {answered}"
            );
            assert!(sent.is_empty(), "{name}: {sent:?}");
        };

        for name in [
            "..%2fetc%2fpasswd",
            "%2f",
            "a%0ab",
            "a%2fb",
            "..",
            "%zz",
            &"a".repeat(256),
        ] {
            refused(name);
        }

        // A name that is not ASCII is undone whole, and carried as it is.
        let (answered, sent) = uploaded(
            &post(
                "x-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: %E6%97%A5%E6%9C%AC%E8%AA%9E.png\r\n",
                "abc",
            ),
            true,
        );

        assert!(
            answered.starts_with("HTTP/1.1 204 No Content\r\n"),
            "{answered}"
        );
        let Up::Upload { name, .. } = serde_json::from_str(sent.trim_end()).unwrap() else {
            panic!("an upload")
        };
        assert_eq!(name, "日本語.png");
    }

    #[test]
    fn an_upload_without_a_session_a_tag_or_a_name_is_refused() {
        for headers in [
            "x-lh-tag: 7\r\nx-lh-name: shot.png\r\n",
            "x-lh-session: s1\r\nx-lh-name: shot.png\r\n",
            "x-lh-session: s1\r\nx-lh-tag: 7\r\n",
            "x-lh-session: \r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\n",
            "x-lh-session: s1\r\nx-lh-tag: seven\r\nx-lh-name: shot.png\r\n",
        ] {
            let (answered, _) = uploaded(&post(headers, "abc"), true);

            assert!(
                answered.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{headers}: {answered}"
            );
        }
    }

    #[test]
    fn an_upload_to_a_stream_nothing_holds_is_gone() {
        let (answered, _) = uploaded(
            &post(
                "x-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\n",
                "abc",
            ),
            false,
        );

        assert!(answered.starts_with("HTTP/1.1 410 Gone\r\n"), "{answered}");
        assert!(answered.ends_with("\r\n\r\nno such stream"), "{answered}");
    }

    #[test]
    fn an_upload_past_its_bound_is_answered_and_the_connection_is_closed() {
        let asked = format!(
            "POST /upload/a HTTP/1.1\r\nHost: h\r\nx-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\nContent-Length: {}\r\n\r\n",
            http::BODY_LIMIT + 1
        );
        let (answered, sent) = uploaded(&asked, true);

        assert!(
            answered.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{answered}"
        );
        assert!(answered.ends_with("\r\n\r\nbody is too long"), "{answered}");
        assert!(sent.is_empty(), "nothing reaches the owner: {sent:?}");
    }

    /// A font is a file a page loads from this origin, and only from it.
    #[cfg(feature = "web")]
    #[test]
    fn a_bundled_font_is_served_whole_with_the_type_and_the_policy_to_load_it() {
        let (_, kind, bytes) = assets::BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/fonts/Inter.woff2")
            .expect("the bundled font");

        assert_eq!(*kind, "font/woff2");

        let (answered, _) = uploaded("GET /fonts/Inter.woff2 HTTP/1.1\r\nHost: h\r\n\r\n", false);

        assert!(
            answered.starts_with("HTTP/1.1 200 OK\r\ncontent-type: font/woff2\r\n"),
            "{}",
            &answered[..answered.len().min(200)]
        );
        assert!(answered.contains("font-src 'self';"), "{answered}");
        assert!(answered.contains(&format!("content-length: {}\r\n", bytes.len())));
    }

    #[test]
    fn peer_slot_enforces_bound_and_releases_on_panic() {
        let served = Arc::new(Served {
            prefix: String::new(),
            state: PathBuf::new(),
            launch: Launch {
                program: PathBuf::new(),
                config: None,
                wait: Duration::ZERO,
                attended: false,
                client: None,
                build: String::new(),
            },
            streams: Mutex::default(),
            peers: AtomicUsize::new(0),
        });

        let slots: Vec<PeerSlot> = (0..PEERS)
            .map(|_| PeerSlot::acquire(&served).expect("slot within PEERS"))
            .collect();
        assert!(PeerSlot::acquire(&served).is_none());
        drop(slots);
        assert_eq!(served.peers.load(Ordering::SeqCst), 0);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = PeerSlot::acquire(&served).unwrap();
            assert_eq!(served.peers.load(Ordering::SeqCst), 1);
            panic!("simulated peer panic");
        }));
        assert!(result.is_err());
        assert_eq!(served.peers.load(Ordering::SeqCst), 0);
    }
}
