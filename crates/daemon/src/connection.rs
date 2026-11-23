//! One client's protocol, independent of the way its bytes travel. Every
//! reply is a callback; taking an Up never waits for a session or a thread.
use crate::{
    actor::{Broadcast, Mail, Sink, Taken},
    journal::Journal,
    registry::{PARENT, Post},
};
use lh_core::{
    argv::LAUNCHER_LIMIT,
    error::{Error, Result},
    record::InputOrigin,
};
use lh_session::{
    machine::{Input, settings::SettingsChange},
    protocol::{Down, Event, Greeting, Launch, Up, VERSION},
    record::Record,
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::Sender,
    },
};

/// Active subscriptions per connection. A replaced or left sink is dead.
pub const SUBSCRIPTIONS: usize = 64;
/// A page of four maximum-size log records fits the local transport line.
pub const PAGE_RECORDS: usize = crate::transport::PAGE_RECORDS;

/// Where a connection's outgoing `Down` frames go: either a socket queue that
/// accepts pre-encoded `Arc<[u8]>` wire frames directly, or an in-process sink.
type DownFn = Box<dyn FnMut(Down) -> bool + Send>;
type BytesFn = Box<dyn FnMut(Arc<[u8]>) -> bool + Send>;

pub struct DownSink {
    send_down: DownFn,
    send_bytes: Option<BytesFn>,
}

impl DownSink {
    pub fn with_bytes(
        send_down: impl FnMut(Down) -> bool + Send + 'static,
        send_bytes: impl FnMut(Arc<[u8]>) -> bool + Send + 'static,
    ) -> Self {
        Self {
            send_down: Box::new(send_down),
            send_bytes: Some(Box::new(send_bytes)),
        }
    }

    pub fn send(&mut self, down: Down) -> bool {
        (self.send_down)(down)
    }

    pub fn send_bytes(&mut self, bytes: Arc<[u8]>) -> bool {
        match &mut self.send_bytes {
            Some(send) => send(bytes),
            None => false,
        }
    }
}

impl From<Sink<Down>> for DownSink {
    fn from(mut sink: Sink<Down>) -> Self {
        Self {
            send_down: Box::new(move |down| sink.send(down)),
            send_bytes: None,
        }
    }
}

impl From<Sender<Down>> for DownSink {
    fn from(sender: Sender<Down>) -> Self {
        Sink::from(sender).into()
    }
}

impl From<std::sync::mpsc::SyncSender<Down>> for DownSink {
    fn from(sender: std::sync::mpsc::SyncSender<Down>) -> Self {
        Sink::from(sender).into()
    }
}

struct Output {
    down: Mutex<DownSink>,
    alive: AtomicBool,
    house: Arc<House>,
    /// Who is at the other end, once it said so.
    client: OnceLock<String>,
}

impl Output {
    fn send(&self, down: Down) -> bool {
        let Ok(mut sink) = self.down.lock() else {
            self.close();
            return false;
        };
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Some(client) = self.client.get() {
            self.house.journal.told(client, &down);
        }
        if !sink.send(down) {
            self.close();
            return false;
        }
        true
    }

    fn send_encoded(&self, down: &Down, bytes: Option<&Arc<[u8]>>) -> bool {
        let Ok(mut sink) = self.down.lock() else {
            self.close();
            return false;
        };
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Some(client) = self.client.get() {
            self.house.journal.told(client, down);
        }
        let sent = match (bytes, sink.send_bytes.as_mut()) {
            (Some(bytes), Some(send_bytes)) => send_bytes(Arc::clone(bytes)),
            _ => sink.send(down.clone()),
        };
        if !sent {
            self.close();
            return false;
        }
        true
    }

    fn send_event(&self, session: &str, event: &Event, bytes: Option<&Arc<[u8]>>) -> bool {
        let Ok(mut sink) = self.down.lock() else {
            self.close();
            return false;
        };
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Some(client) = self.client.get()
            && matches!(event, Event::Refused { .. } | Event::Fault(_))
        {
            self.house.journal.told(
                client,
                &Down::Event {
                    session: session.to_owned(),
                    event: event.clone(),
                },
            );
        }
        let sent = match (bytes, sink.send_bytes.as_mut()) {
            (Some(bytes), Some(send_bytes)) => send_bytes(Arc::clone(bytes)),
            _ => sink.send(Down::Event {
                session: session.to_owned(),
                event: event.clone(),
            }),
        };
        if !sent {
            self.close();
            return false;
        }
        true
    }

    fn close(&self) {
        self.alive.store(false, Ordering::Release);
    }
}

type GreetingReply = Box<dyn FnOnce(bool) -> bool + Send>;

#[derive(Default)]
enum YieldState {
    #[default]
    Open,
    Pending(Vec<GreetingReply>),
    Leaving,
}

/// Resolves an in-flight `Post::Yield` once, closing all waiting connections if
/// the registry exits before answering.
struct Yielding {
    house: Arc<House>,
    finish: Option<GreetingReply>,
}

impl Yielding {
    fn resolve(&mut self, leaves: bool) -> bool {
        let Some(finish) = self.finish.take() else {
            return false;
        };
        let waiters = {
            let mut state = lh_core::lock(&self.house.yield_state);
            let next = if leaves {
                YieldState::Leaving
            } else {
                YieldState::Open
            };
            match std::mem::replace(&mut *state, next) {
                YieldState::Pending(waiters) => waiters,
                _ => Vec::new(),
            }
        };
        let greeted = finish(leaves);
        for waiter in waiters {
            waiter(leaves);
        }
        greeted
    }
}

impl Drop for Yielding {
    fn drop(&mut self) {
        self.resolve(true);
    }
}

/// What the connections to one owner have in common.
#[derive(Default)]
pub struct House {
    /// Which lh the owner is, as a client that starts one says it in its
    /// `Hello`. Empty is an owner that leaves for nobody.
    build: String,
    /// The clients it has greeted and serves.
    clients: AtomicUsize,
    /// Serializes greeting decisions and queues arrivals while a `Yield` is in
    /// flight.
    yield_state: Mutex<YieldState>,
    /// What they asked to be done.
    journal: Journal,
}

impl House {
    pub fn new(build: String, journal: Journal) -> Arc<Self> {
        Arc::new(Self {
            build,
            clients: AtomicUsize::new(0),
            yield_state: Mutex::new(YieldState::Open),
            journal,
        })
    }
}

pub struct Connection {
    registry: Sender<Post>,
    house: Arc<House>,
    output: Arc<Output>,
    attended: bool,
    greeted: bool,
    counted: bool,
    watching: Arc<AtomicBool>,
    subscriptions: BTreeMap<String, Arc<AtomicBool>>,
}

impl Connection {
    /// `down` must return at once, refusing when its bounded queue is full.
    pub fn new(registry: Sender<Post>, house: Arc<House>, down: DownSink) -> Self {
        Self {
            registry,
            output: Arc::new(Output {
                down: Mutex::new(down),
                alive: AtomicBool::new(true),
                house: house.clone(),
                client: OnceLock::new(),
            }),
            house,
            attended: false,
            greeted: false,
            counted: false,
            watching: Arc::new(AtomicBool::new(false)),
            subscriptions: BTreeMap::new(),
        }
    }

    pub fn is_closed(&self) -> bool {
        !self.output.alive.load(Ordering::Acquire)
    }

    /// Takes one line as it came. A first line that is a `Hello` of
    /// another version is answered with this one; any other line that is
    /// not a message closes the connection, and `fault` keeps why.
    pub fn read(&mut self, line: &[u8]) {
        if let Ok(up) = serde_json::from_slice(line) {
            if let Some(client) = self.output.client.get() {
                self.house.journal.took(client, &up, line);
            }
            return self.take(up);
        }

        match Greeting::read(line) {
            Some(other) if !self.greeted && other.version != VERSION => {
                self.greet(&other.build, false);
            }
            _ => self.fault(Error::new("InvalidMessage")),
        }
    }

    /// Closes on a line the protocol does not allow, and keeps why: nothing
    /// is sent back, so the journal is the only place the reason survives.
    pub fn fault(&mut self, error: Error) {
        let client = self.output.client.get().map(String::as_str);
        self.house.journal.fault(client, &error);
        self.output.close();
    }

    /// Answers a first message, and closes after the answer when this
    /// client is not one to `serve`.
    ///
    /// A client that would start another lh as the owner is asking for that
    /// one. If nobody else is here the registry decides: with no turn
    /// running the owner leaves, which closes every connection unanswered,
    /// and the client starts its own.
    fn greet(&mut self, build: &str, serve: bool) {
        self.greeted = true;
        let output = self.output.clone();
        let stay = move |leaves: bool| {
            if leaves {
                output.close();
                return false;
            }

            let greeted = output.send(Down::Hello { version: VERSION });
            if !serve {
                output.close();
            }
            greeted
        };

        let wanted = build.is_empty() || build == self.house.build;
        let mut state = lh_core::lock(&self.house.yield_state);

        match &mut *state {
            YieldState::Leaving => {
                drop(state);
                stay(true);
            }
            YieldState::Pending(waiters) => {
                if serve {
                    self.house.clients.fetch_add(1, Ordering::AcqRel);
                    self.counted = true;
                }
                waiters.push(Box::new(stay));
            }
            YieldState::Open => {
                let alone = self.house.clients.load(Ordering::Acquire) == 0;

                if serve {
                    self.house.clients.fetch_add(1, Ordering::AcqRel);
                    self.counted = true;
                }

                if wanted || self.house.build.is_empty() || !alone {
                    drop(state);
                    stay(false);
                } else {
                    *state = YieldState::Pending(Vec::new());
                    drop(state);

                    let mut yielding = Yielding {
                        house: self.house.clone(),
                        finish: Some(Box::new(stay)),
                    };
                    self.post(Post::Yield(Sink::new(move |leaves| {
                        yielding.resolve(leaves)
                    })));
                }
            }
        }
    }

    pub fn take(&mut self, up: Up) {
        if self.is_closed() {
            return;
        }
        let Some(client) = self.output.client.get().cloned() else {
            if self.greeted {
                return self.fault(Error::new(match up {
                    Up::Hello { .. } => "UnexpectedHello",
                    _ => "MissingHello",
                }));
            }
            return self.hello(up);
        };
        let attended = self.attended;

        match up {
            Up::Hello { .. } => self.fault(Error::new("UnexpectedHello")),
            Up::Watch => self.watch(),
            Up::Subscribe { session } => self.subscribe(session),
            Up::Leave { session } => {
                if let Some(active) = self.subscriptions.remove(&session) {
                    active.store(false, Ordering::Release);
                }
            }
            Up::Seen { session, seq } => self.post(Post::Seen { id: session, seq }),

            // The journal has it already, and nothing else is to be done.
            Up::Did { .. } => {}
            Up::Recall => {
                let prompts = self.house.journal.prompts();

                self.output.send(Down::Recall { prompts });
            }

            Up::Archive { tag, session } => self.archive(tag, session, false),
            Up::Delete { tag, session } => self.delete(tag, session),
            Up::Restore { tag, session } => self.archive(tag, session, true),
            Up::Fork { tag, session } => self.post(Post::Fork {
                id: session,
                reply: self.answer(tag, move |session| Down::Created { tag, session }),
            }),
            Up::Create {
                tag,
                profile,
                directory,
                shells,
                auto,
            } => self.post(Post::Create {
                id: None,
                tree: Some((auto, attended)),
                profile,
                directory: Some(directory.into()),
                shells,
                reply: self.answer(tag, move |session| Down::Created { tag, session }),
            }),
            Up::Profiles { tag } => {
                let reply = self.answer(tag, move |profiles| Down::Profiles { tag, profiles });

                self.post(Post::Profiles(reply));
            }
            Up::Loadable { tag, profile } => {
                let reply = self.answer(tag, move |files| Down::Loadable { tag, files });

                self.post(Post::Loadable { profile, reply });
            }
            Up::Read {
                tag,
                session,
                from,
                limit,
            } => self.page(tag, session, from, limit),

            Up::Prompt {
                session,
                key,
                text,
                load,
            } => {
                let input = Input::Prompt {
                    own: None,
                    attended,
                    grant: None,
                    client,
                    key,
                    text,
                    origin: InputOrigin::View,
                };

                self.submit(session, input, load);
            }
            Up::Compact {
                session,
                key,
                focus,
            } => self.input(session, Input::Compact { client, key, focus }),
            Up::Warm { tag, session } => self.warm(tag, client, session),
            Up::Withdraw { session, inputs } => self.input(session, Input::Withdraw { inputs }),
            Up::Stop { session } => self.input(session, Input::Stop),
            Up::Answer {
                session,
                call,
                approval,
                note,
            } => {
                let input = Input::Answer {
                    call,
                    approval,
                    note,
                };

                self.input(session, input);
            }
            Up::Rewind { session, key, to } => {
                self.input(session, Input::Rewind { client, key, to });
            }
            Up::Continue { session, key } => {
                let input = Input::Continue {
                    attended,
                    client,
                    key,
                };

                self.input(session, input);
            }
            Up::Set {
                session,
                key,
                name,
                effort,
                profile,
                shell,
                switch,
            } => {
                let change = SettingsChange {
                    name: name.map(|name| Some(name).filter(|name| !name.is_empty())),
                    effort: effort.map(Some),
                    profile,
                    switch,
                    ..SettingsChange::default()
                };

                self.set(session, (client, key), change, shell);
            }
        }
    }

    /// Takes the first message: only a `Hello` of this version, from a
    /// client with an id of its own, is one to serve.
    fn hello(&mut self, up: Up) {
        let Up::Hello {
            version,
            client,
            attended,
            build,
        } = up
        else {
            return self.fault(Error::new("MissingHello"));
        };

        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        let valid = client.len() == 16 && client.bytes().all(hex) && client != PARENT;
        let serve = version == VERSION && valid;

        if serve {
            let _ = self.output.client.set(client);
            self.attended = attended;
        }
        self.greet(&build, serve);
    }

    /// Sends the list of sessions as it changes, in place of any watch
    /// asked for before.
    fn watch(&mut self) {
        self.watching.store(false, Ordering::Release);

        let watching = Arc::new(AtomicBool::new(true));
        self.watching = watching.clone();

        let output = self.output.clone();
        let sink = Broadcast::new(move |down, bytes| {
            watching.load(Ordering::Acquire) && output.send_encoded(down, bytes)
        });

        self.post(Post::Watch(sink));
    }

    /// Follows `session`, in place of any earlier following of it. One
    /// that follows more than the bound is closed.
    fn subscribe(&mut self, session: String) {
        if let Some(previous) = self.subscriptions.remove(&session) {
            previous.store(false, Ordering::Release);
        }
        if self.subscriptions.len() == SUBSCRIPTIONS {
            return self.output.close();
        }

        let active = Arc::new(AtomicBool::new(true));
        self.subscriptions.insert(session.clone(), active.clone());

        let output = self.output.clone();
        let id = session.clone();
        let sink = Broadcast::new(move |event, bytes| {
            if !active.load(Ordering::Acquire) || !output.alive.load(Ordering::Acquire) {
                return false;
            }

            output.send_event(&id, event, bytes)
        });

        self.mail(session, Mail::Subscribe(sink));
    }

    /// Asks for at most `limit` records of `session`, the first numbered
    /// `from`.
    fn page(&self, tag: u64, session: String, from: u64, limit: usize) {
        if limit > PAGE_RECORDS {
            let error = "PageLimit".into();
            self.output.send(Down::Failed { tag, error });
            return;
        }

        let id = session.clone();
        let reply = self.answer(tag, move |records: Vec<Record>| Down::Page {
            tag,
            session: id.clone(),
            from,
            records: records.into_iter().map(Arc::new).collect(),
        });

        self.mail(session, Mail::Read { from, limit, reply });
    }

    /// Changes how `session` goes on. Words no launcher could be run with
    /// are refused here: no session need be opened to say so.
    fn set(
        &self,
        session: String,
        (client, key): (String, u64),
        mut change: SettingsChange,
        shell: Option<Launch>,
    ) {
        let runs = |shell: &Launch| {
            let bytes: usize = shell.words.iter().map(String::len).sum();

            bytes <= LAUNCHER_LIMIT && !shell.words.iter().any(|word| word.contains('\0'))
        };

        if shell.as_ref().is_some_and(|shell| !runs(shell)) {
            let event = Event::Refused {
                client,
                key,
                error: Error::new("InvalidArgv").report(false),
            };
            self.output.send(Down::Event { session, event });
            return;
        }
        change.shell = shell.map(|shell| (shell.name, shell.words));

        let change = Box::new(change);
        let input = Input::Settings {
            client,
            key,
            change,
        };

        self.input(session, input);
    }

    /// Where the answer to the request `tag` goes: what `said` makes of
    /// it, or why it failed.
    fn answer<T>(
        &self,
        tag: u64,
        mut said: impl FnMut(T) -> Down + Send + 'static,
    ) -> Sink<Result<T>> {
        let output = self.output.clone();

        Sink::new(move |result: Result<T>| {
            output.send(match result {
                Ok(value) => said(value),
                Err(error) => Down::Failed {
                    tag,
                    error: error.report(false),
                },
            })
        })
    }

    /// An input with no files. Only a keyed one has a sender to tell of
    /// a refusal.
    fn input(&self, id: String, input: Input) {
        self.submit(id, input, Vec::new());
    }

    /// A keyed input, and the files a prompt is sent with. A refusal
    /// comes back to this client alone, whether it follows the session or
    /// not. So does the word that a change of settings was taken: no
    /// record need say so.
    fn submit(&self, id: String, input: Input, load: Vec<String>) {
        let Some((client, key)) = input.sender() else {
            return self.mail(id, Mail::Input(input));
        };
        let client = client.to_owned();
        let change = matches!(input, Input::Settings { .. });

        let output = self.output.clone();
        let session = id.clone();
        let taken = Sink::new(move |taken: Taken| {
            let client = client.clone();
            let event = match taken {
                Ok(()) if change => Event::Taken { client, key },
                Ok(()) => return true,
                Err(error) => Event::Refused { client, key, error },
            };

            output.send(Down::Event {
                session: session.clone(),
                event,
            })
        });

        self.mail(id, Mail::Submit { input, load, taken });
    }

    /// Has the session `id` send the prefix the next turn would send, for
    /// the least answer a provider takes, and answers `Done` once the
    /// exchange is in its log. Nothing of the conversation changes: a
    /// session at work, and one whose conversation has not begun, are
    /// answered `Failed` with why.
    fn warm(&self, tag: u64, client: String, id: String) {
        // A warm is a request of this connection and no prompt: its tag
        // names it to the session too.
        let input = Input::Warm { client, key: tag };
        let output = self.output.clone();
        let done = Sink::new(move |result: std::result::Result<(), String>| {
            output.send(match result {
                Ok(()) => Down::Done { tag },
                Err(error) => Down::Failed { tag, error },
            })
        });

        self.mail(id, Mail::Warm { input, done });
    }

    /// Asks for the session `id` to be put away, or brought `back`.
    fn archive(&self, tag: u64, id: String, back: bool) {
        let reply = self.answer(tag, move |()| Down::Done { tag });

        self.post(Post::Archive { id, back, reply });
    }

    /// Asks for the session `id` to be deleted, files and all.
    fn delete(&self, tag: u64, id: String) {
        let reply = self.answer(tag, move |()| Down::Done { tag });

        self.post(Post::Delete { id, reply });
    }

    fn mail(&self, id: String, mail: Mail) {
        self.post(Post::Mail { id, mail });
    }

    fn post(&self, post: Post) {
        if self.registry.send(post).is_err() {
            self.output.close();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.output.close();

        if self.counted {
            self.house.clients.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
