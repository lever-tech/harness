//! What a person typed and did not send, kept by the owner beside the
//! session's log: written by the actor that holds the session, read when the
//! session is opened again, and told to every client that follows it.
use super::common::*;
use lh_client::protocol::{DRAFT_LIMIT, Down, Event, Up, VERSION};
use lh_core::time::Moment;
use lh_daemon::{
    connection::{Connection, House},
    journal::Journal,
    registry::{Post, Registry},
};
use lh_host::clock::Clock;
use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, Sender, channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How long a test waits for an answer from the owner.
const WAIT: Duration = Duration::from_secs(20);

/// A session's owner, running real actors on their threads, and one client
/// of it.
struct Owner {
    dir: Dir,
    inbox: Sender<Post>,
    connection: Connection,
    down: Receiver<Down>,
    owner: JoinHandle<()>,
}

impl Owner {
    fn new(dir: Dir) -> Self {
        let root = dir.0.path().join("sessions");
        lh_host::file::create_dir(&root).unwrap();

        let (registry, posts) = Registry::new(root, Threads, 8);
        let inbox = registry.inbox();
        let owner = thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));

        // Recall is the journal's: an owner of a state directory with none
        // has nothing to keep what a replaced draft says.
        let journal = Journal::open(&dir.0, Clock::test(None));
        let house = House::new(String::new(), journal);
        let (send, down) = channel();
        let mut connection = Connection::new(inbox.clone(), house, send.into());

        connection.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
            build: String::new(),
        });
        assert!(matches!(Self::heard(&down), Down::Hello { .. }));

        Self {
            dir,
            inbox,
            connection,
            down,
            owner,
        }
    }

    /// Replaces the owner with one that died: its actors are closed and its
    /// thread ends, and what is on disk is what the next one finds.
    ///
    /// A crash takes the actors with the process. These threads outlive the
    /// registry that made them, and `session`'s log is theirs until they let
    /// it go: it is waited for here, so that the next owner finds the session
    /// as free as a crash leaves it.
    fn stop(self, session: &str) -> Dir {
        self.inbox.send(Post::Close).ok().unwrap();
        self.owner.join().expect("the owner ended");

        let dir = lh_host::file::Directory::open(&self.dir.0.path().join("sessions").join(session))
            .unwrap();
        assert!(
            lh_testkit::until(|| lh_daemon::log::Log::open(&dir).is_ok()),
            "the departed owner let go of the log of {session}"
        );

        self.dir
    }

    fn heard(down: &Receiver<Down>) -> Down {
        down.recv_timeout(WAIT).expect("an answer from the owner")
    }

    /// The next message that is not the list.
    fn next(&self) -> Down {
        loop {
            match Self::heard(&self.down) {
                Down::Briefs { .. } => {}
                down => return down,
            }
        }
    }

    /// A session of the owner's default profile.
    fn created(&self) -> String {
        let (reply, made) = channel();
        let post = Post::Create {
            tree: None,
            directory: None,
            id: None,
            profile: "default".into(),
            shells: Vec::new(),
            model: None,
            effort: None,
            archived: false,
            reply: reply.into(),
        };
        self.inbox.send(post).ok().unwrap();

        made.recv_timeout(WAIT).expect("a session").unwrap()
    }

    /// Follows `session`: what its head says, and the draft it holds when it
    /// holds one.
    fn follow(&mut self, session: &str) {
        self.connection.take(Up::Subscribe {
            session: session.into(),
            after: None,
        });

        loop {
            match Self::heard(&self.down) {
                Down::Event {
                    event: Event::Head { .. },
                    ..
                } => return,
                Down::Event {
                    event: Event::Fault(fault),
                    ..
                } => panic!("the owner refused the subscribe: {fault}"),
                _ => {}
            }
        }
    }

    /// The draft told with the head of the session just followed: the head
    /// and the draft are one burst, and what comes between them is read and
    /// passed over until the draft or the deadline. A session with no draft
    /// tells none at all, which is read on the session's own file rather than
    /// waited out here.
    fn held(&mut self) -> Option<(String, usize, u64, String)> {
        let deadline = Instant::now() + WAIT;

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(down) = self.down.recv_timeout(left) else {
                return None;
            };

            match down {
                Down::Event {
                    event:
                        Event::Draft {
                            text,
                            caret,
                            revision,
                            by,
                        },
                    ..
                } => return Some((text, caret, revision, by)),
                // Another message of the same burst: the draft may follow it.
                _ => continue,
            }
        }
    }

    /// Keeps `text` as the draft of `session`, as a client's save does, from
    /// the revision `from` of the draft it was written from.
    fn keep(&mut self, session: &str, text: &str, caret: usize, from: u64) {
        self.connection.take(Up::Draft {
            tag: 9,
            session: session.into(),
            text: text.into(),
            caret,
            from,
        });
    }

    /// The revision the owner holds the draft of `session` under.
    fn revision(&self, session: &str) -> u64 {
        let dir = lh_host::file::Directory::open(&self.dir.0.path().join("sessions").join(session))
            .unwrap();

        lh_daemon::draft::read(&dir).map_or(0, |draft| draft.revision)
    }

    /// The draft every client following `session` is told it holds, once
    /// the state it was told of changes.
    fn drafted(&mut self) -> (String, usize, String) {
        loop {
            if let Down::Event {
                event: Event::Draft {
                    text, caret, by, ..
                },
                ..
            } = Self::heard(&self.down)
            {
                return (text, caret, by);
            }
        }
    }
}

/// The draft file of `session`, as the daemon keeps it.
fn draft_of(owner: &Owner, session: &str) -> PathBuf {
    owner
        .dir
        .0
        .path()
        .join("sessions")
        .join(session)
        .join(lh_daemon::draft::NAME)
}

#[test]
fn a_draft_is_kept_beside_the_session_and_is_there_after_the_owner_dies() {
    let mut owner = Owner::new(Dir::new());
    let session = owner.created();
    owner.follow(&session);
    // A session nobody typed in holds none, which its directory says: the
    // head is all that is told of it.
    assert_eq!(owner.draft_of_text(&session), None);

    owner.keep(&session, "half a thought", 4, 0);

    // The client that saved it is told what the owner keeps, as every client
    // following the session is.
    assert_eq!(owner.drafted(), ("half a thought".into(), 4, CLIENT.into()));

    let dir = lh_host::file::Directory::open(draft_of(&owner, &session).parent().unwrap()).unwrap();
    let kept = lh_daemon::draft::read(&dir).unwrap();
    assert_eq!(kept.text, "half a thought");
    assert_eq!(kept.caret, 4);
    assert_eq!(kept.revision, 1);

    // The owner dies: what it held is on disk, and the next one reads it and
    // tells a client that opens the session.
    let dir = owner.stop(&session);
    let mut owner = Owner::new(dir);
    owner.follow(&session);

    // What the session holds is told with its head, and by no one this
    // owner knows: the client that wrote it is a client of another life.
    assert_eq!(
        owner.held(),
        Some(("half a thought".into(), 4, 1, String::new()))
    );
}

#[test]
fn nothing_of_the_session_is_a_record_and_a_session_is_not_told_of_a_draft_it_has_none_of() {
    let mut owner = Owner::new(Dir::new());
    let session = owner.created();

    // A session nobody typed in holds no file, and a client that follows it
    // is told no draft.
    assert!(!draft_of(&owner, &session).exists());
    owner.follow(&session);
    assert_eq!(owner.draft_of_text(&session), None);

    // Typing, then clearing, leaves none behind either.
    owner.keep(&session, "gone", 4, 0);
    assert_eq!(owner.drafted().0, "gone");
    owner.keep(&session, "", 0, 1);
    assert_eq!(owner.drafted().0, "");
    assert!(!draft_of(&owner, &session).exists());
}

#[test]
fn a_draft_over_what_a_prompt_holds_is_refused_and_the_one_kept_stays() {
    let mut owner = Owner::new(Dir::new());
    let session = owner.created();
    owner.follow(&session);
    owner.keep(&session, "the one kept", 3, 0);
    assert_eq!(owner.drafted().0, "the one kept");

    // The most a prompt holds is the most a draft holds.
    let too_long = "x".repeat(DRAFT_LIMIT + 1);
    owner.connection.take(Up::Draft {
        tag: 21,
        session: session.clone(),
        text: too_long,
        caret: 0,
        from: 1,
    });

    let Down::Failed { tag, error } = owner.next() else {
        panic!("a refused draft is answered");
    };
    assert_eq!(tag, 21);
    assert_eq!(error.code, "InvalidDraft");
    assert_eq!(
        owner.draft_of_text(&session).as_deref(),
        Some("the one kept")
    );

    // The limit itself is taken: a draft is a prompt that nothing has.
    let longest = "y".repeat(DRAFT_LIMIT);
    owner.connection.take(Up::Draft {
        tag: 22,
        session: session.clone(),
        text: longest.clone(),
        caret: DRAFT_LIMIT,
        from: 1,
    });
    assert_eq!(owner.drafted(), (longest, DRAFT_LIMIT, CLIENT.into()));
}

#[test]
fn a_session_put_away_keeps_its_draft_and_a_deleted_one_loses_it() {
    let mut owner = Owner::new(Dir::new());
    let (away, gone) = (owner.created(), owner.created());
    owner.follow(&away);
    owner.keep(&away, "for later", 9, 0);
    assert_eq!(owner.drafted().0, "for later");

    // A draft is told only to whoever follows that session.
    owner.connection.take(Up::Leave {
        session: away.clone(),
    });
    owner.connection.take(Up::Subscribe {
        session: gone.clone(),
        after: None,
    });
    owner.keep(&gone, "for never", 0, 0);
    assert_eq!(owner.drafted().0, "for never");

    let (reply, done) = channel();
    let post = Post::Archive {
        id: away.clone(),
        back: false,
        reply: reply.into(),
    };
    owner.inbox.send(post).ok().unwrap();
    done.recv_timeout(WAIT).expect("an archive").unwrap();

    // Putting it away moves nothing: the draft stays in the session's own
    // directory, where the session is still reached.
    assert!(draft_of(&owner, &away).exists());
    assert!(
        owner
            .dir
            .0
            .path()
            .join("sessions")
            .join(&away)
            .join("archived")
            .is_file()
    );

    // Back it comes, with the draft it was put away with.
    let (reply, done) = channel();
    let post = Post::Archive {
        id: away.clone(),
        back: true,
        reply: reply.into(),
    };
    owner.inbox.send(post).ok().unwrap();
    done.recv_timeout(WAIT).expect("a restore").unwrap();
    assert!(draft_of(&owner, &away).exists());

    // A delete takes the draft with every other file of the session.
    let (reply, done) = channel();
    let post = Post::Delete {
        id: gone.clone(),
        reply: reply.into(),
    };
    owner.inbox.send(post).ok().unwrap();
    done.recv_timeout(WAIT).expect("a delete").unwrap();
    assert!(!draft_of(&owner, &gone).exists());
    assert!(!owner.dir.0.path().join("sessions").join(&gone).exists());
}

#[test]
fn a_save_from_another_draft_is_answered_with_the_one_held_and_replaces_nothing() {
    let mut owner = Owner::new(Dir::new());
    let session = owner.created();
    owner.follow(&session);

    // One connection types and saves: the owner holds it under revision 1.
    owner.keep(&session, "mine", 4, 0);
    assert_eq!(
        owner.drafted(),
        ("mine".into(), 4, CLIENT.into()),
        "the save is taken"
    );
    assert_eq!(owner.revision(&session), 1);

    // Another one, that never saw it, saves from the draft it knows: none.
    owner.keep(&session, "theirs", 6, 0);
    let Down::DraftConflict {
        session: told,
        text,
        caret,
        revision,
    } = owner.next()
    else {
        panic!("a save from another draft is answered with the one held");
    };
    assert_eq!(told, session);
    assert_eq!((text.as_str(), caret, revision), ("mine", 4, 1));

    // Nothing was replaced, and nothing of what the second one typed is lost:
    // the two are joined, and the join is a save from the revision it was
    // sent the held draft under.
    assert_eq!(owner.draft_of_text(&session).as_deref(), Some("mine"));
    owner.keep(&session, "mine\n\ntheirs", 11, 1);
    assert_eq!(owner.drafted().0, "mine\n\ntheirs");
    assert_eq!(owner.revision(&session), 2);

    // A save from the revision the owner does not hold is answered the same,
    // however old it is: nothing is taken on a draft that moved.
    owner.keep(&session, "stale", 5, 1);
    let Down::DraftConflict { text, revision, .. } = owner.next() else {
        panic!("a stale save is answered");
    };
    assert_eq!((text.as_str(), revision), ("mine\n\ntheirs", 2));
    assert_eq!(
        owner.draft_of_text(&session).as_deref(),
        Some("mine\n\ntheirs")
    );
}

/// A save that says nothing of the draft the owner held does not drop it: the
/// text it replaces is kept with the prompts written before, as one nobody
/// sent, so that the person can take it again.
#[test]
fn a_draft_a_save_replaces_is_kept_in_recall() {
    let mut owner = Owner::new(Dir::new());
    let session = owner.created();
    owner.follow(&session);

    let recall = |owner: &mut Owner| {
        owner.connection.take(Up::Recall { tag: 41 });
        let Down::Recall { prompts, .. } = owner.next() else {
            panic!("recall is answered");
        };

        prompts
    };

    owner.keep(&session, "the one nobody read", 0, 0);
    assert_eq!(owner.drafted().0, "the one nobody read");
    assert!(recall(&mut owner).is_empty(), "nothing was replaced yet");

    // A save that says nothing of it: the held text is kept first, and then
    // the new one, and nothing a person typed is dropped to make room.
    owner.keep(&session, "another thought", 0, 1);
    assert_eq!(owner.drafted().0, "another thought");
    assert_eq!(
        recall(&mut owner),
        [lh_client::protocol::Recalled {
            text: "the one nobody read".into(),
            unsent: true,
        }]
    );

    // A save that goes on from it says nothing was replaced.
    owner.keep(&session, "another thought, and more", 0, 2);
    assert_eq!(owner.drafted().0, "another thought, and more");
    assert_eq!(
        recall(&mut owner).len(),
        1,
        "a continuation replaces nothing"
    );
}

#[test]
fn a_draft_no_session_takes_is_answered_as_not_kept() {
    let mut owner = Owner::new(Dir::new());
    owner.created();

    // Nowhere to keep it: the client is told it was not kept, and nothing is
    // written where no session is.
    owner.connection.take(Up::Draft {
        tag: 31,
        session: "aaaa0000bbbb1111".into(),
        text: "where does this go".into(),
        caret: 0,
        from: 0,
    });

    let Down::Failed { tag, error } = owner.next() else {
        panic!("a draft no session took is answered");
    };
    assert_eq!(tag, 31);
    assert!(
        !owner
            .dir
            .0
            .path()
            .join("sessions")
            .join("aaaa0000bbbb1111")
            .exists(),
        "no session, no draft"
    );
    assert!(!error.code.is_empty());
}

impl Owner {
    /// The text the session's draft file holds, if it holds one.
    fn draft_of_text(&self, session: &str) -> Option<String> {
        let dir = lh_host::file::Directory::open(&self.dir.0.path().join("sessions").join(session))
            .ok()?;

        Some(lh_daemon::draft::read(&dir)?.text)
    }
}
