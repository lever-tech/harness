//! One client's protocol, independent of the way its bytes travel. Every
//! reply is a callback; taking an Up never waits for a session or a thread.
use crate::{
    actor::{Mail, Save, Sink, Taken},
    journal::Journal,
    registry::Post,
};
use lh_client::{
    protocol::{
        Attached, DRAFT_LIMIT, Down, Greeting, LOAD_LIMIT, Launch, UPLOAD_LIMIT, Up, Uploaded,
        VERSION, WireError, valid_client,
    },
    record::{Record, Seq},
};
use lh_core::{
    argv::LAUNCHER_LIMIT,
    error::{Error, Fact, Result},
    record::InputOrigin,
};
use lh_session::machine::{Input, settings::SettingsChange};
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

struct Output {
    down: Mutex<Sink<Down>>,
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
    /// The resolved configuration file path this owner runs with, when known.
    config: OnceLock<String>,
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
        Self::with_config(build, None, journal)
    }

    pub fn with_config(build: String, config: Option<String>, journal: Journal) -> Arc<Self> {
        let cell = OnceLock::new();
        if let Some(path) = config {
            let _ = cell.set(path);
        }

        Arc::new(Self {
            build,
            config: cell,
            clients: AtomicUsize::new(0),
            yield_state: Mutex::new(YieldState::Open),
            journal,
        })
    }

    pub fn set_config(&self, config: impl Into<String>) {
        let _ = self.config.set(config.into());
    }

    pub fn config(&self) -> Option<&str> {
        self.config.get().map(String::as_str)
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
    pub fn new(registry: Sender<Post>, house: Arc<House>, down: Sink<Down>) -> Self {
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

            let greeted = output.send(Down::Hello {
                version: VERSION,
                config: output.house.config().map(str::to_owned),
            });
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
                    // An upload is a client's, and one that comes before a
                    // hello has not said who it is.
                    Up::Upload { .. } => "MissingHello",
                    _ => "MissingHello",
                }));
            }
            return self.hello(up);
        };
        let attended = self.attended;

        match up {
            Up::Hello { .. } => self.fault(Error::new("UnexpectedHello")),
            Up::Watch => self.watch(),
            Up::Subscribe { session, after } => self.subscribe(session, after),
            Up::Leave { session } => {
                if let Some(active) = self.subscriptions.remove(&session) {
                    active.store(false, Ordering::Release);
                    self.mail(session, Mail::Leave);
                }
            }
            Up::Seen { session, seq } => self.post(Post::Seen { id: session, seq }),

            // The journal has it already, and nothing else is to be done.
            Up::Did { .. } => {}
            Up::Recall { tag } => {
                let prompts = self.house.journal.prompts();

                self.output.send(Down::Recall { tag, prompts });
            }

            // The journal has it already: a prompt dropped from a draft is
            // one nobody sent, and recall reads it from there.
            Up::Unsent { .. } => {}

            Up::Draft {
                tag,
                session,
                text,
                caret,
                from,
            } => self.draft(tag, session, text, caret, from, client),

            Up::Archive { tag, session } => self.archive(tag, session, false),
            Up::Delete { tag, session } => self.delete(tag, session),
            Up::Restore { tag, session } => self.archive(tag, session, true),
            Up::Fork {
                tag,
                session,
                archived,
            } => self.post(Post::Fork {
                id: session,
                archived,
                reply: self.answer(tag, move |session| Down::Created { tag, session }),
            }),
            Up::Create {
                tag,
                profile,
                directory,
                shells,
                model,
                effort,
                auto,
                archived,
            } => self.post(Post::Create {
                id: None,
                tree: Some((auto, attended)),
                profile,
                directory: Some(directory.into()),
                shells,
                model,
                effort,
                archived,
                reply: self.answer(tag, move |session| Down::Created { tag, session }),
            }),
            Up::Profiles { tag } => {
                let reply = self.answer(tag, move |profiles| Down::Profiles { tag, profiles });

                self.post(Post::Profiles(reply));
            }
            Up::Models { tag } => {
                let reply = self.answer(tag, move |models| Down::Models { tag, models });

                self.post(Post::Models(reply));
            }
            Up::Loadable { tag, profile } => {
                let reply = self.answer(tag, move |files| Down::Loadable { tag, files });

                self.post(Post::Loadable { profile, reply });
            }
            Up::Read {
                tag,
                session,
                before,
                limit,
            } => self.page(tag, session, before, limit),

            Up::Upload {
                tag,
                session,
                name,
                data,
            } => self.upload(tag, session, name, data),

            Up::Prompt {
                tag,
                session,
                key,
                text,
                load,
                files,
            } => {
                if load.len() > LOAD_LIMIT {
                    let error = Error::new("InvalidPrompt").with(Fact::Reason(format!(
                        "at most {LOAD_LIMIT} files can be loaded with a prompt"
                    )));
                    self.output.send(Down::Failed {
                        tag,
                        error: WireError::from(&error),
                    });
                    return;
                }

                if files.len() > lh_core::media::FILES_LIMIT {
                    let error = Error::new("InvalidPrompt").with(Fact::Reason(format!(
                        "at most {} files can be attached to a prompt",
                        lh_core::media::FILES_LIMIT
                    )));
                    self.output.send(Down::Failed {
                        tag,
                        error: WireError::from(&error),
                    });
                    return;
                }

                let input = Input::Prompt {
                    own: None,
                    files: Vec::new(),
                    attended,
                    grant: None,
                    client,
                    key,
                    text,
                    origin: InputOrigin::View,
                };

                self.submit(tag, session, input, load, files);
            }
            Up::Compact { tag, session } => {
                self.submit(tag, session, Input::Compact, Vec::new(), Vec::new());
            }
            Up::Warm { tag, session } => self.warm(tag, session),
            Up::Withdraw { session, inputs } => {
                self.mail(session, Mail::Input(Input::Withdraw { inputs }));
            }
            Up::Steer { session } => self.mail(session, Mail::Input(Input::Steer)),
            Up::Stop { session, children } => self.post(Post::Stop {
                id: session,
                children,
            }),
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

                self.mail(session, Mail::Input(input));
            }
            Up::Rewind { tag, session, to } => {
                self.submit(tag, session, Input::Rewind { to }, Vec::new(), Vec::new());
            }
            Up::Context { tag, session } => {
                let id = session.clone();
                let reply = self.answer(
                    tag,
                    move |(base_seq, slots): (
                        Seq,
                        Vec<(lh_client::record::Source, lh_core::conversation::Message)>,
                    )| {
                        Down::Context {
                            tag,
                            session: id.clone(),
                            base_seq,
                            slots,
                        }
                    },
                );
                self.mail(session, Mail::Context { reply });
            }
            Up::Edit {
                tag,
                session,
                base_seq,
                entries,
            } => {
                self.submit(
                    tag,
                    session,
                    Input::Edit { base_seq, entries },
                    Vec::new(),
                    Vec::new(),
                );
            }
            Up::Continue { tag, session } => {
                self.submit(
                    tag,
                    session,
                    Input::Continue { attended },
                    Vec::new(),
                    Vec::new(),
                );
            }
            Up::Resume { tag, session, on } => {
                self.submit(tag, session, Input::Resume { on }, Vec::new(), Vec::new());
            }
            Up::Set {
                tag,
                session,
                name,
                effort,
                profile,
                model,
                agent_model,
                agent_effort,
                agent_max,
                shell,
                switch,
            } => {
                let change = SettingsChange {
                    name: name.map(|name| Some(name).filter(|name| !name.is_empty())),
                    effort: effort.map(Some),
                    profile,
                    model,
                    agent_model,
                    agent_effort,
                    agent_max,
                    switch: switch.map(|switch| *switch),
                    ..SettingsChange::default()
                };

                self.set(tag, session, change, shell);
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

        let serve = version == VERSION && valid_client(&client);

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
        let sink = Sink::new(move |down| watching.load(Ordering::Acquire) && output.send(down));

        self.post(Post::Watch(sink));
    }

    /// Follows `session`, in place of any earlier following of it. One
    /// that follows more than the bound is closed.
    fn subscribe(&mut self, session: String, after: Option<Seq>) {
        if let Some(previous) = self.subscriptions.remove(&session) {
            previous.store(false, Ordering::Release);
        }
        self.subscriptions
            .retain(|_, active| Arc::strong_count(active) > 1);
        if self.subscriptions.len() == SUBSCRIPTIONS {
            return self.output.close();
        }

        let active = Arc::new(AtomicBool::new(true));
        self.subscriptions.insert(session.clone(), active.clone());

        let output = self.output.clone();
        let alive_flag = active.clone();
        let alive_output = self.output.clone();
        let id = session.clone();
        let view = Sink::guarded(
            move || {
                alive_flag.load(Ordering::Acquire) && alive_output.alive.load(Ordering::Acquire)
            },
            move |event| {
                if !active.load(Ordering::Acquire) || !output.alive.load(Ordering::Acquire) {
                    return false;
                }
                let session = id.clone();

                output.send(Down::Event { session, event })
            },
        );

        self.mail(session, Mail::Subscribe { after, view });
    }

    /// Asks for at most `limit` records of `session` ending at `before`,
    /// bounded by `PAGE_BYTES`.
    fn page(&self, tag: u64, session: String, before: Seq, limit: usize) {
        if limit > PAGE_RECORDS {
            let error = WireError::code("PageLimit");
            self.output.send(Down::Failed { tag, error });
            return;
        }

        let id = session.clone();
        let reply = self.answer(tag, move |(from, records): (Seq, Vec<Record>)| Down::Page {
            tag,
            session: id.clone(),
            from,
            records: records.into_iter().map(Arc::new).collect(),
        });

        self.mail(
            session,
            Mail::Read {
                before,
                limit,
                reply,
            },
        );
    }

    /// Keeps what the person has typed in `session` and not sent, beside the
    /// session, and tells every client following it. A draft over
    /// [`DRAFT_LIMIT`] is refused here, before any session is asked: the bound
    /// of a draft is the same for every one.
    fn draft(&self, tag: u64, session: String, text: String, caret: usize, from: u64, by: String) {
        if text.len() > DRAFT_LIMIT {
            let error = Error::new("InvalidDraft").with(Fact::Reason(format!(
                "a draft is at most {} KiB",
                DRAFT_LIMIT / 1024
            )));

            self.output.send(Down::Failed {
                tag,
                error: WireError::from(&error),
            });
            return;
        }

        let output = self.output.clone();
        let told = session.clone();
        let journal = self.house.journal.clone();
        let kept_for = session.clone();
        let saved_by = by.clone();
        let reply = Sink::new(move |kept: Result<Save>| match kept {
            // A draft taken is answered by the `draft` every client following
            // the session is told, this one included.
            Ok(Save::Kept { replaced }) => {
                // What the save said nothing of is the person's still: it is
                // kept with the prompts written before, to be taken again.
                if let Some(replaced) = &replaced {
                    journal.unsent(&saved_by, &kept_for, replaced);
                }
                true
            }
            // Nothing was replaced: the client joins what it sent with this,
            // and saves the two again from this revision.
            Ok(Save::Behind(held)) => {
                output.send(Down::DraftConflict {
                    session: told.clone(),
                    text: held.text,
                    caret: held.caret,
                    revision: held.revision,
                });
                true
            }
            Err(error) => output.send(Down::Failed {
                tag,
                error: WireError::from(&error),
            }),
        });

        self.mail(
            session,
            Mail::Draft {
                text,
                caret,
                from,
                by,
                reply,
            },
        );
    }

    /// Changes how `session` goes on. Words no launcher could be run with
    /// are refused here: no session need be opened to say so.
    fn set(&self, tag: u64, session: String, mut change: SettingsChange, shell: Option<Launch>) {
        let runs = |shell: &Launch| {
            let bytes: usize = shell.words.iter().map(String::len).sum();

            bytes <= LAUNCHER_LIMIT && !shell.words.iter().any(|word| word.contains('\0'))
        };

        if shell.as_ref().is_some_and(|shell| !runs(shell)) {
            let error = WireError::from(&Error::new("InvalidArgv"));
            self.output.send(Down::Failed { tag, error });
            return;
        }
        change.shell = shell.map(|shell| (shell.name, shell.words));

        let input = Input::Settings {
            change: Box::new(change),
        };
        self.submit(tag, session, input, Vec::new(), Vec::new());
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
                    error: WireError::from(&error),
                },
            })
        })
    }

    /// Stores the bytes a client uploads for the session `id`: as media its
    /// profile takes, or as text a prompt may follow, both kept in the
    /// session's `objects/`. Answers `Down::Uploaded` with the digest
    /// `Up::Prompt.files` names it by. What is no file name, no base64, or
    /// no file a prompt could carry is refused here, before any session is
    /// asked: the bounds of an upload are the same for every one.
    fn upload(&self, tag: u64, id: String, name: String, data: String) {
        let refused = |error: Error| {
            self.output.send(Down::Failed {
                tag,
                error: WireError::from(&error),
            });
        };

        if !lh_core::media::name(&name) {
            return refused(invalid_upload(format!("{name:?} is not a file name")));
        }

        // The most base64 of `UPLOAD_LIMIT` bytes is four characters for
        // each three, padded or not.
        if data.len() > UPLOAD_LIMIT.div_ceil(3) * 4 {
            return refused(invalid_upload(over_upload(&name)));
        }

        let Some(bytes) = lh_core::base64::unstandard(&data) else {
            return refused(invalid_upload("the upload is not base64".into()));
        };
        if bytes.len() > UPLOAD_LIMIT {
            return refused(invalid_upload(over_upload(&name)));
        }

        let output = self.output.clone();
        let session = id.clone();
        let reply = Sink::new(move |kept: std::result::Result<Uploaded, WireError>| {
            output.send(match kept {
                Ok(file) => Down::Uploaded {
                    tag,
                    session: session.clone(),
                    file,
                },
                Err(error) => Down::Failed { tag, error },
            })
        });

        self.mail(id, Mail::Upload { name, bytes, reply });
    }

    /// A tagged input, and the files a prompt is sent with: those of the
    /// profile's mounts, and the uploads it names by digest. Answers `Done`
    /// or `Failed` by `tag` to this client alone.
    fn submit(
        &self,
        tag: u64,
        id: String,
        input: Input,
        load: Vec<String>,
        attached: Vec<Attached>,
    ) {
        let output = self.output.clone();
        let taken = Sink::new(move |taken: Taken| {
            output.send(match taken {
                Ok(()) => Down::Done { tag },
                Err(error) => Down::Failed { tag, error },
            })
        });

        self.mail(
            id,
            Mail::Submit {
                input,
                load,
                attached,
                uploads: Vec::new(),
                mark: 0,
                taken,
            },
        );
    }

    /// Has the session `id` send the prefix the next turn would send, for
    /// the least answer a provider takes, and answers `Done` once the
    /// exchange is in its log. Nothing of the conversation changes: a
    /// session at work, and one whose conversation has not begun, are
    /// answered `Failed` with why.
    fn warm(&self, tag: u64, id: String) {
        let output = self.output.clone();
        let done = Sink::new(move |result: Taken| {
            output.send(match result {
                Ok(()) => Down::Done { tag },
                Err(error) => Down::Failed { tag, error },
            })
        });

        self.mail(
            id,
            Mail::Warm {
                input: Input::Warm,
                done,
            },
        );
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

fn invalid_upload(reason: String) -> Error {
    Error::new("InvalidUpload").with(Fact::Reason(reason))
}

fn over_upload(name: &str) -> String {
    format!(
        "upload {name:?} is over {} MiB",
        UPLOAD_LIMIT / (1024 * 1024)
    )
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.output.close();

        for (session, active) in std::mem::take(&mut self.subscriptions) {
            active.store(false, Ordering::Release);
            if Arc::strong_count(&active) > 1 {
                let _ = self.registry.send(Post::Mail {
                    id: session,
                    mail: Mail::Leave,
                });
            }
        }

        if self.counted {
            self.house.clients.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
