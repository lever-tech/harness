/// A reply whose answer arrives in one burst measured no rate: the span times
/// buffering, not the model, so decode is null rather than absurdly fast.
#[test]
fn a_burst_of_output_is_not_a_measured_decode_rate() {
    use std::{io::Write, net::TcpListener, thread};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (tmp, _) = fixture(Vec::new(), json!({"model":{"provider":{"endpoint":endpoint}}}));
    let dir = tmp.path().to_owned();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        lh_testkit::read_request(&mut socket);
        let body = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":80}}),
        ]) + "data: [DONE]\n\n";
        // Hold the whole answer back, then hand it over at once: this is what
        // a provider that flushed after server-side reasoning looks like.
        lh_testkit::advance(&dir, Duration::from_secs(2));
        let _ = socket.write_all(format!("{}{body}", streaming(body.len())).as_bytes());
    });
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    lh_testkit::joined(serving);
    let log = log(tmp.path());
    let attempt = of_type(&log, "attempt")[0];
    let decode = &attempt["speed"]["decode"];
    assert_eq!(
        decode,
        &Value::Null,
        "a burst is not a measurement: {attempt}"
    );
}

#[test]
fn llama_cpp_timings_give_the_attempt_its_speed() {
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":9},
            "timings":{"cache_n":900,"prompt_n":100,"prompt_ms":125.2,"predicted_n":9,"predicted_ms":200.0}}),
    ]) + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&stream)], json!({}));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    assert_eq!(
        of_type(&log(tmp.path()), "attempt")[0]["timings"],
        json!({"encode":{"tokens":100,"ms":125,"measured":false},
            "decode":{"tokens":9,"ms":200,"measured":false}})
    );
    peer.finish();
}

#[test]
fn a_text_run_prints_only_the_final_reply() {
    let progress = json!({"content":"looking first","tool_calls":[call(0, "one", "echo seen")]});
    let first =
        events(&[json!({"choices":[{"index":0,"delta":progress,"finish_reason":"tool_calls"}]})])
            + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&first), response(&chat(None))], json!({}));
    let args = turn("config", "./s", "go");
    let output = crate::command::output(lh(tmp.path()).args(&args[..7]));
    lh_testkit::succeeded(&output);
    // The reply that called a tool and the command's output are progress: the
    // log has them, stdout has the answer alone, and stderr nothing to act on.
    assert_eq!(stdout(&output), "finished\n");
    let stderr = stderr(&output);
    assert!(
        !stderr.contains("started") && !stderr.contains("seen"),
        "{stderr}"
    );
    let log = fs::read_to_string(crate::command::session(tmp.path()).join("log.jsonl")).unwrap();
    assert!(log.contains("looking first"));
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_run_without_config_uses_the_default_one_or_says_how_to_make_it() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let args = ["run", "--session", "new", "--prompt", "go"];
    // Exercise production autostart, not the fixture wrapper that deliberately
    // starts an owner before invoking run.
    let output = lh_testkit::output(lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir).args(args));
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    assert_eq!(stderr, "lh: MissingConfiguration: no configuration at ~/config/lh/config.yaml: run \"lh\" in a terminal to make one, or \"lh config default\" prints one to start from\n");
    assert!(!dir.join("state/lh").exists());
    let peer = Peer::start(vec![response(&chat(None))]);
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    fs::create_dir_all(dir.join("config/lh")).unwrap();
    write(&dir.join("config/lh/config.yaml"), lh_testkit::single(profile));
    let output = crate::command::output(lh(dir).args(args));
    lh_testkit::succeeded(&output);
    assert_eq!(stdout(&output), "finished\n");
    let check = ["policy", "check", "shell", "pwd"];
    assert_eq!(
        crate::command::output(lh(dir).args(check)).status.code(),
        Some(4)
    );
    peer.finish();
}
