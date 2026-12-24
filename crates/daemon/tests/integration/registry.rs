//! The registry: first with sessions the test plays itself, so every report
//! comes when the test says; then with real actors on their threads.
use lh_client::{
    protocol::{Down, Event, Glance, PARENT_CLIENT},
    record::{Outcome, PREVIEW_LIMIT},
    roster::{Attention, Brief, Ended},
};
use lh_core::{
    error::{Error, Result},
    record::{Dispatch, InputOrigin},
    status::Phase,
    time::Moment,
};
use lh_daemon::{
    actor::{Handle, Mail, Report},
    registry::{
        Host, Post, Registry, SEEN, SHUTDOWN_WAIT, Start,
        agents::{Ask, Reply, Sent},
    },
};
use lh_host::clock::Clock;
use lh_session::machine::Input;
use std::{
    fs,
    sync::{
        Arc,
        mpsc::{Receiver, channel, sync_channel},
    },
};

use super::common::*;

fn at(ms: u64) -> Moment {
    Moment::from_millis(ms)
}

/// The briefs a list was sent last.
fn listed(list: &Receiver<Down>) -> Vec<Brief> {
    match list.try_recv() {
        Ok(Down::Briefs { briefs }) => briefs,
        other => panic!("briefs, not {other:?}"),
    }
}

/// A reply that lands in a channel.
pub(super) fn reply() -> (Reply, Receiver<std::result::Result<String, String>>) {
    let (sender, receiver) = channel();
    let reply: Reply = Box::new(move |text| {
        let _ = sender.send(text);
    });

    (reply, receiver)
}

pub(super) fn send(
    parent: &str,
    name: &str,
    prompt: &str,
    record: u64,
    limit: usize,
    reply: Reply,
) -> Post {
    let call = format!("call-{record}");

    Post::Agent {
        parent: parent.into(),
        ask: Ask::Send(Box::new(Sent {
            name: name.into(),
            profile: "reviewer".into(),
            model: None,
            effort: None,
            prompt: prompt.into(),
            directory: "/".into(),
            dispatch: Dispatch {
                turn: 1,
                tool_call_id: call,
                parent_bytes: record,
            },
            attachment: None,
            grant: Arc::new(lh_core::grant::Grant::root(
                lh_core::grant::Tree {
                    auto: true,
                    running: limit as u32,
                    attended: false,
                },
                grant(true).own,
            )),
        })),
        reply,
    }
}

pub(super) fn stop(parent: &str, name: &str, reply: Reply) -> Post {
    Post::Agent {
        parent: parent.into(),
        ask: Ask::Stop { name: name.into() },
        reply,
    }
}

/// How a played session stands: idle, and it has taken the mail up to `mark`.
pub(super) fn idle(mark: u64) -> Report {
    Report {
        glance: Glance {
            profile: "reviewer".into(),
            ..Glance::default()
        },
        attended: true,
        context_tokens: None,
        context_used: None,
        phase: None,
        call: None,
        asked: None,
        ended: None,
        answer: None,
        views: 0,
        mark,
        gone: false,
        saved: true,
        fault: None,
    }
}

fn running(mark: u64) -> Report {
    Report {
        phase: Some(Phase::Thinking),
        ..idle(mark)
    }
}

fn done(mark: u64, seq: u64, answer: &str) -> Report {
    let mut report = idle(mark);
    report.glance.turns = 1;
    report.ended = Some(Ended {
        seq,
        outcome: Outcome::Completed,
        error: None,
        said: None,
        resets_ms: None,
        resume_ms: None,
    });
    report.answer = Some(Arc::from(answer));
    report
}

struct Stage {
    dir: Dir,
    registry: Registry<Played>,
    posts: Receiver<Post>,
    root: String,
}

impl Stage {
    /// A registry with one session in it, which has said it is idle.
    fn new(budget: usize) -> Self {
        let dir = Dir::new();
        let (registry, posts) = Registry::new(dir.0.path().to_owned(), Played::default(), budget);

        let mut stage = Self {
            dir,
            registry,
            posts,
            root: String::new(),
        };

        let (sender, made) = channel();
        let profile = "default".into();
        stage.post(Post::Create {
            tree: None,
            directory: None,
            id: None,
            profile,
            shells: Vec::new(),
            reply: sender.into(),
            model: None,
            effort: None,
            archived: false,
        });

        stage.root = made.recv().unwrap().unwrap();
        stage.says(&stage.root.clone(), idle(0));
        stage
    }

    fn post(&mut self, post: Post) {
        assert!(self.registry.deliver(post, at(0)));
        self.pump(0);
    }

    /// Delivers what the sessions reported.
    fn pump(&mut self, ms: u64) {
        while let Ok(post) = self.posts.try_recv() {
            assert!(self.registry.deliver(post, at(ms)));
        }
    }

    /// Holds completion answers before storage, so a test can assert the parent
    /// sees nothing until the filesystem slot is given.
    fn defer_storage(&mut self) {
        self.registry.fs_most(0);
    }

    /// Starts the next completion answer's storage job and delivers its result.
    fn store_one(&mut self) {
        self.registry.fs_most(1);
        assert!(self.registry.deliver(Post::Tick, at(0)));
        loop {
            let post = self.posts.recv_timeout(lh_testkit::HANG);
            let post = post.expect("the answer is never stored");
            if matches!(post, Post::CompletionStored { .. }) {
                self.registry.fs_most(0);
                assert!(self.registry.deliver(post, at(0)));
                self.pump(0);
                return;
            }
            assert!(self.registry.deliver(post, at(0)));
            self.pump(0);
        }
    }

    fn child(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    /// The played session `id` reports.
    fn says(&mut self, id: &str, report: Report) {
        (self.registry.host().watchers[id])(report);
        self.pump(0);
    }

    /// What the session `id` was mailed since the last look. It takes
    /// what it is sent.
    fn mailed(&mut self, id: &str) -> Vec<String> {
        let mail = self.registry.host().mail[id].try_iter();

        mail.map(|mail| match mail {
            Mail::Input(Input::Prompt { text, .. }) => format!("prompt {text}"),
            Mail::Submit {
                input: Input::Prompt { text, .. },
                mut taken,
                ..
            } => {
                taken.send(Ok(()));
                format!("prompt {text}")
            }
            Mail::Submit {
                input: Input::Continue { .. },
                mut taken,
                ..
            } => {
                taken.send(Ok(()));
                "continue".into()
            }
            Mail::Input(Input::Stop) => "stop".into(),
            Mail::Input(Input::Due) => "due".into(),
            Mail::Input(Input::Completed(completion)) => {
                format!(
                    "completed {} {}\\n{}",
                    completion.child, completion.load, completion.preview
                )
            }
            Mail::Input(_) | Mail::Submit { .. } => "input".into(),
            Mail::Warm { .. } => "warm".into(),
            Mail::Draft { text, .. } => format!("draft {text}"),
            Mail::Upload { name, .. } => format!("upload {name}"),
            Mail::Subscribe { .. } => "subscribe".into(),
            Mail::Leave => "leave".into(),
            Mail::Read { .. } => "read".into(),
            Mail::Mark(mark) => format!("mark {mark}"),
            Mail::Retire => "retire".into(),
            Mail::Close => "close".into(),
            Mail::Context { .. } => "context".into(),
            Mail::Limits { .. } => "limits".into(),
        })
        .collect()
    }

    fn starts(&mut self, id: &str) -> usize {
        let started = &self.registry.host().started;
        started.iter().filter(|(other, _)| other == id).count()
    }
}

#[test]
fn mail_starts_its_session_and_a_view_of_none_is_told() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    assert_eq!(
        stage.registry.host().started,
        [(root.clone(), Some("default".into()))]
    );

    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Subscribe {
            after: None,
            view: view.into(),
        },
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "hello"),
    });
    assert_eq!(stage.mailed(&root), ["subscribe", "prompt hello", "mark 1"]);

    let (view, events) = sync_channel(8);
    stage.post(Post::Mail {
        id: "nobody".into(),
        mail: Mail::Subscribe {
            after: None,
            view: view.into(),
        },
    });

    let Ok(Event::Fault(fault)) = events.try_recv() else {
        panic!("a fault");
    };
    assert!(fault.code.contains("UnknownSession"), "{fault}");

    // A session by a name of the caller's is made once, then only found.
    for _ in 0..2 {
        let (sender, made) = channel();
        stage.post(Post::Create {
            tree: None,
            directory: None,
            id: Some("named".into()),
            profile: "default".into(),
            shells: Vec::new(),
            reply: sender.into(),
            model: None,
            effort: None,
            archived: false,
        });
        assert_eq!(made.recv().unwrap().unwrap(), "named");
    }
    assert_eq!(stage.starts("named"), 1);

    let (sender, made) = channel();
    stage.post(Post::Create {
        tree: None,
        directory: None,
        id: Some("a/child".into()),
        profile: "default".into(),
        shells: Vec::new(),
        reply: sender.into(),
        model: None,
        effort: None,
        archived: false,
    });
    assert!(made.recv().unwrap().is_err());
}

#[test]
fn a_session_in_which_something_runs_is_not_deleted() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    stage.says(&root, running(0));

    let (sender, done) = channel();
    stage.post(Post::Delete {
        id: root.clone(),
        reply: sender.into(),
    });

    assert_eq!(done.try_recv().unwrap().unwrap_err().name(), "SessionRuns");
    assert!(stage.dir.0.path().join(&root).is_dir());
}

#[test]
fn a_send_is_answered_by_the_child_or_for_it_when_it_is_gone() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    // Only the child can say that it may not be started so.
    let (told, said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    let review = stage.child("review");
    for mail in stage.registry.host().mail[&review].try_iter() {
        if let Mail::Submit { mut taken, .. } = mail {
            taken.send(Err(lh_client::protocol::WireError::from(
                &lh_core::Error::new("NotStartable"),
            )));
        }
    }
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        "review did not take the message: NotStartable"
    );

    // A message nobody took is answered all the same.
    let (told, said) = reply();
    stage.post(send(&root, "other", "look", 9, 4, told));

    let other = stage.child("other");
    drop(
        stage.registry.host().mail[&other]
            .try_iter()
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        "other did not take the message: SessionGone"
    );
}

#[test]
fn a_send_makes_the_child_and_keys_its_prompt_by_the_parents_record() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    let (told, said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    assert_eq!(stage.starts(&review), 1);
    assert_eq!(
        stage.registry.host().started[1].1.as_deref(),
        Some("reviewer")
    );

    let mut mail: Vec<_> = stage.registry.host().mail[&review].try_iter().collect();
    let [
        Mail::Submit {
            input:
                Input::Prompt {
                    attended: false,
                    grant: Some(_),
                    client,
                    key,
                    origin,
                    ..
                },
            taken,
            ..
        },
        Mail::Mark(1),
    ] = &mut mail[..]
    else {
        panic!("a prompt and its mark");
    };
    assert_eq!((client.as_str(), *key), (PARENT_CLIENT, 7));
    assert!(matches!(origin, InputOrigin::Parent { dispatch } if dispatch.parent_bytes == 7));

    // The call is answered once the child has taken the message.
    assert!(said.try_recv().is_err());
    taken.send(Ok(()));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer) is on it\n"
    );

    // While a child is in a turn, another send queues behind it rather than
    // being refused with a busy answer.
    let (told, said) = reply();
    stage.post(send(&root, "review", "and this", 9, 4, told));
    let mut mail: Vec<_> = stage.registry.host().mail[&review].try_iter().collect();
    let [
        Mail::Submit {
            input: Input::Prompt { text, .. },
            taken,
            ..
        },
        Mail::Mark(2),
    ] = &mut mail[..]
    else {
        panic!("the second prompt and its mark");
    };
    assert_eq!(text, "and this");
    assert!(said.try_recv().is_err());
    taken.send(Ok(()));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer) is on it\n"
    );

    // Only so many children run at once.
    let (told, said) = reply();
    stage.post(send(&root, "other", "look too", 11, 1, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        format!(
            "1 agents already running under {}, the most its profile allows",
            stage.root
        )
    );
    assert_eq!(stage.starts(&stage.child("other")), 0);
}

#[test]
fn a_child_completion_is_stored_and_mailed_to_its_parent() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));
    let (told, sent) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&review), ["prompt look", "mark 1"]);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&review, running(1));

    // The answer reaches the parent only after its object is stored.
    stage.defer_storage();
    stage.says(&review, done(1, 6, "it is fine"));
    assert!(stage.mailed(&root).is_empty());

    stage.store_one();
    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [Mail::Input(Input::Completed(completion)), Mail::Mark(1)] = &mail[..] else {
        panic!("a completion input and its mark");
    };
    assert_eq!(completion.child, "review");
    assert_eq!(completion.header, "review (reviewer): done · 1 turn");
    assert_eq!(completion.load, "agent-review-6");
    assert_eq!(completion.bytes, "it is fine".len() as u64);
    assert_eq!(completion.preview, "it is fine");
    assert_eq!(completion.problem, None);
    let value = completion.value.as_ref().expect("the answer was stored");
    assert_eq!(value.bytes, "it is fine".len() as u64);

    use std::io::Read;
    let root_dir = stage.dir.0.path().join(&root);
    let objects = lh_host::objects::Objects::open(&root_dir).unwrap();
    let mut raw = String::new();
    objects
        .read(value)
        .unwrap()
        .read_to_string(&mut raw)
        .unwrap();
    assert_eq!(raw, "it is fine");

    // The same ended turn is not told again.
    stage.says(&review, done(1, 6, "it is fine"));
    assert!(stage.mailed(&root).is_empty());
}

#[test]
fn several_children_complete_in_order_with_distinct_loads() {
    let mut stage = Stage::new(8);
    let (root, a, b) = (stage.root.clone(), stage.child("a"), stage.child("b"));
    for (name, record) in [("a", 1), ("b", 2)] {
        let (told, sent) = reply();
        stage.post(send(&root, name, "work", record, 4, told));
        stage.mailed(&stage.child(name));
        assert!(sent.try_recv().unwrap().is_ok());
        stage.says(&stage.child(name), running(1));
    }

    stage.defer_storage();
    stage.says(&a, done(1, 6, "first a"));
    stage.says(&b, done(1, 8, "first b"));
    assert!(stage.mailed(&root).is_empty());

    for (name, seq, preview) in [("a", 6, "first a"), ("b", 8, "first b")] {
        stage.store_one();
        let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
        let [Mail::Input(Input::Completed(completion)), Mail::Mark(_)] = &mail[..] else {
            panic!("one completion for {name}");
        };
        assert_eq!(completion.child, name);
        assert_eq!(completion.load, format!("agent-{name}-{seq}"));
        assert_eq!(completion.preview, preview);
    }
}

#[test]
fn an_external_cancel_is_a_completion_and_a_parent_stop_is_not() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));
    let (told, sent) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    stage.mailed(&review);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&review, running(1));

    // A person stops the child directly: its end is news to its parent.
    stage.post(Post::Stop {
        id: review.clone(),
        children: false,
    });
    assert_eq!(stage.mailed(&review), ["stop", "mark 2"]);
    let mut cancelled = done(2, 9, "");
    cancelled.answer = None;
    cancelled.ended.as_mut().unwrap().outcome = Outcome::Cancelled;

    stage.defer_storage();
    stage.says(&review, cancelled);
    stage.store_one();
    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [Mail::Input(Input::Completed(completion)), Mail::Mark(_)] = &mail[..] else {
        panic!("the cancelled child is a completion");
    };
    assert_eq!(completion.header, "review (reviewer): stopped · 1 turn");
    assert_eq!(completion.preview, "(no answer)");

    // A child stopped by its parent's own stop call is already known to it.
    let other = stage.child("other");
    let (told, sent) = reply();
    stage.post(send(&root, "other", "work", 8, 4, told));
    stage.mailed(&other);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&other, running(1));

    let (told, stopped) = reply();
    stage.post(stop(&root, "other", told));
    assert_eq!(stopped.try_recv().unwrap().unwrap(), "other is stopping\n");
    assert_eq!(stage.mailed(&other), ["stop", "mark 2"]);

    let mut stopped_done = done(2, 4, "half");
    stopped_done.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&other, stopped_done);
    assert!(stage.mailed(&root).is_empty());
}

#[test]
fn a_tree_stop_does_not_make_a_stopped_child_a_completion() {
    let mut stage = Stage::new(8);
    let (root, child) = (stage.root.clone(), stage.child("child"));
    stage.says(&root, running(1));

    let (told, sent) = reply();
    stage.post(send(&root, "child", "work", 7, 4, told));
    stage.mailed(&child);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&child, running(1));

    // Stopping the root stops the child under it too.
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.mailed(&root), ["stop", "mark 1"]);
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);

    let mut root_done = done(1, 10, "");
    root_done.answer = None;
    root_done.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&root, root_done);

    let mut child_done = done(2, 11, "half");
    child_done.answer = None;
    child_done.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&child, child_done);
    assert!(
        stage.mailed(&root).is_empty(),
        "a child stopped with its ancestor's tree is no completion"
    );
}

#[test]
fn a_completion_wakes_a_retired_parent() {
    let mut stage = Stage::new(1);
    let (root, review) = (stage.root.clone(), stage.child("review"));
    let (told, sent) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&root), ["retire"]);
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);
    stage.mailed(&review);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&review, running(1));
    assert_eq!(stage.starts(&root), 1);

    stage.defer_storage();
    stage.says(&review, done(1, 6, "wake up"));
    stage.store_one();

    assert_eq!(stage.starts(&root), 2);
    assert_eq!(stage.registry.host().started[2], (root.clone(), None));
    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    assert!(matches!(
        &mail[..],
        [
            Mail::Input(Input::Completed(completion)),
            Mail::Mark(_),
        ] if completion.child == "review" && completion.load == "agent-review-6"
    ));
}

#[test]
fn a_shutdown_stops_at_its_deadline_when_a_session_never_does() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    let deadline = at(SHUTDOWN_WAIT.as_millis() as u64);

    // The session keeps a turn running, and never says it is idle.
    stage.says(&root, running(0));

    assert!(stage.registry.deliver(Post::Shutdown, at(0)));
    assert_eq!(stage.registry.deadline(), Some(deadline));
    assert_eq!(stage.mailed(&root), ["stop", "mark 1"]);

    // Before the deadline the registry still waits for it.
    assert!(
        stage
            .registry
            .deliver(Post::Tick, at(deadline.millis() - 1))
    );
    assert!(stage.mailed(&root).is_empty());

    // At the deadline it closes what is left, busy or not.
    assert!(!stage.registry.deliver(Post::Tick, deadline));
    assert_eq!(stage.mailed(&root), ["close"]);
}

/// The report of a session that failed on a limit and goes on at `resume`.
fn limited(mark: u64, clock: &Clock, resume: Option<u64>) -> Report {
    let mut report = done(mark, 7, "");
    let ended = report.ended.as_mut().unwrap();
    let at = |ms| clock.wall().after(ms);

    ended.outcome = Outcome::Failed;
    ended.resets_ms = Some(at(HOUR));
    ended.resume_ms = resume.map(at);
    report
}

const HOUR: u64 = 60 * 60 * 1000;

fn rests(stage: &mut Stage) -> bool {
    let (sender, answer) = channel();

    stage.registry.deliver(Post::Rest(sender.into()), at(0));
    answer.recv().unwrap()
}

#[test]
fn a_session_that_waits_for_a_reset_is_called_once_and_keeps_the_owner_here() {
    let clock = Clock::test(None);
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    stage.registry.wakes_by(&clock);

    stage.says(&root, limited(0, &clock, Some(HOUR)));
    assert!(!rests(&mut stage), "nobody else would wake it");

    // The wall is looked at now and then: a machine that slept is not late by
    // as long as it slept.
    let look = stage.registry.deadline().unwrap();
    assert!(look.since(clock.moment()) <= 60_000);

    stage.post(Post::Tick);
    assert!(stage.mailed(&root).is_empty(), "before its time");

    clock.advance(std::time::Duration::from_millis(HOUR));
    stage.post(Post::Tick);
    assert_eq!(stage.mailed(&root)[0], "due");

    // One that could not go on says it still waits: it is not called again.
    let mut same = limited(1, &clock, Some(0));
    same.ended.as_mut().unwrap().resume_ms = Some(clock.wall());
    stage.says(&root, same);
    stage.post(Post::Tick);
    assert!(stage.mailed(&root).is_empty());
    assert_eq!(stage.registry.deadline(), None);
}

#[test]
fn a_session_no_longer_waiting_is_not_called_and_lets_the_owner_rest() {
    let clock = Clock::test(None);
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    stage.registry.wakes_by(&clock);

    stage.says(&root, limited(0, &clock, Some(HOUR)));
    stage.says(&root, limited(0, &clock, None));
    clock.advance(std::time::Duration::from_millis(HOUR));
    stage.post(Post::Tick);

    assert!(stage.mailed(&root).is_empty());
    assert!(rests(&mut stage));
}

/// A connection posts a continue and then a stop for one session: the stop
/// goes in after the continue it followed, whichever of the session's own
/// states the two find it in.
#[test]
fn a_continue_then_a_stop_stops_the_turn_it_began_even_while_the_session_wakes() {
    let mut stage = Stage::new(1);
    let root = stage.root.clone();

    // Another turn runs, so the idle session is asked to go: what comes for
    // it now waits for the actor that is leaving.
    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&root), ["retire"]);

    // One connection, in the order it posted them: going on, then the stop.
    let (taken, _told) = channel();
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Submit {
            input: Input::Continue { attended: false },
            load: Vec::new(),
            attached: Vec::new(),
            uploads: Vec::new(),
            mark: 0,
            taken: taken.into(),
        },
    });
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(
        stage.mailed(&root),
        [""; 0],
        "nothing of a waking session's moves"
    );

    // It comes back, and reads both in the order they came: the turn the
    // continue began is the one the stop is for.
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);

    assert_eq!(stage.starts(&root), 2);
    assert_eq!(
        stage.mailed(&root),
        ["continue", "mark 1", "stop", "mark 2"]
    );

    // A stop for a session that is idle and owes nothing is no turn's: over
    // the budget it is asked to go as any idle session is, and the stop adds
    // nothing to that, and starts nothing.
    let mut ended = idle(2);
    ended.glance.turns = 1;
    ended.ended = Some(Ended {
        seq: 6,
        outcome: Outcome::Completed,
        error: None,
        said: None,
        resets_ms: None,
        resume_ms: None,
    });
    stage.says(&root, ended);
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.mailed(&root), ["retire"]);
    assert_eq!(
        stage.starts(&root),
        2,
        "an idle session is not started to stop it"
    );
}

#[test]
fn past_the_budget_the_idle_retire_and_their_mail_waits_for_the_answer() {
    let mut stage = Stage::new(1);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    // Two live, and one of them runs: the idle one is asked to go.
    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&root), ["retire"]);

    // Mail for it meanwhile waits: it may be read by nobody.
    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Subscribe {
            after: None,
            view: view.into(),
        },
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "hello"),
    });
    assert_eq!(stage.mailed(&root), [""; 0]);

    // It went: what waited starts it again, from its log.
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);

    assert_eq!(stage.starts(&root), 2);
    assert_eq!(stage.registry.host().started[2], (root.clone(), None));
    assert_eq!(stage.mailed(&root), ["subscribe", "prompt hello", "mark 1"]);

    // Both run now: nobody is asked.
    stage.says(&root, running(1));
    stage.says(&review, running(1));
    assert_eq!(stage.mailed(&review), ["prompt look", "mark 1"]);

    // The child is done. It is asked, and says no: somebody views it.
    stage.says(&review, done(1, 6, "fine"));
    assert_eq!(stage.mailed(&review), ["retire"]);

    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: review.clone(),
        mail: Mail::Subscribe {
            after: None,
            view: view.into(),
        },
    });

    let mut viewed = done(1, 6, "fine");
    viewed.views = 1;
    stage.says(&review, viewed);

    // It got what waited, and is not asked again and again.
    assert_eq!(stage.mailed(&review), ["subscribe", "mark 1"]);
    assert_eq!(stage.starts(&review), 1);
}

#[test]
fn a_brief_goes_to_the_lists_when_it_changes_and_seen_is_kept_on_disk() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    let (list, briefs) = sync_channel::<Down>(8);
    stage.post(Post::Watch(list.into()));

    let all = listed(&briefs);
    assert_eq!(all.len(), 1);
    assert_eq!(
        (all[0].id.as_str(), all[0].attention()),
        (root.as_str(), Attention::Idle)
    );

    stage.says(&root, running(0));
    assert_eq!(listed(&briefs)[0].attention(), Attention::Running);

    // The same again is no news.
    stage.says(&root, running(0));
    assert!(briefs.try_recv().is_err());

    stage.says(&root, done(0, 6, "fine"));
    assert_eq!(listed(&briefs)[0].attention(), Attention::Unseen);

    stage.post(Post::Seen {
        id: root.clone(),
        seq: 6,
    });
    let brief = listed(&briefs).remove(0);
    assert_eq!((brief.seen, brief.attention()), (Some(6), Attention::Idle));

    let mark = stage.dir.0.path().join(&root).join(SEEN);
    assert_eq!(fs::read_to_string(mark).unwrap(), "6\n");

    // Another daemon reads the mark with the session.
    let path = stage.dir.0.path().to_owned();
    let (mut registry, _posts) = Registry::new(path, Played::default(), 8);

    let report = Box::new(done(0, 6, "fine"));
    registry.deliver(
        Post::Report {
            id: root.clone(),
            life: 0,
            report,
        },
        at(0),
    );

    let (list, briefs) = sync_channel::<Down>(8);
    registry.deliver(Post::Watch(list.into()), at(0));
    assert_eq!(listed(&briefs)[0].seen, Some(6));
}

#[test]
fn a_brief_says_the_model_window_its_report_states() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    let (list, briefs) = sync_channel::<Down>(8);
    stage.post(Post::Watch(list.into()));
    let _ = listed(&briefs);

    let mut report = idle(0);
    report.context_tokens = Some(200_000);
    stage.says(&root, report);

    assert_eq!(listed(&briefs)[0].context_tokens, Some(200_000));
}

#[test]
fn a_session_stays_where_it_is_while_anything_runs_in_it() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    let archive = |stage: &mut Stage, id: &str, back: bool| {
        let (sender, done) = channel();
        stage.post(Post::Archive {
            id: id.into(),
            back,
            reply: sender.into(),
        });

        done.recv().unwrap().map_err(|error| error.report(false))
    };
    let delete = |stage: &mut Stage, id: &str| {
        let (sender, done) = channel();
        stage.post(Post::Delete {
            id: id.into(),
            reply: sender.into(),
        });

        let failed: Error = done.recv().unwrap().unwrap_err();
        failed.report(false)
    };

    // Its agent runs, though the session itself is idle.
    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    // Putting it away and bringing it back are asked of a running session
    // too: each writes or removes the marker and moves nothing.
    assert_eq!(archive(&mut stage, &root, false), Ok(()));
    assert!(stage.dir.0.path().join(&root).join("archived").is_file());
    assert_eq!(archive(&mut stage, &root, true), Ok(()));
    assert!(!stage.dir.0.path().join(&root).join("archived").exists());
    assert!(stage.dir.0.path().join(&root).is_dir());

    // Delete still refuses what runs, and names the first thing that does.
    assert_eq!(
        delete(&mut stage, &root),
        format!("SessionRuns: {review} is running; stop it first")
    );
    assert_eq!(
        archive(&mut stage, &review, false).unwrap_err(),
        "NotARootSession: an agent goes with the session that began it"
    );
    assert!(
        archive(&mut stage, "nobody", false)
            .unwrap_err()
            .starts_with("UnknownSession")
    );

    assert!(stage.dir.0.path().join(&root).is_dir());
    assert!(stage.mailed(&root).is_empty());
}

#[test]
fn a_parent_sends_and_completions_wake_while_idle_sessions_retire() {
    let dir = Dir::new();
    let root_log = |root: &str| dir.0.path().join(root).join(lh_daemon::log::NAME);
    let child_log = |root: &str| {
        dir.0
            .path()
            .join(root)
            .join("agents")
            .join("review")
            .join(lh_daemon::log::NAME)
    };
    let read = |path: &std::path::Path| fs::read_to_string(path).unwrap_or_default();
    let completions = |text: &str| text.matches("\"type\":\"completion\"").count();

    // The root's log already records the child its agent call sent.
    let root = "root".to_owned();
    seed_root(dir.0.path(), &root, Some(("review", "reviewer")));

    // No budget at all: whatever is idle and unviewed goes, and comes back
    // for its next mail.
    let inbox = daemon(&dir, 0);

    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "look", 7, 4, told))
        .ok()
        .unwrap();
    assert!(
        heard(&said)
            .unwrap()
            .starts_with("review (reviewer) is on it")
    );

    // The child answers, its completion is stored, and the idle parent wakes
    // and finishes the digest turn.
    let (root_path, review_path) = (root_log(&root), child_log(&root));
    let woke = lh_testkit::until(|| {
        let child = read(&review_path);
        let parent = read(&root_path);
        child.contains("heard: look")
            && completions(&parent) >= 1
            && parent.contains("\"outcome\":\"completed\"")
    });
    assert!(
        woke,
        "child:\n{}\nparent:\n{}",
        read(&review_path),
        read(&root_path)
    );

    // The same send again, as after a crash of the parent: taken once.
    let before = read(&review_path);
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "look", 7, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());
    assert_eq!(read(&review_path), before);

    // The next message is a second child turn and completion.
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "again", 12, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());
    assert!(lh_testkit::until(|| {
        read(&review_path).contains("heard: again") && completions(&read(&root_path)) >= 2
    }));

    inbox.send(Post::Close).ok().unwrap();

    // Another daemon knows the child from its log alone and wakes its parent
    // with the next completion.
    let inbox = daemon(&dir, 0);

    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "after restart", 13, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());
    assert!(lh_testkit::until(|| {
        read(&review_path).contains("heard: after restart") && completions(&read(&root_path)) >= 3
    }));

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_start_that_fails_is_the_sends_answer() {
    struct Broken;

    impl Host for Broken {
        fn start(&mut self, _: Start<'_>) -> Result<Handle> {
            Err(Error::new("SessionBusy"))
        }
    }

    let dir = Dir::new();
    fs::create_dir(dir.0.path().join("root")).unwrap();

    let (mut registry, _posts) = Registry::new(dir.0.path().to_owned(), Broken, 8);

    let (told, said) = reply();
    registry.deliver(send("root", "review", "look", 7, 4, told), at(0));

    let error = said.try_recv().unwrap().unwrap_err();
    assert!(
        error.starts_with("review did not take the message: SessionBusy"),
        "{error}"
    );
}

#[path = "registry/trees.rs"]
mod trees;

#[test]
fn a_prompt_held_during_retirement_keeps_its_open_failure_reply() {
    let mut stage = Stage::new(1);
    let root = stage.root.clone();
    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&root), ["retire"]);
    let Mail::Input(input) = prompt(9, "must be refused") else {
        unreachable!()
    };
    let (reply, refused) = channel();
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            taken: reply.into(),
            uploads: Vec::new(),
            mark: 0,
        },
    });
    assert!(refused.try_recv().is_err());
    fs::remove_file(stage.dir.0.path().join(&root).join(lh_daemon::log::NAME)).unwrap();
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);
    assert!(refused.try_recv().unwrap().is_err());
}

#[test]
fn watchers_receive_asked_approvals_in_arrival_order_on_change_and_watch() {
    use lh_client::protocol::{Asked, LINE_LIMIT};
    use lh_core::conversation::Call;

    let mut stage = Stage::new(8);
    let (tx, rx) = channel();
    stage.post(Post::Watch(tx.into()));
    assert!(matches!(rx.try_recv(), Ok(Down::Briefs { .. })));

    let make_asked = |id: &str, cmd: &str| Asked {
        call: Call::shell(id.into(), format!(r#"{{"command":"{cmd}"}}"#)),
        why: "rule asks".into(),
        loads: Vec::new(),
    };
    let asking_report = |asked: Asked| Report {
        phase: Some(Phase::Approval),
        call: Some(asked.call.id.clone()),
        asked: Some(asked),
        ..idle(1)
    };

    // The children are on disk under the stage's root, as a child is before
    // it reports: each is `ROOT/agents/NAME`. A report of a session nobody
    // owns and nothing holds is of nothing.
    let (b, a) = (stage.child("b"), stage.child("a"));
    for name in ["a", "b"] {
        let agent = stage
            .dir
            .0
            .path()
            .join(&stage.root)
            .join("agents")
            .join(name);
        std::fs::create_dir_all(&agent).unwrap();
    }

    // Child b asks first, then child a asks second.
    let asked_b = make_asked("cb", "echo b");
    let asked_a = make_asked("ca", "echo a");
    stage.post(Post::Report {
        id: b.clone(),
        life: 0,
        report: Box::new(asking_report(asked_b)),
    });
    stage.post(Post::Report {
        id: a.clone(),
        life: 0,
        report: Box::new(asking_report(asked_a)),
    });

    let mut live = Vec::new();
    while let Ok(down) = rx.try_recv() {
        if let Down::Asked { session, asked } = down {
            live.push((session, asked.map(|a| a.call.id)));
        }
    }
    assert_eq!(
        live,
        vec![
            (b.clone(), Some("cb".into())),
            (a.clone(), Some("ca".into())),
        ]
    );

    // A late-joining watcher gets Briefs followed by Down::Asked in the same arrival order.
    let (late_tx, late_rx) = channel();
    stage.post(Post::Watch(late_tx.into()));
    assert!(matches!(late_rx.try_recv(), Ok(Down::Briefs { .. })));
    let mut snapshot = Vec::new();
    while let Ok(down) = late_rx.try_recv() {
        if let Down::Asked { session, asked } = down {
            snapshot.push((session, asked.map(|a| a.call.id)));
        }
    }
    assert_eq!(
        snapshot,
        vec![
            (b.clone(), Some("cb".into())),
            (a.clone(), Some("ca".into())),
        ]
    );

    // Clearing b emits Down::Asked { asked: None }.
    stage.post(Post::Report {
        id: b.clone(),
        life: 0,
        report: Box::new(idle(2)),
    });
    let mut cleared = Vec::new();
    while let Ok(down) = rx.try_recv() {
        if let Down::Asked { session, asked } = down {
            cleared.push((session, asked));
        }
    }
    assert_eq!(cleared, vec![(b.clone(), None)]);

    // An oversized approval over LINE_LIMIT is omitted rather than poisoning watchers.
    let huge = Asked {
        call: Call::shell("chuge".into(), "x".repeat(LINE_LIMIT)),
        why: "huge".into(),
        loads: Vec::new(),
    };
    let huge_id = stage.child("huge");
    let agent = stage
        .dir
        .0
        .path()
        .join(&stage.root)
        .join("agents")
        .join("huge");
    std::fs::create_dir_all(&agent).unwrap();
    stage.post(Post::Report {
        id: huge_id.clone(),
        life: 0,
        report: Box::new(asking_report(huge)),
    });
    let mut saw_huge = false;
    while let Ok(down) = rx.try_recv() {
        if let Down::Asked { session, .. } = down
            && session == huge_id
        {
            saw_huge = true;
        }
    }
    assert!(!saw_huge, "oversized Down::Asked must not be sent");
}

#[test]
fn a_completion_preview_is_bounded_escaped_and_has_no_cost() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));
    let (told, sent) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    stage.mailed(&review);
    assert!(sent.try_recv().unwrap().is_ok());
    stage.says(&review, running(1));

    let answer = format!("first\u{202e}\n{}TAIL", "x".repeat(PREVIEW_LIMIT + 200));
    let mut report = done(1, 6, &answer);
    report.glance.usage.reported = 1;
    report.glance.usage.cost_usd = 4.79;

    stage.defer_storage();
    stage.says(&review, report);
    stage.store_one();

    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [Mail::Input(Input::Completed(completion)), Mail::Mark(_)] = &mail[..] else {
        panic!("the completion reaches its parent");
    };
    assert_eq!(completion.bytes, answer.len() as u64);
    assert!(completion.preview.len() <= PREVIEW_LIMIT);
    assert!(completion.preview.contains("\\u{202e}"));
    assert!(completion.preview.contains("\\u{a}"));
    assert!(!completion.preview.contains("TAIL"));
    assert!(!completion.header.contains('$'));
    assert!(!completion.preview.contains('$'));
    assert!(!completion.load.contains('$'));
}
