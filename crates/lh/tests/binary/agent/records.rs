/// The log alone answers an analysis of a past session: what answered, which
/// turn each record belongs to, which request each reply came from, what each
/// command did, and how the turn ended.
#[test]
fn the_log_numbers_turns_and_carries_the_facts() {
    let calls = json!([
        call(0, "call-2", "printf two"),
        call(1, "call-3", "printf three")
    ]);
    let replies = vec![
        response(&chat(Some(json!([call(0, "call-1", "printf one")])))),
        response(&chat(Some(calls))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"effort":"low"}));
    let output = run(tmp.path(), "fixture");
    lh_testkit::succeeded(&output);
    let url = peer.url.clone();
    peer.finish();
    let log = log(tmp.path());
    // What answered: the header, what requests carry, then the settings.
    let header = (log[0]["type"].as_str(), log[0]["version"].as_u64());
    assert_eq!(
        header,
        (
            Some("session"),
            Some(u64::from(lh_client::record::VERSION))
        )
    );
    let frame = [
        &log[1]["type"],
        &log[1]["model"],
        &log[1]["endpoint"],
        &log[1]["wire"],
    ];
    assert_eq!(
        frame,
        [
            &json!("frame"),
            &json!("fixture"),
            &json!(url),
            &json!("chat_completions")
        ]
    );
    assert!(log[1].get("effort").is_none(), "frame carries no effort");
    let settings = [&log[2]["type"], &log[2]["profile"], &log[2]["effort"]];
    assert_eq!(
        settings,
        [&json!("settings"), &json!("fixture"), &json!("low")]
    );
    assert_eq!(log[3]["type"], "grant");
    // Idle admission records the prompt's receipt and its run together.
    let (accepted, started) = (&log[4], &log[5]);
    assert_eq!([&accepted["type"], &started["type"]], ["input", "started"]);
    assert!(started["at_ms"].is_u64());
    // What the session works with is said before the prompt, by nobody.
    assert_eq!(log[6]["message"]["prompt"], "note");
    assert!(log[6]["input"].is_null());
    assert_eq!(log[7]["input"], accepted["id"]);
    // Every reply follows the attempt that brought it.
    let kind = |r: &Value| match (r["type"].as_str().unwrap(), &r["message"]["role"]) {
        ("message", role) => role.as_str().unwrap().to_owned(),
        (kind, _) => kind.to_owned(),
    };
    let kinds: Vec<_> = log[7..].iter().map(kind).collect();
    let expected = "user attempt assistant policy tool attempt assistant policy tool policy \
                    tool attempt assistant done";
    assert_eq!(kinds, expected.split_whitespace().collect::<Vec<_>>());
    for attempt in of_type(&log, "attempt") {
        let facts = (attempt["attempt"].as_u64(), attempt["http_status"].as_u64());
        assert_eq!(facts, (Some(1), Some(200)));
        assert!(
            attempt["error"].is_null() && attempt["ms"].is_u64(),
            "{attempt}"
        );
        assert_eq!(attempt["body_sha256"].as_str().unwrap().len(), 16);
    }
    let tools = log.iter().filter(|r| r["message"]["role"] == "tool");
    for (index, tool) in tools.enumerate() {
        let result = &tool["message"]["result"];
        let ended = (result["status"].as_str(), result["exit_code"].as_u64());
        assert_eq!(ended, (Some("exited"), Some(0)));
        assert_eq!(result["value"]["kind"], "bytes");
        let id = result["value"]["id"].as_str().unwrap();
        assert_eq!(id.len(), 64);
        let bytes = fs::read(crate::command::session(tmp.path()).join("objects").join(id)).unwrap();
        assert_eq!(
            bytes.len() as u64,
            result["value"]["bytes"].as_u64().unwrap()
        );
        assert_eq!(bytes, [b"one".as_slice(), b"two", b"three"][index]);
        let timed = result["elapsed_ms"].is_u64() && result["error"].is_null();
        assert!(timed, "{result}");
    }
    let done = log.last().unwrap();
    assert_eq!(done["outcome"], "completed");
    assert!(
        done["failure"].is_null() && done["timing"]["total_ms"].is_u64(),
        "{done}"
    );
    // `--json` tells the same turn, in the same order.
    let events = crate::command::printed(&output);
    let told: Vec<_> = (events.iter())
        .map(|event| event["type"].as_str().unwrap())
        .filter(|kind| *kind != "text_delta")
        .collect();
    let expected = "session started request reply call_ended request reply call_ended call_ended \
                    request reply end";
    assert_eq!(told, expected.split_whitespace().collect::<Vec<_>>());
    let calls: Vec<_> = (events.iter())
        .filter(|event| event["type"] == "call_ended")
        .map(|event| json!([event["id"], event["status"], event["exit_code"]]))
        .collect();
    let ended = ["call-1", "call-2", "call-3"].map(|id| json!([id, "exited", 0]));
    assert_eq!(calls, ended);
}

fn streaming(length: impl std::fmt::Display) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
}
#[test]
fn slow_steady_stream_is_not_an_idle_timeout_but_a_stall_is() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        process::Stdio,
    };
    for stall in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (tmp, _) = fixture(Vec::new(), json!({"model":{"provider":{"endpoint":endpoint}}}));
        let mut command = turned(tmp.path(), "next message");
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stdout.take().unwrap();
        let root = tmp.path().to_path_buf();
        let (send, lines) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut total = 0;
            loop {
                let mut line = String::new();
                let count = reader
                    .by_ref()
                    .take(1024 * 1024)
                    .read_line(&mut line)
                    .unwrap();
                if count == 0 {
                    break;
                }
                total += count;
                assert!(total <= 32 * 1024 * 1024);
                assert!(line.ends_with('\n'), "bounded protocol line");
                let event: Value = serde_json::from_str(&line).unwrap();
                if let Some(delay) = event["retry_ms"].as_u64() {
                    lh_testkit::advance(&root, Duration::from_millis(delay));
                }
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut socket = lh_testkit::accept(&listener);
        lh_testkit::read_request(&mut socket);
        let piece = cut(json!({"content":"."}));
        let pieces = 8;
        let body = piece.repeat(pieces) + &chat(None);
        socket.write_all(streaming(body.len()).as_bytes()).unwrap();
        let idle = u64::from(lh_config::settings::IDLE_TIMEOUT_S);
        // Past the idle limit, `IDLE_TIMEOUT_S`.
        let silence = || lh_testkit::advance(tmp.path(), Duration::from_secs(idle + 1));
        if stall {
            socket.write_all(piece.as_bytes()).unwrap();
            lh_testkit::until_closed(&mut socket, silence);
            // The retries find no server.
            drop(listener);
        } else {
            // Each gap is under the idle limit; all of them are far over it.
            let gap = Duration::from_secs(idle / 2);
            for _ in 0..pieces {
                lh_testkit::advance(tmp.path(), gap);
                socket.write_all(piece.as_bytes()).unwrap();
                // The next gap starts once this piece is through.
                let text = |line: &str| {
                    let event: Value = serde_json::from_str(line).unwrap();
                    event["type"] == "text_delta"
                };
                loop {
                    let line = lines
                        .recv_timeout(lh_testkit::HANG)
                        .expect("stream progress");
                    if text(&line) {
                        break;
                    }
                }
            }
            socket.write_all(chat(None).as_bytes()).unwrap();
        }
        let mut rest = Vec::new();
        loop {
            match lines.recv_timeout(lh_testkit::HANG) {
                Ok(line) => rest.push(line),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(error) => panic!("stream did not finish: {error}"),
            }
        }
        lh_testkit::joined(reader);
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .expect("the run's stderr is a pipe")
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.success(), !stall, "{stderr}");
        let first = (rest.iter()).find(|line| line.contains(r#""type":"request""#));
        let timed_out = first.is_some_and(|line| line.contains(r#""name":"RequestTimeout""#));
        assert_eq!(timed_out, stall, "{rest:?}");
    }
}

#[test]
fn cancelled_text_is_kept_and_sent_with_the_next_prompt() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        process::Stdio,
        sync::mpsc,
        thread,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, next) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        lh_testkit::read_request(&mut socket);
        let piece = cut(json!({"content":"kept-text"}));
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n";
        let _ = socket.write_all(format!("{head}{piece}").as_bytes());
        // Stall until the client gives up.
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = socket.read(&mut [0; 1]);
        let (mut socket, _) = listener.accept().unwrap();
        sender.send(lh_testkit::read_request(&mut socket)).unwrap();
        let _ = socket.write_all(&response(&chat(None)));
    });
    let (tmp, _) = fixture(Vec::new(), json!({"model":{"provider":{"endpoint":endpoint}}}));
    let mut command = turned(tmp.path(), "first");
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // Cancel only after the text has reached the reader.
    let text = |line: &str| line.contains("\"type\":\"text_delta\"");
    assert!(lines.by_ref().any(|line| text(&line.unwrap())));
    signal(&child, libc::SIGTERM);
    let rest = thread::spawn(move || lines.for_each(drop));
    assert_eq!(exited(&mut child), Some(130));
    lh_testkit::joined(rest);
    lh_testkit::succeeded(&run_in(tmp.path()));
    let request = next.recv_timeout(lh_testkit::HANG).unwrap();
    lh_testkit::joined(serving);
    let body = body(&request);
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<_> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "user", "assistant", "user"]);
    assert_eq!(body["messages"][3]["content"], "kept-text");
}
