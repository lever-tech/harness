//! A session's profile and its shell changed through the real owner's
//! socket: what the next request carries, what the next command runs
//! through, and that both are still so under another owner.
use super::daemon::{self, Owner};
use lh_daemon::{client::Connection, connection::PAGE_RECORDS};
use lh_session::{
    protocol::{Down, Event, Mirror, Up},
    record::Outcome,
};
use lh_testkit::{Captured, Peer, body, call, chat, config, response, sh, tempdir, write};
use serde_json::{Value, json};

/// Sends a prompt and reads the session until its turn ends.
fn turn(client: &mut Connection, mirror: &mut Mirror, session: &str, key: u64) -> Outcome {
    let prompt = Up::Prompt {
        session: session.into(),
        key,
        text: "go".into(),
        load: Vec::new(),
    };
    client.send(&prompt).unwrap();

    daemon::done(client, mirror)
}

/// Follows the session from its head on.
pub(super) fn follow(client: &mut Connection, session: &str) -> Mirror {
    let mut mirror = Mirror::new(PAGE_RECORDS);
    let follow = Up::Subscribe {
        session: session.into(),
    };
    client.send(&follow).unwrap();

    loop {
        if let Down::Event { event, .. } = daemon::next(client)
            && matches!(event, Event::Head { .. })
        {
            mirror.apply(event);
            return mirror;
        }
    }
}

fn set(session: &str, key: u64, profile: Option<&str>, shell: Option<Vec<String>>) -> Up {
    Up::Set {
        session: session.into(),
        key,
        name: None,
        effort: None,
        profile: profile.map(str::to_owned),
        shell,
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

    write(
        &root.path().join("config.json"),
        config(json!({
            "endpoint": provider.url, "wire": "chat_completions", "shell": sh(),
            "profiles": {
                "fixture": {"model": "m"},
                "other": {"model": "n", "reasoning_effort": "high"},
            }
        })),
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
        if let Down::Event {
            event: Event::Refused { key, error, .. },
            ..
        } = daemon::next(&client)
        {
            assert_eq!(key, 2);
            assert!(error.starts_with("UnknownProfile"), "{error}");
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

    let words = ["env", "-C", elsewhere, "/bin/sh", "-c"];
    let shell: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();

    client
        .send(&set(&session, 5, None, Some(shell.clone())))
        .unwrap();
    assert_eq!(
        turn(&mut client, &mut mirror, &session, 6),
        Outcome::Completed
    );
    assert_eq!(mirror.glance.shell.as_ref().unwrap().words(), shell);

    // Another owner reads the same from the log.
    drop(client);
    owner.stop(libc::SIGTERM);
    let (mut owner, mut client) = Owner::start(root.path());
    let mut mirror = follow(&mut client, &session);
    assert_eq!(mirror.glance.profile, "other");
    assert_eq!(
        turn(&mut client, &mut mirror, &session, 7),
        Outcome::Completed
    );

    drop(client);
    owner.stop(libc::SIGTERM);

    let requests = provider.finish();
    let models: Vec<Value> = (requests.iter())
        .map(|request| body(request)["model"].clone())
        .collect();
    assert_eq!(models, ["m", "n", "n", "n", "n"]);
    assert_eq!(body(&requests[1])["reasoning_effort"], "high");

    // The model is told where its commands run, as that is at each request.
    let placed = format!(" Commands run as the last argument of `env -C {elsewhere} /bin/sh -c`.");
    assert!(!described(&requests[1]).ends_with(&placed));
    assert!(described(&requests[1]).ends_with(" /bin/sh -c`."));
    for request in &requests[2..] {
        assert!(described(request).ends_with(&placed));
    }

    // The conversation says that it changed: once, before the prompt that
    // came next, and to every request from then on.
    let noted = |request: &Captured| {
        let messages = body(request)["messages"].clone();
        let texts = messages.as_array().unwrap().iter();
        let texts: Vec<String> = texts
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .collect();

        texts
    };
    let ends =
        format!("and run as the last argument of `env -C {elsewhere} /bin/sh -c` from now on]");
    assert_eq!(noted(&requests[1]), ["go", "go"]);
    for request in &requests[2..4] {
        let said = noted(request);

        assert_eq!(said.len(), 4, "{said:?}");
        assert!(said[2].starts_with("[the session's shell changed: commands ran as "));
        assert!(said[2].ends_with(&ends), "{said:?}");
        assert_eq!(said[3], "go");
    }
    assert_eq!(noted(&requests[4]).len(), 5);

    // And they ran there.
    let messages = body(&requests[3])["messages"].clone();
    let result = messages.as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"].as_str().unwrap().contains(elsewhere),
        "{result}"
    );
}
