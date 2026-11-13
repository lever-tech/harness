//! Local Up/Down: private Unix sockets, newline JSON, one bounded writer
//! queue per client. Socket threads, never registry/actor threads, do I/O.
use crate::{
    actor::Sink,
    connection::Connection,
    log::RECORD_LIMIT,
    registry::Post,
    transport::{encode, read_line},
};
use lh_core::error::{Error, Result};
use lh_host::{file::Directory, socket as host};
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
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const NAME: &str = "daemon.sock";
/// JSON bytes, not counting the newline. Four maximum log lines plus an
/// envelope fit without encoding records as strings and escaping them twice.
pub const LINE_LIMIT: usize = crate::transport::LINE_LIMIT;
pub const WRITER_QUEUE: usize = 4;
pub const CONNECTIONS: usize = 16;
const WRITE_WAIT: Duration = Duration::from_secs(5);

pub struct Server {
    bound: Option<host::PrivateSocket>,
    _gate: std::fs::File,
    lock_identity: (u64, u64),
    path: PathBuf,
    active: Arc<AtomicUsize>,
}

impl Server {
    /// Creates a 0700 directory if absent; unsafe existing paths are refused.
    /// Binding/ownership/stale cleanup and peer checks reuse host's leaves.
    pub fn bind(path: &Path) -> Result<Self> {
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
        if !lh_host::file::lock(&gate)? {
            return Err(Error::new("SocketInUse"));
        }
        let bound = host::PrivateSocket::bind(directory, NAME, ".daemon.lock")?;
        let lock = std::fs::symlink_metadata(path.join(".daemon.lock"))?;
        let lock_identity = (lock.dev(), lock.ino());
        Ok(Self {
            bound: Some(bound),
            _gate: gate,
            lock_identity,
            path: path.join(NAME),
            active: Arc::new(AtomicUsize::new(0)),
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

    /// Stops accepting while retaining the directory lock through actor shutdown.
    pub fn stop_accepting(&mut self) {
        drop(self.bound.take());
    }

    /// The listener's caller accepts; each Peer owns two transport threads.
    /// Keep it until shutdown, or drop it to join both. No subscription thread.
    pub fn accept(&self, registry: std::sync::mpsc::Sender<Post>) -> Result<Peer> {
        let (stream, _) = self
            .bound
            .as_ref()
            .expect("bound listener")
            .listener
            .accept()?;
        host::peer(&stream)?;
        let permit =
            reserve(self.active.clone()).ok_or_else(|| Error::new("ConnectionCapacity"))?;
        Peer::start(stream, registry, permit)
    }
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
    queue: SyncSender<Option<Down>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl Peer {
    fn start(
        stream: UnixStream,
        registry: std::sync::mpsc::Sender<Post>,
        permit: Permit,
    ) -> Result<Self> {
        stream.set_write_timeout(Some(WRITE_WAIT))?;
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let control = Arc::new(Control {
            stream,
            alive: AtomicBool::new(true),
            _permit: permit,
        });
        let (queue, replies) = sync_channel(WRITER_QUEUE);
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
                    let mut connection = Connection::new(registry, down);
                    while let Ok(Some(line)) = read_line(&mut reader, RECORD_LIMIT) {
                        let Ok(up) = serde_json::from_slice::<Up>(&line) else {
                            break;
                        };
                        connection.take(up);
                        if connection.is_closed() {
                            break;
                        }
                    }
                    drop(connection);
                    // Queue the close after any Hello/refusal already accepted. A full
                    // writer is too far behind and must not hold up this reader either.
                    if queue.try_send(None).is_err() {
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
        let _ = self.queue.try_send(None);
        for thread in [&mut self.reader, &mut self.writer] {
            if let Some(thread) = thread.take() {
                let _ = thread.join();
            }
        }
    }
}

fn queue_sink(control: &Arc<Control>, delivery: SyncSender<Option<Down>>) -> Sink<Down> {
    let weak = Arc::downgrade(control);
    Sink::new(move |down| {
        let Some(control) = weak.upgrade() else {
            return false;
        };
        if !control.alive.load(Ordering::Acquire) {
            return false;
        }
        if delivery.try_send(Some(down)).is_err() {
            control.stop();
            return false;
        }
        true
    })
}

fn write_replies(writer: &mut impl Write, replies: Receiver<Option<Down>>, control: &Control) {
    while let Ok(Some(down)) = replies.recv() {
        if !control.alive.load(Ordering::Acquire) {
            break;
        }
        let Ok(line) = encode(&down, LINE_LIMIT) else {
            break;
        };
        if writer.write_all(&line).is_err() {
            break;
        }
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

    #[test]
    fn a_full_writer_drops_the_peer_instead_of_waiting() {
        let (stream, mut remote) = UnixStream::pair().unwrap();
        let control = Arc::new(Control {
            stream,
            alive: AtomicBool::new(true),
            _permit: reserve(Arc::new(AtomicUsize::new(0))).unwrap(),
        });
        let (queue, replies) = sync_channel(WRITER_QUEUE);
        let mut down = queue_sink(&control, queue);
        for _ in 0..WRITER_QUEUE {
            assert!(down.send(Down::Hello { version: 1 }));
        }
        assert!(!down.send(Down::Hello { version: 1 }));
        assert!(!control.alive.load(Ordering::Acquire));
        assert_eq!(replies.try_iter().count(), WRITER_QUEUE);
        assert!(!down.send(Down::Hello { version: 1 }));
        use std::io::Read;
        let mut byte = [0];
        assert_eq!(remote.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn four_maximum_log_records_fit_a_page_line() {
        use lh_core::record::Settings;
        use lh_session::record::Record;
        let mut settings = Settings {
            name: Some(String::new()),
            profile: String::new(),
            effort: None,
            shell: None,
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
            records: vec![record; crate::transport::PAGE_RECORDS],
        };
        let bytes = encode(&page, LINE_LIMIT).unwrap();
        assert!(bytes.len() <= LINE_LIMIT + 1);
    }
}
