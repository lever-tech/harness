//! A child that is the owner's socket on stdin and stdout: `lh pipe` here, or
//! whatever command reaches one elsewhere.
//!
//! No message is read here. Two threads move lines, and the window is woken
//! when one came; both queues are bounded, and a full one ends the link, which
//! a new one replaces.
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
    time::Duration,
};

use lh_client::protocol::{LINE_LIMIT, Up};

use super::{DOWN_MOST, Down, UP_MOST, Upload, Wake};

/// The bytes kept of what the child says went wrong.
const SAID_MOST: u64 = 4 * 1024;

/// How long leaving waits for what was said to go.
const LEAVING: Duration = Duration::from_millis(500);

/// How the owner is reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// `lh pipe`, of this binary.
    Here(PathBuf),
    /// A shell command that joins this end to an owner, as `lh --host` takes.
    Through(String),
}

impl Launch {
    fn command(&self) -> Command {
        match self {
            Self::Here(lh) => {
                let mut command = Command::new(lh);
                command.arg("pipe");
                command
            }
            Self::Through(line) => {
                let mut command = Command::new("sh");
                command.args(["-c", line]);
                command
            }
        }
    }
}

/// One connection. Dropping it closes the child's stdin, which is how it is
/// told to leave: what was already sent still goes.
pub struct Link {
    up: SyncSender<String>,
    down: Receiver<Down>,
    /// Closed once the last line went.
    sent: Receiver<()>,
}

impl Link {
    pub fn open(launch: &Launch, wake: Wake) -> Result<Self, String> {
        Self::spawn(launch, wake).map_err(|error| match launch {
            Launch::Here(lh) => format!("{} did not start: {error}", lh.display()),
            Launch::Through(_) => error.to_string(),
        })
    }

    fn spawn(launch: &Launch, wake: Wake) -> io::Result<Self> {
        let mut child = launch
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;

        let (up, lines) = mpsc::sync_channel(UP_MOST);
        let (said, down) = mpsc::sync_channel(DOWN_MOST);
        let (sending, sent) = mpsc::sync_channel(0);

        thread::Builder::new()
            .name("link-up".into())
            .spawn(move || {
                write(stdin, &lines);
                drop(sending);
            })?;
        thread::Builder::new()
            .name("link-down".into())
            .spawn(move || read(child, &said, &wake))?;

        Ok(Self { up, down, sent })
    }

    /// Sends one line. `false` is a link that takes no more.
    pub fn send(&self, line: String) -> bool {
        self.up.try_send(line).is_ok()
    }

    /// Sends one file, or says why it is not one that goes.
    pub fn upload(&self, upload: Upload) -> Result<(), String> {
        let bytes = upload
            .file
            .read_bytes()
            .map_err(|error| error.to_string())?;
        let line = serde_json::to_string(&Up::Upload {
            tag: upload.tag,
            session: upload.session,
            name: upload.file.name().to_owned(),
            data: lh_core::base64::standard(&bytes),
        })
        .map_err(|error| error.to_string())?;

        match self.send(line) {
            true => Ok(()),
            false => Err("the link is full".into()),
        }
    }

    /// Whether the link still is one after the window was away: the reader
    /// says so itself.
    pub fn check(&self) {}

    /// Takes no more, and waits a moment for what was said to go: a process
    /// that ends takes its threads with it.
    pub fn finish(self) {
        self.finish_within(LEAVING);
    }

    fn finish_within(self, most: Duration) {
        let Self { up, down, sent } = self;
        drop((up, down));
        let _ = sent.recv_timeout(most);
    }

    /// The next thing that came, if one did.
    pub fn next(&self) -> Option<Down> {
        match self.down.try_recv() {
            Ok(down) => Some(down),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Down::Gone(String::new())),
        }
    }
}

fn write(mut stdin: ChildStdin, lines: &Receiver<String>) {
    while let Ok(line) = lines.recv() {
        let sent = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush());

        if sent.is_err() {
            return;
        }
    }
}

fn read(mut child: Child, said: &SyncSender<Down>, wake: &Wake) {
    // What the child complains of, read beside its lines so that neither pipe
    // fills while the other is waited on.
    let complaint = child.stderr.take().and_then(|stderr| {
        thread::Builder::new()
            .name("link-said".into())
            .spawn(move || complaint(stderr))
            .ok()
    });

    let ended = child
        .stdout
        .take()
        .map_or(Ok(()), |stdout| lines(BufReader::new(stdout), said, wake));

    let _ = child.kill();
    let _ = child.wait();

    let why = complaint
        .and_then(|thread| thread.join().ok())
        .unwrap_or_default();
    let why = match (why.is_empty(), ended) {
        (true, Err(error)) => error.to_string(),
        _ => why,
    };

    let _ = said.send(Down::Gone(why));
    wake();
}

/// Reads whole lines until the end of `from`, whether or not they are read. A
/// line longer than the owner may write is an error, not a buffer.
fn lines(mut from: impl BufRead, said: &SyncSender<Down>, wake: &Wake) -> io::Result<()> {
    loop {
        let mut line = Vec::new();
        let most = LINE_LIMIT as u64 + 1;
        let count = from.by_ref().take(most).read_until(b'\n', &mut line)?;

        if count == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            return Err(io::Error::other("the owner's last line was cut"));
        }

        line.pop();
        if said.send(Down::Line(line)).is_err() {
            // The window left. The child is still sending what it was given,
            // and ends once its stdin does: its words go nowhere until then.
            return io::copy(&mut from, &mut io::sink()).map(drop);
        }
        wake();
    }
}

/// The last line of what `from` says, of its first bytes; the rest is read and
/// dropped, so that the child never waits on it.
fn complaint(mut from: impl Read) -> String {
    let mut bytes = Vec::new();
    let _ = from.by_ref().take(SAID_MOST).read_to_end(&mut bytes);
    let _ = io::copy(&mut from, &mut io::sink());

    String::from_utf8_lossy(&bytes)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn quiet() -> Wake {
        Arc::new(|| {})
    }

    fn all(link: &Link) -> Vec<Down> {
        let mut came = Vec::new();

        loop {
            let down = link.down.recv().expect("a link says when it is gone");
            let gone = matches!(down, Down::Gone(_));
            came.push(down);
            if gone {
                return came;
            }
        }
    }

    #[test]
    fn a_line_goes_up_and_comes_down_whole() {
        let link = Link::open(&Launch::Through("head -n 1".into()), quiet()).expect("a shell");

        assert!(link.send("{\"type\":\"hello\"}".into()));
        assert_eq!(
            all(&link),
            [
                Down::Line(b"{\"type\":\"hello\"}".to_vec()),
                Down::Gone(String::new())
            ]
        );
    }

    #[test]
    fn a_command_that_fails_says_why() {
        let launch = Launch::Through("echo no route >&2; exit 1".into());
        let link = Link::open(&launch, quiet()).expect("a shell");

        assert_eq!(all(&link), [Down::Gone("no route".into())]);
    }

    #[test]
    fn what_was_said_is_gone_when_the_link_is_finished() {
        let file = std::env::temp_dir().join(format!("lh-link-{}", std::process::id()));
        let (tell, woken) = mpsc::channel();
        let wake: Wake = Arc::new(move || {
            let _ = tell.send(());
        });
        // It answers before it has read it all, and nobody reads the answer.
        let line = format!("echo early; exec tee '{}'", file.display());
        let link = Link::open(&Launch::Through(line), wake).expect("a shell");

        assert!(link.send("last words".into()));
        link.finish_within(Duration::from_secs(30));

        // The reader lets go of its wake once the child is gone.
        while woken.recv().is_ok() {}
        let said = std::fs::read_to_string(&file);
        let _ = std::fs::remove_file(&file);
        assert_eq!(said.expect("a file"), "last words\n");
    }

    #[test]
    fn a_line_past_the_limit_ends_the_link() {
        let (said, down) = mpsc::sync_channel(4);
        let long = vec![b'x'; LINE_LIMIT + 2];

        assert!(lines(&long[..], &said, &quiet()).is_err());
        assert!(down.try_recv().is_err());
    }

    #[test]
    fn a_full_queue_refuses_rather_than_waits() {
        // Nothing reads the child's stdin, so the pipe fills and then the queue.
        let link = Link::open(&Launch::Through("exec sleep 30".into()), quiet()).expect("a shell");
        let line = "x".repeat(64 * 1024);
        let taken = (0..UP_MOST * 2)
            .take_while(|_| link.send(line.clone()))
            .count();

        assert!(taken < UP_MOST * 2);
    }
}
