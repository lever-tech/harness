//! A session put away and brought back, and one made again beside itself,
//! by real actors on their threads: the directory moves or is copied
//! whole, and the lists are told.
use super::{
    common::*,
    registry::{idle, reply, send, wait},
};
use lh_core::{error::Result, time::Moment};
use lh_daemon::{
    actor::Mail,
    registry::{Post, Registry},
};
use lh_session::protocol::{Down, Event};
use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, Sender, channel},
    thread,
    time::Duration,
};

/// The sessions of `dir`, in a directory of their own as the daemon has
/// them: what is put away goes beside it.
fn sessions(dir: &Dir) -> PathBuf {
    dir.0.path().join("sessions")
}

fn owner(dir: &Dir) -> Sender<Post> {
    let root = sessions(dir);
    lh_host::file::create_dir(&root).unwrap();

    let (registry, posts) = Registry::new(root, Threads, 8);
    let inbox = registry.inbox();

    thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));
    inbox
}

fn archive(inbox: &Sender<Post>, id: &str, back: bool) -> Result<()> {
    let (sender, done) = channel();
    let post = Post::Archive {
        id: id.into(),
        back,
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    heard(&done)
}

/// The next thing the list is told that is not a brief.
fn gone(list: &Receiver<Down>) -> Vec<String> {
    loop {
        if let Down::Gone { sessions } = heard(list) {
            return sessions;
        }
    }
}

fn fork(inbox: &Sender<Post>, id: &str) -> Result<String> {
    let (sender, made) = channel();
    let post = Post::Fork {
        id: id.into(),
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    heard(&made)
}

/// A session with an agent, `review`, that has answered: the session's
/// id, and the answer.
fn begun(inbox: &Sender<Post>) -> (String, String) {
    let (sender, made) = channel();
    let create = Post::Create {
        tree: None,
        directory: None,
        id: None,
        profile: "default".into(),
        reply: sender.into(),
    };
    inbox.send(create).ok().unwrap();
    let root = heard(&made).unwrap();

    // An agent of it, which has answered.
    let (told, said) = reply();
    let post = send(&root, "review", "look", 7, 4, told);
    inbox.send(post).ok().unwrap();
    heard(&said).unwrap();

    let (told, said) = reply();
    let post = wait(&root, "w", &["review"], None, told);
    inbox.send(post).ok().unwrap();
    let answer = heard(&said).unwrap();
    assert_eq!(answer, "review (reviewer): done · 1 turn\nheard: look\n");

    (root, answer)
}

/// The ids of the next `count` sessions the list is told of.
fn listed(list: &Receiver<Down>, count: usize) -> Vec<String> {
    let mut ids = Vec::new();

    while ids.len() < count {
        if let Down::Briefs { briefs } = heard(list) {
            ids.extend(briefs.into_iter().map(|brief| brief.id));
        }
    }
    ids
}

#[test]
fn half_a_copy_left_by_a_daemon_that_died_is_gone_at_the_next_start() {
    let dir = Dir::new();
    let (half, other) = (dir.0.path().join(".fork-abc"), dir.0.path().join("auth"));

    std::fs::create_dir_all(half.join("agents")).unwrap();
    std::fs::write(half.join("agents/log"), "{}").unwrap();
    std::fs::create_dir(&other).unwrap();

    let _inbox = owner(&dir);

    assert!(!half.exists());
    assert!(other.is_dir());
}

#[test]
fn a_session_is_put_away_with_its_agents_and_comes_back_as_it_was() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, answer) = begun(&inbox);
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();

    // The agent has answered, and may not have said yet that it is idle.
    while let Err(error) = archive(&inbox, &root, false) {
        assert_eq!(error.name(), "SessionRuns");
        thread::sleep(Duration::from_millis(2));
    }

    assert_eq!(gone(&lists), [root.clone(), review.clone()]);

    let (home, shelf) = (sessions(&dir), dir.0.path().join("archive"));
    let log = PathBuf::from("agents/review").join(lh_daemon::log::NAME);
    assert!(!home.join(&root).exists());
    assert!(shelf.join(&root).join(&log).is_file());

    // Nobody knows it any more: a view of it is told so, and it is not
    // put away twice.
    let (view, events) = channel();
    let mail = Mail::Subscribe(view.into());
    let post = Post::Mail {
        id: root.clone(),
        mail,
    };
    inbox.send(post).ok().unwrap();

    let Event::Fault(fault) = heard(&events) else {
        panic!("a fault");
    };
    assert!(fault.starts_with("UnknownSession"), "{fault}");
    assert_eq!(
        archive(&inbox, &root, false).unwrap_err().name(),
        "UnknownSession"
    );

    // A word of the first look at the directory that comes late is of
    // nothing here: a new list is not told of it.
    for id in [&root, &review] {
        let post = Post::Report {
            id: id.clone(),
            life: 0,
            report: Box::new(idle(0)),
        };
        inbox.send(post).ok().unwrap();
    }

    let (late, told) = channel();
    inbox.send(Post::Watch(late.into())).ok().unwrap();

    let Down::Briefs { briefs } = heard(&told) else {
        panic!("the briefs");
    };
    assert!(briefs.is_empty());

    // Only what was put away comes back, and only whole.
    for id in ["nobody", review.as_str(), "../sessions"] {
        assert!(archive(&inbox, id, true).is_err(), "{id}");
    }
    archive(&inbox, &root, true).unwrap();

    assert!(home.join(&root).join(&log).is_file());
    assert!(!shelf.join(&root).exists());

    // The lists hear of both, and the agent's answer is what it was.
    assert_eq!(listed(&lists, 2), [root.clone(), review]);

    let (told, said) = reply();
    let post = wait(&root, "w", &["review"], Some(0), told);
    inbox.send(post).ok().unwrap();
    assert_eq!(heard(&said).unwrap(), answer);

    assert_eq!(
        archive(&inbox, &root, true).unwrap_err().name(),
        "UnknownSession"
    );

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_session_is_made_again_with_its_agents_and_is_nobodys_but_its_own() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, answer) = begun(&inbox);
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    assert_eq!(listed(&lists, 2), [root.clone(), review.clone()]);

    let copy = fork(&inbox, &root).unwrap();
    assert_ne!(copy, root);
    assert!(lh_host::session::id::valid_id(&copy) && !copy.contains('/'));

    // The lists hear of it and of its agent, before whoever asked does.
    assert_eq!(listed(&lists, 2), [copy.clone(), format!("{copy}/review")]);

    // Both logs are there as they were, in files of the copy's own.
    let home = sessions(&dir);
    let log = PathBuf::from(lh_daemon::log::NAME);
    for log in [log.clone(), PathBuf::from("agents/review").join(&log)] {
        let (first, second) = (home.join(&root).join(&log), home.join(&copy).join(&log));

        assert_eq!(
            std::fs::read(&first).unwrap(),
            std::fs::read(&second).unwrap()
        );
    }

    // The agent's answer is what it was, and the first session's is still.
    for parent in [&copy, &root] {
        let (told, said) = reply();
        let post = wait(parent, "w", &["review"], Some(0), told);
        inbox.send(post).ok().unwrap();

        assert_eq!(heard(&said).unwrap(), answer);
    }

    // An agent is made again as a session a person began.
    let alone = fork(&inbox, &review).unwrap();
    assert!(!alone.contains('/'));
    assert_eq!(listed(&lists, 1), std::slice::from_ref(&alone));
    assert!(home.join(&alone).join(&log).is_file());

    // What is not there is not copied, and nothing is left of the try.
    assert_eq!(fork(&inbox, "nobody").unwrap_err().name(), "UnknownSession");

    let beside = std::fs::read_dir(dir.0.path()).unwrap();
    let beside: Vec<_> = beside.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(beside, ["sessions"]);

    inbox.send(Post::Close).ok().unwrap();
}
