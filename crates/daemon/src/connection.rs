//! One client's protocol, independent of the way its bytes travel. Every
//! reply is a callback; taking an Up never waits for a session or a thread.
use crate::{
    actor::{Mail, Sink},
    registry::{PARENT, Post},
};
use lh_core::record::InputOrigin;
use lh_session::{
    machine::{Input, settings::SettingsChange},
    protocol::{Down, Event, Up, VERSION},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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

pub struct Connection {
    registry: Sender<Post>,
    output: Arc<Output>,
    client: Option<String>,
    attended: bool,
    watching: Arc<AtomicBool>,
    subscriptions: BTreeMap<String, Arc<AtomicBool>>,
}

impl Connection {
    /// `down` must return at once, refusing when its bounded queue is full.
    pub fn new(registry: Sender<Post>, down: Sink<Down>) -> Self {
        Self {
            registry,
            output: Arc::new(Output {
                down: Mutex::new(down),
                alive: AtomicBool::new(true),
            }),
            client: None,
            attended: false,
            watching: Arc::new(AtomicBool::new(false)),
            subscriptions: BTreeMap::new(),
        }
    }

    pub fn is_closed(&self) -> bool {
        !self.output.alive.load(Ordering::Acquire)
    }

    pub fn take(&mut self, up: Up) {
        if self.is_closed() {
            return;
        }
        let Some(client) = self.client.clone() else {
            if let Up::Hello {
                version,
                client,
                attended,
            } = up
            {
                self.output.send(Down::Hello { version: VERSION });
                let valid = client.len() == 16
                    && client
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    && client != PARENT;
                if version == VERSION && valid && !self.is_closed() {
                    self.client = Some(client);
                    self.attended = attended;
                    return;
                }
            }
            self.output.close();
            return;
        };

        match up {
            Up::Hello { .. } => self.output.close(),
            Up::Watch => {
                self.watching.store(false, Ordering::Release);
                let watching = Arc::new(AtomicBool::new(true));
                self.watching = watching.clone();
                let output = self.output.clone();
                self.post(Post::Watch(Sink::new(move |briefs| {
                    watching.load(Ordering::Acquire) && output.send(Down::Briefs { briefs })
                })));
            }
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
                    if matches!(&event, Event::Refused { client: other, .. } if other != &client) {
                        return true;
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
            Up::Prompt { session, key, text } => self.input(
                session,
                Input::Prompt {
                    attended: self.attended,
                    grant: None,
                    client,
                    key,
                    text,
                    origin: InputOrigin::View,
                },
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
            Up::Set {
                session,
                key,
                name,
                effort,
            } => {
                let change = SettingsChange {
                    name: name.map(|name| Some(name).filter(|name| !name.is_empty())),
                    effort: effort.map(Some),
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
        }
    }

    fn input(&self, id: String, input: Input) {
        // Only a keyed input has a sender to tell of a refusal.
        if input.sender().is_none() {
            self.mail(id, Mail::Input(input));
            return;
        }
        let output = self.output.clone();
        let session = id.clone();
        self.mail(
            id,
            Mail::Submit {
                input,
                refused: Sink::new(move |event| {
                    output.send(Down::Event {
                        session: session.clone(),
                        event,
                    })
                }),
            },
        );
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
    }
}
