//! A session put away and brought back, and one made again beside itself,
//! by real actors on their threads: the directory moves or is copied
//! whole, and the lists are told.
use super::{
    common::*,
    registry::{idle, reply, send},
};
use lh_core::{error::Result, record::InputOrigin, time::Moment};
use lh_daemon::{
    actor::Mail,
    registry::{Post, Registry},
};
use lh_session::{
    machine::Input,
    protocol::{Down, Event},
};
use std::{
    fs,
    path::PathBuf,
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

/// The next delete the list is told of.
fn deleted(list: &Receiver<Down>) -> Vec<String> {
    for _ in 0..MESSAGES {
        if let Down::Deleted { sessions } = heard(list) {
            return sessions;
        }
    }
    panic!("no delete was heard in {MESSAGES} messages");
}

/// Waits until `id` is idle in the list, with no sleep and no clock.
fn idle_brief(list: &Receiver<Down>, id: &str) {
    for _ in 0..MESSAGES {
        if let Down::Briefs { briefs } = heard(list)
            && briefs
                .iter()
                .any(|brief| brief.id == id && brief.phase.is_none())
        {
            return;
        }
    }
    panic!("{id} was not heard idle in {MESSAGES} messages");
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
        archived: false,
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    heard(&made)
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
        archived: false,
    };
    inbox.send(create).ok().unwrap();

    heard(&made).unwrap()
}

/// A session with an agent, `review`, that has answered: the session's
/// id, and the answer.
fn begun(dir: &Dir, inbox: &Sender<Post>) -> (String, String) {
    begun_with(dir, inbox, None)
}

/// `begun` at a name of the caller's.
fn begun_named(dir: &Dir, inbox: &Sender<Post>, id: &str) -> (String, String) {
    begun_with(dir, inbox, Some(id))
}

fn begun_with(dir: &Dir, inbox: &Sender<Post>, id: Option<&str>) -> (String, String) {
    let root = id
        .map(str::to_owned)
        .unwrap_or_else(|| lh_host::session::id::new_id().unwrap());
    seed_root(&sessions(dir), &root, Some(("review", "reviewer")));

    // An agent of it, which has answered and whose completion woke the parent.
    let (told, said) = reply();
    let post = send(&root, "review", "look", 7, 4, told);
    inbox.send(post).ok().unwrap();
    let answer = heard(&said).unwrap();

    let review = format!("{root}/review");
    let (watch, briefs) = channel();
    inbox.send(Post::Watch(watch.into())).ok().unwrap();
    let (mut child_idle, mut root_done) = (false, false);
    for _ in 0..MESSAGES {
        if child_idle && root_done {
            break;
        }
        let Down::Briefs { briefs } = heard(&briefs) else {
            continue;
        };
        for brief in briefs {
            if brief.id == review && brief.phase.is_none() {
                child_idle = true;
            }
            if brief.id == root && brief.turns >= 1 && brief.phase.is_none() {
                root_done = true;
            }
        }
    }
    assert!(child_idle && root_done, "the child answered and the parent woke");

    (root, answer)
}

/// The ids of the next `count` sessions the list is told of.
fn listed(list: &Receiver<Down>, count: usize) -> Vec<String> {
    let mut ids = Vec::new();

    for _ in 0..MESSAGES {
        if ids.len() >= count {
            break;
        }
        if let Down::Briefs { briefs } = heard(list) {
            ids.extend(briefs.into_iter().map(|brief| brief.id));
        }
    }
    ids
}

/// The most messages a helper reads before it fails, so no wait is unbounded.
const MESSAGES: usize = 64;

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

    assert_eq!(delete(&inbox, &kept).unwrap_err().name(), "FsBusy");
    assert_eq!(fork(&inbox, &kept).unwrap_err().name(), "FsBusy");

    // Putting away only writes a marker, so no filesystem job is needed:
    // it works where the others are refused.
    archive(&inbox, &away, false).unwrap();
    assert!(sessions(&dir).join(&away).join("archived").is_file());

    let leftovers = std::fs::read_dir(dir.0.path()).unwrap();
    assert_eq!(leftovers.count(), 1, "sessions only");
    assert!(sessions(&dir).join(&kept).is_dir());
    inbox.send(Post::Close).ok().unwrap();
}

/// Waits until each of `ids` is told as archived `flag`: the list is told
/// in order, so what came before is read first.
fn told_archived(list: &Receiver<Down>, ids: &[&str], flag: bool) {
    let mut told: Vec<String> = Vec::new();

    for _ in 0..MESSAGES {
        if told.len() == ids.len() {
            return;
        }
        let said = heard(list);
        if let Down::Briefs { briefs } = said {
            for brief in briefs {
                let wanted = ids.contains(&brief.id.as_str());
                if wanted && brief.archived == flag && !told.contains(&brief.id) {
                    told.push(brief.id);
                }
            }
        }
    }
    panic!("the list was not told {ids:?} as {flag} in {MESSAGES} messages");
}

/// Archive writes a marker in the root's own directory and moves nothing:
/// the session stays reachable, and its list is told of the root and its
/// agent as archived. Restore removes the marker and is told the same way.
#[test]
fn a_session_is_archived_by_its_marker_and_stays_reachable() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _answer) = begun(&dir, &inbox);
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();

    // The agent has answered, and may not have said yet that it is idle.
    idle_brief(&lists, &root);

    archive(&inbox, &root, false).unwrap();

    let home = sessions(&dir).join(&root);
    assert!(home.join("archived").is_file(), "the marker is written");
    assert!(home.is_dir(), "the session stays where it is");
    assert!(!dir.0.path().join("archive").exists());
    told_archived(&lists, &[&root, &review], true);

    // Archived, the session is still reachable: a view follows it, and a
    // prompt is taken.
    let (view, events) = channel();
    let mail = Mail::Subscribe {
        after: None,
        view: view.into(),
    };
    inbox
        .send(Post::Mail {
            id: root.clone(),
            mail,
        })
        .ok()
        .unwrap();
    assert!(matches!(heard(&events), Event::Head { .. }), "a head");

    let (taken, said) = channel();
    let input = Input::Prompt {
        own: None,
        attended: false,
        grant: None,
        client: CLIENT.into(),
        key: 1,
        text: "again".into(),
        files: Vec::new(),
        origin: InputOrigin::View,
    };
    let mail = Mail::Submit {
        input,
        load: Vec::new(),
        attached: Vec::new(),
        uploads: Vec::new(),
        mark: 0,
        taken: taken.into(),
    };
    inbox
        .send(Post::Mail {
            id: root.clone(),
            mail,
        })
        .ok()
        .unwrap();
    heard(&said).unwrap();

    // Restore takes the marker away, and the list is told it is back.
    archive(&inbox, &root, true).unwrap();

    assert!(!home.join("archived").exists(), "the marker is gone");
    assert!(home.is_dir());
    told_archived(&lists, &[&root, &review], false);

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_session_is_made_again_with_its_agents_and_is_nobodys_but_its_own() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _answer) = begun(&dir, &inbox);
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

    // The agent's answer is in both copies, and the first session's is still.
    for parent in [&copy, &root] {
        let child_log = home
            .join(parent)
            .join("agents")
            .join("review")
            .join(&log);
        let written = std::fs::read_to_string(child_log).unwrap();
        assert!(written.contains("heard: look"), "{parent} kept its answer");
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
    let (root, _) = begun(&dir, &inbox);
    let review = format!("{root}/review");
    let (home, state) = (sessions(&dir), dir.0.path().to_owned());

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    idle_brief(&lists, &root);

    // A symlink is removed, not followed.
    let outside = state.join("outside");
    std::fs::write(&outside, "kept").unwrap();
    std::os::unix::fs::symlink(&outside, home.join(&root).join("outside-link")).unwrap();

    let (sender, done) = channel();
    let post = Post::Delete {
        id: root.clone(),
        reply: sender.into(),
    };
    inbox.send(post).ok().unwrap();

    assert_eq!(deleted(&lists), [root.clone(), review.clone()]);
    assert!(!home.join(&root).exists());

    heard(&done).unwrap();
    assert!(outside.is_file());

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
fn a_folded_id_names_the_session_as_it_is_archived_and_deleted() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _) = begun_named(&dir, &inbox, "k7m2x9qd");
    assert_eq!(root, "k7m2x9qd");
    let review = format!("{root}/review");

    let (list, lists) = channel();
    inbox.send(Post::Watch(list.into())).ok().unwrap();
    idle_brief(&lists, &root);

    archive(&inbox, "K7M2X9QD", false).unwrap();
    assert!(sessions(&dir).join(&root).join("archived").is_file());
    told_archived(&lists, &[&root, &review], true);

    archive(&inbox, "K7M2X9QD", true).unwrap();
    assert!(!sessions(&dir).join(&root).join("archived").exists());
    told_archived(&lists, &[&root, &review], false);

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

    let (id, _) = begun(&dir, &inbox);
    let (reply_tx, reply_rx) = channel();
    inbox
        .send(Post::Fork {
            id,
            reply: reply_tx.into(),
            archived: false,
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
fn a_session_put_away_is_copied_as_it_lies_and_the_copy_is_put_away() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let root = created(&inbox, None);
    archive(&inbox, &root, false).unwrap();

    // The copy is a session a person began: it is not put away, though
    // its source is, because the copy says nothing of the source's marker.
    let copy = fork(&inbox, &root).unwrap();

    assert_ne!(copy, root);
    assert!(sessions(&dir).join(&copy).is_dir());
    assert!(!sessions(&dir).join(&copy).join("archived").exists());
    assert!(sessions(&dir).join(&root).join("archived").is_file());

    inbox.send(Post::Close).ok().unwrap();
}

/// Warm asks the same of an archived begun session as of an unarchived one:
/// the archive changes where a session is listed, not what it can do.
#[test]
fn a_session_put_away_is_warmed_as_it_would_be_unarchived() {
    let dir = Dir::new();
    let inbox = owner(&dir);
    let (root, _answer) = begun(&dir, &inbox);
    let (other, _other_answer) = begun(&dir, &inbox);

    archive(&inbox, &root, false).unwrap();
    assert!(sessions(&dir).join(&root).join("archived").is_file());

    let warm = |id: &str| {
        let (sender, done) = channel();
        let post = Post::Mail {
            id: id.into(),
            mail: Mail::Warm {
                input: Input::Warm {},
                done: sender.into(),
            },
        };
        inbox.send(post).ok().unwrap();
        heard(&done)
    };

    // Put away, the session is reached like any other: its answer is the
    // one an unarchived begun session gives.
    assert_eq!(warm(&root), warm(&other));

    inbox.send(Post::Close).ok().unwrap();
}

/// A daemon that ran before sessions were marked left each root put away in
/// `archive/`. The next start moves each into `sessions/`, marked, and leaves
/// one whose id `sessions/` already holds, naming it.
#[test]
fn a_root_put_away_in_the_old_archive_is_moved_into_sessions_marked() {
    let dir = Dir::new();
    let state = dir.0.path();
    let archive_dir = state.join("archive");
    let sessions_dir = state.join("sessions");
    lh_host::file::create_dir(&sessions_dir).unwrap();
    for id in ["old", "twin"] {
        lh_host::file::create_dir(&archive_dir.join(id)).unwrap();
        fs::write(archive_dir.join(id).join("log.jsonl"), id).unwrap();
    }
    lh_host::file::create_dir(&sessions_dir.join("twin")).unwrap();

    let migrated = lh_daemon::registry::archive::migrate(&archive_dir, &sessions_dir);

    assert_eq!(migrated.moved, 1);
    assert_eq!(
        fs::read(sessions_dir.join("old").join("log.jsonl")).unwrap(),
        b"old"
    );
    assert!(sessions_dir.join("old").join("archived").is_file());
    assert!(!archive_dir.join("old").exists());
    assert!(archive_dir.join("twin").is_dir());
    assert!(!sessions_dir.join("twin").join("archived").exists());
    assert_eq!(migrated.left.len(), 1);
    assert_eq!(migrated.left[0].0, "twin");
}

/// A start reads at most the limit of entries in the old `archive/`, junk
/// included. The rest stay there, so `archive/` stays too.
#[test]
fn a_start_moves_no_more_than_the_limit_and_leaves_the_rest() {
    use lh_daemon::registry::archive::MIGRATE_LIMIT;

    assert_eq!(MIGRATE_LIMIT, 10_000);
    let dir = Dir::new();
    let state = dir.0.path();
    let archive_dir = state.join("archive");
    let sessions_dir = state.join("sessions");
    lh_host::file::create_dir(&sessions_dir).unwrap();
    for n in 0..=MIGRATE_LIMIT {
        lh_host::file::create_dir(&archive_dir.join(format!("r{n}"))).unwrap();
    }

    let migrated = lh_daemon::registry::archive::migrate(&archive_dir, &sessions_dir);

    assert!(migrated.capped);
    assert_eq!(migrated.moved, MIGRATE_LIMIT);
    assert!(archive_dir.is_dir());
    assert_eq!(migrated.failed, None);
}

/// Junk in the old `archive/` is not moved, and is named in the result the
/// way a collision is, rather than passed over in silence.
#[test]
fn junk_in_the_old_archive_is_left_and_named() {
    let dir = Dir::new();
    let state = dir.0.path();
    let archive_dir = state.join("archive");
    let sessions_dir = state.join("sessions");
    lh_host::file::create_dir(&sessions_dir).unwrap();
    lh_host::file::create_dir(&archive_dir).unwrap();
    lh_host::file::create_dir(&archive_dir.join("keep")).unwrap();
    // Longer than an id may be, so it is not a valid one.
    let too_long = "x".repeat(129);
    lh_host::file::create_dir(&archive_dir.join(&too_long)).unwrap();
    std::fs::write(archive_dir.join("a-file"), b"x").unwrap();

    let migrated = lh_daemon::registry::archive::migrate(&archive_dir, &sessions_dir);

    assert_eq!(migrated.moved, 1);
    assert!(sessions_dir.join("keep").is_dir());
    let named: Vec<&str> = migrated
        .left
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(named.len(), 2, "{:?}", migrated.left);
    assert!(named.contains(&"a-file"), "{named:?}");
    assert!(named.contains(&too_long.as_str()), "{named:?}");
    assert!(archive_dir.is_dir(), "junk keeps archive/");
    assert_eq!(migrated.failed, None);
}

/// A name that is not UTF-8 is junk too, left and named with its reason.
///
/// Linux only: APFS refuses to make such a name (`EILSEQ`), so on macOS the
/// directory this is about cannot exist.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_utf8_is_left_and_named() {
    use std::os::unix::ffi::OsStrExt;

    let dir = Dir::new();
    let state = dir.0.path();
    let archive_dir = state.join("archive");
    let sessions_dir = state.join("sessions");
    lh_host::file::create_dir(&sessions_dir).unwrap();
    lh_host::file::create_dir(&archive_dir).unwrap();
    let not_utf8 = std::ffi::OsStr::from_bytes(b"bad\xff");
    lh_host::file::create_dir(&archive_dir.join(not_utf8)).unwrap();

    let migrated = lh_daemon::registry::archive::migrate(&archive_dir, &sessions_dir);

    assert_eq!(migrated.moved, 0);
    assert_eq!(migrated.left.len(), 1, "{:?}", migrated.left);
    let (name, why) = &migrated.left[0];
    assert!(name.starts_with("bad"), "{name}");
    assert!(why.contains("UTF-8"), "{why}");
    assert!(archive_dir.is_dir(), "junk keeps archive/");
    assert_eq!(migrated.failed, None);
}
