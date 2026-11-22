//! Process lifetime and stdio implementation of the wire seam.
use super::*;

/// How lh skips the rest of a line past the output limit: in pieces this
/// big, at most this many, so a runaway stream still ends.
pub(super) const DRAIN_LIMIT: usize = 64 * 1024;
pub(super) const DRAIN_PAGES: usize = 1024;
/// Bytes of a server's stderr its log keeps.
pub(super) const LOG_LIMIT: u64 = 1024 * 1024;

enum Queue {
    Sent,
    Full(Vec<u8>),
    Closed,
}
enum Lifecycle {
    Running {
        child: Child,
        writer: Option<SyncSender<Vec<u8>>>,
    },
    Exited {
        status: Option<ExitStatus>,
    },
}
pub(super) struct Stdio {
    name: String,
    noise: Vec<String>,
    state: Lifecycle,
    written: Receiver<()>,
    incoming: Receiver<Incoming>,
    logged: bool,
    pub(super) stderr_done: Option<Receiver<io::Result<()>>>,
    pub(super) stderr_error: Option<String>,
    clock: Clock,
    closing: bool,
}
impl Stdio {
    pub(super) fn start(
        name: &str,
        launch: &Launch,
        until: Until<'_>,
        clock: &Clock,
    ) -> Result<Self, Failure> {
        if let Some(stop) = stopped(clock, until) {
            return Err(stop);
        }
        let log_file = launch
            .logs
            .map(|logs| {
                logs.file(&log(name), Open::Either).map_err(|error| {
                    Failure::Failed(format!(
                        "could not open its stderr log {}: {error}",
                        log(name)
                    ))
                })
            })
            .transpose()?;
        let mut command = Command::new(launch.program);
        command
            .args(launch.args)
            .env_clear()
            .envs(launch.environment.iter().cloned())
            .stdin(ProcessStdio::piped())
            .stdout(ProcessStdio::piped())
            .stderr(match launch.logs {
                Some(_) => ProcessStdio::piped(),
                None => ProcessStdio::inherit(),
            })
            .process_group(0);
        if let Some(directory) = launch.directory {
            command.current_dir(directory);
        }
        let (sender, incoming) = mpsc::sync_channel(QUEUE);
        let (writer, lines) = mpsc::sync_channel(QUEUE);
        let (written_tx, written) = mpsc::sync_channel(1);
        // Own the child before any helper can fail. Every partial start then
        // follows the same group cleanup and reap path as an initialized one.
        let child = executor::spawn(&mut command).map_err(|error| {
            Failure::Failed(format!(
                "{} did not start: {error}",
                launch.program.display()
            ))
        })?;
        let mut server = Self {
            name: name.into(),
            noise: Vec::new(),
            state: Lifecycle::Running {
                child,
                writer: Some(writer),
            },
            written,
            incoming,
            logged: log_file.is_some(),
            stderr_done: None,
            stderr_error: None,
            clock: clock.clone(),
            closing: false,
        };
        let (stdin, stdout, stderr) = {
            let Lifecycle::Running { child, .. } = &mut server.state else {
                unreachable!("started")
            };
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        };
        let (stdin, stdout) = (stdin.expect("piped stdin"), stdout.expect("piped stdout"));
        if let (Some(log), Some(stderr)) = (log_file, stderr) {
            let (done, drained) = mpsc::channel();
            server.stderr_done = Some(drained);
            server.helper("stderr", move || {
                let _ = done.send(keep(stderr, Some(log)));
            })?;
        }
        server.helper("reader", move || read(stdout, &sender))?;
        server.helper("writer", move || write(stdin, &lines, written_tx))?;
        Ok(server)
    }
    /// Keeps the last `NOISE_LIMIT` lines that were not messages, for the
    /// next failure to name.
    fn note_noise(&mut self, why: String) {
        self.noise.push(why);
        if self.noise.len() > NOISE_LIMIT {
            self.noise.remove(0);
        }
    }
    /// Start one named I/O helper while this server already owns cleanup.
    fn helper(&self, role: &str, task: impl FnOnce() + Send + 'static) -> Result<(), Failure> {
        let failed = |error: std::io::Error| {
            Failure::Failed(format!("could not start its {role} helper: {error}"))
        };
        #[cfg(test)]
        if super::tests::helper_failure(role, self.child().expect("unreaped").id() as libc::pid_t) {
            return Err(failed(std::io::Error::other(
                "synthetic thread-start failure",
            )));
        }
        thread::Builder::new()
            .name(format!("mcp-{}-{role}", self.name))
            .spawn(task)
            .map(|_| ())
            .map_err(failed)
    }
    /// Whether its output closed; what came meanwhile is dropped, at most
    /// what the queue holds.
    fn closed(&self) -> bool {
        for _ in 0..QUEUE {
            match self.incoming.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
        false
    }
    /// Queues `line` for the writer thread; gives it back if the queue is
    /// full. A closed stdin is not a send: the line never left.
    fn queue(&self, line: Vec<u8>) -> Queue {
        let Lifecycle::Running {
            writer: Some(writer),
            ..
        } = &self.state
        else {
            return Queue::Closed;
        };
        match writer.try_send(line) {
            Ok(()) => Queue::Sent,
            Err(TrySendError::Full(line)) => Queue::Full(line),
            Err(TrySendError::Disconnected(_)) => Queue::Closed,
        }
    }
    /// Stops a server that broke or exited; why, with how it exited and
    /// where its stderr is.
    pub(super) fn died(&mut self, why: &str) -> Failure {
        let exit = self.stop().map_or(String::new(), |exit| match exit.code() {
            Some(code) => format!(" (exit {code})"),
            None => " (killed)".into(),
        });
        let noise = match self.noise.pop() {
            Some(noise) if !why.contains(noise.as_str()) => format!("; it also sent {noise}"),
            _ => String::new(),
        };
        self.noise.clear();
        let capture = self
            .stderr_error
            .as_ref()
            .map(|error| format!("; stderr capture failed: {error}"))
            .unwrap_or_default();
        Failure::Failed(match self.logged {
            true => format!(
                "{why}{exit}{noise}{capture}; its stderr is in {} in the session directory",
                log(&self.name)
            ),
            false => format!("{why}{exit}{noise}"),
        })
    }
    /// A cleanup guard, shared across the stopped batch, not a protocol deadline.
    pub(super) fn drain_stderr(&mut self, clock: &Clock, deadline: Instant) {
        let Some(done) = self.stderr_done.take() else {
            return;
        };
        let result = done.recv_timeout(deadline.saturating_duration_since(clock.now()));
        self.stderr_error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(RecvTimeoutError::Timeout) => {
                Some("did not drain before the cleanup deadline".into())
            }
            Err(RecvTimeoutError::Disconnected) => Some("its capture helper stopped".into()),
        };
    }
    /// Complete this wire's cleanup; a shared owner already gave closed wires their grace.
    pub(super) fn stop(&mut self) -> Option<ExitStatus> {
        let Some(child) = self.child() else {
            return self.exit();
        };
        let pid = child.id() as libc::pid_t;
        if !self.closing {
            self.close();
            let grace = self.clock.now() + GRACE;
            while !self.closed() && self.clock.now() < grace {
                let _ = self
                    .clock
                    .sleep(&Flag::new(false), Duration::from_millis(5));
            }
        }
        // SAFETY: the unreaped leader still reserves its original process group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let mut child = self.take_child().expect("unreaped");
        // The exact leader may have left its original group.
        let _ = child.kill();
        self.state = Lifecycle::Exited {
            status: child.wait().ok(),
        };
        let cleanup = Clock::default();
        self.drain_stderr(&cleanup, cleanup.now() + GRACE);
        self.exit()
    }
    #[cfg(test)]
    pub(super) fn alive(&self) -> bool {
        matches!(self.state, Lifecycle::Running { .. })
    }
    pub(super) fn close_stdin(&mut self) {
        if let Lifecycle::Running { writer, .. } = &mut self.state {
            *writer = None;
        }
    }
    pub(super) fn child(&self) -> Option<&Child> {
        match &self.state {
            Lifecycle::Running { child, .. } => Some(child),
            Lifecycle::Exited { .. } => None,
        }
    }
    pub(super) fn exit(&self) -> Option<ExitStatus> {
        match &self.state {
            Lifecycle::Running { .. } => None,
            Lifecycle::Exited { status } => *status,
        }
    }
    pub(super) fn take_child(&mut self) -> Option<Child> {
        let old = std::mem::replace(&mut self.state, Lifecycle::Exited { status: None });
        match old {
            Lifecycle::Running { child, .. } => Some(child),
            Lifecycle::Exited { .. } => None,
        }
    }
}
impl Drop for Stdio {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Transport for Stdio {
    fn send(&mut self, message: &[u8], until: Until<'_>) -> Result<(), Failure> {
        let mut bytes = message.to_vec();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        loop {
            if self.written.try_recv() == Err(TryRecvError::Disconnected) {
                return Err(self.died("it stopped reading its input"));
            }
            match self.queue(bytes) {
                Queue::Sent => return Ok(()),
                Queue::Closed => return Err(self.died("it stopped reading its input")),
                Queue::Full(unsent) => bytes = unsent,
            }
            if let Some(stop) = stopped(&self.clock, until) {
                return Err(stop);
            }
            let _ = self.written.recv_timeout(Duration::from_millis(5));
        }
    }

    fn receive(&mut self, until: Until<'_>) -> Result<Vec<u8>, Failure> {
        loop {
            if !self.closing && self.written.try_recv() == Err(TryRecvError::Disconnected) {
                return Err(self.died("it stopped reading its input"));
            }
            if !self.closing
                && until.0 <= self.clock.now()
                && self.child().is_some_and(|child| {
                    executor::exited(child.id() as libc::pid_t).unwrap_or(false)
                })
            {
                return Err(self.died("it exited before it answered"));
            }
            let wait = if until.0 <= self.clock.now() {
                Duration::ZERO
            } else {
                Duration::from_millis(5)
            };
            match self.incoming.recv_timeout(wait) {
                Ok(Incoming::Messages { bytes, .. }) => {
                    self.noise.clear();
                    return Ok(bytes);
                }
                Ok(Incoming::Noise(why)) => self.note_noise(why),
                Ok(Incoming::Oversized { bytes }) => return Err(Failure::Oversized(bytes)),
                Ok(Incoming::Broken(why)) => return Err(self.died(&why)),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.died("it exited before it answered"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if let Some(stop) = stopped(&self.clock, until) {
                return Err(stop);
            }
        }
    }

    /// Begin shutdown without waiting, so every wire in a batch gets TERM first.
    /// Draining and Drop complete cleanup under the shared owner's grace period.
    fn close(&mut self) {
        self.closing = true;
        self.close_stdin();
        if let Some(child) = self.child() {
            let pid = child.id() as libc::pid_t;
            // SAFETY: the unreaped child reserves its original process group.
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
                libc::kill(-pid, libc::SIGCONT);
            }
        }
    }
}

#[cfg(test)]
pub(super) struct Tracked(pub(super) Arc<Mutex<Stdio>>);
#[cfg(test)]
impl Transport for Tracked {
    fn send(&mut self, message: &[u8], until: Until<'_>) -> Result<(), Failure> {
        self.0.lock().unwrap().send(message, until)
    }
    fn receive(&mut self, until: Until<'_>) -> Result<Vec<u8>, Failure> {
        self.0.lock().unwrap().receive(until)
    }
    fn close(&mut self) {
        self.0.lock().unwrap().close();
    }
}
#[cfg(test)]
impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.lock().unwrap().stop();
    }
}

impl Server {
    pub(super) fn start(
        name: &str,
        launch: &Launch,
        until: Until<'_>,
        clock: &Clock,
    ) -> Result<Self, Failure> {
        let wire = stdio::Stdio::start(name, launch, until, clock)?;
        #[cfg(test)]
        let wire = Arc::new(Mutex::new(wire));
        #[cfg(test)]
        let mut server = Self::new(
            Box::new(stdio::Tracked(wire.clone())),
            launch.settings(),
            clock,
        );
        #[cfg(not(test))]
        let mut server = Self::new(Box::new(wire), launch.settings(), clock);
        #[cfg(test)]
        {
            server.stdio = Some(wire);
        }
        server.initialize(until)?;
        Ok(server)
    }
}

/// What the reader thread passes on.
pub(super) enum Incoming {
    /// The messages of one line: one, or a batch of them.
    Messages { bytes: Vec<u8> },
    /// A line that is not a JSON-RPC message: noted, skipped.
    Noise(String),
    /// A line past the output limit: its first `OUTPUT_LIMIT` bytes, the
    /// rest of the line skipped; RPC correlates the prefix's id above the seam.
    Oversized { bytes: Vec<u8> },
    /// The server broke the protocol, or its output stopped being readable;
    /// in words. Nothing follows.
    Broken(String),
}

pub(super) fn read(stdout: impl Read, sender: &SyncSender<Incoming>) {
    let mut reader = BufReader::new(stdout);
    let mut noise = 0usize;
    loop {
        let line = match file::line(&mut reader, OUTPUT_LIMIT + 1) {
            Ok(line) => line,
            // A failed read is not an exit: the caller must report what went
            // wrong, not "it exited before it answered".
            Err(error) => {
                let why = format!("reading its output failed: {error}");
                let _ = sender.send(Incoming::Broken(why));
                return;
            }
        };
        if line.is_empty() {
            return;
        }
        let message = line.strip_suffix(b"\n").unwrap_or(&line);
        if message.len() > OUTPUT_LIMIT {
            let most = OUTPUT_LIMIT / (1024 * 1024);
            let prefix = message[..OUTPUT_LIMIT].to_vec();
            // The rest of the line is skipped, so the next one still reads.
            let why = match drain(&mut reader) {
                Some(true) => None,
                Some(false) => Some(format!(
                    "it sent a message past {most} MiB that never ended"
                )),
                None => Some(format!(
                    "it sent a message past {most} MiB that did not end in {} MiB",
                    DRAIN_LIMIT * DRAIN_PAGES / (1024 * 1024)
                )),
            };
            if let Some(why) = why {
                let _ = sender.send(Incoming::Broken(why));
                return;
            }
            if sender.send(Incoming::Oversized { bytes: prefix }).is_err() {
                return;
            }
            continue;
        }
        if message.trim_ascii().is_empty() {
            continue;
        }
        let object = |value| match value {
            Value::Object(message) => Some(message),
            _ => None,
        };
        let parsed = match serde_json::from_slice(message) {
            Ok(Value::Array(batch)) if !batch.is_empty() => (batch.into_iter())
                .map(object)
                .collect::<Option<_>>()
                .map(|messages| (messages, true)),
            Ok(value) => object(value).map(|message| (vec![message], false)),
            Err(_) => None,
        };
        match parsed {
            Some(_) => {
                noise = 0;
                if sender
                    .send(Incoming::Messages {
                        bytes: message.to_vec(),
                    })
                    .is_err()
                {
                    return;
                }
            }
            None => {
                // A banner or a stray print is not a broken stream: skip it,
                // up to a limit, then say the stream is broken.
                noise += 1;
                let why = "a line that is not a JSON-RPC message";
                if noise > NOISE_LIMIT {
                    let _ =
                        sender.send(Incoming::Broken(format!("it sent {why}, {noise} in a row")));
                    return;
                }
                if sender.send(Incoming::Noise(why.into())).is_err() {
                    return;
                }
            }
        }
    }
}
fn drain(reader: &mut impl BufRead) -> Option<bool> {
    for _ in 0..DRAIN_PAGES {
        let rest = file::line(reader, DRAIN_LIMIT).ok()?;
        if rest.is_empty() {
            return Some(false);
        }
        if rest.last() == Some(&b'\n') {
            return Some(true);
        }
    }
    None
}
/// Writes each line to the server's stdin, until it stops reading or lh
/// closes it.
pub(super) fn write(mut stdin: ChildStdin, lines: &Receiver<Vec<u8>>, _written: SyncSender<()>) {
    for line in lines {
        if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
            return;
        }
    }
}
/// Copies the server's stderr to the end of its log, which stays under
/// `LOG_LIMIT` bytes: a full log starts over, so it always ends with the
/// newest stderr, the reason for the latest exit. Without a log, stderr is
/// read and dropped, so the server never blocks.
pub(super) fn keep(mut stderr: impl Read, log: Option<File>) -> io::Result<()> {
    let mut failure = None;
    let mut log = log.and_then(|mut log| match log.seek(SeekFrom::End(0)) {
        Ok(size) => Some((log, size)),
        Err(error) => {
            failure = Some(error);
            None
        }
    });
    let mut bytes = [0u8; 8192];
    loop {
        let count = match stderr.read(&mut bytes) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        let Some((file, size)) = &mut log else {
            continue;
        };
        let written = (|| {
            if *size + count as u64 > LOG_LIMIT {
                *size = 0;
                file.set_len(0)?;
                file.rewind()?;
            }
            file.write_all(&bytes[..count])?;
            *size += count as u64;
            io::Result::Ok(())
        })();
        if let Err(error) = written {
            failure = Some(error);
            log = None;
        }
    }
    if let Some((file, _)) = log {
        file::sync(&file)?;
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
