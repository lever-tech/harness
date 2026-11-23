//! Local Up/Down: private Unix sockets, newline JSON, a byte-bounded backlog
//! per client. Sinks encode without waiting; only socket threads do I/O.
use crate::{
    connection::{Connection, DownSink, House},
    journal::Journal,
    log::RECORD_LIMIT,
    registry::Post,
    transport::{encode, read_line},
};
use lh_core::error::{Error, Fact, Result};
use lh_host::{
    file::{self, Directory, Locked, Open},
    socket::{self as host, reader::Reader},
};
use lh_session::protocol::{Down, Up};
use std::{
    io::{BufReader, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const NAME: &str = "daemon.sock";
pub const LOG: &str = "daemon.log";
pub const LOG_PREVIOUS: &str = "daemon.log.1";
/// Diagnostic logs larger than this are rotated on daemon startup, under the
/// exclusive state-directory lock.
pub const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// JSON bytes, not counting the newline. Four maximum log lines plus an
/// envelope fit without encoding records as strings and escaping them twice.
pub const LINE_LIMIT: usize = crate::transport::LINE_LIMIT;
/// Queued bytes include the line currently being written. An empty queue
/// accepts even a maximum line with its newline, which exceeds this by one.
const BACKLOG: usize = LINE_LIMIT;
/// The most clients at once: every terminal, every `lh run` of a script
/// and every page of one person is one. Each costs a descriptor and two
/// threads that sleep.
pub const CONNECTIONS: usize = 256;
const WRITE_WAIT: Duration = Duration::from_secs(5);
/// How long a peer that is not admitted has to read why. A client that is
/// not reading must not hold the loop that accepts the others.
const REFUSAL_WAIT: Duration = Duration::from_millis(250);

pub struct Server {
    bound: Option<host::PrivateSocket>,
    _gate: Locked,
    lock_identity: (u64, u64),
    path: PathBuf,
    active: Arc<AtomicUsize>,
    house: Arc<House>,
}

impl Server {
    /// Creates a 0700 directory if absent; unsafe existing paths are refused.
    /// Binding/ownership/stale cleanup and peer checks reuse host's leaves.
    ///
    /// `build` is which lh this owner is, as its clients say theirs: see
    /// `Up::Hello`. An owner with an empty one leaves for no client.
    pub fn bind(path: &Path, build: String, journal: Journal) -> Result<Self> {
        Self::bind_with(path, build, |_| journal)
    }

    /// Like [`Server::bind`], constructing the [`Journal`] inside `make_journal`
    /// only after the exclusive state-directory lock is acquired.
    pub fn bind_with(
        path: &Path,
        build: String,
        make_journal: impl FnOnce(&Directory) -> Journal,
    ) -> Result<Self> {
        let _directory = if path.exists() {
            Directory::open(path)?
        } else {
            Directory::create(path)?
        };
        // macOS temporary roots commonly pass through /var, a root-owned
        // alias. Check the actual ancestors, never relax host's leaf policy.
        let path = path.canonicalize()?;
        host::safe_ancestors(&path)?;
        let directory = Directory::open(&path)?;
        // The directory inode is the stable lock rendezvous. Unlike an unlinked
        // lock file it cannot give two racing starters different lock inodes.
        let gate = std::fs::File::open(&path)?;
        let Ok(gate) = Locked::take(gate)? else {
            return Err(Error::new("SocketInUse"));
        };
        let journal = make_journal(&directory);
        let bound = host::PrivateSocket::bind(directory, NAME, ".daemon.lock")?;

        // Whoever accepts waits in `poll`, beside what else may wake it: an
        // `accept` with nobody there any more must say so, not wait.
        bound.listener.set_nonblocking(true)?;
        let lock = std::fs::symlink_metadata(path.join(".daemon.lock"))?;
        let lock_identity = (lock.dev(), lock.ino());
        Ok(Self {
            bound: Some(bound),
            _gate: gate,
            lock_identity,
            path: path.join(NAME),
            active: Arc::new(AtomicUsize::new(0)),
            house: House::new(build, journal),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Readiness for accepting, without changing either socket half's framing.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.bound
            .as_ref()
            .expect("bound listener")
            .listener
            .as_fd()
    }

    /// Native path-change notifications for the bound socket and the
    /// directories above it: a name that is renamed, unlinked or replaced is
    /// seen here rather than served under another.
    pub fn watch(&self) -> Result<host::Watch> {
        self.bound.as_ref().expect("bound listener").watch()
    }

    /// Stops accepting while retaining the directory lock through actor shutdown.
    pub fn stop_accepting(&mut self) {
        drop(self.bound.take());
    }

    /// The listener's caller accepts; each Peer owns two transport threads.
    /// Keep it until shutdown, or drop it to join both. No subscription thread.
    ///
    /// It does not wait: with nobody to accept it fails with the system's
    /// `EAGAIN`. Wait on `fd` first.
    ///
    /// A peer over `CONNECTIONS` is told so: one bounded `Failed` frame
    /// within `REFUSAL_WAIT`, and `ConnectionCapacity` as before.
    pub fn accept(&self, registry: std::sync::mpsc::Sender<Post>) -> Result<Peer> {
        let listener = &self.bound.as_ref().expect("bound listener").listener;
        let (stream, _) = listener.accept()?;

        // Where a connection takes after its listener, it would not wait
        // either.
        stream.set_nonblocking(false)?;
        host::peer(&stream)?;
        let Some(permit) = reserve(self.active.clone()) else {
            return Err(refuse(stream));
        };
        Peer::start(stream, registry, self.house.clone(), permit)
    }
}

/// Opens `daemon.log` for appending, rotating it to `daemon.log.1` (or
/// truncating as a fallback) when it exceeds `LOG_MAX_BYTES`. Call while
/// holding the exclusive state-directory lock.
pub fn open_log(state: &Directory) -> Result<std::fs::File> {
    if let Some(existing) = file::missing(state.file(LOG, Open::Read))?
        && existing.metadata()?.len() > LOG_MAX_BYTES
    {
        drop(existing);
        if state.rename(LOG, LOG_PREVIOUS).is_ok() {
            let _ = state.sync();
        } else if let Ok(file) = state.file(LOG, Open::Write) {
            let _ = file.set_len(0);
        }
    }

    state.file(LOG, Open::Either)
}

/// Tells a peer that there is no room for it, and why, then lets it go.
/// The write is bounded, so a peer that never reads costs this one wait.
fn refuse(mut stream: UnixStream) -> Error {
    let error = Error::new("ConnectionCapacity");
    let down = Down::Failed {
        tag: 0,
        error: lh_session::protocol::WireError::from(&error),
    };

    // A peer that is gone, or that will not read, is refused either way:
    // it is not admitted, and the reason is a courtesy.
    let _ = stream.set_write_timeout(Some(REFUSAL_WAIT));
    if let Ok(line) = encode(&down, LINE_LIMIT) {
        let _ = stream.write_all(&line);
    }
    let _ = stream.shutdown(Shutdown::Both);

    error
}

/// Whether `error` is a line refused for its bounds: one that is too long
/// to be a line, or one the client left unfinished. A socket that broke
/// says nothing of the protocol, and a client that dies is common.
fn broken_line(error: &Error) -> bool {
    matches!(error.name(), "LineLimit" | "IncompleteLine")
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.bound.take());
        let lock = self.path.with_file_name(".daemon.lock");
        if std::fs::symlink_metadata(&lock)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.lock_identity)
        {
            let _ = std::fs::remove_file(lock);
        }
        // The directory lock remains held until after socket and lock cleanup.
    }
}

struct Permit(Arc<AtomicUsize>);

fn reserve(active: Arc<AtomicUsize>) -> Option<Permit> {
    active
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < CONNECTIONS).then_some(count + 1)
        })
        .ok()?;
    Some(Permit(active))
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Control {
    stream: UnixStream,
    alive: AtomicBool,
    queued: AtomicUsize,
    _permit: Permit,
}

impl Control {
    fn stop(&self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub struct Peer {
    control: Arc<Control>,
    queue: Sender<Option<Arc<[u8]>>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl Peer {
    fn start(
        stream: UnixStream,
        registry: std::sync::mpsc::Sender<Post>,
        house: Arc<House>,
        permit: Permit,
    ) -> Result<Self> {
        // A local discovery probe can close before accept. On macOS the
        // accepted socket then rejects SO_SNDTIMEO with EINVAL: reject only
        // this peer, not the listener and every existing connection.
        stream
            .set_write_timeout(Some(WRITE_WAIT))
            .map_err(|error| {
                Error::new("ConnectionRejected").with(Fact::Reason(error.to_string()))
            })?;
        let mut writer = stream.try_clone()?;
        // Its reads are ended by `Control::stop`, from other threads.
        let mut reader = BufReader::new(Reader::new(stream.try_clone()?));
        let control = Arc::new(Control {
            stream,
            alive: AtomicBool::new(true),
            queued: AtomicUsize::new(0),
            _permit: permit,
        });
        let (queue, replies) = channel();
        let mut peer = Self {
            control: control.clone(),
            queue: queue.clone(),
            reader: None,
            writer: None,
        };
        let output = control.clone();
        peer.writer = Some(
            thread::Builder::new()
                .name("connection-write".into())
                .spawn(move || {
                    write_replies(&mut writer, replies, &output);
                    output.stop();
                })?,
        );
        let down = queue_sink(&control, queue.clone());
        peer.reader = Some(
            thread::Builder::new()
                .name("connection-read".into())
                .spawn(move || {
                    let mut connection = Connection::new(registry, house, down);
                    loop {
                        match read_line(&mut reader, RECORD_LIMIT) {
                            Ok(Some(line)) => {
                                connection.read(&line);
                                if connection.is_closed() {
                                    break;
                                }
                            }
                            // The client closed as a line ended.
                            Ok(None) => break,

                            // A line that never arrived whole: longer than
                            // a line may be, or left unfinished by a close.
                            Err(error) => {
                                if broken_line(&error) {
                                    connection.fault(error);
                                }
                                break;
                            }
                        }
                    }
                    drop(connection);
                    // Close follows all accepted lines and costs no backlog bytes.
                    if queue.send(None).is_err() {
                        control.stop();
                    }
                })?,
        );
        Ok(peer)
    }

    pub fn is_closed(&self) -> bool {
        !self.control.alive.load(Ordering::Acquire)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.control.stop();
        let _ = self.queue.send(None);
        for thread in [&mut self.reader, &mut self.writer] {
            if let Some(thread) = thread.take() {
                let _ = thread.join();
            }
        }
    }
}

fn enqueue(control: &Control, delivery: &Sender<Option<Arc<[u8]>>>, line: Arc<[u8]>) -> bool {
    let length = line.len();
    if control
        .queued
        .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
            queued
                .checked_add(length)
                .filter(|total| queued == 0 || *total <= BACKLOG)
        })
        .is_err()
    {
        control.stop();
        return false;
    }

    if delivery.send(Some(line)).is_err() {
        control.queued.fetch_sub(length, Ordering::AcqRel);
        control.stop();
        return false;
    }
    true
}

fn queue_sink(control: &Arc<Control>, delivery: Sender<Option<Arc<[u8]>>>) -> DownSink {
    let weak_down = Arc::downgrade(control);
    let delivery_down = delivery.clone();
    let weak_bytes = Arc::downgrade(control);

    DownSink::with_bytes(
        move |down| {
            let Some(control) = weak_down.upgrade() else {
                return false;
            };
            if !control.alive.load(Ordering::Acquire) {
                return false;
            }
            let Ok(line) = encode(&down, LINE_LIMIT) else {
                control.stop();
                return false;
            };
            enqueue(&control, &delivery_down, Arc::from(line))
        },
        move |line| {
            let Some(control) = weak_bytes.upgrade() else {
                return false;
            };
            if !control.alive.load(Ordering::Acquire) {
                return false;
            }
            enqueue(&control, &delivery, line)
        },
    )
}

fn write_replies(writer: &mut impl Write, replies: Receiver<Option<Arc<[u8]>>>, control: &Control) {
    while let Ok(Some(line)) = replies.recv() {
        if !control.alive.load(Ordering::Acquire) {
            break;
        }
        if writer.write_all(&line).is_err() {
            break;
        }
        control.queued.fetch_sub(line.len(), Ordering::AcqRel);
    }
}

/// The client half is synchronous: its owner chooses its reader thread or
/// event loop. Dropping it shuts down both socket halves.
pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    pub fn connect(path: &Path, wait: Duration) -> Result<Self> {
        let meta = host::owned(path)?;
        if meta.permissions().mode() & 0o7777 != 0o600 {
            return Err(Error::new("UnsafePermissions"));
        }
        let writer = host::connect(path, wait)?;
        host::peer(&writer)?;
        writer.set_read_timeout(Some(wait))?;
        writer.set_write_timeout(Some(wait))?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self { reader, writer })
    }

    pub fn send(&mut self, up: &Up) -> Result<()> {
        self.writer.write_all(&encode(up, RECORD_LIMIT)?)?;
        Ok(())
    }

    pub fn receive(&mut self) -> Result<Option<Down>> {
        read_line(&mut self.reader, LINE_LIMIT)?
            .map(|line| serde_json::from_slice(&line).map_err(Error::from))
            .transpose()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frames_and_encoders_accept_the_boundary_but_not_one_over() {
        let mut reader = Cursor::new(b"1234\n5\n");
        assert_eq!(read_line(&mut reader, 4).unwrap().unwrap(), b"1234");
        assert_eq!(read_line(&mut reader, 4).unwrap().unwrap(), b"5");
        assert!(read_line(&mut reader, 4).unwrap().is_none());
        assert_eq!(
            read_line(&mut Cursor::new(b"12345\n"), 4)
                .unwrap_err()
                .name(),
            "LineLimit"
        );
        assert_eq!(
            read_line(&mut Cursor::new(b"1234"), 4).unwrap_err().name(),
            "IncompleteLine"
        );
        assert_eq!(encode(&"xx", 4).unwrap(), b"\"xx\"\n");
        assert_eq!(encode(&"xxx", 4).unwrap_err().name(), "LineLimit");
    }

    #[test]
    fn connection_admission_releases_slots() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut held = Vec::new();
        for _ in 0..CONNECTIONS {
            held.push(reserve(count.clone()).unwrap());
        }
        assert!(reserve(count.clone()).is_none());
        held.pop();
        assert!(reserve(count.clone()).is_some());
    }

    fn control() -> (Arc<Control>, UnixStream) {
        let (stream, remote) = UnixStream::pair().unwrap();
        stream.set_write_timeout(Some(lh_testkit::HANG)).unwrap();
        remote.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let control = Arc::new(Control {
            stream,
            alive: AtomicBool::new(true),
            queued: AtomicUsize::new(0),
            _permit: reserve(Arc::new(AtomicUsize::new(0))).unwrap(),
        });
        (control, remote)
    }

    fn sized_down(length: usize) -> Down {
        let mut down = Down::Failed {
            tag: 0,
            error: lh_session::protocol::WireError {
                code: "X".into(),
                summary: String::new(),
                detail: None,
            },
        };
        let overhead = encode(&down, LINE_LIMIT).unwrap().len();
        let Down::Failed { error, .. } = &mut down else {
            unreachable!();
        };
        error.summary = "x".repeat(length - overhead);
        down
    }

    #[test]
    fn backlog_accepts_the_byte_boundary_then_cuts_without_waiting() {
        use std::io::Read;

        let (control, mut remote) = control();
        let (queue, replies) = channel();
        let mut down = queue_sink(&control, queue.clone());
        assert!(down.send(sized_down(BACKLOG / 2)));
        assert!(down.send(sized_down(BACKLOG / 2)));
        assert_eq!(control.queued.load(Ordering::Acquire), BACKLOG);
        assert!(!down.send(Down::Hello { version: 1 }));
        assert!(!control.alive.load(Ordering::Acquire));
        assert!(!down.send(Down::Hello { version: 1 }));
        // Even at the bound, closing is always accepted and ordered last.
        queue.send(None).unwrap();
        assert!(replies.recv().unwrap().is_some());
        assert!(replies.recv().unwrap().is_some());
        assert!(replies.recv().unwrap().is_none());
        assert_eq!(remote.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn a_maximum_line_is_accepted_on_an_empty_queue_but_one_over_closes() {
        let (control, _remote) = control();
        let (queue, replies) = channel();
        let mut down = queue_sink(&control, queue);
        assert!(down.send(sized_down(LINE_LIMIT + 1)));
        assert_eq!(control.queued.load(Ordering::Acquire), LINE_LIMIT + 1);
        assert_eq!(replies.recv().unwrap().unwrap().len(), LINE_LIMIT + 1);

        let (other, _remote) = self::control();
        let (queue, replies) = channel();
        let mut down = queue_sink(&other, queue);
        assert!(!down.send(sized_down(LINE_LIMIT + 2)));
        assert!(!other.alive.load(Ordering::Acquire));
        assert_eq!(other.queued.load(Ordering::Acquire), 0);
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn ten_thousand_small_lines_reach_a_slow_reader_in_order_and_clear_the_counter() {
        use std::io::Read;

        let (control, mut remote) = control();
        let (queue, replies) = channel();
        let mut down = queue_sink(&control, queue.clone());
        // Offer the entire burst before either transport half can run.
        for version in 0..10_000 {
            assert!(down.send(Down::Hello { version }));
        }
        assert!(control.queued.load(Ordering::Acquire) < BACKLOG);
        queue.send(None).unwrap();

        let output = control.clone();
        let writer = thread::spawn(move || {
            let mut stream = output.stream.try_clone().unwrap();
            write_replies(&mut stream, replies, &output);
            output.stop();
        });
        // One byte per read forces slow, fragmented consumption without sleeps.
        for version in 0..10_000 {
            let expected = encode(&Down::Hello { version }, LINE_LIMIT).unwrap();
            for byte in expected {
                let mut received = [0];
                remote.read_exact(&mut received).unwrap();
                assert_eq!(received[0], byte);
            }
        }
        writer.join().unwrap();
        assert_eq!(control.queued.load(Ordering::Acquire), 0);
        assert_eq!(remote.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn four_maximum_log_records_fit_a_page_line() {
        use lh_core::record::Settings;
        use lh_session::record::Record;
        let mut settings = Settings {
            name: Some(String::new()),
            profile: String::new(),
            effort: None,
            shells: None,
            off: std::collections::BTreeMap::new(),
            agent_descriptions: std::collections::BTreeMap::new(),
        };
        let overhead = serde_json::to_vec(&Record::Settings(settings.clone()))
            .unwrap()
            .len()
            + 1;
        settings.name = Some("x".repeat(RECORD_LIMIT - overhead));
        let record = Arc::new(Record::Settings(settings));
        assert_eq!(serde_json::to_vec(&record).unwrap().len() + 1, RECORD_LIMIT);
        let page = Down::Page {
            tag: u64::MAX,
            session: "a".repeat(2048),
            from: u64::MAX,
            records: vec![record],
        };
        let bytes = encode(&page, LINE_LIMIT).unwrap();
        assert!(bytes.len() <= LINE_LIMIT + 1);
    }

    #[test]
    fn open_log_keeps_at_limit_and_rotates_over_limit() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let log = state.path().join(LOG);
        let prev = state.path().join(LOG_PREVIOUS);

        // Exactly at LOG_MAX_BYTES: untouched, no rotation.
        file::create_file(&log, &vec![b'a'; LOG_MAX_BYTES as usize]).unwrap();
        let _file = open_log(&state).unwrap();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), LOG_MAX_BYTES);
        assert!(!prev.exists());

        // One byte over LOG_MAX_BYTES: rotated to daemon.log.1 and fresh daemon.log created.
        file::replace_with(&state, LOG, &[&vec![b'b'; LOG_MAX_BYTES as usize + 1]]).unwrap();
        let _file = open_log(&state).unwrap();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(&prev).unwrap().len(), LOG_MAX_BYTES + 1);
    }

    #[test]
    fn open_log_handles_rename_failure_and_symlinks_safely() {
        use std::os::unix::fs::symlink;

        // (a) When daemon.log.1 is a non-empty directory, rename fails and
        // open_log falls back to truncating daemon.log to 0.
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let log = state.path().join(LOG);
        let prev = state.path().join(LOG_PREVIOUS);
        file::create_dir(&prev).unwrap();
        file::create_file(&prev.join("blocker"), b"x").unwrap();
        file::create_file(&log, &vec![b'a'; LOG_MAX_BYTES as usize + 1]).unwrap();

        let _file = open_log(&state).unwrap();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert!(prev.is_dir());

        // (b) When daemon.log is a symlink, open_log rejects it.
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let target = dir.path().join("outside");
        file::create_file(&target, b"keep").unwrap();
        symlink(&target, state.path().join(LOG)).unwrap();
        assert!(open_log(&state).is_err());

        // (c) When daemon.log.1 is a symlink, rotation atomically replaces the
        // symlink itself without modifying its target.
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let log = state.path().join(LOG);
        let prev = state.path().join(LOG_PREVIOUS);
        let target = dir.path().join("outside");
        file::create_file(&target, b"untouched").unwrap();
        symlink(&target, &prev).unwrap();
        file::create_file(&log, &vec![b'c'; LOG_MAX_BYTES as usize + 1]).unwrap();

        let _file = open_log(&state).unwrap();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert!(
            !std::fs::symlink_metadata(&prev)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::metadata(&prev).unwrap().len(), LOG_MAX_BYTES + 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
    }

    #[test]
    fn pre_encoded_bytes_preserve_backlog_accounting() {
        let (control, _remote) = control();
        let (queue, replies) = channel();
        let mut down = queue_sink(&control, queue);

        let half: Arc<[u8]> = Arc::from(encode(&sized_down(BACKLOG / 2), LINE_LIMIT).unwrap());
        assert!(down.send_bytes(Arc::clone(&half)));
        assert!(down.send_bytes(Arc::clone(&half)));
        assert_eq!(control.queued.load(Ordering::Acquire), BACKLOG);

        let extra: Arc<[u8]> = Arc::from(encode(&Down::Hello { version: 1 }, LINE_LIMIT).unwrap());
        assert!(!down.send_bytes(extra));
        assert!(!control.alive.load(Ordering::Acquire));

        let first = replies.recv().unwrap().unwrap();
        let second = replies.recv().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &half));
        assert!(Arc::ptr_eq(&second, &half));
    }
}
