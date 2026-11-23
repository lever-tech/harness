//! Faithful stdout and independently bounded diagnostics through the real worker.
use super::*;
use lh_core::{
    conversation::{Message, Status},
    tool::ShellCall,
    value::{DIAGNOSTIC_LIMIT, Ref},
};
use lh_host::objects::Objects;
use lh_session::machine::{Job, ToolRequest};

fn start(session: &mut Session, command: &str) {
    let back = session.actor.handle();
    let grant = session.actor.machine().state().grant().unwrap().clone();
    session.actor.workers().run(
        Job {
            grant,
            request: ToolRequest::Shell(ShellCall {
                tool_call_id: "c".into(),
                name: "shell".into(),
                command: Some(command.into()),
                shell: Argv::read("/bin/sh\n-c").unwrap(),
                cwd: None,
                input: lh_core::argv::InputMode::Arg,
                env: std::collections::BTreeMap::new(),
                timeout: 1,
                view: false,
                load: None,
                store: None,
                output_bytes: 32768,
            }),
            ordinal: 7,
            loads: vec![],
        },
        back,
    );
}

fn receive(session: &Session) -> Message {
    let Mail::Input(Input::Ran {
        ran: Ok(message), ..
    }) = session.receive()
    else {
        panic!("shell did not produce a result")
    };
    *message
}

fn bytes(session: &Session, value: &Ref) -> Vec<u8> {
    let objects = Objects::open(session.root.path()).unwrap();
    objects.verify(value).unwrap();
    fs::read(objects.path(&value.id)).unwrap()
}

#[test]
fn stdout_and_stderr_are_exact_separate_values() {
    let mut session = Session::new("http://127.0.0.1:1");
    start(&mut session, "printf '{\"a\":1}'; printf 'warning\\n' >&2");
    let message = receive(&session);
    let result = message.result.unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(
        bytes(&session, result.value.as_ref().unwrap()),
        b"{\"a\":1}"
    );
    assert_eq!(result.parts.len(), 1);
    assert_eq!(result.parts[0].name, "stderr");
    assert_eq!(bytes(&session, &result.parts[0].value), b"warning\n");
    assert!(!result.parts[0].value.partial);
    assert!(
        message
            .content
            .unwrap()
            .ends_with("{\"a\":1}\n[stderr]\nwarning\n")
    );
}

#[test]
fn no_diagnostics_means_no_part() {
    let mut session = Session::new("http://127.0.0.1:1");
    start(&mut session, "printf stdout");
    let message = receive(&session);
    assert!(message.result.unwrap().parts.is_empty());
    assert!(!message.content.unwrap().contains("[stderr]"));
}

#[test]
fn explicit_redirection_keeps_a_merged_value() {
    let mut session = Session::new("http://127.0.0.1:1");
    start(&mut session, "{ printf stdout; printf warning >&2; } 2>&1");
    let message = receive(&session);
    let result = message.result.unwrap();
    assert_eq!(
        bytes(&session, result.value.as_ref().unwrap()),
        b"stdoutwarning"
    );
    assert!(result.parts.is_empty());
}

#[test]
fn diagnostic_flood_is_clipped_but_does_not_stop_stdout_or_the_command() {
    let mut session = Session::new("http://127.0.0.1:1");
    start(
        &mut session,
        "head -c 204800 /dev/zero >&2; printf complete",
    );
    let message = receive(&session);
    let result = message.result.unwrap();
    assert_eq!(result.status, Status::Exited);
    assert_eq!(result.exit_code, Some(0));
    let value = result.value.as_ref().unwrap();
    assert!(!value.partial);
    assert_eq!(bytes(&session, value), b"complete");
    let diagnostic = &result.parts[0].value;
    assert_eq!(diagnostic.bytes, DIAGNOSTIC_LIMIT);
    assert!(diagnostic.partial);
    assert_eq!(
        bytes(&session, diagnostic),
        vec![0; DIAGNOSTIC_LIMIT as usize]
    );
    let text = message.content.unwrap();
    assert!(text.contains("\"7/stderr\" holds"), "{text}");
    assert!(text.ends_with("[stderr past 64 KiB was dropped]"));
}

#[test]
fn timeout_marks_both_captures_partial() {
    let mut session = Session::new("http://127.0.0.1:1");
    let marker = session.root.path().join("ready");
    start(
        &mut session,
        &format!(
            "printf out; printf err >&2; printf ready > '{}'; exec sleep 100",
            marker.display()
        ),
    );
    assert!(lh_testkit::until(|| marker.exists()));
    session.clock.advance(Duration::from_secs(2));
    let message = receive(&session);
    let result = message.result.unwrap();
    assert_eq!(result.status, Status::Timeout);
    assert!(result.value.as_ref().unwrap().partial);
    assert!(result.parts[0].value.partial);
    assert_eq!(bytes(&session, result.value.as_ref().unwrap()), b"out");
    assert_eq!(bytes(&session, &result.parts[0].value), b"err");
}

#[test]
fn stored_stdout_and_later_diagnostic_load_never_mix() {
    let arguments = [
        json!({"command":"printf '{\"a\":1}'; printf 'warning\\n' >&2", "store":"data"}),
        json!({"command":"cat", "load":"data"}),
        json!({"command":"cat", "load":"0/stderr"}),
        json!({"load":"0/stderr"}),
    ];
    let calls: Vec<_> = arguments.iter().enumerate().map(|(index, arguments)| {
        json!({"index":index,"id":format!("c{index}"),"type":"function","function":{"name":"shell","arguments":arguments.to_string()}})
    }).collect();
    let peer = Peer::start(vec![
        response(&chat(Some(json!(calls)))),
        response(&chat(None)),
    ]);
    let mut session = Session::new(&peer.url);
    session.prompt();
    let records = session.finish();
    let messages: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } if message.role == Role::Tool => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(messages.len(), 4);
    let text = messages[0].content.as_deref().unwrap();
    assert!(
        text.contains("stored as \"data\": 7 bytes, 0 lines"),
        "{text}"
    );
    assert!(text.contains("[stderr]\nwarning\n"), "{text}");
    for message in &messages[..2] {
        assert_eq!(
            bytes(
                &session,
                message.result.as_ref().unwrap().value.as_ref().unwrap()
            ),
            b"{\"a\":1}"
        );
    }
    assert_eq!(
        bytes(
            &session,
            messages[2].result.as_ref().unwrap().value.as_ref().unwrap()
        ),
        b"warning\n"
    );
    let direct = messages[3].result.as_ref().unwrap();
    assert_eq!(
        bytes(&session, direct.value.as_ref().unwrap()),
        b"warning\n"
    );
    assert!(direct.parts.is_empty());
    peer.finish();
}

#[test]
fn stdout_limit_stops_the_command_and_marks_both_values_partial() {
    let mut session = Session::new("http://127.0.0.1:1");
    start(
        &mut session,
        "printf warning >&2; head -c 17825792 /dev/zero; exec sleep 100",
    );
    let message = receive(&session);
    let result = message.result.unwrap();
    assert_eq!(result.status, Status::Limit);
    let value = result.value.as_ref().unwrap();
    assert_eq!(value.bytes, lh_core::value::VALUE_LIMIT);
    assert!(value.partial);
    assert!(result.parts[0].value.partial);
    assert_eq!(bytes(&session, &result.parts[0].value), b"warning");
}

#[test]
fn a_shells_output_bytes_bound_what_the_model_reads() {
    let wide = json!([{"index":0,"id":"wide","type":"function","function":{
        "name":"shell",
        "arguments":json!({"command":"head -c 5000 /dev/zero | tr '\\0' x"}).to_string(),
    }}]);
    let peer = Peer::start(vec![response(&chat(Some(wide))), response(&chat(None))]);
    let mut session = Session::configured(
        &peer.url,
        "chat_completions",
        json!({"shells": lh_testkit::default_shell(json!({"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "$PWD", "output_bytes": 1024}))}),
    );
    session.prompt();
    let records = session.finish();
    let message = tool_message(&records);
    let text = message.content.as_deref().unwrap();
    assert!(text.contains("omitted"), "{text}");
    assert!(text.len() < 2048, "{}", text.len());
    // What the model reads is cut; what is kept is whole.
    let value = message.result.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(bytes(&session, value).len(), 5000);
    peer.finish();
}

#[test]
fn a_shells_timeout_s_is_the_deadline_of_a_call_that_names_none() {
    let elsewhere = tempdir();
    let marker = elsewhere.path().join("ready");
    // A shell that says it started, then outlasts any deadline a test waits for.
    let slow = format!("printf ready > '{}'; exec sleep 100", marker.display());
    let ask = json!([{"index":0,"id":"slow","type":"function","function":{
        "name":"shell",
        "arguments":json!({"command": slow}).to_string(),
    }}]);
    let peer = Peer::start(vec![response(&chat(Some(ask))), response(&chat(None))]);
    let limits = json!({"shells": lh_testkit::default_shell(json!({"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "$PWD", "timeout_s": 30}))});
    let mut session = Session::configured(&peer.url, "chat_completions", limits);
    session.prompt();
    // The clock only moves once the call runs: a deadline before it would race a shell not started.
    session.pump_while(|| marker.exists());
    session.clock.advance(Duration::from_secs(31));
    let records = session.finish();
    let message = tool_message(&records);
    let result = message.result.as_ref().unwrap();
    assert_eq!(result.status, Status::Timeout);
    // 31 seconds of the test clock passed, so a 30 second deadline ended it, not the 60 second default.
    assert!(
        result.elapsed_ms.unwrap() >= 30_000,
        "{:?}",
        result.elapsed_ms
    );
    peer.finish();
}

/// The one tool message the turn's reply produced.
fn tool_message(records: &[Record]) -> lh_core::conversation::Message {
    let found = |record: &Record| match record {
        Record::Message { message, .. } if message.role == Role::Tool => Some(message.clone()),
        _ => None,
    };

    *(records.iter()).find_map(found).expect("a shell ran")
}

#[test]
fn shell_view_preserves_value_in_objects_for_subsequent_load() {
    let png = super::tiny_png();
    let png_path = tempdir();
    let file_path = png_path.path().join("shot.png");
    fs::write(&file_path, &png).unwrap();

    let calls = json!([
        {
            "index": 0,
            "id": "view-call",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({
                    "command": format!("cat '{}'", file_path.display()),
                    "view": true,
                }).to_string(),
            }
        },
        {
            "index": 1,
            "id": "load-call",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({
                    "command": "wc -c | tr -d ' \n'",
                    "load": "0",
                }).to_string(),
            }
        }
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut session = Session::configured(
        &peer.url,
        "chat_completions",
        json!({"model": {"media": ["image/png"]}}),
    );
    session.prompt();
    let records = session.finish();
    let messages: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } if message.role == Role::Tool => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(messages.len(), 2);

    // Call 0 (`view: true`) attached the PNG AND preserved `result.value` in `objects/`.
    assert_eq!(messages[0].files.len(), 1);
    let value0 = messages[0]
        .result
        .as_ref()
        .unwrap()
        .value
        .as_ref()
        .expect("view: true within VALUE_LIMIT preserves result.value");
    assert_eq!(bytes(&session, value0), png);

    // Call 1 loaded call 0 by ordinal `"0"` and got the exact PNG byte count.
    let value1 = messages[1].result.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(bytes(&session, value1), png.len().to_string().as_bytes());
    peer.finish();
}
