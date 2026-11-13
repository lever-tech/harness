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
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001", "alpha001/review"]);
    for (prefix, full) in [
        ("alph", "alpha001"),
        ("alpha001/rev", "alpha001/review"),
        ("alpha001/", "alpha001/review"),
    ] {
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
    assert_eq!(provider.finish().len(), 3);
}

#[test]
fn ambiguous_beginnings_list_at_most_eight_ids_in_roster_order() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let ids: Vec<_> = (0..10).rev().map(|index| format!("aa{index:02}")).collect();
    let refs: Vec<_> = ids.iter().map(String::as_str).collect();
    let (root, mut owner, connection) = inventory(&provider, &refs);
    lh_testkit::succeeded(&run(root.path(), "aa09"));
    ended(&connection, "aa09");
    let output = run(root.path(), "aa");
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("SessionAmbiguous"), "{error}");
    assert!(
        error.contains("aa09, aa00, aa01, aa02, aa03, aa04, aa05, aa06"),
        "{error}"
    );
    assert!(
        !error.contains("aa07") && !error.contains("aa08"),
        "{error}"
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

/// Waits for the owner to publish the settings change before starting a command.
fn name(connection: &mut Connection, id: &str, name: &str) {
    connection
        .send(&Up::Set {
            session: id.into(),
            key: 42,
            name: Some(name.into()),
            effort: None,
        })
        .unwrap();
    loop {
        if let Down::Briefs { briefs } = daemon::next(connection)
            && briefs
                .iter()
                .any(|brief| brief.id == id && brief.name.as_deref() == Some(name))
        {
            return;
        }
    }
}

/// Waits until a finished turn is in the roster the next command will read.
fn ended(connection: &Connection, id: &str) {
    loop {
        if let Down::Briefs { briefs } = daemon::next(connection)
            && briefs
                .iter()
                .any(|brief| brief.id == id && brief.ended.is_some())
        {
            return;
        }
    }
}

fn sessions(root: &Path, args: &[&str]) -> Output {
    super::command::output(
        crate::lh(root)
            .args(["sessions", "--state-dir", "daemon"])
            .args(args),
    )
}

#[test]
fn the_text_list_pads_display_columns_caps_name_padding_and_uses_the_clock() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, mut connection) =
        inventory(&provider, &["aaaaaa01", "bbbbbb01", "cccccc01", "dddddd01"]);
    name(&mut connection, "aaaaaa01", "中e\u{301}");
    name(&mut connection, "bbbbbb01", &"x".repeat(40));
    name(&mut connection, "dddddd01", "z");
    lh_testkit::advance(root.path(), std::time::Duration::from_secs(120));
    let output = sessions(root.path(), &[]);
    lh_testkit::succeeded(&output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "中e\u{301}{}idle  aaaaaa · 2m\n{}  idle  bbbbbb · 2m\ncccccc{}idle  2m\nz{}idle  dddddd · 2m\n",
            " ".repeat(31),
            "x".repeat(40),
            " ".repeat(28),
            " ".repeat(33)
        )
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn the_json_list_uses_attention_order_and_omits_quiet_children() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let (root, mut owner, connection) = inventory(&provider, &["aaa001", "zzz001", "aaa001/quiet"]);
    lh_testkit::succeeded(&run(root.path(), "zzz001"));
    ended(&connection, "zzz001");
    let output = sessions(root.path(), &["--json"]);
    lh_testkit::succeeded(&output);
    let briefs: Vec<lh_session::roster::Brief> = output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(
        briefs
            .iter()
            .map(|brief| brief.id.as_str())
            .collect::<Vec<_>>(),
        ["zzz001", "aaa001"]
    );
    assert_eq!(briefs[0].turns, 1);
    assert_eq!(briefs[0].attention(), lh_session::roster::Attention::Unseen);
    assert_eq!(briefs[1].attention(), lh_session::roster::Attention::Idle);
    let text = sessions(root.path(), &[]);
    lh_testkit::succeeded(&text);
    assert!(
        String::from_utf8(text.stdout)
            .unwrap()
            .starts_with("zzz001  done · unseen  now\n")
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn no_sessions_prints_nothing_and_an_existing_owner_does_not_read_config() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, connection) = inventory(&provider, &[]);
    for args in [vec![], vec!["--json"], vec!["--config", "absent"]] {
        let output = sessions(root.path(), &args);
        lh_testkit::succeeded(&output);
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn text_watch_prints_the_initial_list_then_each_changed_row_even_a_quiet_child() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, mut connection) = inventory(&provider, &["aaaaaa01", "aaaaaa01/quiet"]);
    let mut watch = super::session_output::Printed::start(
        root.path(),
        &["sessions", "--state-dir", "daemon", "--watch"],
    );
    assert_eq!(watch.line(), "aaaaaa01  idle  now\n");
    name(&mut connection, "aaaaaa01", "renamed");
    assert_eq!(watch.line(), "renamed  idle  aaaaaa01 · now\n");
    name(&mut connection, "aaaaaa01/quiet", "child");
    assert_eq!(watch.line(), "  child  idle  quiet · now\n");
    watch.signal(libc::SIGINT);
    assert_eq!(watch.wait().code(), Some(130));
    assert_eq!(watch.error(), "");
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn json_watch_emits_each_changed_brief_and_stops_when_its_reader_closes() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, mut connection) = inventory(&provider, &["aaaaaa01", "aaaaaa01/quiet"]);
    let mut watch = super::session_output::Printed::start(
        root.path(),
        &["sessions", "--state-dir", "daemon", "--watch", "--json"],
    );
    let first: lh_session::roster::Brief = serde_json::from_str(&watch.line()).unwrap();
    assert_eq!(first.id, "aaaaaa01");
    for (id, changed) in [("aaaaaa01", "renamed"), ("aaaaaa01/quiet", "child")] {
        name(&mut connection, id, changed);
        let brief: lh_session::roster::Brief = serde_json::from_str(&watch.line()).unwrap();
        assert_eq!(brief.id, id);
        assert_eq!(brief.name.as_deref(), Some(changed));
    }
    watch.close();
    assert_eq!(watch.wait().code(), Some(0));
    assert_eq!(watch.error(), "");
    assert!(owner.alive());
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}
