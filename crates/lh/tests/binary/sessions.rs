//! Session selectors and roster output through the real executable.
use super::{
    daemon::{self, Owner},
    scripted::Script,
};
use lh_daemon::client::{self, Connection};
use lh_host::file::{self, Directory};
use lh_session::{
    client::Mirror,
    protocol::{Down, Up},
    record::Outcome,
    roster::{Attention, Brief},
};
use lh_testkit::{HANG, Peer, TempDir, chat, response, tempdir, tool_call};
use serde_json::json;
use std::{collections::BTreeSet, fs, io::Write, path::Path, process::Output, sync::mpsc};

/// Copies one real empty log to deterministic ids without changing the id generator.
fn inventory(provider: &Peer, ids: &[&str]) -> (TempDir, Owner, Connection) {
    inventory_with(provider, ids, &[])
}

/// `inventory`, and an agent under each `(parent, child)`.
fn inventory_with(
    provider: &Peer,
    ids: &[&str],
    agents: &[(&str, &str)],
) -> (TempDir, Owner, Connection) {
    let root = tempdir();
    daemon::settings(root.path(), provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let template = daemon::create(&mut connection, false);
    // A name taken and let go writes a log, and leaves no turn in it.
    name(&mut connection, &template, "template");
    connection
        .send(&Up::Set {
            session: template.clone(),
            tag: 43,
            name: Some(String::new()),
            effort: None,
            profile: None,
            shell: None,
            switch: None,
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        })
        .unwrap();
    daemon::brief(&mut connection, |brief| {
        brief.id == template && brief.name.is_none()
    });
    let path = owner.state.join("sessions").join(&template);
    let log = fs::read(path.join("log.jsonl")).unwrap();
    drop(connection);
    owner.stop(libc::SIGTERM);
    fs::remove_dir_all(&path).unwrap();

    for id in ids {
        let path = owner.state.join("sessions").join(id);
        Directory::create(&path).unwrap();
        file::create_file(&path.join("log.jsonl"), &log).unwrap();
    }

    for (parent, child) in agents {
        let path = owner
            .state
            .join("sessions")
            .join(parent)
            .join("agents")
            .join(child);
        file::create_dir(path.parent().unwrap()).unwrap();
        Directory::create(&path).unwrap();
        file::create_file(&path.join("log.jsonl"), &log).unwrap();
    }

    let (owner, mut connection) = Owner::start(root.path());
    connection.send(&Up::Watch).unwrap();
    let expected: BTreeSet<_> = ids
        .iter()
        .map(|id| (*id).to_owned())
        .chain(
            agents
                .iter()
                .map(|(parent, child)| format!("{parent}/{child}")),
        )
        .collect();
    let mut known = BTreeSet::new();
    while known.len() < expected.len() {
        if let Down::Briefs { briefs } = daemon::next(&connection) {
            known.extend(briefs.into_iter().map(|brief| brief.id));
        }
    }
    assert_eq!(known, expected);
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

fn name(connection: &mut Connection, id: &str, name: &str) {
    connection
        .send(&Up::Set {
            session: id.into(),
            tag: 42,
            name: Some(name.into()),
            effort: None,
            profile: None,
            shell: None,
            switch: None,
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        })
        .unwrap();
    daemon::brief(connection, |brief| {
        brief.id == id && brief.name.as_deref() == Some(name)
    });
}

#[test]
fn a_session_nothing_was_sent_to_is_not_listed_and_keeps_only_a_draft() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, false);
    let path = owner.state.join("sessions").join(&session);

    let listed = || {
        let mut command = crate::lh(root.path());
        command.args(["sessions", "--state-dir", "daemon"]);
        let output = super::command::output(&mut command);
        lh_testkit::succeeded(&output);

        String::from_utf8(output.stdout).unwrap()
    };

    assert_eq!(listed(), "");
    assert!(!path.join("log.jsonl").exists());
    assert!(path.join("log.draft").is_file());

    // The first prompt makes it, and the list shows it from then on.
    daemon::prompt(&mut connection, &session, 1);
    assert_eq!(
        daemon::done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );
    assert!(path.join("log.jsonl").is_file());
    assert!(!path.join("log.draft").exists());
    assert_ne!(listed(), "");
}

#[test]
fn resolve_accepts_a_unique_beginning_and_reports_ambiguous_and_unknown_ids() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001", "alpha002", "beta0001"]);
    let output = run(root.path(), "bet");
    lh_testkit::succeeded(&output);
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("\"session\":\"beta0001\"")
    );

    for (id, expected) in [
        ("alpha", "SessionAmbiguous"),
        ("nosuch", "SessionNotOpened"),
    ] {
        let output = run(root.path(), id);
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
        if id == "alpha" {
            assert!(error.contains("alpha001, alpha002"), "{error}");
        } else {
            assert!(error.contains("nosuch"), "{error}");
        }
    }
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn sessions_prints_the_same_state_as_text_and_json() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, mut connection) = inventory(&provider, &["alpha001", "beta0001"]);
    name(&mut connection, "alpha001", "中");
    let mut command = crate::lh(root.path());
    command.args(["sessions", "--state-dir", "daemon"]);
    let text = super::command::output(&mut command);
    lh_testkit::succeeded(&text);
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        "中      idle  alpha0 · now\nbeta00  idle  now\n"
    );

    let json = super::command::output(crate::lh(root.path()).args([
        "sessions",
        "--state-dir",
        "daemon",
        "--json",
    ]));
    lh_testkit::succeeded(&json);
    let briefs: Vec<Brief> = json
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
        ["alpha001", "beta0001"]
    );
    assert_eq!(briefs[0].name.as_deref(), Some("中"));
    assert_eq!(briefs[1].name, None);
    assert!(
        briefs
            .iter()
            .all(|brief| brief.turns == 0 && brief.phase.is_none())
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_client_is_one_of_the_daemon_the_command_of_host_reaches() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001", "beta0001"]);
    let reach = crate::reach(&owner.state);
    let through = |words: &[&str], host: &str| {
        let mut command = crate::lh(root.path());
        // Nothing of this machine is read: it has no state to find.
        command.env("XDG_STATE_HOME", "/dev/null/none");
        command.args(words).args(["--host", host]);

        super::command::output(&mut command)
    };
    let said = |output: &Output| String::from_utf8(output.stderr.clone()).unwrap();

    let listed = through(&["sessions"], &reach);
    lh_testkit::succeeded(&listed);
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        "alpha0  idle  now\nbeta00  idle  now\n"
    );

    // A turn there, followed from here to its end.
    let run = ["run", "--session", "bet", "--prompt", "go", "--json"];
    let ran = through(&run, &reach);
    lh_testkit::succeeded(&ran);
    let ran = String::from_utf8(ran.stdout).unwrap();
    assert!(ran.contains("\"session\":\"beta0001\""), "{ran}");
    assert!(ran.contains("\"type\":\"done\""), "{ran}");

    // A command that reaches nothing says why itself, and is named.
    let nowhere = through(&["sessions"], "echo no route >&2; exit 3");
    assert_eq!(nowhere.status.code(), Some(1));
    assert_eq!(
        said(&nowhere),
        "no route\nlh: HostUnreachable\n  through: echo no route >&2; exit 3\n"
    );

    // A place is named one way.
    let both = through(&["sessions", "--state-dir", "daemon"], &reach);
    assert_eq!(both.status.code(), Some(2), "{}", said(&both));

    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn watch_prints_one_changed_row_and_exits_quietly_on_a_closed_pipe_write() {
    let provider = Peer::start(vec![]);
    let (root, owner, mut connection) = inventory(&provider, &["alpha001"]);
    let mut command = crate::lh(root.path());
    command.args(["sessions", "--state-dir", "daemon", "--watch"]);
    let mut watch = Script::spawn(root.path(), &mut command, "watch", owner);
    watch.until_text("alpha0  idle  now\n");
    name(&mut connection, "alpha001", "renamed");
    watch.until_text("renamed  idle  alpha0 · now\n");
    assert_eq!(
        String::from_utf8(watch.output.clone()).unwrap(),
        "alpha0  idle  now\nrenamed  idle  alpha0 · now\n"
    );

    watch.lose();
    name(&mut connection, "alpha001", "closed");
    assert_eq!(watch.wait().code(), Some(0));
    assert_eq!(fs::read_to_string(&watch.stderr).unwrap(), "");
    drop(connection);
    watch.owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_session_is_put_away_and_brought_back_from_the_command_line() {
    let provider = Peer::start(vec![]);
    let (root, owner, connection) = inventory(&provider, &["alpha001", "alpha002", "beta0001"]);
    let lh = |words: &[&str]| {
        let mut command = crate::lh(root.path());
        command.args(words).args(["--state-dir", "daemon"]);

        super::command::output(&mut command)
    };
    let said = |output: &Output| String::from_utf8(output.stderr.clone()).unwrap();

    // Whoever follows the list is told what changed: the session, marked.
    let mut command = crate::lh(root.path());
    command.args(["sessions", "--state-dir", "daemon", "--watch", "--json"]);
    let mut watch = Script::spawn(root.path(), &mut command, "watch", owner);
    watch.until_text("\"id\":\"beta0001\"");

    // A session is named as anywhere, and only one at a time.
    let ambiguous = lh(&["archive", "alpha"]);
    assert_eq!(ambiguous.status.code(), Some(1));
    assert!(
        said(&ambiguous).starts_with("lh: SessionAmbiguous"),
        "{}",
        said(&ambiguous)
    );

    let away = lh(&["archive", "bet"]);
    lh_testkit::succeeded(&away);
    assert!(away.stdout.is_empty());
    watch.until_text("\"id\":\"beta0001\",\"saved\":true");
    watch.until_text("\"archived\":true");

    // Put away is a marker: the session stays where it was, and is marked.
    let state = watch.owner.state.clone();
    assert!(state.join("sessions/beta0001/archived").is_file());
    assert!(state.join("sessions/beta0001/log.jsonl").is_file());
    assert!(!state.join("archive").exists());

    // The list keeps every session, the put away one marked.
    let listed = lh(&["sessions"]);
    lh_testkit::succeeded(&listed);
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        "alpha001  idle             now\nalpha002  idle             now\nbeta00    idle · archived  now\n"
    );

    let live = lh(&["sessions", "--json"]);
    lh_testkit::succeeded(&live);
    let live = String::from_utf8(live.stdout).unwrap();
    assert!(live.contains("\"id\":\"beta0001\""), "{live}");
    assert!(live.contains("\"archived\":true"), "{live}");

    // --archived keeps only those put away, and is followed like any list.
    let shelf = lh(&["sessions", "--archived", "--json"]);
    lh_testkit::succeeded(&shelf);
    let shelf = String::from_utf8(shelf.stdout).unwrap();
    assert_eq!(shelf.lines().count(), 1, "{shelf}");
    assert!(shelf.contains("\"id\":\"beta0001\""), "{shelf}");

    let rows = lh(&["sessions", "--archived"]);
    lh_testkit::succeeded(&rows);
    assert_eq!(
        String::from_utf8(rows.stdout).unwrap(),
        "beta00  idle · archived  now\n"
    );

    // Putting away what is put away already changes nothing and says so.
    lh_testkit::succeeded(&lh(&["archive", "bet"]));
    assert!(state.join("sessions/beta0001/archived").is_file());

    // One put away has no name but its id, as every session has.
    let unknown = lh(&["restore", "bet"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        said(&unknown).starts_with("lh: SessionNotRestored: UnknownSession"),
        "{}",
        said(&unknown)
    );

    lh_testkit::succeeded(&lh(&["restore", "beta0001"]));
    assert!(!state.join("sessions/beta0001/archived").exists());
    assert!(state.join("sessions/beta0001/log.jsonl").is_file());

    // Nothing is put away now, so the listing of them says nothing.
    let shelf = lh(&["sessions", "--archived", "--json"]);
    lh_testkit::succeeded(&shelf);
    assert!(shelf.stdout.is_empty());

    let listed = lh(&["sessions"]);
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        "alpha001  idle  now\nalpha002  idle  now\nbeta00    idle  now\n"
    );

    watch.lose();
    drop(connection);
    watch.owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_copy_does_not_bear_the_name_of_what_it_copies() {
    let provider = Peer::start(Vec::new());
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (_owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, false);
    name(&mut connection, &session, "errand");

    let mut command = crate::lh(root.path());
    command.args(["fork", &session, "--state-dir", "daemon"]);
    let forked = super::command::output(&mut command);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.trim_end();

    // The copy's own log says it has none, and the name stays where it
    // was given.
    daemon::brief(&mut connection, |brief| {
        brief.id == copy && brief.name.is_none()
    });
    daemon::brief(&mut connection, |brief| {
        brief.id == session && brief.name.as_deref() == Some("errand")
    });

    assert!(provider.finish().is_empty());
}

#[test]
fn fork_prints_the_id_of_a_copy_that_goes_on_alone_from_what_the_first_held() {
    let reply = |text: &str| response(&chat(None).replace("finished", text));
    let provider = Peer::start(vec![reply("first-reply"), reply("second-reply")]);
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, false);

    let lh = |words: &[&str]| {
        let mut command = crate::lh(root.path());
        command.args(words).args(["--state-dir", "daemon"]);

        super::command::output(&mut command)
    };
    let turn = |id: &str, prompt: &str| {
        lh_testkit::succeeded(&lh(&["run", "--session", id, "--prompt", prompt]));
    };
    let log = |id: &str| {
        let path = owner.state.join("sessions").join(id).join("log.jsonl");

        fs::read_to_string(path).unwrap()
    };

    turn(&session, "first-prompt");
    let first = log(&session);

    // A session is named as anywhere, and the copy by what is printed.
    let forked = lh(&["fork", &session[..6]]);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.strip_suffix('\n').unwrap();

    assert_ne!(copy, session);
    assert_eq!(log(copy), first);

    // The copy goes on from what the first held, which stays as it was.
    turn(copy, "second-prompt");

    let requests = provider.finish();
    let sent = String::from_utf8_lossy(&requests[1].body);
    for said in ["first-prompt", "first-reply", "second-prompt"] {
        assert!(sent.contains(said), "{said}: {sent}");
    }
    assert!(log(copy).starts_with(&first));
    assert!(log(copy).contains("second-reply"));
    assert_eq!(log(&session), first);

    let unknown = lh(&["fork", "nosuch"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(unknown.stdout.is_empty());
}

/// The list as the owner has it, each brief as the command printed it.
fn briefs(root: &Path) -> Vec<Brief> {
    let listed = lh_at(root, &["sessions", "--json"]);
    lh_testkit::succeeded(&listed);

    (listed.stdout.split(|byte| *byte == b'\n'))
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

/// How the list ranks the session `id`.
fn standing(listed: &[Brief], id: &str) -> Attention {
    let brief = (listed.iter())
        .find(|brief| brief.id == id)
        .unwrap_or_else(|| panic!("no brief for {id}"));

    brief.attention()
}

/// Runs `lh` with `words` as the owner at the state directory of the daemon
/// beside `root` has it.
fn lh_at(root: &Path, words: &[&str]) -> Output {
    let mut command = crate::lh(root);
    command.args(words).args(["--state-dir", "daemon"]);

    super::command::output(&mut command)
}

/// The ids of the sessions in the list, in the order it holds them.
fn listed(root: &Path) -> Vec<String> {
    (briefs(root).iter())
        .map(|brief| brief.id.clone())
        .collect()
}

#[test]
fn a_filter_takes_what_it_picks_and_leaves_what_runs() {
    let root = tempdir();
    let (started, observed) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    // The last turn is held open, so one session is at work while the
    // commands that take many look at the list.
    let provider = Peer::serve(4, move |request, stream| {
        if request == 3 {
            started.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
        }
        stream.write_all(&response(&chat(None))).unwrap();
    });
    daemon::settings(root.path(), &provider);
    let (mut owner, mut tool) = Owner::start(root.path());
    let mut person = client::open(&owner.state.join("daemon.sock"), true).unwrap();

    // Two roots: one a person's client began, one a tool's, each finishing a
    // turn nobody watched.
    let away = daemon::create(&mut person, false);
    let tool_root = daemon::create(&mut tool, false);
    lh_testkit::succeeded(&run(root.path(), &away));
    lh_testkit::succeeded(&run(root.path(), &tool_root));

    // Only the one a person's client began ended unseen.
    let list = briefs(root.path());
    assert_eq!(standing(&list, &away), Attention::Unseen);
    assert_eq!(standing(&list, &tool_root), Attention::Idle);

    // A filter that deletes every session it picks says so outright, and
    // says how many it would take.
    let refused = lh_at(root.path(), &["delete", "--all"]);
    let said = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert!(said.contains("--yes"), "{said}");
    assert!(said.contains("2 sessions stand so"), "{said}");
    assert_eq!(listed(root.path()).len(), 2, "nothing was deleted");

    // Putting away what is unseen says what it did, and leaves the rest. A
    // session put away stays in the list, marked, as it was.
    let archived = lh_at(root.path(), &["archive", "--unseen"]);
    lh_testkit::succeeded(&archived);
    assert_eq!(
        String::from_utf8(archived.stdout).unwrap(),
        format!("archived 1: {away}\n")
    );
    let mut kept_in_list = [away.clone(), tool_root.clone()];
    kept_in_list.sort();
    let mut now_listed = listed(root.path());
    now_listed.sort();
    assert_eq!(now_listed, kept_in_list, "put away is still listed");
    let put_away = briefs(root.path());
    assert!(
        put_away
            .iter()
            .any(|brief| brief.id == away && brief.archived),
        "the one put away is marked"
    );
    assert!(
        put_away
            .iter()
            .any(|brief| brief.id == tool_root && !brief.archived),
        "the one nobody watched is not"
    );

    // A turn that ended is marked seen once, and says so.
    let kept = daemon::create(&mut person, false);
    lh_testkit::succeeded(&run(root.path(), &kept));

    // The put-away one is unseen too, and is marked with the rest: a put away
    // session is still in the list the filter reads.
    let marked = lh_at(root.path(), &["sessions", "seen", "--unseen"]);
    lh_testkit::succeeded(&marked);
    let mut both = [away.clone(), kept.clone()];
    both.sort();
    assert_eq!(
        String::from_utf8(marked.stdout).unwrap(),
        format!("seen 2: {} {}\n", both[0], both[1])
    );

    let again = lh_at(root.path(), &["sessions", "seen", "--unseen"]);
    lh_testkit::succeeded(&again);
    assert_eq!(String::from_utf8(again.stdout).unwrap(), "seen 0\n");

    // A turn held open: the list says so. It is headless, so a filter that
    // takes headless sessions would take it were it not running.
    let busy = daemon::create(&mut tool, false);
    daemon::prompt(&mut tool, &busy, 4);
    observed.recv_timeout(HANG).unwrap();
    daemon::brief(&mut tool, |brief| brief.id == busy && brief.phase.is_some());

    // Naming one that is at work says so, and which.
    let running = lh_at(root.path(), &["sessions", "seen", &busy]);
    let said = String::from_utf8(running.stderr).unwrap();
    assert_eq!(running.status.code(), Some(1));
    assert!(said.contains("SessionRuns"), "{said}");
    assert!(said.contains(&busy), "{said}");

    // Headless means nobody is at it. The one a person is at is not taken,
    // and the one a tool began is taken only if nothing runs in it: a filter
    // leaves out what runs, as a delete does. The running one is not marked.
    let headless = lh_at(root.path(), &["archive", "--headless"]);
    lh_testkit::succeeded(&headless);
    assert_eq!(
        String::from_utf8(headless.stdout).unwrap(),
        format!("archived 1: {tool_root}\n")
    );
    assert!(
        briefs(root.path())
            .iter()
            .any(|brief| brief.id == tool_root && brief.archived),
        "the headless root that nothing runs in is marked"
    );
    assert!(
        briefs(root.path())
            .iter()
            .any(|brief| brief.id == busy && !brief.archived),
        "the headless root at work is left out by the filter"
    );

    // Named outright, the one at work is put away: the marker is written,
    // and nothing stops.
    let named = lh_at(root.path(), &["archive", &busy]);
    lh_testkit::succeeded(&named);
    assert!(
        owner
            .state
            .join("sessions")
            .join(&busy)
            .join("archived")
            .is_file(),
        "a named session at work is marked"
    );
    assert!(
        briefs(root.path())
            .iter()
            .any(|brief| brief.id == busy && brief.archived),
        "the named one at work is marked in the list"
    );

    // Put away sessions are still listed, so all four are.
    let mut stays = [away.clone(), tool_root.clone(), kept.clone(), busy.clone()];
    stays.sort();
    let mut left = listed(root.path());
    left.sort();
    assert_eq!(left, stays);

    // Once the turn ends, nothing is left to keep it where it is.
    release.send(()).unwrap();
    daemon::brief(&mut tool, |brief| brief.id == busy && brief.phase.is_none());

    // Everything, put away ones included: a delete of what is put away is an
    // ordinary delete.
    let deleted = lh_at(root.path(), &["delete", "--all", "--yes"]);
    lh_testkit::succeeded(&deleted);
    let mut all = [away.clone(), tool_root.clone(), kept.clone(), busy.clone()];
    all.sort();
    assert_eq!(
        String::from_utf8(deleted.stdout).unwrap(),
        format!("deleted 4: {} {} {} {}\n", all[0], all[1], all[2], all[3])
    );
    assert!(listed(root.path()).is_empty());

    let shelf = lh_at(root.path(), &["sessions", "--archived", "--json"]);
    lh_testkit::succeeded(&shelf);
    assert!(shelf.stdout.is_empty());

    drop(tool);
    drop(person);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 4);
}

/// A turn whose one call is a shell's, which the test profile asks about.
fn asks() -> Vec<u8> {
    let call = tool_call(0, "one", "shell", json!({"command": "true"}));

    response(&chat(Some(json!([call]))))
}

#[test]
fn a_filter_of_failed_or_idle_sessions_takes_them() {
    let root = tempdir();
    let provider = Peer::start(vec![asks(), response(&chat(None))]);
    daemon::settings(root.path(), &provider);
    let (mut owner, mut tool) = Owner::start(root.path());

    // One turn asks a call nobody is there to allow, and one simply ends.
    let failed = daemon::create(&mut tool, false);
    let idle = daemon::create(&mut tool, false);
    let asked = run(root.path(), &failed);
    assert_eq!(
        asked.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&asked.stderr)
    );
    lh_testkit::succeeded(&run(root.path(), &idle));

    let list = briefs(root.path());
    assert_eq!(standing(&list, &failed), Attention::Failed);
    assert_eq!(standing(&list, &idle), Attention::Idle);

    // Each filter takes what stands so, and nothing else.
    let failures = lh_at(root.path(), &["archive", "--failed"]);
    lh_testkit::succeeded(&failures);
    assert_eq!(
        String::from_utf8(failures.stdout).unwrap(),
        format!("archived 1: {failed}\n")
    );

    let idles = lh_at(root.path(), &["archive", "--idle"]);
    lh_testkit::succeeded(&idles);
    assert_eq!(
        String::from_utf8(idles.stdout).unwrap(),
        format!("archived 1: {idle}\n")
    );

    drop(tool);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn a_person_prompting_a_headless_session_makes_it_attended() {
    let root = tempdir();
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    daemon::settings(root.path(), &provider);
    let (mut owner, mut tool) = Owner::start(root.path());
    let mut person = client::open(&owner.state.join("daemon.sock"), true).unwrap();

    let session = daemon::create(&mut tool, false);
    lh_testkit::succeeded(&run(root.path(), &session));
    let first = daemon::brief(&mut person, |brief| {
        brief.id == session && brief.ended.is_some()
    });
    let seq = first.ended.unwrap().seq;
    assert_eq!(standing(&briefs(root.path()), &session), Attention::Idle);

    // A person says something in it: its next turn is news, and it is
    // headless no more.
    daemon::prompt(&mut person, &session, 2);
    daemon::brief(&mut person, |brief| {
        brief.id == session
            && brief.phase.is_none()
            && brief.ended.as_ref().is_some_and(|ended| ended.seq > seq)
    });
    assert_eq!(standing(&briefs(root.path()), &session), Attention::Unseen);

    let headless = lh_at(root.path(), &["archive", "--headless"]);
    lh_testkit::succeeded(&headless);
    assert_eq!(String::from_utf8(headless.stdout).unwrap(), "archived 0\n");

    // Naming it marks the turn that ended, and then there is nothing to mark.
    let marked = lh_at(root.path(), &["sessions", "seen", &session]);
    lh_testkit::succeeded(&marked);
    assert_eq!(
        String::from_utf8(marked.stdout).unwrap(),
        format!("seen 1: {session}\n")
    );

    let again = lh_at(root.path(), &["sessions", "seen", &session]);
    let said = String::from_utf8(again.stderr).unwrap();
    assert_eq!(again.status.code(), Some(1));
    assert!(said.contains("NothingToSee"), "{said}");

    drop(person);
    drop(tool);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn a_mark_that_cannot_be_written_is_not_kept() {
    let root = tempdir();
    let provider = Peer::start(vec![response(&chat(None))]);
    daemon::settings(root.path(), &provider);
    let (mut owner, tool) = Owner::start(root.path());
    let mut person = client::open(&owner.state.join("daemon.sock"), true).unwrap();

    let session = daemon::create(&mut person, false);
    lh_testkit::succeeded(&run(root.path(), &session));
    assert_eq!(standing(&briefs(root.path()), &session), Attention::Unseen);

    // Where the mark is kept is a directory, so no mark can be.
    let place = owner.state.join("sessions").join(&session).join(".seen");
    fs::create_dir(&place).unwrap();

    let marked = lh_at(root.path(), &["sessions", "seen", &session]);
    let said = String::from_utf8(marked.stderr).unwrap();
    assert_eq!(marked.status.code(), Some(1));
    assert!(said.contains("SessionNotSeen"), "{said}");
    assert!(said.contains(&session), "{said}");
    assert_eq!(String::from_utf8(marked.stdout).unwrap(), "seen 0\n");

    fs::remove_dir(&place).unwrap();
    drop(person);
    drop(tool);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn a_filtered_delete_reaches_the_sessions_put_away() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001"]);
    lh_testkit::succeeded(&lh_at(root.path(), &["archive", "alpha001"]));

    // The list holds it no more, and the filter reaches it anyway.
    let deleted = lh_at(root.path(), &["delete", "--headless", "--yes"]);
    lh_testkit::succeeded(&deleted);
    assert_eq!(
        String::from_utf8(deleted.stdout).unwrap(),
        "deleted 1: alpha001\n"
    );
    assert!(!owner.state.join("archive/alpha001").exists());

    let shelf = lh_at(root.path(), &["sessions", "--archived", "--json"]);
    lh_testkit::succeeded(&shelf);
    assert!(shelf.stdout.is_empty());

    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_change_of_many_goes_on_past_a_refusal_and_names_what_it_left() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, connection) = inventory(&provider, &["alpha001", "alpha002"]);

    // One is put away, and then named again beside one that is still here:
    // putting away what is put away already is no refusal, and both are put
    // away after it.
    lh_testkit::succeeded(&lh_at(root.path(), &["archive", "alpha001"]));

    let mixed = lh_at(root.path(), &["archive", "alpha001", "alpha002"]);
    lh_testkit::succeeded(&mixed);
    assert_eq!(
        String::from_utf8(mixed.stdout).unwrap(),
        "archived 2: alpha001 alpha002\n"
    );

    // Both stay where they were, marked as put away.
    let mut ids = listed(root.path());
    ids.sort();
    assert_eq!(ids, ["alpha001", "alpha002"]);
    let shelf = lh_at(root.path(), &["sessions", "--archived", "--json"]);
    lh_testkit::succeeded(&shelf);
    let shelf = String::from_utf8(shelf.stdout).unwrap();
    assert_eq!(shelf.lines().count(), 2, "{shelf}");

    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_session_is_deleted_with_its_agents_from_the_command_line() {
    let provider = Peer::start(vec![]);
    let (root, owner, connection) = inventory_with(
        &provider,
        &["alpha001", "alpha002", "beta0001"],
        &[("alpha001", "review"), ("beta0001", "review")],
    );
    let lh = |words: &[&str]| {
        let mut command = crate::lh(root.path());
        command.args(words).args(["--state-dir", "daemon"]);

        super::command::output(&mut command)
    };
    let said = |output: &Output| String::from_utf8(output.stderr.clone()).unwrap();

    let mut command = crate::lh(root.path());
    command.args(["sessions", "--state-dir", "daemon", "--watch", "--json"]);
    let mut watch = Script::spawn(root.path(), &mut command, "watch", owner);
    watch.until_text("\"id\":\"beta0001\"");

    let ambiguous = lh(&["delete", "alpha"]);
    assert_eq!(ambiguous.status.code(), Some(1));
    assert!(
        said(&ambiguous).starts_with("lh: SessionAmbiguous"),
        "{}",
        said(&ambiguous)
    );

    lh_testkit::succeeded(&lh(&["delete", "bet"]));
    watch.until_text("{\"deleted\":true,\"gone\":true,\"id\":\"beta0001\"}\n");
    watch.until_text("{\"deleted\":true,\"gone\":true,\"id\":\"beta0001/review\"}\n");

    let state = watch.owner.state.clone();
    assert!(!state.join("sessions/beta0001").exists());
    assert!(!state.join("archive/beta0001").exists());
    let trash: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".delete-"))
        .collect();
    assert!(trash.is_empty(), "{trash:?}");

    let unknown = lh(&["delete", "nosuch"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        said(&unknown).starts_with("lh: SessionNotDeleted: UnknownSession"),
        "{}",
        said(&unknown)
    );

    let child = lh(&["delete", "alpha001/review"]);
    assert_eq!(child.status.code(), Some(1));
    assert!(
        said(&child).starts_with("lh: SessionNotDeleted: NotARootSession"),
        "{}",
        said(&child)
    );

    // A session put away is deleted as any other: the marker goes with it.
    lh_testkit::succeeded(&lh(&["archive", "alpha001"]));
    assert!(state.join("sessions/alpha001/archived").is_file());

    // Put away, it is still copied as any session is. Warm is not refused for
    // being put away; this session has no turn to warm, so the command says
    // NothingToWarm, and the warm success path is not reached here.
    lh_testkit::succeeded(&lh(&["fork", "alpha001"]));
    let warmed = lh(&["warm", "alpha001"]);
    assert!(
        !said(&warmed).contains("SessionArchived"),
        "{}",
        said(&warmed)
    );
    assert!(said(&warmed).contains("NothingToWarm"), "{}", said(&warmed));
    lh_testkit::succeeded(&lh(&["restore", "alpha001"]));
    assert!(!state.join("sessions/alpha001/archived").exists());

    watch.lose();
    drop(connection);
    watch.owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn fork_applies_profile_name_and_effort_to_the_copy() {
    let reply = |text: &str| response(&chat(None).replace("finished", text));
    let provider = Peer::start(vec![reply("first-reply"), reply("second-reply")]);
    let root = tempdir();
    let mut fixture = lh_testkit::profile("first-model", &provider.url);
    fixture["shells"] = lh_testkit::default_shell(lh_testkit::sh());
    let mut second = lh_testkit::profile("second-model", &provider.url);
    second["shells"] = lh_testkit::default_shell(lh_testkit::sh());
    lh_testkit::write(
        &root.path().join("config.json"),
        serde_json::json!({
            "default": "fixture",
            "profiles": {
                "fixture": fixture,
                "second": second,
            },
        }),
    );
    let (_owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, false);
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let elsewhere = elsewhere.to_str().unwrap();

    let lh = |words: &[&str]| {
        let mut command = crate::lh(root.path());
        command.args(words).args(["--state-dir", "daemon"]);

        super::command::output(&mut command)
    };
    lh_testkit::succeeded(&lh(&["run", "--session", &session, "--prompt", "hi"]));

    let forked = lh(&[
        "fork",
        "--profile",
        "second",
        "--name",
        "branch",
        "--effort",
        "high",
        "--shell",
        elsewhere,
        &session,
    ]);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.strip_suffix('\n').unwrap();

    // The copy uses the new profile; the original is untouched.
    lh_testkit::succeeded(&lh(&["run", "--session", copy, "--prompt", "next"]));

    let listed = lh(&["sessions", "--json"]);
    lh_testkit::succeeded(&listed);
    let briefs: Vec<lh_session::roster::Brief> = String::from_utf8(listed.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let copy_brief = briefs.iter().find(|b| b.id == copy).unwrap();
    assert_eq!(copy_brief.profile, "second");
    assert_eq!(copy_brief.name.as_deref(), Some("branch"));

    let orig_brief = briefs.iter().find(|b| b.id == session).unwrap();
    assert_eq!(orig_brief.profile, "fixture");
    assert_eq!(orig_brief.name, None);

    let requests = provider.finish();
    assert_eq!(lh_testkit::body(&requests[1])["model"], "second-model");

    // A copy takes the shell the command asks for, and only its own
    // prompt says that it changed.
    let said = |request: &lh_testkit::Captured| -> Vec<String> {
        let body = lh_testkit::body(request);
        let messages = body["messages"].as_array().unwrap().clone();

        messages
            .iter()
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str().map(str::to_owned))
            .collect()
    };
    let changed = |words: &Vec<String>| {
        words
            .iter()
            .any(|word| word.contains("the tool `shell` changed:") && word.contains(elsewhere))
    };
    assert!(changed(&said(&requests[1])), "{:?}", said(&requests[1]));
    assert!(!changed(&said(&requests[0])), "{:?}", said(&requests[0]));

    // A failed settle on fork deletes the copy so no orphan remains.
    let before = String::from_utf8(lh(&["sessions", "--json"]).stdout)
        .unwrap()
        .lines()
        .count();
    let failed = lh(&["fork", "--profile", "nosuch", &session]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(failed.stdout.is_empty());
    let after = String::from_utf8(lh(&["sessions", "--json"]).stdout)
        .unwrap()
        .lines()
        .count();
    assert_eq!(after, before);

    // Invalid positional session IDs fail at parse time with exit 2.
    let bad = lh(&["fork", "../bad"]);
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn a_fork_is_archived_unless_it_is_listed() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (owner, _connection) = Owner::start(root.path());
    let state = owner.state.join("sessions");
    let source = run_new(root.path(), &["--listed"]).1;
    assert!(!state.join(&source).join("archived").exists());

    // Without `--listed`, the copy is put away: its root is marked, and the
    // source is not.
    let forked = lh_at(root.path(), &["fork", &source]);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.strip_suffix('\n').unwrap();
    assert_ne!(copy, source);
    assert!(state.join(copy).join("archived").is_file());
    assert!(!state.join(&source).join("archived").exists());

    // With `--listed`, the copy is not put away.
    let forked = lh_at(root.path(), &["fork", &source, "--listed"]);
    lh_testkit::succeeded(&forked);
    let listed = String::from_utf8(forked.stdout).unwrap();
    let listed = listed.strip_suffix('\n').unwrap();
    assert_ne!(listed, copy);
    assert!(!state.join(listed).join("archived").exists());

    // A copy of a session put away is listed when `--listed` says so: the
    // marker the source carries is not copied on.
    let put_away = run_new(root.path(), &[]).1;
    assert!(state.join(&put_away).join("archived").is_file());
    let forked = lh_at(root.path(), &["fork", &put_away, "--listed"]);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.strip_suffix('\n').unwrap();
    assert!(!state.join(copy).join("archived").exists());
}

/// `lh run` of one prompt in a new session, as a headless client, with
/// `extra` words before the prompt. Returns the output and the new id.
fn run_new(root: &Path, extra: &[&str]) -> (Output, String) {
    let mut command = crate::lh(root);
    command
        .args(["run", "--state-dir", "daemon", "--session", "new"])
        .args(extra)
        .args(["--prompt", "go", "--auto"]);
    let output = super::command::output(&mut command);
    lh_testkit::succeeded(&output);
    let said = String::from_utf8(output.stderr.clone()).unwrap();
    let id = said.trim().strip_prefix("session ").unwrap().to_owned();

    (output, id)
}

#[test]
fn a_new_run_is_archived_unless_it_is_listed() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (owner, _connection) = Owner::start(root.path());
    let state = owner.state.join("sessions");

    // Without `--listed`, the run's session is put away: its root is marked,
    // and the session is still listed, with the word.
    let (_, archived) = run_new(root.path(), &[]);
    assert!(state.join(&archived).join("archived").is_file());
    let all = lh_at(root.path(), &["sessions"]);
    lh_testkit::succeeded(&all);
    let said = String::from_utf8(all.stdout).unwrap();
    // The list shows an id's first six characters.
    let row = said
        .lines()
        .find(|line| line.contains(&archived[..6]))
        .unwrap_or_else(|| panic!("{archived} is not listed: {said}"));
    assert!(row.contains("archived"), "{row}");

    // A prefix of its id resolves to it, and runs in it.
    let prefix = &archived[..6];
    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--state-dir",
        "daemon",
        "--session",
        prefix,
        "--prompt",
        "again",
    ]);
    let resumed = super::command::output(&mut command);
    lh_testkit::succeeded(&resumed);
    // A resumed run names no new session: its prompt lands in the one the
    // prefix named, which is therefore the one it resolved to.
    let log = fs::read_to_string(state.join(&archived).join("log.jsonl")).unwrap();
    assert!(
        log.contains("again"),
        "the prompt did not land in {archived}"
    );

    // With `--listed`, the run's session is not put away.
    let (_, listed) = run_new(root.path(), &["--listed"]);
    assert_ne!(listed, archived);
    assert!(!state.join(&listed).join("archived").exists());
    let shown = lh_at(root.path(), &["sessions", "--archived"]);
    lh_testkit::succeeded(&shown);
    let shelf = String::from_utf8(shown.stdout).unwrap();
    assert!(shelf.contains(&archived[..6]), "{shelf}");
    assert!(!shelf.contains(&listed[..6]), "{shelf}");
}
