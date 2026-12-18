//! A session's profile and its shell changed through the real owner's
//! socket: what the next request carries, what the next command runs
//! through, and that both are still so under another owner.
use super::daemon::{self, Owner};
use lh_daemon::client::Connection;
use lh_session::{
    client::Mirror,
    protocol::{Down, Event, Launch, Up},
    record::Outcome,
};
use lh_testkit::{
    Captured, Peer, body, call, chat, default_shell, profile, response, sh, shell_entry, tempdir,
    write,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Sends a prompt and reads the session until its turn ends.
fn turn(client: &mut Connection, mirror: &mut Mirror, session: &str, key: u64) -> Outcome {
    let prompt = Up::Prompt {
        tag: key,
        session: session.into(),
        key,
        text: "go".into(),
        load: Vec::new(),
        files: Vec::new(),
    };
    client.send(&prompt).unwrap();

    daemon::done(client, mirror)
}

/// Follows the session from its head on.
pub(super) fn follow(client: &mut Connection, session: &str) -> Mirror {
    let mut mirror = Mirror::new("s");
    let follow = Up::Subscribe {
        session: session.into(),
        after: None,
    };
    client.send(&follow).unwrap();

    loop {
        if let Down::Event { event, .. } = daemon::next(client)
            && matches!(event, Event::Head { .. })
        {
            mirror.apply(event, None, 0, 0);
            return mirror;
        }
    }
}

/// A change of profile, or the session's `shell` with a word for its line.
fn set(session: &str, key: u64, profile: Option<&str>, word: Option<&str>) -> Up {
    let shell = word.map(|word| Launch {
        name: "shell".into(),
        words: vec![word.into()],
    });

    Up::Set {
        tag: key,
        session: session.into(),
        name: None,
        effort: None,
        profile: profile.map(str::to_owned),
        shell,
        switch: None,
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    }
}

/// What a request tells the model of the shell tool.
fn described(request: &Captured) -> String {
    let tools = body(request)["tools"].clone();
    let shell = tools.as_array().unwrap().iter().find(|tool| {
        let name = &tool["function"]["name"];

        name == "shell"
    });

    shell.unwrap()["function"]["description"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Reads the session until `ready` holds of what it is at a glance.
fn settle(client: &Connection, mirror: &mut Mirror, ready: impl Fn(&Mirror) -> bool) {
    while !ready(mirror) {
        let Down::Event { event, .. } = daemon::next(client) else {
            continue;
        };
        if let Event::Fault(error) = &event {
            panic!("{error}");
        }

        mirror.apply(event, None, 0, 0);
    }
}

#[test]
fn a_profile_and_a_shell_asked_for_together_run_through_the_new_profiles_shell() {
    let root = tempdir();
    let mut dirs = [root.path().join("word"), root.path().join("again")].into_iter();
    let (word, again) = (dirs.next().unwrap(), dirs.next().unwrap());
    for dir in [&word, &again] {
        std::fs::create_dir(dir).unwrap();
    }
    // A shell that runs through a word of its own: `$target` is where it
    // runs, and the word the person names is its target.
    let line = lh_testkit::shell(&json!(["echo", "$target"]));

    let mut fixture = profile("m", "http://127.0.0.1:1");
    fixture["shells"] = default_shell(sh());
    let mut other = profile("n", "http://127.0.0.1:1");
    other["shells"] = default_shell(line);
    write(
        &root.path().join("config.json"),
        json!({"default": "fixture", "profiles": {"fixture": fixture, "other": other}}),
    );
    let (_owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, true);
    let mut mirror = follow(&mut client, &session);
    let through = |mirror: &Mirror| mirror.glance.shells[0].launcher.words();
    let is = |profile: &'static str| move |mirror: &Mirror| mirror.glance.profile == profile;

    // A session that goes on as another profile keeps what its shell runs
    // through: none of the record's own is resolved.
    client.send(&set(&session, 1, Some("other"), None)).unwrap();
    settle(&client, &mut mirror, is("other"));
    assert_eq!(through(&mirror)[..2], ["env", "-C"]);

    client
        .send(&set(&session, 2, Some("fixture"), None))
        .unwrap();
    settle(&client, &mut mirror, is("fixture"));

    // Asked for with the shell, the target is read from the record of the
    // profile the session goes on as.
    let word = word.to_str().unwrap();
    client
        .send(&set(&session, 3, Some("other"), Some(word)))
        .unwrap();
    settle(&client, &mut mirror, is("other"));
    assert_eq!(through(&mirror), ["echo", word]);

    // A target that is no directory takes the profile with it: none of the
    // change is.
    client
        .send(&set(&session, 4, Some("fixture"), Some("nowhere")))
        .unwrap();
    loop {
        match daemon::next(&client) {
            Down::Failed { tag, error } => {
                assert_eq!(tag, 4);
                assert_eq!(error.code, "FileNotFound");
                assert!(error.display_detail().contains("shell: shell"), "{error}");
                break;
            }
            Down::Event { event, .. } => {
                mirror.apply(event, None, 0, 0);
            }
            _ => {}
        }
    }
    assert_eq!(mirror.glance.profile, "other");

    // And the owner goes on with the profile the session has: the next
    // word is for that one's shell.
    let again = again.to_str().unwrap();
    client.send(&set(&session, 5, None, Some(again))).unwrap();
    settle(&client, &mut mirror, |mirror| {
        through(mirror).last().is_some_and(|word| word == again)
    });
    assert_eq!(through(&mirror), ["echo", again]);

    drop(client);
}

#[test]
fn a_command_line_changes_the_session_before_its_prompt_or_sends_nothing() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();

    let mut fixture = profile("m", &provider.url);
    fixture["shells"] = default_shell(sh());
    let mut other = profile("n", &provider.url);
    other["shells"] = default_shell(sh());
    other["effort"] = json!("high");
    write(
        &root.path().join("config.json"),
        json!({"default": "fixture", "profiles": {"fixture": fixture, "other": other}}),
    );
    let (_owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, true);
    let mut mirror = follow(&mut client, &session);

    let run = |words: &[&str]| {
        let mut command = crate::lh(root.path());
        command.args(["run", "--state-dir", "daemon", "--session", &session]);
        command.args(["--prompt", "go"]).args(words);

        super::command::output(&mut command)
    };

    // A session that cannot be what was asked for gets no prompt, and
    // none of the change.
    let refused = run(&["--name", "errand", "--profile", "nosuch"]);
    let said = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{said}");
    assert!(
        said.starts_with("lh: SessionNotSet: UnknownProfile"),
        "{said}"
    );

    // One that takes it runs the turn as what it is then.
    let ran = run(&["--name", "errand", "--profile", "other", "--effort", "low"]);
    lh_testkit::succeeded(&ran);
    assert_eq!(daemon::done(&client, &mut mirror), Outcome::Completed);

    assert_eq!(mirror.glance.name.as_deref(), Some("errand"));
    assert_eq!(mirror.glance.profile, "other");
    assert_eq!(mirror.glance.effort, Some(lh_core::model::Effort::Low));

    drop(client);

    let requests: Vec<Value> = provider.finish().iter().map(body).collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "n");
    assert_eq!(requests[0]["reasoning_effort"], "low");
}

/// A model named on the command line is the record the session runs on: a
/// new session is made on it, one that names it after the fact changes to
/// it, and a name the file has no model of is refused before a prompt goes.
#[test]
fn a_model_named_on_the_command_line_is_the_one_the_session_runs_on() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let root = tempdir();
    write(
        &root.path().join("config.json"),
        json!({
            "default": "fixture",
            "models": {
                "own": {"id": "own-id", "provider": {"endpoint": &provider.url}},
                "big": {"id": "big-id", "provider": {"endpoint": &provider.url}},
            },
            "profiles": {"fixture": {"model": "models/own", "shells": default_shell(sh())}},
        }),
    );
    let (owner, client) = Owner::start(root.path());
    drop(client);

    let run = |session: &str, words: &[&str]| {
        let mut command = lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), root.path());
        command.args([
            "run",
            "--state-dir",
            owner.state.to_str().unwrap(),
            "--session",
            session,
        ]);
        command.args(["--prompt", "go"]).args(words);

        lh_testkit::output(&mut command)
    };
    let made = |output: &std::process::Output| {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .find_map(|line| line.strip_prefix("session ").map(str::to_owned))
            .expect("session id on stderr")
    };

    // A name the file has no model of is refused, loudly, and no prompt goes.
    let refused = run("new", &["--model", "nope"]);
    let said = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{said}");
    assert!(said.contains("UnknownModel"), "{said}");
    let offered = (said.lines())
        .find_map(|line| line.trim().strip_prefix("models: "))
        .unwrap_or_default();
    assert!(offered.contains("own") && offered.contains("big"), "{said}");

    // A new session is made on the model named, and one that names none
    // runs the model its profile names.
    let paired = run("new", &["--model", "big"]);
    lh_testkit::succeeded(&paired);
    let session = made(&paired);
    let plain = run("new", &[]);
    lh_testkit::succeeded(&plain);

    // A session that names it after the fact runs it from the next prompt,
    // by the whole name the file writes it as.
    let changed = run(&session, &["--model", "models/big"]);
    lh_testkit::succeeded(&changed);

    // A profile switch keeps the model the session was given: the switch
    // names no model, so the session stays on `big` and not `own`.
    let back = run(&session, &["--profile", "fixture"]);
    lh_testkit::succeeded(&back);

    drop(owner);
    let requests: Vec<Value> = provider.finish().iter().map(body).collect();
    let models: Vec<&str> = requests
        .iter()
        .map(|request| request["model"].as_str().unwrap())
        .collect();
    assert_eq!(models, ["big-id", "own-id", "big-id", "big-id"]);
}

#[test]
fn a_session_goes_on_as_another_profile_and_through_another_shell() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(Some(json!([call(0, "c1", "pwd")])))),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let root = tempdir();
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let elsewhere = elsewhere.canonicalize().unwrap();
    let elsewhere = elsewhere.to_str().unwrap();

    let mut fixture = profile("m", &provider.url);
    fixture["shells"] = default_shell(sh());
    let mut other = profile("n", &provider.url);
    other["shells"] = default_shell(sh());
    other["effort"] = json!("high");
    write(
        &root.path().join("config.json"),
        json!({"default": "fixture", "profiles": {"fixture": fixture, "other": other}}),
    );
    let (mut owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, true);
    let mut mirror = follow(&mut client, &session);

    assert_eq!(
        turn(&mut client, &mut mirror, &session, 1),
        Outcome::Completed
    );

    // A profile the configuration does not have is refused, and the
    // session is as it was.
    client
        .send(&set(&session, 2, Some("nosuch"), None))
        .unwrap();
    loop {
        if let Down::Failed { tag, error } = daemon::next(&client) {
            assert_eq!(tag, 2);
            assert_eq!(error.code, "UnknownProfile");
            break;
        }
    }

    client.send(&set(&session, 3, Some("other"), None)).unwrap();
    assert_eq!(
        turn(&mut client, &mut mirror, &session, 4),
        Outcome::Completed
    );
    assert_eq!(mirror.glance.profile, "other");
    assert_eq!(mirror.glance.model, "n");

    // The word is the shell's target, and where it runs is that directory:
    // the record's launcher is what the commands run through.
    let through = ["env", "-C", elsewhere, "/bin/sh", "-c"];
    let shells = |mirror: &Mirror| -> Vec<(String, Vec<String>, Option<PathBuf>)> {
        let shells = mirror.glance.shells.iter();

        shells
            .map(|shell| {
                let cwd = shell.cwd.clone();

                (shell.name.clone(), shell.launcher.words(), cwd)
            })
            .collect()
    };

    client
        .send(&set(&session, 5, None, Some(elsewhere)))
        .unwrap();
    assert_eq!(
        turn(&mut client, &mut mirror, &session, 6),
        Outcome::Completed
    );
    assert_eq!(shells(&mirror).len(), 1);
    assert_eq!(shells(&mirror)[0].1, through);
    assert_eq!(shells(&mirror)[0].2.as_deref(), Some(Path::new(elsewhere)));

    // A target that is no directory leaves the shell as it was.
    client
        .send(&set(&session, 7, None, Some("nowhere")))
        .unwrap();
    loop {
        if let Down::Failed { tag, error } = daemon::next(&client) {
            assert_eq!(tag, 7);
            assert_eq!(error.code, "FileNotFound");
            break;
        }
    }

    // Another owner reads the same from the log, and the profile again: a
    // shell it has got since is the session's too, and the one the session
    // had runs through what it did.
    drop(client);
    owner.stop(libc::SIGTERM);
    let line = lh_testkit::shell(&json!(["echo", "query:"]));
    let mut fixture = profile("m", &provider.url);
    fixture["shells"] = default_shell(sh());
    let mut other = profile("n", &provider.url);
    other["shells"] = json!([shell_entry("db", line), shell_entry("shell", sh())]);
    write(
        &root.path().join("config.json"),
        json!({"default": "fixture", "profiles": {"fixture": fixture, "other": other}}),
    );
    let (_owner, mut client) = Owner::start(root.path());
    let mut mirror = follow(&mut client, &session);
    assert_eq!(mirror.glance.profile, "other");
    assert_eq!(
        turn(&mut client, &mut mirror, &session, 8),
        Outcome::Completed
    );

    let now = shells(&mirror);
    let names: Vec<_> = now.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(names, ["db", "shell"]);
    assert_eq!(now[0].1, ["echo", "query:"]);
    assert_eq!(now[1].1, through);

    drop(client);

    let requests = provider.finish();
    let models: Vec<Value> = (requests.iter())
        .map(|request| body(request)["model"].clone())
        .collect();
    assert_eq!(models, ["m", "n", "n", "n", "n"]);
    assert_eq!(body(&requests[1])["reasoning_effort"], "high");

    // No description says where commands run: it is the profile's alone,
    // the same for every session of it.
    for request in &requests {
        assert!(!described(request).contains("/bin/sh"));
    }

    // The shell the profile got is a tool from the request after.
    let tools = |request: &Captured| -> Vec<String> {
        let tools = body(request)["tools"].clone();
        let names = tools.as_array().unwrap().iter();

        names
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(tools(&requests[3]), ["shell"]);
    assert_eq!(tools(&requests[4]), ["db", "shell"]);

    // The conversation says it: where it begins, and that it changed,
    // once, before the prompt that came next, to every request from then
    // on.
    let noted = |request: &Captured| {
        let messages = body(request)["messages"].clone();
        let texts = messages.as_array().unwrap().iter();
        let texts: Vec<String> = texts
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .collect();

        texts
    };
    // The target as it was named, the profile's own launcher around it, run
    // in the directory it names.
    let ends = format!(
        "and run as the last argument of `env -C {elsewhere} /bin/sh -c (cwd: {elsewhere})` from now on]"
    );
    let begun = noted(&requests[1]);
    assert_eq!(begun.len(), 3, "{begun:?}");
    assert!(begun[0].starts_with("[`shell`: commands run as the last argument of `env -C "));
    assert!(begun[0].contains(" /bin/sh -c (cwd: "), "{begun:?}");
    assert_eq!(begun[1..], ["go", "go"]);

    for request in &requests[2..4] {
        let said = noted(request);

        assert_eq!(said.len(), 5, "{said:?}");
        assert!(said[3].starts_with("[the tool `shell` changed: commands ran as "));
        assert!(said[3].ends_with(&ends), "{said:?}");
        assert_eq!(said[4], "go");
    }

    // And of the shell the profile got since, when it became a tool.
    let said = noted(&requests[4]);
    let got = "[`db`: commands run as the last argument of `echo query:`]";
    assert_eq!(said[5..], [got, "go"], "{said:?}");

    // And they ran there.
    let messages = body(&requests[3])["messages"].clone();
    let result = messages.as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"].as_str().unwrap().contains(elsewhere),
        "{result}"
    );
}
