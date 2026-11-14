//! One client's protocol, independent of the way its bytes travel. Every
//! reply is a callback; taking an Up never waits for a session or a thread.
use crate::{
    actor::{Mail, Sink, Taken},
    journal::Journal,
    registry::{PARENT, Post},
};
use lh_core::{argv::Argv, record::InputOrigin};
use lh_session::{
    machine::{Input, settings::SettingsChange},
    protocol::{Down, Event, Greeting, Loadable, Up, VERSION},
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

/// What the connections to one owner have in common.
#[derive(Default)]
pub struct House {
    /// Which lh the owner is, as a client that starts one says it in its
    /// `Hello`. Empty is an owner that leaves for nobody.
    build: String,
    /// The clients it has greeted and serves.
    clients: AtomicUsize,
    /// What they asked to be done.
    journal: Journal,
}

impl House {
    pub fn new(build: String, journal: Journal) -> Arc<Self> {
        Arc::new(Self {
            build,
            clients: AtomicUsize::new(0),
            journal,
        })
    }
}

pub struct Connection {
    registry: Sender<Post>,
    house: Arc<House>,
    output: Arc<Output>,
    attended: bool,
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
            watching: Arc::new(AtomicBool::new(false)),
            subscriptions: BTreeMap::new(),
        }
    }

    pub fn is_closed(&self) -> bool {
        !self.output.alive.load(Ordering::Acquire)
    }

    /// Takes one line as it came. A first line that is a `Hello` of
    /// another version is answered with this one; any other line that is
    /// not a message closes the connection.
    pub fn read(&mut self, line: &[u8]) {
        if let Ok(up) = serde_json::from_slice(line) {
            if let Some(client) = self.output.client.get() {
                self.house.journal.took(client, &up, line);
            }
            return self.take(up);
        }

        match Greeting::read(line) {
            Some(other) if self.output.client.get().is_none() && other.version != VERSION => {
                self.greet(&other.build, false);
            }
            _ => self.output.close(),
        }
    }

    /// Answers a first message, and closes after the answer when this
    /// client is not one to `serve`.
    ///
    /// A client that would start another lh as the owner is asking for that
    /// one. If nobody else is here the registry decides: with no turn
    /// running the owner leaves, which closes every connection unanswered,
    /// and the client starts its own.
    fn greet(&mut self, build: &str, serve: bool) {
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
        let alone = self.house.clients.load(Ordering::Acquire) == 0;

        if serve {
            self.house.clients.fetch_add(1, Ordering::AcqRel);
        }

        if wanted || self.house.build.is_empty() || !alone {
            stay(false);
        } else {
            self.post(Post::Yield(Sink::new(stay)));
        }
    }

    pub fn take(&mut self, up: Up) {
        if self.is_closed() {
            return;
        }
        let Some(client) = self.output.client.get().cloned() else {
            let Up::Hello {
                version,
                client,
                attended,
                build,
            } = up
            else {
                self.output.close();
                return;
            };

            let valid = client.len() == 16
                && client
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && client != PARENT;
            let serve = version == VERSION && valid;

            if serve {
                let _ = self.output.client.set(client);
                self.attended = attended;
            }
            self.greet(&build, serve);
            return;
        };

        match up {
            Up::Hello { .. } => self.output.close(),
            Up::Watch => {
                self.watching.store(false, Ordering::Release);
                let watching = Arc::new(AtomicBool::new(true));
                self.watching = watching.clone();
                let output = self.output.clone();
                self.post(Post::Watch(Sink::new(move |down| {
                    watching.load(Ordering::Acquire) && output.send(down)
                })));
            }
            Up::Archive { tag, session } => self.archive(tag, session, false),
            Up::Restore { tag, session } => self.archive(tag, session, true),

            // The journal has it already, and nothing else is to be done.
            Up::Did { .. } => {}
            Up::Create {
                tag,
                profile,
                directory,
                auto,
            } => {
                let output = self.output.clone();
                let reply = Sink::new(move |result: lh_core::error::Result<String>| {
                    output.send(match result {
                        Ok(session) => Down::Created { tag, session },
                        Err(error) => Down::Failed {
                            tag,
                            error: error.report(false),
                        },
                    })
                });
                self.post(Post::Create {
                    id: None,
                    tree: Some((auto, self.attended)),
                    profile,
                    directory: Some(directory.into()),
                    reply,
                });
            }
            Up::Profiles { tag } => {
                let output = self.output.clone();
                let reply = Sink::new(move |result: lh_core::error::Result<Vec<String>>| {
                    output.send(match result {
                        Ok(profiles) => Down::Profiles { tag, profiles },
                        Err(error) => Down::Failed {
                            tag,
                            error: error.report(false),
                        },
                    })
                });
                self.post(Post::Profiles(reply));
            }
            Up::Loadable { tag, profile } => {
                let output = self.output.clone();
                let reply = Sink::new(move |result: lh_core::error::Result<Vec<Loadable>>| {
                    output.send(match result {
                        Ok(files) => Down::Loadable { tag, files },
                        Err(error) => Down::Failed {
                            tag,
                            error: error.report(false),
                        },
                    })
                });
                self.post(Post::Loadable { profile, reply });
            }
            Up::Subscribe { session } => {
                if let Some(previous) = self.subscriptions.remove(&session) {
                    previous.store(false, Ordering::Release);
                }
                if self.subscriptions.len() == SUBSCRIPTIONS {
                    self.output.close();
                    return;
                }
                let active = Arc::new(AtomicBool::new(true));
                self.subscriptions.insert(session.clone(), active.clone());
                let output = self.output.clone();
                let id = session.clone();
                let sink = Sink::new(move |event| {
                    if !active.load(Ordering::Acquire) || !output.alive.load(Ordering::Acquire) {
                        return false;
                    }
                    output.send(Down::Event {
                        session: id.clone(),
                        event,
                    })
                });
                self.mail(session, Mail::Subscribe(sink));
            }
            Up::Leave { session } => {
                if let Some(active) = self.subscriptions.remove(&session) {
                    active.store(false, Ordering::Release);
                }
            }
            Up::Read {
                tag,
                session,
                from,
                limit,
            } => {
                if limit > PAGE_RECORDS {
                    self.output.send(Down::Failed {
                        tag,
                        error: "PageLimit".into(),
                    });
                    return;
                }
                let output = self.output.clone();
                let id = session.clone();
                let reply = Sink::new(
                    move |result: lh_core::error::Result<Vec<lh_session::record::Record>>| {
                        output.send(match result {
                            Ok(records) => Down::Page {
                                tag,
                                session: id.clone(),
                                from,
                                records: records.into_iter().map(Arc::new).collect(),
                            },
                            Err(error) => Down::Failed {
                                tag,
                                error: error.report(false),
                            },
                        })
                    },
                );
                self.mail(session, Mail::Read { from, limit, reply });
            }
            Up::Prompt {
                session,
                key,
                text,
                load,
            } => self.submit(
                session,
                Input::Prompt {
                    own: None,
                    attended: self.attended,
                    grant: None,
                    client,
                    key,
                    text,
                    origin: InputOrigin::View,
                },
                load,
            ),
            Up::Compact {
                session,
                key,
                focus,
            } => self.input(session, Input::Compact { client, key, focus }),
            Up::Withdraw { session, inputs } => self.input(session, Input::Withdraw { inputs }),
            Up::Stop { session } => self.input(session, Input::Stop),
            Up::Answer {
                session,
                call,
                approval,
                note,
            } => self.input(
                session,
                Input::Answer {
                    call,
                    approval,
                    note,
                },
            ),
            Up::Rewind { session, key, to } => {
                self.input(session, Input::Rewind { client, key, to });
            }
            Up::Continue { session, key } => self.input(
                session,
                Input::Continue {
                    attended: self.attended,
                    client,
                    key,
                },
            ),
            Up::Set {
                session,
                key,
                name,
                effort,
                profile,
                shell,
            } => {
                let shell = match shell.map(Argv::try_from).transpose() {
                    Ok(shell) => shell,

                    // No session need be opened to say so.
                    Err(error) => {
                        let event = Event::Refused {
                            client,
                            key,
                            error: error.report(false),
                        };
                        self.output.send(Down::Event { session, event });
                        return;
                    }
                };
                let change = SettingsChange {
                    name: name.map(|name| Some(name).filter(|name| !name.is_empty())),
                    effort: effort.map(Some),
                    profile,
                    shell,
                    ..SettingsChange::default()
                };
                let change = Box::new(change);

                self.input(
                    session,
                    Input::Settings {
                        client,
                        key,
                        change,
                    },
                );
            }
            Up::Seen { session, seq } => self.post(Post::Seen { id: session, seq }),
            Up::Recall => {
                let prompts = self.house.journal.prompts();

                self.output.send(Down::Recall { prompts });
            }
        }
    }

    /// An input with no files. Only a keyed one has a sender to tell of
    /// a refusal.
    fn input(&self, id: String, input: Input) {
        self.submit(id, input, Vec::new());
    }

    /// A keyed input, and the files a prompt is sent with. A refusal
    /// comes back to this client alone, whether it follows the session or
    /// not.
    fn submit(&self, id: String, input: Input, load: Vec<String>) {
        let Some((client, key)) = input.sender() else {
            return self.mail(id, Mail::Input(input));
        };
        let client = client.to_owned();

        let output = self.output.clone();
        let session = id.clone();
        let taken = Sink::new(move |taken: Taken| {
            let Err(error) = taken else {
                return true;
            };
            let event = Event::Refused {
                client: client.clone(),
                key,
                error,
            };

            output.send(Down::Event {
                session: session.clone(),
                event,
            })
        });

        self.mail(id, Mail::Submit { input, load, taken });
    }

    /// Asks for the session `id` to be put away, or brought `back`.
    fn archive(&self, tag: u64, id: String, back: bool) {
        let output = self.output.clone();
        let reply = Sink::new(move |result: lh_core::error::Result<()>| {
            output.send(match result {
                Ok(()) => Down::Done { tag },
                Err(error) => Down::Failed {
                    tag,
                    error: error.report(false),
                },
            })
        });

        self.post(Post::Archive { id, back, reply });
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

        if self.output.client.get().is_some() {
            self.house.clients.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
