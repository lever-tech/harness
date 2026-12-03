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
    registry::{Post, Registry, scan::UNREADABLE_LIMIT},
};
use lh_session::{
    machine::Input,
    protocol::{Down, Event, WireError},
    roster::Brief,
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

/// The sessions of `dir`, in a directory of their own as the daemon has
/// them: what is put away goes beside it.
fn sessions(dir: &Dir) -> PathBuf {
    dir.0.path().join("sessions")
}

fn owner(dir: &Dir) -> Sender<Post> {
    owner_with(dir, 64)
}

/// An owner that runs `most` filesystem jobs at once.
fn owner_with(dir: &Dir, most: usize) -> Sender<Post> {
    let root = sessions(dir);
    lh_host::file::create_dir(&root).unwrap();

    let (mut registry, posts) = Registry::new(root, Threads, 8);
    registry.fs_most(most);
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

/// A session put on the shelf as a person's copy of a state directory leaves
/// one: a directory of `mode`, holding `log` as its log when given.
fn shelf_entry(shelf: &Path, id: &str, log: Option<&str>, mode: u32) {
    use std::os::unix::fs::PermissionsExt;

    let path = shelf.join(id);
    std::fs::create_dir_all(&path).unwrap();
    if let Some(log) = log {
        let file = path.join("log.jsonl");
        std::fs::write(&file, log).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The sessions put away, as the owner tells a listing of them: the ones it
/// can show, the ones it cannot with the error each gave, and how many more it
/// could not name.
fn put_away(inbox: &Sender<Post>, tag: u64) -> (Vec<Brief>, Vec<(String, WireError)>, u64) {
    let (sender, downs) = channel();
    let post = Post::Archived {
        tag,
        sink: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    let mut briefs = Vec::new();
    let mut unreadable = Vec::new();
    let mut unnamed = 0;
    loop {
        match heard(&downs) {
            Down::Archived { brief, .. } => briefs.push(brief),
            Down::Unreadable { id, error, .. } => unreadable.push((id, error)),
            Down::Unnamed { count, .. } => unnamed = count,
            Down::Done { .. } => return (briefs, unreadable, unnamed),
            other => panic!("a listing said {other:?}"),
        }
    }
}

/// What the list says of `id` the next time it is told of it.
fn brief_of(list: &Receiver<Down>, id: &str) -> Brief {
    loop {
        if let Down::Briefs { briefs } = heard(list)
            && let Some(brief) = briefs.into_iter().find(|brief| brief.id == id)
        {
            return brief;
        }
    }
}

/// The next thing the list is told that is not a brief.
fn gone(list: &Receiver<Down>) -> Vec<String> {
    loop {
        if let Down::Gone { sessions } = heard(list) {
            return sessions;
        }
    }
}

/// The next delete the list is told of.
fn deleted(list: &Receiver<Down>) -> Vec<String> {
    loop {
        if let Down::Deleted { sessions } = heard(list) {
            return sessions;
        }
    }
}

/// Waits until `id` is idle in the list, with no sleep and no clock.
fn idle_brief(list: &Receiver<Down>, id: &str) {
    loop {
        if let Down::Briefs { briefs } = heard(list)
            && briefs
                .iter()
                .any(|brief| brief.id == id && brief.phase.is_none())
        {
            return;
        }
    }
}

fn delete(inbox: &Sender<Post>, id: &str) -> Result<()> {
    let (sender, done) = channel();
    let post = Post::Delete {
        id: id.into(),
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    heard(&done)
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
    begun_with(inbox, None)
}

/// `begun` at a name of the caller's.
fn begun_named(inbox: &Sender<Post>, id: &str) -> (String, String) {
    begun_with(inbox, Some(id))
}

/// A session with no turn yet.
fn created(inbox: &Sender<Post>, id: Option<&str>) -> String {
    let (sender, made) = channel();
    let create = Post::Create {
        tree: None,
        directory: None,
        id: id.map(str::to_owned),
        profile: "default".into(),
        shells: Vec::new(),
        reply: sender.into(),
        model: None,
    };
    inbox.send(create).ok().unwrap();

    heard(&made).unwrap()
}

fn begun_with(inbox: &Sender<Post>, id: Option<&str>) -> (String, String) {
    let root = created(inbox, id);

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
fn leftovers_from_a_daemon_that_died_are_gone_at_the_next_start() {
    let dir = Dir::new();
    let (half, trash, other) = (
        dir.0.path().join(".fork-abc"),
        dir.0.path().join(".delete-def"),
        dir.0.path().join("auth"),
    );

    std::fs::create_dir_all(half.join("agents")).unwrap();
    std::fs::write(half.join("agents/log"), "{}").unwrap();
    std::fs::create_dir_all(trash.join("agents")).unwrap();
    std::fs::write(trash.join("agents/log"), "{}").unwrap();
    std::fs::create_dir(&other).unwrap();

    let _inbox = owner(&dir);

    assert!(!half.exists());
    assert!(!trash.exists());
    assert!(other.is_dir());
}

#[test]
fn past_the_filesystem_limit_nothing_on_disk_moves() {
    let dir = Dir::new();
    let inbox = owner_with(&dir, 0);
    let (kept, away) = (created(&inbox, None), created(&inbox, None));
    archive(&inbox, &away, false).unwrap();

    assert_eq!(delete(&inbox, &kept).unwrap_err().name(), "FsBusy");
    assert_eq!(fork(&inbox, &kept).unwrap_err().name(), "FsBusy");
    assert_eq!(archive(&inbox, &away, true).unwrap_err().name(), "FsBusy");

    let leftovers = std::fs::read_dir(dir.0.path()).unwrap();
    assert_eq!(leftovers.count(), 2, "sessions and archive only");
    assert!(sessions(&dir).join(&kept).is_dir());
    assert!(dir.0.path().join("archive").join(&away).is_dir());
    inbox.send(Post::Close).ok().unwrap();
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
    idle_brief(&lists, &root);

    archive(&inbox, &root, false).unwrap();

    assert_eq!(gone(&lists), [root.clone(), review.clone()]);

    let (home, shelf) = (sessions(&dir), dir.0.path().join("archive"));
    let log = PathBuf::from("agents/review").join(lh_daemon::log::NAME);
    assert!(!home.join(&root).exists());
    assert!(shelf.join(&root).join(&log).is_file());

    // Nobody knows it any more: a view of it is told so, and it is not
    // put away twice: the one way back is to restore it.
    let (view, events) = channel();
    let mail = Mail::Subscribe {
        after: None,
        view: view.into(),
    };
    let post = Post::Mail {
        id: root.clone(),
        mail,
    };
    inbox.send(post).ok().unwrap();

    let Event::Fault(fault) = heard(&events) else {
        panic!("a fault");
    };
    assert!(fault.code.starts_with("UnknownSession"), "{fault}");
    assert_eq!(
        archive(&inbox, &root, false).unwrap_err().name(),
        "SessionArchived"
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

#[test]
fn a_session_is_deleted_with_its_agents_and_its_files_are_gone() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _) = begun(&inbox);
    let review = format!("{root}/review");
    let (home, state) = (sessions(&dir), dir.0.path().to_owned());

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    idle_brief(&lists, &root);

    // A symlink is removed, not followed.
    let outside = state.join("outside");
    std::fs::write(&outside, "kept").unwrap();
    std::os::unix::fs::symlink(&outside, home.join(&root).join("outside-link")).unwrap();
    std::fs::create_dir(state.join("archive")).unwrap();

    let (sender, done) = channel();
    let post = Post::Delete {
        id: root.clone(),
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    assert_eq!(deleted(&lists), [root.clone(), review.clone()]);
    assert!(!home.join(&root).exists());
    assert!(state.join("archive").is_dir());

    heard(&done).unwrap();
    assert!(outside.is_file());
    assert!(state.join("archive").is_dir());

    let trash: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".delete-"))
        .collect();
    assert!(trash.is_empty(), "{trash:?}");

    // A word of a first look that comes late is of nothing here.
    let post = Post::Report {
        id: root.clone(),
        life: 0,
        report: Box::new(idle(0)),
    };
    inbox.send(post).ok().unwrap();

    let (late, told) = channel();
    inbox.send(Post::Watch(late.into())).ok().unwrap();
    let Down::Briefs { briefs } = heard(&told) else {
        panic!("the briefs");
    };
    assert!(briefs.is_empty());

    assert_eq!(delete(&inbox, &root).unwrap_err().name(), "UnknownSession");

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_folded_id_names_the_session_as_it_is_put_away_and_deleted() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _) = begun_named(&inbox, "k7m2x9qd");
    assert_eq!(root, "k7m2x9qd");
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    idle_brief(&lists, &root);

    archive(&inbox, "K7M2X9QD", false).unwrap();
    assert_eq!(gone(&lists), [root.clone(), review.clone()]);
    assert!(
        dir.0
            .path()
            .join("archive")
            .join(&root)
            .join(lh_daemon::log::NAME)
            .is_file()
    );

    archive(&inbox, "K7M2X9QD", true).unwrap();
    assert_eq!(listed(&lists, 2), [root.clone(), review.clone()]);

    // A report after the restore is heard: the restored name is the one
    // the owner keeps away, not the text the person typed.
    let mut report = idle(1);
    report.glance.name = Some("renamed".into());
    let post = Post::Report {
        id: root.clone(),
        life: 0,
        report: Box::new(report),
    };
    inbox.send(post).ok().unwrap();

    loop {
        if let Down::Briefs { briefs } = heard(&lists)
            && briefs
                .iter()
                .any(|brief| brief.id == root && brief.name.as_deref() == Some("renamed"))
        {
            break;
        }
    }

    delete(&inbox, "K7M2X9QD").unwrap();
    assert_eq!(deleted(&lists), [root.clone(), review]);
    assert!(!sessions(&dir).join(&root).exists());
    assert_eq!(
        delete(&inbox, "K7M2X9QD").unwrap_err().name(),
        "UnknownSession"
    );

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn an_off_list_root_is_deleted_by_its_exact_id() {
    let dir = Dir::new();
    let inbox = owner(&dir);

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();

    let root = sessions(&dir).join("offlist");
    std::fs::create_dir(&root).unwrap();

    delete(&inbox, "offlist").unwrap();
    assert_eq!(deleted(&lists), ["offlist"]);
    assert!(!root.exists());

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn shutdown_cancels_and_joins_in_flight_fs_worker_cleanly() {
    let dir = Dir::new();
    let root = sessions(&dir);
    lh_host::file::create_dir(&root).unwrap();

    let (registry, posts) = Registry::new(root.clone(), Threads, 8);
    let inbox = registry.inbox();
    let thread = thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));

    let (id, _) = begun(&inbox);
    let (reply_tx, reply_rx) = channel();
    inbox
        .send(Post::Fork {
            id,
            reply: reply_tx.into(),
        })
        .unwrap();
    inbox.send(Post::Close).unwrap();

    // Joining the registry thread guarantees `Registry::drop` -> `FsJobs::drop`
    // has cancelled and joined the FS worker before returning.
    thread.join().unwrap();

    // The fork either finished cleanly before cancel or was cancelled cleanly;
    // either way no partial `.fork-*` directory remains beside `sessions`.
    let _ = reply_rx.try_recv();
    let leftovers: Vec<_> = std::fs::read_dir(dir.0.path())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fork-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover partial fork: {leftovers:?}");
}

#[test]
fn the_shelf_says_of_a_session_what_the_list_said_while_it_ran() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _) = begun(&inbox);
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    let live = brief_of(&lists, &root);

    archive(&inbox, &root, false).unwrap();
    assert_eq!(gone(&lists), [root.clone(), review.clone()]);

    // One line a session, the same one the list would print, though
    // nothing of it runs: the owner reads its logs and starts nothing.
    let (away, unreadable, unnamed) = put_away(&inbox, 3);

    assert!(unreadable.is_empty(), "{unreadable:?}");
    assert_eq!(unnamed, 0);
    assert_eq!(
        away.iter()
            .map(|brief| brief.id.as_str())
            .collect::<Vec<_>>(),
        [root.as_str(), review.as_str()]
    );
    let one = &away[0];
    assert_eq!(one.name, live.name);
    assert_eq!(one.profile, live.profile);
    assert_eq!(one.model, live.model);
    assert_eq!(one.turns, live.turns);
    assert_eq!(one.usage, live.usage);
    assert_eq!(one.ended, live.ended);

    // What only a running configuration gives is not there to say.
    assert!(one.phase.is_none());
    assert_eq!(one.context_tokens, None);
    assert_eq!(one.context_used, None);

    archive(&inbox, &root, true).unwrap();
    assert_eq!(put_away(&inbox, 4), (Vec::new(), Vec::new(), 0));

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_session_put_away_is_not_copied_where_it_lies() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let root = created(&inbox, None);
    archive(&inbox, &root, false).unwrap();

    let before = std::fs::read_dir(sessions(&dir)).unwrap().count();
    let error = fork(&inbox, &root).unwrap_err();

    assert_eq!(error.name(), "SessionArchived");
    assert!(
        error.report(false).contains("restore it first"),
        "{}",
        error.report(false)
    );
    assert_eq!(std::fs::read_dir(sessions(&dir)).unwrap().count(), before);
    assert!(dir.0.path().join("archive").join(&root).is_dir());

    // Brought back, it is copied as any other.
    archive(&inbox, &root, true).unwrap();
    let copy = fork(&inbox, &root).unwrap();

    assert_ne!(copy, root);
    assert!(sessions(&dir).join(&copy).is_dir());

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_session_put_away_is_not_warmed_where_it_lies() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let root = created(&inbox, None);
    archive(&inbox, &root, false).unwrap();

    let (sender, done) = channel();
    let post = Post::Mail {
        id: root.clone(),
        mail: Mail::Warm {
            input: Input::Warm {},
            done: sender.into(),
        },
    };
    inbox.send(post).ok().unwrap();

    // The one rule of a session named and not in reach: it is put away,
    // and the way back is to restore it.
    let refused = heard(&done).unwrap_err();

    assert_eq!(refused.code, "SessionArchived");
    assert_eq!(
        refused.display_detail(),
        "SessionArchived: restore it first"
    );
    assert!(dir.0.path().join("archive").join(&root).is_dir());
    assert!(!sessions(&dir).join(&root).exists());

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_shelf_entry_that_cannot_be_read_is_named_and_not_dropped() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let good = created(&inbox, None);
    archive(&inbox, &good, false).unwrap();

    // A shelf may hold entries lh cannot read: it says so rather than
    // nothing.
    let shelf = dir.0.path().join("archive");
    shelf_entry(&shelf, "bad00001", Some("not a log at all\n"), 0o700);
    shelf_entry(&shelf, "blank001", Some(""), 0o700);
    // A directory others may read is no session of ours, whatever it holds.
    shelf_entry(&shelf, "unsafe01", Some("not a log at all\n"), 0o755);
    // A session whose log went away as the walk reached it: a restore racing
    // the listing leaves the same, and it is no failure.
    shelf_entry(&shelf, "gone0001", None, 0o700);

    let (listed, unreadable, unnamed) = put_away(&inbox, 5);

    assert_eq!(unnamed, 0);

    assert_eq!(
        listed
            .iter()
            .map(|brief| brief.id.as_str())
            .collect::<Vec<_>>(),
        [good.as_str()]
    );

    let named: Vec<&str> = unreadable.iter().map(|(id, _)| id.as_str()).collect();

    assert_eq!(named, ["bad00001", "blank001", "unsafe01"]);
    for (id, error) in &unreadable {
        assert_eq!(error.code, "SessionUnreadable", "{id}");
        assert!(!error.display_detail().is_empty(), "{id}");
    }
    // Each says what was wrong with it: the one nobody may read is refused
    // for its permissions, and the two that can be read for what they hold.
    let why = |id: &str| -> String {
        let (_, error) = unreadable.iter().find(|(other, _)| other == id).unwrap();

        error.display_detail().to_owned()
    };
    assert!(
        why("unsafe01").contains("UnsafePermissions"),
        "{}",
        why("unsafe01")
    );
    assert!(
        !why("bad00001").contains("UnsafePermissions"),
        "{}",
        why("bad00001")
    );
    assert_eq!(why("blank001"), "its log holds no record lh can read");

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_shelf_bigger_than_the_budget_names_its_share_and_counts_the_rest() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let good = created(&inbox, None);
    archive(&inbox, &good, false).unwrap();

    // A shelf larger than the listing's budget: what a whole disk of put-away
    // sessions that no longer read as lh wrote them would cost. Logs that do
    // not parse and logs that hold no record both cost a name.
    let shelf = dir.0.path().join("archive");
    let unparsed = UNREADABLE_LIMIT + 3;
    let empty = UNREADABLE_LIMIT + 5;
    for number in 0..unparsed {
        let id = format!("bad{number:05}");

        shelf_entry(&shelf, &id, Some("not a log at all\n"), 0o700);
    }
    for number in 0..empty {
        let id = format!("blank{number:03}");

        shelf_entry(&shelf, &id, Some(""), 0o700);
    }

    let (listed, unreadable, unnamed) = put_away(&inbox, 6);

    // The one that reads is still shown, and the budget bounds the names.
    assert_eq!(
        listed
            .iter()
            .map(|brief| brief.id.as_str())
            .collect::<Vec<_>>(),
        [good.as_str()]
    );
    assert_eq!(unreadable.len(), UNREADABLE_LIMIT);
    assert_eq!(unnamed, (unparsed + empty - UNREADABLE_LIMIT) as u64);
    // The first by id, so two listings name the same ones.
    assert_eq!(unreadable[0].0, "bad00000");
    assert_eq!(unreadable[UNREADABLE_LIMIT - 1].0, {
        format!("bad{:05}", UNREADABLE_LIMIT - 1)
    });
    assert!(
        unreadable
            .iter()
            .all(|(_, error)| error.code == "SessionUnreadable")
    );

    inbox.send(Post::Close).ok().unwrap();
}
