//! The command-line view of the owner's inventory, through the real executable.
use super::daemon::{self, Owner};
use lh_daemon::client::Connection;
use lh_host::file::{self, Directory};
use lh_session::protocol::{Down, Up};
use lh_testkit::{Peer, TempDir, chat, response, tempdir};
use std::{collections::BTreeSet, fs, path::Path, process::Output};

/// A real empty log supplies deterministic names without changing the id generator.
pub(super) fn inventory(provider: &Peer, ids: &[&str]) -> (TempDir, Owner, Connection) {
    let root = tempdir();
    daemon::settings(root.path(), provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let template = daemon::create(&mut connection, false, false);
    let path = owner.state.join("sessions").join(&template);
    let log = fs::read(path.join("log.jsonl")).unwrap();
    drop(connection);
    owner.stop(libc::SIGTERM);
    fs::remove_dir_all(&path).unwrap();

    for id in ids {
        let mut path = owner.state.join("sessions");
        for (index, part) in id.split('/').enumerate() {
            if index > 0 {
                path.push("agents");
                if !path.exists() {
                    Directory::create(&path).unwrap();
                }
            }
            path.push(part);
            if !path.exists() {
                Directory::create(&path).unwrap();
            }
        }
        file::create_file(&path.join("log.jsonl"), &log).unwrap();
    }

    let (owner, mut connection) = Owner::start(root.path());
    connection.send(&Up::Watch).unwrap();
    let mut known = BTreeSet::new();
    while known.len() < ids.len() {
        if let Down::Briefs { briefs } = daemon::next(&connection) {
            known.extend(briefs.into_iter().map(|brief| brief.id));
        }
    }
    assert_eq!(known, ids.iter().map(|id| (*id).to_owned()).collect());
    (root, owner, connection)
}

fn run(root: &Path, id: &str) -> Output {
    super::command::output(crate::lh(root).args([
        "run",
        "--state-dir",
        "daemon",
        "--session",
        id,
        "--prompt",
        "go",
        "--json",
    ]))
}

#[test]
fn exact_ids_win_over_longer_ids_and_child_ids() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha", "alphabet", "alpha/child"]);
    let output = run(root.path(), "alpha");
    lh_testkit::succeeded(&output);
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(printed.contains("\"session\":\"alpha\""), "{printed}");
    assert!(!printed.contains("alphabet") && !printed.contains("alpha/child"));
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn unique_beginnings_resolve_roots_and_quiet_children_at_the_same_depth() {
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001", "alpha001/review"]);
    for (prefix, full) in [("alph", "alpha001"), ("alpha001/rev", "alpha001/review")] {
        let output = run(root.path(), prefix);
        lh_testkit::succeeded(&output);
        let printed = String::from_utf8(output.stdout).unwrap();
        assert!(
            printed.contains(&format!("\"session\":\"{full}\"")),
            "{printed}"
        );
    }
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn ambiguous_beginnings_list_at_most_eight_ids_in_roster_order() {
    let provider = Peer::start(vec![]);
    let ids: Vec<_> = (0..10).rev().map(|index| format!("aa{index:02}")).collect();
    let refs: Vec<_> = ids.iter().map(String::as_str).collect();
    let (root, mut owner, connection) = inventory(&provider, &refs);
    let output = run(root.path(), "aa");
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("SessionAmbiguous"), "{error}");
    assert!(
        error.contains("aa00, aa01, aa02, aa03, aa04, aa05, aa06, aa07"),
        "{error}"
    );
    assert!(
        !error.contains("aa08") && !error.contains("aa09"),
        "{error}"
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}
