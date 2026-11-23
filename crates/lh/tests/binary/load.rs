//! Files a person sends along with a prompt, through the real owner's
//! socket: what it lists, what the model then reads, and that a file it
//! cannot read refuses the prompt whole.
use super::daemon::{self, Owner};
use super::set::follow;
use lh_session::{
    protocol::{Down, Up},
    record::Outcome,
};
use lh_testkit::{
    Peer, body, chat, default_shell, profile_wire, response, sh, single, tempdir, write,
};
use serde_json::json;

#[test]
fn a_prompt_goes_to_the_model_with_the_files_its_sender_names() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let own = root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("fix.md"), "Fix it.\n").unwrap();

    // The model is not shown the mount: the person reads it all the same.
    let mut profile = profile_wire("m", &provider.url, "chat_completions");
    profile["shells"] = default_shell(sh());
    profile["private_mounts"] = json!({"own": own});
    write(&root.path().join("config.json"), single(profile));
    let (mut owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, true);
    let mut mirror = follow(&mut client, &session);

    let listing = Up::Loadable {
        tag: 9,
        profile: String::new(),
    };
    client.send(&listing).unwrap();
    let files = loop {
        if let Down::Loadable { tag: 9, files } = daemon::next(&client) {
            break files;
        }
    };
    let names: Vec<_> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names, ["own/fix.md"]);

    let prompt = |key, name: &str| Up::Prompt {
        tag: key,
        session: session.clone(),
        key,
        text: format!("do as @{name} says"),
        load: vec![name.into()],
    };

    // What cannot be read refuses the prompt, and no turn begins.
    client.send(&prompt(1, "own/missing.md")).unwrap();
    loop {
        if let Down::Failed { tag, error } = daemon::next(&client) {
            assert_eq!(tag, 1);
            assert!(
                error
                    .display_detail()
                    .contains("load \"own/missing.md\" cannot be read"),
                "{error}"
            );
            break;
        }
    }

    client.send(&prompt(2, "own/fix.md")).unwrap();
    assert_eq!(daemon::done(&client, &mut mirror), Outcome::Completed);

    drop(client);
    owner.stop(libc::SIGTERM);

    let requests = provider.finish();
    let [request] = &requests[..] else {
        panic!("one request");
    };
    let request = body(request);
    let messages = request["messages"].as_array().unwrap();
    let said = messages.last().unwrap();
    assert_eq!(said["role"], "user");
    assert_eq!(said["content"], "do as @own/fix.md says\n\nFix it.\n");

    // And the mount is still none of the model's.
    assert!(!request["tools"].to_string().contains("Mounts for"));
}

#[test]
fn run_expands_mentioned_mount_files_and_archives_on_completion() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let own = root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("fix.md"), "Fix it.\n").unwrap();

    let mut profile = profile_wire("m", &provider.url, "chat_completions");
    profile["shells"] = default_shell(sh());
    profile["private_mounts"] = json!({"own": own});
    write(&root.path().join("config.json"), single(profile));
    let (mut owner, client) = Owner::start(root.path());
    drop(client);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_lh"))
        .args([
            "run",
            "--state-dir",
            owner.state.to_str().unwrap(),
            "--session",
            "new",
            "--prompt",
            "do as @own/fix.md says, ignoring @not/a/file",
            "--archive",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).trim().is_empty());

    let stderr = String::from_utf8_lossy(&output.stderr);
    let session = stderr
        .lines()
        .find_map(|line| line.strip_prefix("session "))
        .expect("session id on stderr");

    assert!(!owner.state.join("sessions").join(session).exists());
    assert!(owner.state.join("archive").join(session).exists());

    owner.stop(libc::SIGTERM);

    let requests = provider.finish();
    let [request] = &requests[..] else {
        panic!("one request");
    };
    let request = body(request);
    let messages = request["messages"].as_array().unwrap();
    let said = messages.last().unwrap();
    assert_eq!(said["role"], "user");
    assert_eq!(
        said["content"],
        "do as @own/fix.md says, ignoring @not/a/file\n\nFix it.\n"
    );
}

#[test]
fn a_prompt_attaches_non_utf8_media_from_mounts_into_objects() {
    let chunk = |kind: &[u8], data: &[u8]| -> Vec<u8> {
        let len = (data.len() as u32).to_be_bytes();
        [&len[..], kind, data, &[0; 4]].concat()
    };
    let ihdr = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    let png = [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &ihdr),
        &chunk(b"IDAT", b"\x78\x9c\xff\xd9"),
        &chunk(b"IEND", b""),
    ]
    .concat();

    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let own = root.path().join("own");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("shot.png"), &png).unwrap();

    let mut profile = profile_wire("m", &provider.url, "chat_completions");
    profile["model"]["media"] = json!(["image/png"]);
    profile["shells"] = default_shell(sh());
    profile["private_mounts"] = json!({"own": own});
    write(&root.path().join("config.json"), single(profile));
    let (mut owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, true);
    let mut mirror = follow(&mut client, &session);

    client
        .send(&Up::Prompt {
            tag: 1,
            session: session.clone(),
            key: 1,
            text: "inspect @own/shot.png".into(),
            load: vec!["own/shot.png".into()],
        })
        .unwrap();
    assert_eq!(daemon::done(&client, &mut mirror), Outcome::Completed);

    // Stored in `objects/{sha256}`, with no legacy `media-` files in the session directory.
    let session_dir = owner.state.join("sessions").join(&session);
    let legacy: Vec<_> = std::fs::read_dir(&session_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("/media-"))
        .collect();
    assert!(legacy.is_empty(), "legacy media- files should not exist");
    let digest = lh_core::digest::hex(&lh_host::file::sha256(&png));
    assert_eq!(
        std::fs::read(session_dir.join("objects").join(digest)).unwrap(),
        png
    );

    drop(client);
    owner.stop(libc::SIGTERM);

    let requests = provider.finish();
    let [request] = &requests[..] else {
        panic!("one request");
    };
    let request = body(request);
    let messages = request["messages"].as_array().unwrap();
    let said = messages.last().unwrap();
    assert_eq!(said["role"], "user");
    let expected_url = format!("data:image/png;base64,{}", lh_core::base64::standard(&png));
    assert!(
        said["content"].to_string().contains(&expected_url),
        "{said}"
    );
}
