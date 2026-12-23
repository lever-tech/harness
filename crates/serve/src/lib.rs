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
//!
//! How the owner is found, and started where there is none, is the caller's:
//! this crate is handed a way to connect and reads no command line.
#![deny(unreachable_pub, clippy::pub_use)]
mod assets;
mod http;
mod objects;
mod pair;
mod prefs;
mod qr;

use lh_client::protocol::Up;
use lh_core::{
    error::{Error, Fact, Result},
    usage::Billings,
};
use lh_host::{clock::Clock, file};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, BufReader, ErrorKind, IsTerminal, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    os::{
        fd::{FromRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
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

/// Reaches the owner: a connection of its own for each stream.
pub type Connect = Box<dyn Fn() -> Result<UnixStream> + Send + Sync>;

/// What a server is started with.
pub struct Options<'a> {
    pub state: PathBuf,
    /// Where to listen: a socket file or a port of this machine.
    pub listen: Option<&'a str>,
    /// The address a phone reaches this server at.
    pub public_url: Option<&'a str>,
    pub connect: Connect,
    /// How each provider bills, or why that could not be read.
    pub billings: Result<Billings>,
    /// The error for options that make no sense together, in the caller's
    /// own words for how it is asked.
    pub invalid: &'a dyn Fn(&str) -> Error,
}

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
    /// What every path of the key's begins with: the key on a port, nothing
    /// on a file.
    prefix: String,
    /// Where the page stands for a device that paired, where a phone was told
    /// an address to reach: nothing at all on a socket, or where none was
    /// given, and then nobody pairs.
    public: Option<Public>,
    /// The page's settings, which any admitted device may read and change.
    prefs: prefs::Prefs,
    /// The devices that paired, and the file that holds them.
    grants: pair::Grants,
    /// The codes that have not been spent. They are never written down: one
    /// outlives the terminal it was drawn on by nothing.
    codes: Mutex<pair::Codes>,
    state: PathBuf,
    /// Reaches the owner, starting one where there is none.
    connect: Connect,
    /// How the configuration says each provider bills, read once at start:
    /// a report over logs can only ask the file what those names mean now.
    /// A file that cannot be read is kept as the reason the stats endpoint
    /// states: the session path reads only the profile it runs, so a spare
    /// record it never reads is no reason to keep the page from being served.
    billings: Result<Billings>,
    /// The way up of each open stream, by the name its client gave it.
    streams: Streams,
    peers: AtomicUsize,
}

/// The address a phone reaches this server at, when `--public-url` said one:
/// what a pairing code is made for, and what its cookie is good for.
struct Public {
    /// `https://lh.example.com`: what a code's address begins with.
    origin: String,
    /// "" where the page is the host's root, else "/workspace".
    path: String,
    /// A cookie is only sent back over https, so it says so where the address
    /// is one — and says nothing where it is not, or a phone on a mesh would
    /// be told to send a cookie no browser accepts over `http`.
    secure: bool,
}

impl Public {
    /// What a code is worth as an address: a URL, and nothing else, so a
    /// camera opens it and an app parses the same string.
    fn pair_url(&self, code: &str) -> String {
        format!("{}{}/pair/{code}", self.origin, self.path)
    }

    /// Where the page stands, with the slash its paths begin with.
    fn root(&self) -> String {
        format!("{}/", self.path)
    }

    /// The path a cookie is good for: the page's, and not the key's, which is
    /// what pairing exists to save a person from.
    fn cookie_path(&self) -> String {
        self.root()
    }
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

/// Serves until the listener can take nobody, saying the address on `out`.
pub fn run(options: Options<'_>, out: &mut dyn Write) -> Result<()> {
    let Options {
        state,
        listen: asked,
        public_url: given,
        connect,
        billings,
        invalid,
    } = options;

    // There is an owner, or one is started: one that cannot be says so
    // now.
    drop(connect()?);

    let public = match given {
        Some(given) => {
            Some(public_url(given).map_err(|why| invalid(&format!("{given} is not {why}")))?)
        }
        None => None,
    };

    let (listener, prefix, address) = match passed()? {
        Some(_) if asked.is_some() => {
            return Err(invalid(
                "--listen beside a socket the service manager passed",
            ));
        }
        Some(listener) => listener,
        None => listen(asked.unwrap_or(LISTEN), &state)?,
    };

    let served = Arc::new(Served {
        prefix,
        public,
        prefs: prefs::Prefs::in_state(&state),
        grants: pair::Grants::in_state(&state),
        codes: Mutex::default(),
        state,
        connect,
        billings,
        streams: Mutex::default(),
        peers: AtomicUsize::new(0),
    });

    // One line of this server's own, and the only one: three things parse it.
    writeln!(out, "{address}")?;
    out.flush()?;

    // What a person needs of this server is beside it, and on the terminal
    // they are looking at: a code a phone can scan, where the page is, and
    // anything of theirs that this server could not read.
    served.announce(&address);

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

/// The descriptor a service manager passes its first socket as.
const PASSED: RawFd = 3;

/// The socket a service manager made for this process, as systemd passes one
/// (`LISTEN_PID` this process, `LISTEN_FDS` 1, the socket at descriptor 3):
/// it owns the file, who may reach it, and when this server starts. As a
/// socket file of its own, it is keyless: the proxy in front is the
/// admission. A port is refused, since what may reach it is not this
/// server's to tell.
fn passed() -> Result<Option<(Listener, String, String)>> {
    let refused = |why: &str| Error::new("ListenRefused").with(Fact::Reason(why.into()));
    let var = |name| std::env::var(name).ok();

    let pid = var("LISTEN_PID").and_then(|pid| pid.parse::<u32>().ok());
    if pid != Some(std::process::id()) {
        return Ok(None);
    }

    if var("LISTEN_FDS").as_deref() != Some("1") {
        return Err(refused("one socket passed, as descriptor 3"));
    }

    // SAFETY: fcntl reads and sets flags of a descriptor, which the manager
    // said is open; a closed one fails and is refused.
    let flags = unsafe { libc::fcntl(PASSED, libc::F_GETFD) };
    if flags < 0 {
        return Err(refused("descriptor 3 is not open"));
    }

    // It is the server's alone: no command a session runs inherits it.
    // SAFETY: as above, on the open descriptor.
    if unsafe { libc::fcntl(PASSED, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }

    // SAFETY: the manager passed descriptor 3 to this process, and nothing
    // else here owns it.
    let listener = unsafe { UnixListener::from_raw_fd(PASSED) };
    let Ok(address) = listener.local_addr() else {
        return Err(refused(
            "a passed socket is a socket file: a port is this machine's only",
        ));
    };

    let address = match address.as_pathname() {
        Some(path) => path.display().to_string(),
        None => "the socket passed as descriptor 3".to_owned(),
    };

    Ok(Some((Listener::File(listener), String::new(), address)))
}

/// The address a phone reaches this server at, as `--public-url` gives it: a
/// scheme, a host with a port where it has one, and the path a proxy mounts
/// this server under. `Err` for what is not that, naming what it is not.
fn public_url(given: &str) -> std::result::Result<Public, String> {
    let (scheme, rest) = given
        .split_once("://")
        .ok_or("a URL: it begins with http:// or https://")?;

    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err("a URL of http or https".into()),
    };

    let (host, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };

    if host.is_empty() {
        return Err("a URL with a host in it".into());
    }

    if host.contains('@') || host.contains('?') || host.contains('#') || host.contains(' ') {
        return Err("a URL of a host and nothing else before its path".into());
    }

    // A path is what a proxy mounts this server under, and the query and the
    // fragment are never part of one.
    if path.contains('?') || path.contains('#') || path.contains(' ') {
        return Err("a URL with no query in it".into());
    }

    let path = path.trim_end_matches('/');

    if path.contains("//") {
        return Err("a URL with one path".into());
    }

    Ok(Public {
        origin: format!("{}://{host}", scheme.to_ascii_lowercase()),
        path: path.to_owned(),
        secure,
    })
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
    /// Answers a peer's requests, one after another, until it leaves or asks
    /// for a stream, which is the rest of its connection.
    fn peer(&self, reader: Box<dyn Read + Send>, mut writer: Box<dyn Write + Send>) {
        let mut reader = BufReader::new(reader);

        loop {
            let request = match http::read(&mut reader) {
                Ok(Some(request)) => request,

                // What was not read of an oversized body stays on the
                // connection: it is answered once and closed, still naming the
                // app's origin so it reads 413 rather than a network error.
                Err(error) => {
                    if let Some(site) = http::too_long(&error) {
                        let said = b"body is too long";
                        let allow = site.allow();

                        let _ =
                            http::answer(&mut writer, "413 Payload Too Large", TEXT, &allow, said);
                    }
                    return;
                }

                Ok(None) => return,
            };

            // A HEAD asks what a GET would answer, and is sent that answer's
            // head alone.
            let only = request.method == "HEAD";

            // What every answer to this request says besides its own words: an
            // app's page reads the answer from another origin, and nothing else
            // needs telling.
            let allow = request.site.allow();

            // A page the app bundled asks whether it may make the request at
            // all, before it makes one. A preflight carries no credential by
            // the browser's own rule, so it is answered from the origin alone
            // and admits nothing: what admits a page is still its bearer. Any
            // other `OPTIONS` is no request of this server's and is answered as
            // such, where it is admitted or not.
            if request.method == "OPTIONS" && request.site.app() {
                let said = Answered::Plain("200 OK", b"");

                if answering(&mut writer, false, &said, &request.site.preflight()).is_err() {
                    return;
                }
                continue;
            }

            // Either mount, asked for without its last slash, is sent to the
            // one with it.
            let asks = matches!(request.method.as_str(), "GET" | "HEAD");

            if let Some(location) = self.bare(&request.path).filter(|_| asks) {
                if http::redirect(&mut writer, &location, &allow).is_err() {
                    return;
                }
                continue;
            }

            // A code is answered before any mount is asked for: a browser that
            // scanned one holds nothing else, and this is the one request it
            // can make.
            let inside = self.inside(&request.path);

            if let Some(code) = inside.and_then(|path| path.strip_prefix("/pair/")) {
                if self.pair(&request, code, &mut writer).is_err() {
                    return;
                }
                continue;
            }

            // Everything else is admitted first: the key in the path, an app's
            // bearer, or the cookie of a device that paired.
            let Some(path) = self.admit(&request) else {
                // Nothing was admitted. A request another site had the browser
                // make is said to be that, which is what its credential was
                // refused for.
                let answered = match request.site.foreign() {
                    true => Answered::Plain("403 Forbidden", b"not from this page"),
                    false => Answered::Plain("401 Unauthorized", NOT_PAIRED),
                };

                if answering(&mut writer, only, &answered, &allow).is_err() {
                    return;
                }
                continue;
            };

            // Refuse another site before opening a stream, sending on one,
            // storing what it uploads, or showing it a stored file. A cookie is
            // already refused on one, and the key in the path is an address
            // another page can name.
            let streams = path.starts_with("/down/")
                || path.starts_with("/up/")
                || path.starts_with("/upload/")
                || path.starts_with(objects::PREFIX);
            let foreign = streams && request.site.foreign();

            // A stream is the rest of this connection: nothing of it is
            // counted, and another site's request never opens one.
            let opens = request.method == "GET" && path.strip_prefix("/down/").is_some_and(named);

            if opens && !foreign {
                return self.stream(&path[6..], writer, request.site);
            }

            let answered = match (request.method.as_str(), path) {
                _ if foreign => answering(
                    &mut writer,
                    only,
                    &Answered::Plain("403 Forbidden", b"not from this page"),
                    &allow,
                ),

                ("GET" | "HEAD", PREFERENCES) => answering(
                    &mut writer,
                    only,
                    &Answered::Json(self.prefs.document()),
                    &allow,
                ),

                ("PUT", PREFERENCES) => {
                    answering(&mut writer, only, &self.preferences(&request), &allow)
                }

                ("GET" | "HEAD", STATS) => {
                    answering(&mut writer, only, &self.stats(&request), &allow)
                }

                ("POST", path) if path.strip_prefix("/up/").is_some_and(named) => {
                    match self.up(&path[4..], &request.body) {
                        true => answering(
                            &mut writer,
                            only,
                            &Answered::Plain("204 No Content", b""),
                            &allow,
                        ),
                        false => answering(
                            &mut writer,
                            only,
                            &Answered::Plain("410 Gone", b"no such stream"),
                            &allow,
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

                    answering(&mut writer, only, &answered, &allow)
                }

                ("GET" | "HEAD", path) if path.starts_with(objects::PREFIX) => {
                    let rest = &path[objects::PREFIX.len()..];
                    let sessions = self.state.join("sessions");

                    objects::answer(&mut writer, &sessions, rest, only, &allow)
                }

                ("GET" | "HEAD", path) => answering(
                    &mut writer,
                    only,
                    &Answered::Asset(path, request.if_none_match.as_deref()),
                    &allow,
                ),

                _ => answering(
                    &mut writer,
                    only,
                    &Answered::Plain("404 Not Found", b"nothing here"),
                    &allow,
                ),
            };

            if answered.is_err() {
                return;
            }
        }
    }

    /// The path inside this server `request` asks for, and nothing where it
    /// asks without a credential. The order is the security property: the key
    /// in the path, then a program's bearer, which is never ambient, then a
    /// device's cookie, which is, and so is refused on a request another site
    /// had the browser make. The files a home screen is installed from are
    /// bundled with this server and say nothing about anyone, so a GET or a
    /// HEAD of one is answered without a credential, between the key and the
    /// bearer.
    fn admit<'a>(&self, request: &'a http::Request) -> Option<&'a str> {
        // A socket is keyless as it always was: the proxy in front of it is
        // the admission, and this server adds none.
        if self.prefix.is_empty() {
            return Some(self.inside_any(&request.path));
        }

        if let Some(rest) = request.path.strip_prefix(&self.prefix) {
            return Some(rest);
        }

        // Nobody pairs without an address a phone can reach, and then a path
        // outside the key is simply not there, as it always was.
        if self.pairing().is_none() {
            return Some("");
        }

        // The files a home screen is drawn with and installed from are static,
        // bundled with this server, and say nothing about anyone. A GET or a
        // HEAD of one is answered whether or not it carries a credential, so
        // an install that asks with none is not turned away. Every other path,
        // and every other method, is still a credential's.
        if matches!(request.method.as_str(), "GET" | "HEAD") {
            let home = self
                .inside(&request.path)
                .filter(|path| assets::HOME_SCREEN.contains(path));

            if let Some(home) = home {
                return Some(home);
            }
        }

        // A bearer that is present and does not verify is never tried again as
        // a cookie: one request carrying two credentials is how one of them
        // comes to be bypassed.
        if let Some(head) = request.authorization.as_deref() {
            let token = pair::bearer(head)?;

            return self
                .inside(&request.path)
                .filter(|_| self.grants.holds(token));
        }

        // A cookie is ambient: the browser sends it with whatever page asks.
        // It is honoured on this server's own page alone — never on one of
        // another site's, and never on the app's bundle, which carries a bearer
        // it was given when it paired.
        if !matches!(request.site, http::Site::Own) {
            return None;
        }

        let token = pair::cookie(request.cookie.as_deref()?)?;

        self.inside(&request.path)
            .filter(|_| self.grants.holds(token))
    }

    /// `GET {public}pair/{code}`: what a code is traded for. It is answered
    /// before any mount is asked for because a browser holding nothing has no
    /// other way in. One route, two answers: a browser is given a cookie and
    /// sent to the page; an app that says in as many words that it reads JSON
    /// is given the same grant as text, and carries it as a bearer.
    fn pair<W: Write>(
        &self,
        request: &http::Request,
        code: &str,
        writer: &mut W,
    ) -> io::Result<()> {
        let only = request.method == "HEAD";
        let allow = request.site.allow();
        let nothing = || Answered::Plain("404 Not Found", b"nothing here");

        let Some(public) = self.pairing() else {
            return answering(writer, only, &nothing(), &allow);
        };

        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return answering(writer, only, &nothing(), &allow);
        }

        // A browser that already paired is sent to the page: a reload, a back
        // button and a second scan of the same code are then one harmless
        // thing, and none of them spends a code.
        if self.admit(request).is_some() {
            return answering(
                writer,
                only,
                &Answered::Moved {
                    location: public.root(),
                    cookie: None,
                },
                &allow,
            );
        }

        // Another site's request spends no code: one a page caused is not one
        // a person scanned. The app's own page is no other site, and is the
        // one that says it reads JSON.
        if request.site.foreign() {
            return answering(
                writer,
                only,
                &Answered::Plain("403 Forbidden", b"not from this page"),
                &allow,
            );
        }

        // A code that was never made and one already spent are answered the
        // same way, so a code cannot be found by asking for one.
        if !self.spend(code) {
            return answering(writer, only, &nothing(), &allow);
        }

        let app = reads_json(request);
        let label = match app {
            true => "app",
            false => "browser",
        };

        let (token, gone) = match self.grants.mint(label) {
            Ok(minted) => minted,

            // The grant could not be written down: nothing was paired, and
            // saying so is the whole of what can be done about it.
            Err(error) => {
                let why = error.report(false);

                return answering(
                    writer,
                    only,
                    &Answered::Told("500 Internal Server Error", why),
                    &allow,
                );
            }
        };

        if let Some(gone) = gone {
            let said = format!("{GRANTS} devices were already paired: {gone} is forgotten");

            let _ = writeln!(io::stderr(), "{BANNER}: {said}");
        }

        if app {
            let body = json!({ "token": token, "server_url": public.root(), "label": label });

            return answering(writer, only, &Answered::Json(body.to_string()), &allow);
        }

        let cookie = pair::set_cookie(&token, &public.cookie_path(), public.secure);

        answering(
            writer,
            only,
            &Answered::Moved {
                location: public.root(),
                cookie: Some(cookie),
            },
            &allow,
        )
    }

    /// `GET {public}/api/stats`: aggregated token/cost/cache/latency analytics.
    fn stats(&self, request: &http::Request) -> Answered<'_> {
        let now = Clock::default().wall();
        let parsed = (|| -> std::result::Result<(lh_client::stats::StatsFilter, bool), String> {
            let mut filter = lh_client::stats::StatsFilter::default();
            let mut include_archived = true;
            if let Some(query) = &request.query {
                for pair in query.split('&').filter(|part| !part.is_empty()) {
                    let (k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
                    let v = lh_core::percent::decode(raw_v).unwrap_or_else(|| raw_v.to_owned());
                    match k {
                        "since" => {
                            filter.since_ms = lh_client::stats::parse_time_bound(&v, now, false)?;
                            filter.range = filter.since_ms.and(Some(v))
                        }
                        "until" => {
                            filter.until_ms = lh_client::stats::parse_time_bound(&v, now, true)?
                        }
                        "group_by" => filter.group_by = lh_client::stats::GroupBy::parse(&v)?,
                        "purpose" if !v.is_empty() => {
                            filter.purpose = Some(lh_client::stats::parse_purpose(&v)?)
                        }
                        "model" if !v.is_empty() => filter.model = Some(v),
                        "provider" if !v.is_empty() => filter.provider = Some(v),
                        "profile" if !v.is_empty() => filter.profile = Some(v),
                        "active_only" => include_archived = !(v == "1" || v == "true"),
                        _ => {}
                    }
                }
            }
            Ok((filter, include_archived))
        })();
        let (filter, include_archived) = match parsed {
            Ok(parts) => parts,
            Err(reason) => return Answered::Told("400 Bad Request", reason),
        };
        // A file that cannot be read is said in the answer rather than read as
        // one that names no provider: every attempt would be read as metered,
        // and a plan's dollars would be fiction.
        let billings = match &self.billings {
            Ok(billings) => billings,
            Err(error) => {
                let why = format!("the configuration could not be read: {error}");

                return Answered::Told("503 Service Unavailable", why);
            }
        };
        let collected = lh_daemon::stats::collect(
            &self.state,
            filter,
            billings,
            include_archived,
            now,
            &mut |_| {},
        );

        match collected {
            Ok(report) => match serde_json::to_string(&report) {
                Ok(body) => Answered::Json(body),
                Err(error) => Answered::Told("500 Internal Server Error", error.to_string()),
            },
            Err(error) => Answered::Told("500 Internal Server Error", error.report(false)),
        }
    }

    /// `PUT {public}/api/preferences`: the page's settings after what a
    /// device asks for. Three guards, and another site's request is refused
    /// before this: a body that is not JSON is refused here, since a page
    /// cannot send one cross-origin without asking first; and a change
    /// carries the writing of the settings it was made against, so two
    /// devices changing at once is visible rather than lost.
    fn preferences<'a>(&'a self, request: &'a http::Request) -> Answered<'a> {
        let json = request
            .content_type
            .as_deref()
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("application/json"));

        if !json {
            return Answered::Plain("400 Bad Request", b"a change is application/json");
        }

        if request.body.len() > prefs::BODY_LIMIT {
            let said = format!("a change is at most {} bytes", prefs::BODY_LIMIT);

            return Answered::Told("413 Payload Too Large", said);
        }

        match self.prefs.change(&request.body) {
            prefs::Reply::Saved(body) => Answered::Json(body),
            prefs::Reply::Refused(status, why) => Answered::Told(status, why),
        }
    }

    /// The path inside the server a public one asks for: what a proxy passes
    /// on, and what is under it.
    fn inside<'a>(&self, path: &'a str) -> Option<&'a str> {
        path.strip_prefix(self.public.as_ref()?.path.as_str())
    }

    /// The same where a proxy may pass the public mount on or strip it: both
    /// are the page, and neither is a path this server does not serve.
    fn inside_any<'a>(&self, path: &'a str) -> &'a str {
        self.inside(path).unwrap_or(path)
    }

    /// Where either mount is asked for without its last slash: the keyed
    /// address and the public one alike, and nothing else.
    fn bare(&self, path: &str) -> Option<String> {
        let keyed = &self.prefix;
        let public = self.public.as_ref().map(|public| &public.path);

        let asked = [Some(keyed), public]
            .into_iter()
            .flatten()
            .any(|mount| !mount.is_empty() && path == mount);

        asked.then(|| format!("{path}/"))
    }

    /// The address a device pairs at: a port a phone reaches, on a server that
    /// was told what a phone reaches it as. A socket is admitted by the proxy
    /// in front of it, and a port with no public address is this machine's
    /// own, where nobody has to pair.
    fn pairing(&self) -> Option<&Public> {
        self.public.as_ref().filter(|_| !self.prefix.is_empty())
    }

    /// A new code, for a terminal that can show one.
    fn mint_code(&self) -> Option<String> {
        let mut codes = self.codes.lock().unwrap_or_else(PoisonError::into_inner);

        codes.mint(Clock::from_env().now())
    }

    /// The code `asked` for, spent by taking it: whether it was one.
    fn spend(&self, asked: &str) -> bool {
        let mut codes = self.codes.lock().unwrap_or_else(PoisonError::into_inner);

        codes.take(asked, Clock::from_env().now())
    }

    /// What a person needs of this server, said on the terminal they started
    /// it from: a code a phone scans, where the page is, and anything of
    /// theirs this server could not read. Never on the one line a client
    /// parses, and never where nobody is looking at a terminal.
    fn announce(&self, address: &str) {
        let mut said = io::stderr();

        if let Some(why) = self.prefs.trouble() {
            let _ = writeln!(said, "{BANNER}: {why}");
        }

        let Some(public) = self.public.as_ref() else {
            return;
        };

        let url = match self.pairing() {
            Some(pairing) => match self.mint_code() {
                Some(code) => pairing.pair_url(&code),
                None => return,
            },

            None => public.root(),
        };

        let drawing = io::stderr().is_terminal()
            && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());

        if let Some(room) = drawing.then(qr::Room::measure).flatten() {
            let _ = writeln!(said, "\npair this browser or app within a minute:\n");
            let _ = qr::draw(&mut said, &url, &room);
        }

        let _ = writeln!(said, "\n{url}");

        // The keyed address is this machine's way in. A socket path is the
        // proxy's, and names nothing a person can open.
        if address.starts_with("http") {
            let _ = writeln!(said, "{address} opens it on this machine");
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
        let name = lh_core::percent::decode(given)?;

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
    fn stream(&self, name: &str, mut writer: Box<dyn Write + Send>, site: http::Site) {
        let allow = site.allow();

        let owner = (self.connect)().and_then(|owner| {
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
                    &allow,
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

        let _ = http::events(&mut writer, &allow).and_then(|()| relay(&down, &mut writer));

        // This stream's entry is its own to take back: one that took the
        // name after it is another's.
        release(&self.streams, name, &mine);
        let _ = down.shutdown(Shutdown::Both);
    }
}

/// What every answer of this server's own words says it is.
const TEXT: &str = "text/plain; charset=utf-8";

/// What a document of the server's is, such as the page's settings.
const JSON: &str = "application/json; charset=utf-8";

/// Where the page's settings are, under the public mount as under the key's.
const PREFERENCES: &str = "/api/preferences";
const STATS: &str = "/api/stats";

/// What a request with no credential is told: that nothing of this server's
/// is its, and both ways in.
const NOT_PAIRED: &[u8] =
    b"this server has not paired this browser: open the address lh printed, or scan its code";

/// How every line this server says on a terminal begins.
const BANNER: &str = "lh serve";

/// How many devices one server pairs with before the oldest is forgotten.
const GRANTS: usize = pair::GRANTS;

/// Whether a request says in as many words that it reads JSON: an app's
/// `fetch` must, since a browser's camera asks for a page and would otherwise
/// be given a document to display.
fn reads_json(request: &http::Request) -> bool {
    request
        .accept
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
}

/// What one request is answered with, whichever writer it goes to: the
/// answer a `HEAD` sends the head of is the answer its `GET` sends whole.
enum Answered<'a> {
    /// Words of this server's, under the status they are said with.
    Plain(&'a str, &'a [u8]),
    /// The bundled client's own answer for `path`.
    Asset(&'a str, Option<&'a str>),
    /// A document of this server's, made for this request.
    Json(String),
    /// Words of this server's that were made for this request.
    Told(&'a str, String),
    /// A `302` for a browser: where it goes next, with the cookie that lets it
    /// in there where it has just paired.
    Moved {
        location: String,
        cookie: Option<String>,
    },
}

impl Answered<'_> {
    /// `extra` is what this request's answer says of itself besides what every
    /// answer of this server's does.
    fn write<W: Write>(&self, out: &mut W, extra: &str) -> io::Result<()> {
        match self {
            Self::Plain(status, body) => http::answer(out, status, TEXT, extra, body),
            Self::Asset(path, tag) => assets::answer(out, path, assets::BUNDLED, *tag, extra),
            Self::Json(body) => http::answer(out, "200 OK", JSON, extra, body.as_bytes()),
            Self::Told(status, body) => http::answer(out, status, TEXT, extra, body.as_bytes()),
            Self::Moved { location, cookie } => {
                // The answer never carries its own address anywhere but the
                // `location`: `referrer-policy: no-referrer` and
                // `cache-control: no-store` ride along on every answer, which
                // is what keeps a code out of the next request's history.
                let head = match cookie {
                    Some(cookie) => format!("location: {location}\r\n{extra}{cookie}"),
                    None => format!("location: {location}\r\n{extra}"),
                };

                http::answer(out, "302 Found", TEXT, &head, b"")
            }
        }
    }
}

/// `answered`, as the request asks for it: a `HEAD` is sent the head of the
/// answer its `GET` would be sent, and none of the body, so that a proxy
/// counts what it was not given and the connection stays in step.
fn answering<W: Write>(
    out: &mut W,
    head: bool,
    answered: &Answered<'_>,
    extra: &str,
) -> io::Result<()> {
    if !head {
        return answered.write(out, extra);
    }

    let mut only = http::HeadOnly::new(out);

    answered.write(&mut only, extra)?;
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
    use lh_testkit::tempdir;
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

    /// A server of `prefix` over the state directory `state`, which pairs
    /// with nobody until a test says what a phone reaches it at.
    fn server(prefix: &str, state: &Path) -> Served {
        Served {
            prefix: prefix.into(),
            public: None,
            prefs: prefs::Prefs::in_state(state),
            grants: pair::Grants::in_state(state),
            codes: Mutex::default(),
            state: state.to_path_buf(),
            billings: Ok(Billings::default()),
            connect: Box::new(|| Err(Error::new("NoOwner"))),
            streams: Mutex::default(),
            peers: AtomicUsize::new(0),
        }
    }

    /// What `served` answered the `requests` one peer sent, in the order it
    /// wrote them.
    fn ask(served: &Served, requests: &str) -> Vec<u8> {
        let wrote = Echo::default();
        let reader: Box<dyn Read + Send> = Box::new(Cursor::new(requests.as_bytes().to_vec()));

        served.peer(reader, Box::new(wrote.clone()));

        let bytes = wrote.0.lock().unwrap_or_else(PoisonError::into_inner);

        bytes.clone()
    }

    /// A server of `prefix` that serves nothing of its own, and what it
    /// answered the `requests` one peer sent.
    fn answered(prefix: &str, requests: &str) -> Vec<u8> {
        let state = tempdir();
        let served = server(prefix, state.path());

        ask(&served, requests)
    }

    /// An answer as the words of it: a head is always text, and so is the body
    /// of every answer that a test reads this way.
    fn words(answer: &[u8]) -> &str {
        std::str::from_utf8(answer).expect("an answer of words")
    }

    /// What `served` answered, as text, for the tests that read it as a
    /// person would.
    fn told(served: &Served, requests: &str) -> String {
        words(&ask(served, requests)).to_owned()
    }

    /// The one line a code is traded for: its token, as a browser would keep
    /// it in its jar.
    fn cookie_of(answer: &str) -> String {
        let line = answer
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: lh_device="))
            .unwrap_or_else(|| panic!("no cookie in {answer}"));

        line.split(';').next().unwrap().to_owned()
    }

    /// A server of `prefix` that a phone can reach at `url`, and the state
    /// directory it keeps its grants in: the directory outlives the server,
    /// since it is where a grant is written.
    fn paired(prefix: &str, url: &str) -> (lh_testkit::TempDir, Served) {
        let state = tempdir();
        let mut served = server(prefix, state.path());

        served.public = Some(public_url(url).unwrap());

        (state, served)
    }

    /// A server of no prefix with its stream `a` open to `owner`'s end, and
    /// what it answered `requests` and sent the owner.
    fn uploaded(requests: &str, open: bool) -> (Vec<u8>, String) {
        let state = tempdir();
        let served = Arc::new(server("", state.path()));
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

        (answered.clone(), sent)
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

        let answered = words(&answered);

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

        let answered = words(&answered);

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

            let answered = words(&answered);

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

        let answered = words(&answered);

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
            let answered = words(&answered);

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

        let answered = words(&answered);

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
        let answered = words(&answered);

        assert!(
            answered.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{answered}"
        );
        assert!(
            !answered.contains("access-control-allow-origin"),
            "{answered}"
        );
        assert!(answered.ends_with("\r\n\r\nbody is too long"), "{answered}");
        assert!(sent.is_empty(), "nothing reaches the owner: {sent:?}");

        // An app's own oversized upload still hears its origin back so the
        // page can report 413 instead of a generic network error.
        let app = format!(
            "POST /upload/a HTTP/1.1\r\nHost: h\r\nOrigin: tauri://localhost\r\nx-lh-session: s1\r\nx-lh-tag: 7\r\nx-lh-name: shot.png\r\nContent-Length: {}\r\n\r\n",
            http::BODY_LIMIT + 1
        );
        let (app_answered, app_sent) = uploaded(&app, true);
        let app_answered = words(&app_answered);

        assert!(
            app_answered.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{app_answered}"
        );
        assert!(
            app_answered.contains("access-control-allow-origin: tauri://localhost\r\n"),
            "{app_answered}"
        );
        assert!(app_answered.contains("vary: origin\r\n"), "{app_answered}");
        assert!(
            app_sent.is_empty(),
            "nothing reaches the owner: {app_sent:?}"
        );
    }

    /// A font is a file a page loads from this origin, and only from it.
    #[cfg(feature = "web")]
    #[test]
    fn a_bundled_font_is_served_whole_with_the_type_and_the_policy_to_load_it() {
        let assets::Asset {
            kind, body: bytes, ..
        } = assets::BUNDLED
            .iter()
            .find(|asset| asset.path == "/fonts/Inter.woff2")
            .expect("the bundled font");

        assert_eq!(*kind, "font/woff2");

        let (answered, _) = uploaded("GET /fonts/Inter.woff2 HTTP/1.1\r\nHost: h\r\n\r\n", false);

        // A head is words and a body is bytes: the font is read as the bytes it
        // was served from, and never handed to anything that expects text.
        let (head, body) = split(&answered);
        let head = words(head);

        assert!(
            head.starts_with("HTTP/1.1 200 OK\r\ncontent-type: font/woff2\r\n"),
            "{head}"
        );
        assert!(head.contains("font-src 'self';"), "{head}");
        assert!(head.contains(&format!("content-length: {}\r\n", bytes.len())));
        assert_eq!(body, *bytes, "every byte of the font, as the file has them");

        // Revalidating with the returned ETag answers 304 with no body bytes
        // and keeps the app's CORS origin header intact.
        let tag = http::etag(bytes);
        let (revalidated, _) = uploaded(
            &format!(
                "GET /fonts/Inter.woff2 HTTP/1.1\r\nHost: h\r\nOrigin: tauri://localhost\r\nIf-None-Match: {tag}\r\n\r\n"
            ),
            false,
        );
        let (head304, body304) = split(&revalidated);
        let head304 = words(head304);

        assert!(
            head304.starts_with("HTTP/1.1 304 Not Modified\r\n"),
            "{head304}"
        );
        assert!(
            head304.contains("access-control-allow-origin: tauri://localhost\r\n"),
            "{head304}"
        );
        assert!(body304.is_empty(), "304 carries no body bytes");
    }

    #[test]
    fn a_code_is_traded_for_a_cookie_that_opens_the_page_and_is_spent_by_it() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let code = served.mint_code().expect("a code");
        let answer = told(
            &served,
            &format!(
                "GET /pair/{code} HTTP/1.1\r\nHost: lh.example.com\r\nAccept: text/html\r\n\r\n"
            ),
        );

        assert!(answer.starts_with("HTTP/1.1 302 Found\r\n"), "{answer}");
        assert!(answer.contains("location: /\r\n"), "{answer}");
        assert!(
            answer.contains("; Path=/; HttpOnly; SameSite=Strict; Max-Age=15552000; Secure\r\n"),
            "{answer}"
        );
        // The answer a browser is redirected with keeps the headers that stop
        // the next request carrying where this one came from.
        assert!(answer.contains("cache-control: no-store\r\n"), "{answer}");
        assert!(
            answer.contains("referrer-policy: no-referrer\r\n"),
            "{answer}"
        );

        let cookie = cookie_of(&answer);
        let paired = |head: &str| {
            told(&served, &format!("GET / HTTP/1.1\r\nHost: h\r\n{head}\r\n"))
                .starts_with("HTTP/1.1 401 ")
        };

        // The code is spent: the same address again is nothing at all, and
        // the cookie it was traded for is the page from then on.
        assert!(
            told(
                &served,
                &format!("GET /pair/{code} HTTP/1.1\r\nHost: h\r\n\r\n")
            )
            .starts_with("HTTP/1.1 404 Not Found\r\n")
        );
        assert!(paired(""));
        assert!(!paired(&format!("Cookie: lh_device={cookie}\r\n")));
        assert!(!paired(&format!("Cookie: other=1; lh_device={cookie}\r\n")));
        assert!(paired("Cookie: lh_device=nonsense\r\n"));
    }

    /// A public mount answers a GET or a HEAD of each of a home screen's files
    /// with no cookie and no bearer, and everything else it serves still wants
    /// one.
    #[cfg(feature = "web")]
    #[test]
    fn a_home_screen_is_answered_without_a_credential() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let send = |line: &str, more: &str| {
            ask(
                &served,
                &format!("{line} HTTP/1.1\r\nHost: h\r\n{more}\r\n"),
            )
        };

        // Each of the install's files, with the type it is read as: what a
        // browser asks for, whether or not the list of them has drifted.
        let files = [
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/icons/icon-192.png", "image/png"),
            ("/icons/icon-512.png", "image/png"),
            ("/icons/maskable-512.png", "image/png"),
            ("/icons/apple-touch-icon.png", "image/png"),
        ];
        let names: Vec<&str> = files.iter().map(|(path, _)| *path).collect();

        assert_eq!(
            assets::HOME_SCREEN,
            names,
            "the files an install asks for are the ones a public mount answers"
        );

        // The files are bytes: the head is read as words, and the body as the
        // bytes it is, never as text.
        for (path, kind) in files {
            let answered = send(&format!("GET {path}"), "");
            let (head, body) = split(&answered);
            let head = words(head);

            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{path}: {head}");
            assert!(
                head.contains(&format!("content-type: {kind}\r\n")),
                "{path}: {head}"
            );
            assert!(!body.is_empty(), "{path} is answered whole");
        }

        // A head asks what a get would be answered with, and is sent that
        // answer's head alone.
        let answered = send("HEAD /manifest.webmanifest", "");
        let (head, body) = split(&answered);
        let head = words(head);

        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("content-length: "), "{head}");
        assert!(body.is_empty(), "a head carries no body: {body:?}");

        // Everything else is still a credential's, and so is every method of
        // these files but a get or a head.
        let mine = [
            ("GET /", ""),
            ("GET /lh.js", ""),
            ("GET /lh_bg.wasm", ""),
            ("GET /api/preferences", ""),
            ("PUT /manifest.webmanifest", "Content-Length: 0\r\n"),
            ("POST /icons/icon-192.png", "Content-Length: 0\r\n"),
            ("GET /icons/icon-999.png", ""),
        ];

        for (line, more) in mine {
            let answered = send(line, more);
            let (head, _) = split(&answered);

            assert!(
                words(head).starts_with("HTTP/1.1 401 Unauthorized\r\n"),
                "{line}: {}",
                words(head)
            );
        }
    }

    /// Under a public address with a path of its own, the install's files
    /// answer inside that mount and nowhere else: a path outside it is not
    /// this server's to serve at all.
    #[cfg(feature = "web")]
    #[test]
    fn a_home_screen_is_inside_the_mount_its_page_is_under() {
        let (_state, served) = paired("/k", "https://lh.example.com/workspace/");
        let status = |path: &str| {
            let answered = ask(&served, &format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n"));
            let (head, _) = split(&answered);

            words(head).to_owned()
        };

        for path in ["/manifest.webmanifest", "/icons/icon-192.png"] {
            let inside = status(&format!("/workspace{path}"));

            assert!(
                inside.starts_with("HTTP/1.1 200 OK\r\n"),
                "{path} in the mount: {inside}"
            );

            let outside = status(path);

            assert!(
                outside.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
                "{path} out of the mount: {outside}"
            );
        }
    }

    #[test]
    fn a_spent_code_a_wrong_one_and_a_foreign_request_are_answered_without_an_oracle() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let code = served.mint_code().expect("a code");
        let get = |path: &str, head: &str| {
            told(
                &served,
                &format!("GET {path} HTTP/1.1\r\nHost: h\r\n{head}\r\n"),
            )
        };

        // Another site's request spends nothing, and is refused on its own
        // terms.
        let foreign = get(&format!("/pair/{code}"), "Sec-Fetch-Site: cross-site\r\n");

        assert!(
            foreign.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "{foreign}"
        );
        assert!(foreign.ends_with("\r\n\r\nnot from this page"), "{foreign}");

        // The code is still worth what it was.
        assert!(get(&format!("/pair/{code}"), "").starts_with("HTTP/1.1 302 "));

        // A code that was spent and one that never was say the same thing,
        // byte for byte.
        let spent = get(&format!("/pair/{code}"), "");
        let never = get("/pair/never-was-one", "");

        assert!(spent.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert_eq!(spent, never);

        // A code is a GET, and nothing else.
        let post = told(
            &served,
            &format!("POST /pair/{code} HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n"),
        );

        assert!(post.starts_with("HTTP/1.1 404 "), "{post}");
    }

    #[test]
    fn an_app_that_says_it_reads_json_is_given_a_bearer_rather_than_a_cookie() {
        let (_state, served) = paired("/k", "https://lh.example.com/workspace/");
        let code = served.mint_code().expect("a code");
        let answer = told(
            &served,
            &format!(
                "GET /workspace/pair/{code} HTTP/1.1\r\nHost: h\r\nAccept: application/json\r\n\r\n"
            ),
        );

        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(
            answer.contains("content-type: application/json; charset=utf-8\r\n"),
            "{answer}"
        );
        assert!(!answer.contains("set-cookie"), "{answer}");

        let body = answer.split("\r\n\r\n").nth(1).unwrap();
        let read: serde_json::Value = serde_json::from_str(body).unwrap();
        let token = read["token"].as_str().unwrap();

        assert_eq!(read["server_url"], "/workspace/");
        assert_eq!(read["label"], "app");
        // The page, for an app that paired: the bearer is the whole of what it
        // carries, and the public mount is what its paths are under.
        assert!(
            !told(
                &served,
                &format!(
                    "GET /workspace/ HTTP/1.1\r\nHost: h\r\nAuthorization: Bearer {token}\r\n\r\n"
                )
            )
            .starts_with("HTTP/1.1 401 ")
        );
        // Out of that mount is not this server's, whatever the bearer says.
        assert!(
            told(
                &served,
                &format!(
                    "GET /page.css HTTP/1.1\r\nHost: h\r\nAuthorization: Bearer {token}\r\n\r\n"
                )
            )
            .starts_with("HTTP/1.1 401 ")
        );
        // A browser's `*/*` is the browser's answer: a mis-set `Accept` fails
        // loudly rather than showing a document as a page.
        let browser = told(
            &served,
            &format!(
                "GET /workspace/pair/{} HTTP/1.1\r\nHost: h\r\nAccept: */*\r\n\r\n",
                served.mint_code().unwrap()
            ),
        );

        assert!(browser.starts_with("HTTP/1.1 302 "), "{browser}");
        assert_eq!(cookie_of(&browser).len(), 55);
    }

    /// The app is a shell on this page: it loads the bundle from an origin of
    /// its own and asks a server at another one, so a browser needs the origin
    /// of the page it shows said back to it, and its preflight answered before
    /// any request that carries the bearer.
    #[test]
    fn the_apps_own_page_is_told_what_it_may_read_and_pairs_from_its_own_origin() {
        let (_state, served) = paired("/k", "https://lh.example.com/workspace/");
        let app = "tauri://localhost";
        let ask = |request: &str| told(&served, &format!("{request}Origin: {app}\r\n\r\n"));

        // A preflight carries no credential by the browser's own rule, and is
        // answered out of the origin list alone: it admits nothing.
        let preflight = ask(
            "OPTIONS /workspace/api/preferences HTTP/1.1\r\nHost: lh.example.com\r\nAccess-Control-Request-Method: PUT\r\nAccess-Control-Request-Headers: authorization,content-type\r\n",
        );

        assert!(preflight.starts_with("HTTP/1.1 200 OK\r\n"), "{preflight}");
        assert!(
            preflight.contains(&format!("access-control-allow-origin: {app}\r\n")),
            "{preflight}"
        );
        assert!(preflight.contains("vary: origin\r\n"), "{preflight}");
        assert!(
            preflight.contains(
                "access-control-allow-headers: authorization, content-type, x-lh-session, x-lh-name, x-lh-tag\r\n"
            ),
            "{preflight}"
        );
        assert!(
            preflight.contains("access-control-allow-methods: GET, HEAD, POST, PUT\r\n"),
            "{preflight}"
        );
        // What lets a page in is its bearer, so no answer of this server's ever
        // lets a page send its cookie instead.
        assert!(
            !preflight.contains("access-control-allow-credentials"),
            "{preflight}"
        );

        // The app pairs as an app, from that origin: the code is spent, and the
        // token it is given is the whole of what it carries from then on.
        let paired = ask(&format!(
            "GET /workspace/pair/{} HTTP/1.1\r\nHost: lh.example.com\r\nAccept: application/json\r\n",
            served.mint_code().unwrap()
        ));

        assert!(paired.starts_with("HTTP/1.1 200 OK\r\n"), "{paired}");
        assert!(
            paired.contains(&format!("access-control-allow-origin: {app}\r\n")),
            "{paired}"
        );
        let body = paired.split("\r\n\r\n").nth(1).unwrap();
        let token = serde_json::from_str::<serde_json::Value>(body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        // A webview calls its own bundle's request one of another site's, which
        // is what the browser's own word on the request says and not what it
        // is: the origin is read first, and a bearer is no ambient credential
        // either way.
        for site in ["", "Sec-Fetch-Site: cross-site\r\n"] {
            let read = told(
                &served,
                &format!(
                    "GET /workspace/api/preferences HTTP/1.1\r\nHost: lh.example.com\r\n{site}Authorization: Bearer {token}\r\nOrigin: {app}\r\n\r\n"
                ),
            );

            assert!(read.starts_with("HTTP/1.1 200 OK\r\n"), "{site}: {read}");
            assert!(
                read.contains(&format!("access-control-allow-origin: {app}\r\n")),
                "{site}: {read}"
            );
        }

        // A cookie is ambient: this server's own page carries one, and the
        // app's page carries the bearer it paired for and nothing else.
        let cookie = cookie_of(&told(
            &served,
            &format!(
                "GET /workspace/pair/{} HTTP/1.1\r\nHost: lh.example.com\r\n\r\n",
                served.mint_code().unwrap()
            ),
        ));
        let ambient = ask(&format!(
            "GET /workspace/api/preferences HTTP/1.1\r\nHost: lh.example.com\r\nCookie: lh_device={cookie}\r\n"
        ));

        assert!(
            ambient.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "{ambient}"
        );
    }

    /// One origin is the app's own. Every other is told nothing, and a page of
    /// another site is still refused before it reaches anything.
    #[test]
    fn only_an_origin_the_page_is_loaded_from_is_told_what_it_may_read() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let ask = |origin: &str| {
            told(
                &served,
                &format!(
                    "OPTIONS /api/preferences HTTP/1.1\r\nHost: lh.example.com\r\nOrigin: {origin}\r\nAccess-Control-Request-Method: GET\r\n\r\n"
                ),
            )
        };

        // The three origins the v2 webviews load a bundle from. A list that
        // lost one leaves every app on that platform unable to pair.
        assert_eq!(
            http::APP,
            [
                "tauri://localhost",
                "http://tauri.localhost",
                "https://tauri.localhost"
            ]
        );

        for app in http::APP {
            let answer = ask(app);

            assert!(
                answer.contains(&format!("access-control-allow-origin: {app}\r\n")),
                "{app}: {answer}"
            );
        }

        for other in [
            "https://evil.example",
            "null",
            "http://tauri.localhost.evil.example",
            "https://lh.example.com",
        ] {
            let answer = ask(other);

            assert!(
                !answer.contains("access-control-allow-origin"),
                "{other}: {answer}"
            );
        }

        // Another site's page is no more the app's for asking on the same
        // connection, and its requests are still refused as another site's.
        let foreign = told(
            &served,
            "GET /api/preferences HTTP/1.1\r\nHost: lh.example.com\r\nOrigin: https://evil.example\r\n\r\n",
        );

        assert!(
            foreign.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "{foreign}"
        );
        assert!(
            !foreign.contains("access-control-allow-origin"),
            "{foreign}"
        );
    }

    #[test]
    fn a_cookie_is_never_sent_by_another_site_and_a_bearer_is_never_asked_to_be() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let code = served.mint_code().expect("a code");
        let answer = told(
            &served,
            &format!("GET /pair/{code} HTTP/1.1\r\nHost: h\r\n\r\n"),
        );
        let cookie = cookie_of(&answer);
        let app = told(
            &served,
            &format!(
                "GET /pair/{} HTTP/1.1\r\nHost: h\r\nAccept: application/json\r\n\r\n",
                served.mint_code().unwrap()
            ),
        );
        let body = app.split("\r\n\r\n").nth(1).unwrap();
        let token = serde_json::from_str::<serde_json::Value>(body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let change = "{\"set\":{\"theme\":\"dark\"}}";
        let put = |head: &str| {
            told(
                &served,
                &format!(
                    "PUT /api/preferences HTTP/1.1\r\nHost: lh.example.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{head}\r\n{change}",
                    change.len()
                ),
            )
        };

        // A page of another site cannot make the browser send the cookie, and
        // this server would refuse it if it did.
        assert!(
            put(&format!(
                "Cookie: lh_device={cookie}\r\nOrigin: https://evil.example\r\n"
            ))
            .starts_with("HTTP/1.1 403 ")
        );
        // The same request with the same cookie, from this page: the page's.
        assert!(
            put(&format!(
                "Cookie: lh_device={cookie}\r\nOrigin: https://lh.example.com\r\n"
            ))
            .starts_with("HTTP/1.1 200 ")
        );
        // A bearer is not ambient: an app's request is admitted whatever it
        // says it is from, since no page can set that header for it.
        assert!(
            put(&format!(
                "Authorization: Bearer {token}\r\nOrigin: https://evil.example\r\n"
            ))
            .starts_with("HTTP/1.1 200 ")
        );
        // A bearer that does not verify is never tried again as a cookie, so
        // a wrong one beside a good one admits nothing at all.
        assert!(
            put(&format!(
                "Authorization: Bearer nope\r\nCookie: lh_device={cookie}\r\n"
            ))
            .starts_with("HTTP/1.1 401 ")
        );
        assert!(
            put(&format!(
                "Authorization: Basic {token}\r\nCookie: lh_device={cookie}\r\n"
            ))
            .starts_with("HTTP/1.1 401 ")
        );
        // And nothing at all is told where to get in.
        let bare = put("");

        assert!(bare.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{bare}");
        assert!(!bare.contains("www-authenticate"), "{bare}");
        assert!(bare.ends_with("\r\n\r\nthis server has not paired this browser: open the address lh printed, or scan its code"), "{bare}");
    }

    #[test]
    fn the_page_settings_are_read_and_changed_under_either_mount() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let cookie = cookie_of(&told(
            &served,
            &format!(
                "GET /pair/{} HTTP/1.1\r\nHost: h\r\n\r\n",
                served.mint_code().unwrap()
            ),
        ));
        let get = |path: &str| {
            told(
                &served,
                &format!("GET {path} HTTP/1.1\r\nHost: h\r\nCookie: lh_device={cookie}\r\n\r\n"),
            )
        };

        for path in ["/api/preferences", "/k/api/preferences"] {
            let answer = get(path);

            assert!(
                answer.starts_with("HTTP/1.1 200 OK\r\n"),
                "{path}: {answer}"
            );
            assert!(answer.contains("\"notify\":\"all\""), "{path}: {answer}");
            assert!(answer.contains("\"values\""), "{path}: {answer}");
        }

        let put = |head: &str, body: &str| {
            told(
                &served,
                &format!(
                    "PUT /api/preferences HTTP/1.1\r\nHost: h\r\nCookie: lh_device={cookie}\r\n{head}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
        };

        // A change is a document of a kind another site cannot send without
        // asking first.
        assert!(put("", "{}").starts_with("HTTP/1.1 400 Bad Request"));
        assert!(put("Content-Type: text/plain\r\n", "{}").starts_with("HTTP/1.1 400 "));

        let saved = put(
            "Content-Type: application/json\r\n",
            "{\"set\":{\"notify\":\"off\"}}",
        );

        assert!(saved.starts_with("HTTP/1.1 200 OK\r\n"), "{saved}");
        assert!(saved.contains("\"notify\":\"off\""), "{saved}");
        assert!(get("/api/preferences").contains("\"notify\":\"off\""));

        // A change made against another writing of the settings is refused
        // with the one there is.
        let stale = put(
            "Content-Type: application/json\r\n",
            "{\"rev\":0,\"set\":{\"theme\":\"dark\"}}",
        );

        assert!(stale.starts_with("HTTP/1.1 409 Conflict\r\n"), "{stale}");
        // A field that is not one, and a body that is not a document.
        assert!(
            put(
                "Content-Type: application/json\r\n",
                "{\"set\":{\"rail\":300}}"
            )
            .starts_with("HTTP/1.1 400 ")
        );
        assert!(put("Content-Type: application/json\r\n", "nonsense").starts_with("HTTP/1.1 400 "));

        // A change is at most the size of one, never a file's.
        let large = "x".repeat(prefs::BODY_LIMIT + 1);
        let refused = put("Content-Type: application/json\r\n", &large);

        assert!(
            refused.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{refused}"
        );
    }

    #[test]
    fn a_head_of_a_code_is_the_head_of_its_get_and_no_body() {
        let (_state, served) = paired("/k", "https://lh.example.com");
        let code = served.mint_code().expect("a code");
        let get = told(
            &served,
            &format!("GET /pair/{code} HTTP/1.1\r\nHost: h\r\n\r\n"),
        );

        // The same code cannot be spent twice, so the head is asked of a
        // second one and compared as a shape.
        let code = served.mint_code().expect("a code");
        let head = told(
            &served,
            &format!("HEAD /pair/{code} HTTP/1.1\r\nHost: h\r\n\r\n"),
        );

        assert!(head.starts_with("HTTP/1.1 302 Found\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "no body: {head}");
        assert!(get.starts_with("HTTP/1.1 302 Found\r\n"), "{get}");
    }

    #[test]
    fn a_socket_pairs_nobody_and_a_bare_mount_goes_to_the_one_with_its_slash() {
        let state = tempdir();
        let mut socket = server("", state.path());

        socket.public = Some(public_url("https://lh.example.com/workspace/").unwrap());

        // A socket is keyless: the proxy in front is the admission, and the
        // page is served to whatever it passes on, in either shape.
        for path in ["/", "/workspace/"] {
            let answer = told(&socket, &format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n"));

            assert!(!answer.starts_with("HTTP/1.1 401 "), "{path}: {answer}");
        }

        let bare = told(&socket, "GET /workspace HTTP/1.1\r\nHost: h\r\n\r\n");

        assert!(
            bare.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"),
            "{bare}"
        );
        assert!(bare.contains("location: /workspace/\r\n"), "{bare}");

        // And a socket shows no code, since nobody can pair with one.
        assert!(socket.pairing().is_none());
    }

    #[test]
    fn an_address_a_phone_reaches_is_a_scheme_a_host_and_where_it_is_mounted() {
        let read = |given: &str| {
            let public = public_url(given).unwrap();

            (public.pair_url("CODE"), public.cookie_path(), public.secure)
        };

        assert_eq!(
            read("https://lh.example.com"),
            ("https://lh.example.com/pair/CODE".into(), "/".into(), true)
        );
        assert_eq!(
            read("https://host/workspace/"),
            (
                "https://host/workspace/pair/CODE".into(),
                "/workspace/".into(),
                true
            )
        );
        assert_eq!(
            read("http://host.example:10804"),
            (
                "http://host.example:10804/pair/CODE".into(),
                "/".into(),
                false
            )
        );

        for wrong in [
            "",
            "lh.example.com",
            "ftp://lh.example.com",
            "https://",
            "https://host/path?query",
            "https://user@host",
            "https://host//two",
        ] {
            assert!(public_url(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn peer_slot_enforces_bound_and_releases_on_panic() {
        let state = tempdir();
        let served = Arc::new(server("", state.path()));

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
