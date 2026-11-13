//! Cold discovery keeps unreadable logs visible and never follows links.
use lh_daemon::{
    log::Log,
    registry::{
        Post,
        scan::{UNREADABLE_LIMIT, scan},
    },
};
use lh_host::file::Directory;
use lh_session::record::{Record, VERSION};
use lh_testkit::tempdir;
use std::{fs, os::unix::fs::symlink, path::Path, sync::mpsc};

use super::common;

/// Writes a real current log, or an intentionally old header, into a private directory.
fn session(path: &Path, old: bool) {
    let dir = Directory::create(path).unwrap();
    let mut log = Log::create(&dir).unwrap();
    let mut records = common::opening();
    if old && let Record::Session(header) = &mut records[0] {
        header.version = VERSION - 1;
    }
    for record in records {
        log.append(&record).unwrap();
    }
    log.sync().unwrap();
}

/// Roots, children and grandchildren are found, while old logs are counted and links ignored.
#[test]
fn real_tree_reports_current_logs_and_old_version_without_following_links() {
    let root = tempdir();
    session(&root.path().join("parent"), false);
    fs::create_dir(root.path().join("parent/agents")).unwrap();
    session(&root.path().join("parent/agents/review"), false);
    fs::create_dir(root.path().join("parent/agents/review/agents")).unwrap();
    session(
        &root.path().join("parent/agents/review/agents/detail"),
        false,
    );
    session(&root.path().join("old"), true);
    symlink(root.path().join("parent"), root.path().join("linked")).unwrap();
    symlink(
        root.path().join("parent"),
        root.path().join("parent/agents/loop"),
    )
    .unwrap();
    let linked_log = Directory::create(&root.path().join("linked-log")).unwrap();
    symlink(
        root.path().join("parent/log.jsonl"),
        linked_log.path().join("log.jsonl"),
    )
    .unwrap();
    let external = tempdir();
    session(&external.path().join("hidden"), false);
    let linked_agents = Directory::create(&root.path().join("linked-agents")).unwrap();
    symlink(external.path(), linked_agents.path().join("agents")).unwrap();
    let (inbox, posts) = mpsc::channel();
    let result = scan(root.path(), &inbox);
    assert_eq!(result.found, 3);
    assert_eq!(result.unreadable_count, 1);
    assert_eq!(result.unreadable[0].0, "old");
    assert!(!result.disconnected);
    let mut names = vec![];
    for post in posts.try_iter() {
        let Post::Report { id, life, report } = post else {
            panic!()
        };
        assert_eq!(life, 0);
        assert!(report.gone);
        names.push(id);
    }
    names.sort();
    assert_eq!(names, ["parent", "parent/review", "parent/review/detail"]);
}

/// Diagnostics are capped without losing the number of unreadable sessions.
#[test]
fn unreadable_diagnostic_budget_keeps_total_count() {
    let root = tempdir();
    for index in 0..UNREADABLE_LIMIT + 3 {
        session(&root.path().join(format!("old-{index}")), true);
    }
    let (inbox, _posts) = mpsc::channel();
    let result = scan(root.path(), &inbox);
    assert_eq!(result.found, 0);
    assert_eq!(result.unreadable_count, UNREADABLE_LIMIT + 3);
    assert_eq!(result.unreadable.len(), UNREADABLE_LIMIT);
    assert!(
        result
            .unreadable
            .iter()
            .all(|(id, error)| id.len() <= 128 && error.len() <= 512)
    );
}

/// Discovery stops when there is no registry left to receive its reports.
#[test]
fn disconnected_registry_stops_scan() {
    let root = tempdir();
    session(&root.path().join("parent"), false);
    let (inbox, posts) = mpsc::channel();
    drop(posts);
    let result = scan(root.path(), &inbox);
    assert!(result.disconnected);
    assert_eq!(result.found, 0);
    assert_eq!(result.unreadable_count, 0);
}
