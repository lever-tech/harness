//! The registry: first with sessions the test plays itself, so every report
//! comes when the test says; then with real actors on their threads.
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
        agents::{Ask, Reply},
    },
};
use lh_session::{
    machine::Input,
    protocol::{Down, Event, Glance, PARENT_CLIENT},
    record::Outcome,
    roster::{Attention, Brief, Ended},
};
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

/// Test-only inspection helpers for `agents::Answer`.
pub(super) trait AnswerExt {
    fn text(&self) -> String;
    fn value(&self) -> Option<&str>;
    fn parts(&self) -> Vec<(&str, &str)>;
}

impl AnswerExt for lh_daemon::registry::agents::Answer {
    fn text(&self) -> String {
        use lh_daemon::registry::agents::Answer;
        match self {
            Answer::Plain(text) => text.clone(),
            Answer::Wait { sections } => {
                lh_daemon::registry::agents::format_wait(sections, |_, answer| {
                    Ok::<_, std::convert::Infallible>(answer.to_owned())
                })
                .unwrap()
            }
        }
    }

    fn value(&self) -> Option<&str> {
        use lh_daemon::registry::agents::{Answer, Body};
        let Answer::Wait { sections, .. } = self else {
            return None;
        };
        let [section] = sections.as_slice() else {
            return None;
        };
        match &section.body {
            Some(Body::Answer(answer)) => Some(answer),
            _ => None,
        }
    }

    fn parts(&self) -> Vec<(&str, &str)> {
        use lh_daemon::registry::agents::{Answer, Body};
        let Answer::Wait { sections, .. } = self else {
            return Vec::new();
        };
        if sections.len() <= 1 {
            return Vec::new();
        }
        sections
            .iter()
            .filter_map(|section| match &section.body {
                Some(Body::Answer(answer)) => Some((section.name.as_str(), answer.as_ref())),
                _ => None,
            })
            .collect()
    }
}

/// A reply that lands in a channel.
pub(super) fn reply() -> (Reply, Receiver<std::result::Result<String, String>>) {
    let (sender, receiver) = channel();
    let reply: Reply = Box::new(move |text, ack| {
        let _ = sender.send(text.map(|answer| answer.text()));
        ack.confirm();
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
        call: call.clone(),
        ask: Ask::Send {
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
            grant: Arc::new(lh_core::grant::Grant {
                tree: lh_core::grant::Tree {
                    auto: true,
                    running: limit as u32,
                    attended: false,
                },
                ..grant(true)
            }),
        },
        reply,
    }
}

pub(super) fn wait(
    parent: &str,
    call: &str,
    names: &[&str],
    timeout_s: Option<u32>,
    reply: Reply,
) -> Post {
    Post::Agent {
        parent: parent.into(),
        call: call.into(),
        ask: Ask::Wait {
            names: names.iter().map(|name| (*name).into()).collect(),
            timeout_s,
        },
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
            Mail::Input(Input::Rested { key }) => format!("rested {key}"),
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
            taken.send(Err(lh_session::protocol::WireError::from(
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

    // Until the child says it is done with that, it takes no other.
    let (told, said) = reply();
    stage.post(send(&root, "review", "and this", 9, 4, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        "review is still on its last message: wait for it, or stop it"
    );

    // Only so many children run at once.
    let (told, said) = reply();
    stage.post(send(&root, "other", "look too", 11, 1, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        format!(
            "1 agents already running under {}, the most its profile allows: wait for one first",
            stage.root
        )
    );
    assert_eq!(stage.starts(&stage.child("other")), 0);
}

#[test]
fn a_wait_is_answered_by_the_report_that_holds_the_send() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review"], None, told));

    // Written before the prompt was taken: it says nothing about it.
    stage.says(&review, idle(0));
    assert!(said.try_recv().is_err());

    stage.says(&review, running(1));
    assert!(said.try_recv().is_err());

    stage.says(&review, done(1, 6, "it is fine"));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer): done · 1 turn\nit is fine\n"
    );

    // Nothing runs now: a wait reads how they stand. Among others, an
    // answer that was given is not said again.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review", "ghost"], None, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "ghost: not started\n\nalready given: review\n"
    );

    // A wait for that child alone says it as often as it is asked.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review"], None, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer): done · 1 turn\nit is fine\n"
    );

    // Its next answer is new to its parent, among others too.
    let (told, _said) = reply();
    stage.post(send(&root, "review", "and this", 9, 4, told));
    stage.says(&review, done(2, 12, "that too"));

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review", "ghost"], None, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer): done · 1 turn\nthat too\n\nghost: not started\n"
    );
}

#[test]
fn a_wait_is_answered_at_once_by_a_child_that_ended_before_it_came() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    for (name, record) in [("a", 3), ("b", 5)] {
        let (told, _said) = reply();
        stage.post(send(&root, name, "look", record, 4, told));
        stage.says(&stage.child(name), running(1));
    }
    stage.says(&stage.child("a"), done(1, 6, "a's answer"));

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b"], None, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "a (reviewer): done · 1 turn\na's answer\n\n\
         b (reviewer): running · thinking · 0 turns\n"
    );

    // Its parent has heard of a now: the next wait is for b.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b"], None, told));
    assert!(said.try_recv().is_err());

    stage.says(&stage.child("b"), done(1, 8, "b's answer"));
    let text = said.try_recv().unwrap().unwrap();
    assert!(
        text == "b (reviewer): done · 1 turn\nb's answer\n\nalready given: a\n",
        "{text}"
    );
}

#[test]
fn a_wait_ends_on_the_first_child_and_says_how_to_wait_for_the_rest() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    for (name, record) in [("a", 3), ("b", 5), ("c", 7)] {
        let (told, _said) = reply();
        stage.post(send(&root, name, "look", record, 4, told));
        stage.says(&stage.child(name), running(1));
    }

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b", "c"], None, told));
    assert!(said.try_recv().is_err());

    stage.says(&stage.child("b"), done(1, 6, "b's answer"));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "a (reviewer): running · thinking · 0 turns\n\n\
         b (reviewer): done · 1 turn\nb's answer\n\n\
         c (reviewer): running · thinking · 0 turns\n"
    );

    // A wait concerns the children that ran when it began: b's end is old.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b"], None, told));
    assert!(said.try_recv().is_err());

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "s".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert_eq!(stopped.try_recv().unwrap().unwrap(), "a is stopping\n");
    assert_eq!(
        stage.mailed(&stage.child("a")),
        ["prompt look", "mark 1", "stop", "mark 2"]
    );

    let mut cut = idle(2);
    cut.glance.turns = 1;
    cut.ended = Some(Ended {
        seq: 9,
        outcome: Outcome::Cancelled,
        error: None,
        said: None,
    });
    stage.says(&stage.child("a"), cut);

    let text = said.try_recv().unwrap().unwrap();
    assert!(
        text == "a (reviewer): stopped · 1 turn\n\nalready given: b\n",
        "{text}"
    );

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "s".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert_eq!(
        stopped.try_recv().unwrap().unwrap(),
        "a is idle: nothing to stop\n"
    );
}

#[test]
fn a_wait_ends_when_its_time_is_up_or_its_parent_stops_waiting() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    let (told, _said) = reply();
    stage.post(send(&root, "slow", "look", 3, 4, told));
    stage.says(&stage.child("slow"), running(1));

    assert_eq!(stage.registry.deadline(), None);

    let (told, read) = reply();
    stage.post(wait(&root, "r", &["slow"], Some(0), told));
    assert_eq!(
        read.try_recv().unwrap().unwrap(),
        "slow (reviewer): running · thinking · 0 turns\n"
    );

    let (told, timed) = reply();
    stage.post(wait(&root, "t", &["slow"], Some(30), told));
    let (told, killed) = reply();
    stage.post(wait(&root, "k", &["slow"], None, told));

    assert_eq!(stage.registry.deadline(), Some(at(30_000)));

    assert!(stage.registry.deliver(Post::Tick, at(29_999)));
    assert!(timed.try_recv().is_err());

    assert!(stage.registry.deliver(Post::Tick, at(30_000)));
    assert_eq!(
        timed.try_recv().unwrap().unwrap(),
        "slow (reviewer): running · thinking · 0 turns\n"
    );
    assert_eq!(stage.registry.deadline(), None);

    assert!(killed.try_recv().is_err());
    stage.post(Post::Kill {
        parent: root.clone(),
        call: "k".into(),
    });
    assert!(killed.try_recv().unwrap().is_ok());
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
fn a_parent_sends_and_waits_while_every_idle_session_retires() {
    let dir = Dir::new();

    // No budget at all: whatever is idle and unviewed goes, and comes back
    // for its next mail.
    let inbox = daemon(&dir, 0);

    let (sender, made) = channel();
    let profile = "default".into();
    inbox
        .send(Post::Create {
            tree: None,
            directory: None,
            id: None,
            profile,
            shells: Vec::new(),
            reply: sender.into(),
            model: None,
            archived: false,
        })
        .ok()
        .unwrap();
    let root = heard(&made).unwrap();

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

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 1 turn\nheard: look\n"
    );

    // The same send again, as after a crash of the parent: taken once.
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "look", 7, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 1 turn\nheard: look\n"
    );

    // The next message is a second turn of the same child.
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "again", 12, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 2 turns\nheard: again\n"
    );

    inbox.send(Post::Close).ok().unwrap();

    // Another daemon knows the child from its log alone.
    let inbox = daemon(&dir, 0);

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], Some(0), told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 2 turns\nheard: again\n"
    );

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

#[path = "registry/values.rs"]
mod values;

#[path = "registry/rests.rs"]
mod rests;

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
    use lh_core::conversation::Call;
    use lh_session::protocol::{Asked, LINE_LIMIT};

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
fn cold_child_wait_offloads_report_read_through_fs_jobs() {
    let dir = Dir::new();
    let root_path = dir.0.path().join("root");
    let child_path = root_path.join("agents/corrupt");
    fs::create_dir_all(&child_path).unwrap();
    fs::write(
        child_path.join(lh_daemon::log::NAME),
        b"not valid json
",
    )
    .unwrap();

    // With fs_most(0), a wait touching a cold child on disk refuses with FsBusy
    // instead of reading synchronously on the registry thread.
    let (mut registry, _posts) = Registry::new(dir.0.path().to_owned(), Played::default(), 8);
    registry.fs_most(0);
    let (told, said) = reply();
    registry.deliver(wait("root", "w", &["corrupt"], Some(0), told), at(0));
    assert!(said.try_recv().unwrap().unwrap_err().contains("FsBusy"));

    // With an available fs job slot, the cold read runs off-thread and reports unreadable.
    let inbox = daemon(&dir, 0);
    let (told, said) = reply();
    inbox
        .send(wait("root", "w", &["corrupt"], Some(0), told))
        .unwrap();
    let text = heard(&said).unwrap();
    assert!(text.starts_with("corrupt: unreadable:"), "{text}");
    inbox.send(Post::Close).unwrap();
}

#[test]
fn waiting_on_wrong_case_cold_child_reports_not_started_without_learning_duplicate() {
    let dir = Dir::new();

    // First daemon creates `root` and runs child `Review` to completion on disk.
    let root = {
        let inbox = daemon(&dir, 8);
        let (sender, made) = channel();
        inbox
            .send(Post::Create {
                tree: None,
                directory: None,
                id: None,
                profile: "default".into(),
                shells: Vec::new(),
                reply: sender.into(),
                model: None,
                archived: false,
            })
            .ok()
            .unwrap();
        let root = heard(&made).unwrap();

        let (told, said) = reply();
        inbox
            .send(send(&root, "Review", "look", 7, 4, told))
            .ok()
            .unwrap();
        assert!(heard(&said).is_ok());

        let (told, said) = reply();
        inbox
            .send(wait(&root, "w", &["Review"], None, told))
            .ok()
            .unwrap();
        assert_eq!(
            heard(&said).unwrap(),
            "Review (reviewer): done · 1 turn\nheard: look\n"
        );
        let _ = inbox.send(Post::Close);
        root
    };

    // Fresh daemon has neither `root/Review` nor `root/review` in `known`/`live`.
    // Waiting on wrong-case `"review"` must report `"not started"` even on a
    // case-insensitive filesystem, and must not learn a duplicate brief.
    let inbox = daemon(&dir, 8);
    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(heard(&said).unwrap(), "review: not started\n");

    let (watch, briefs_rx) = channel();
    inbox.send(Post::Watch(watch.into())).ok().unwrap();
    let briefs = match heard(&briefs_rx) {
        Down::Briefs { briefs } => briefs,
        other => panic!("expected Down::Briefs, got {other:?}"),
    };
    let wrong_case = format!("{root}/review");
    assert!(
        !briefs.iter().any(|brief| brief.id == wrong_case),
        "wrong-case cold child was learned into briefs: {briefs:?}"
    );
    let _ = inbox.send(Post::Close);
}

#[test]
fn wait_and_notice_never_expose_cost_and_collapse_already_given_children() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    let priced_done = |mark: u64, seq: u64, text: &str| {
        let mut report = done(mark, seq, text);
        report.glance.usage.reported = 1;
        report.glance.usage.cost_usd = 4.79;
        report
    };

    for (name, record) in [("a", 3), ("b", 5), ("c", 7)] {
        let (told, _said) = reply();
        stage.post(send(&root, name, "look", record, 4, told));
        stage.says(&stage.child(name), running(1));
    }

    stage.says(&stage.child("a"), priced_done(1, 6, "a answer"));
    stage.says(&stage.child("b"), priced_done(1, 6, "b answer"));
    let mut stopped_c = idle(1);
    stopped_c.glance.turns = 1;
    stopped_c.glance.usage.reported = 1;
    stopped_c.glance.usage.cost_usd = 2.50;
    stopped_c.ended = Some(Ended {
        seq: 6,
        outcome: Outcome::Cancelled,
        error: None,
        said: None,
    });
    stopped_c.answer = Some(Arc::from("partial c"));
    stage.says(&stage.child("c"), stopped_c);

    // First wait delivers answers without any dollar cost.
    let (told, said) = reply();
    stage.post(wait(&root, "w1", &["a", "b", "c"], None, told));
    let first = said.try_recv().unwrap().unwrap();
    assert!(!first.contains("$"), "cost must not be exposed: {first}");
    assert_eq!(
        first,
        concat!(
            "a (reviewer): done · 1 turn\na answer\n\n",
            "b (reviewer): done · 1 turn\nb answer\n\n",
            "c (reviewer): stopped · 1 turn\npartial c\n",
        )
    );

    // Second multi-child wait collapses completed already-given children into one line,
    // keeps non-completed already-given child status inline, and never repeats instructions.
    let (told, said) = reply();
    stage.post(wait(&root, "w2", &["a", "b", "c"], None, told));
    let second = said.try_recv().unwrap().unwrap();
    assert!(!second.contains("$"), "cost must not be exposed: {second}");
    assert_eq!(
        second,
        "c (reviewer): stopped · 1 turn · already given\n\nalready given: a, b\n"
    );

    // Single-child wait still repeats the full answer without cost.
    let (told, said) = reply();
    stage.post(wait(&root, "w3", &["a"], None, told));
    let single = said.try_recv().unwrap().unwrap();
    assert!(!single.contains("$"), "cost must not be exposed: {single}");
    assert_eq!(single, "a (reviewer): done · 1 turn\na answer\n");

    // Unwaited notice also omits cost and does not duplicate child names in a wait snippet.
    let (told, _said) = reply();
    stage.post(send(&root, "d", "work", 9, 4, told));
    stage.says(&stage.child("d"), running(1));
    stage.says(&root, running(1));
    stage.post(Post::Rest {
        parent: root.clone(),
        key: 11,
    });
    stage.says(&stage.child("d"), priced_done(1, 6, "d answer"));
    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [Mail::Input(Input::Prompt { text, .. }), Mail::Mark(_)] = &mail[..] else {
        panic!("expected unwaited child notice");
    };
    assert!(!text.contains("$"), "cost must not be exposed: {text}");
    assert_eq!(
        text,
        "Agents finished while unwaited (use `wait` to read):\nd (reviewer): done · 1 turn\n"
    );
}
