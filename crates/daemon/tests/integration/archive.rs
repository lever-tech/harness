//! A session put away and brought back, by real actors on their threads:
//! the directory moves whole, and the lists are told.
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

#[test]
fn a_session_is_put_away_with_its_agents_and_comes_back_as_it_was() {
    let dir = Dir::new();
    let inbox = owner(&dir);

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
    let review = format!("{root}/review");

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
    let mut back = Vec::new();
    while back.len() < 2 {
        if let Down::Briefs { briefs } = heard(&lists) {
            back.extend(briefs.into_iter().map(|brief| brief.id));
        }
    }
    assert_eq!(back, [root.clone(), review]);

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
