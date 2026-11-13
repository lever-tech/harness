//! Slice-four security and raw-value qualification through the shared owner.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Rotating {
    calls: Arc<AtomicUsize>,
}
impl Credentials for Rotating {
    fn headers(&mut self, _until: Until<'_>) -> Result<Vec<(String, String)>, Failure> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(vec![(
            "Authorization".into(),
            format!("Bearer synthetic-{}", if n < 2 { "old" } else { "new" }),
        )])
    }
    fn refused(&mut self, _challenge: &str) {}
}

#[test]
fn catalog_and_call_pin_credentials_and_rotation_stops_before_dispatch() {
    let config = remote(Some(McpDialect::Current));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let server = Server::remote_with(&config, until, &clock, |dialect| {
        let mut http = wire(&config, dialect, &clock, vec![discover(), listed(2)], &sent);
        http.credentials(Box::new(Rotating {
            calls: calls.clone(),
        }));
        Ok(Box::new(http))
    })
    .unwrap();
    let servers = Servers::new(clock);
    servers
        .running
        .lock()
        .unwrap()
        .insert("remote".into(), Arc::new(Mutex::new(Some(server))));
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        protocol("credentials changed; start a new operation")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|(_, h)| header(h, "Authorization") == Some("Bearer synthetic-old"))
    );
}

#[test]
fn credential_echo_withholds_without_rewriting_even_escaped_duplicate_members() {
    for (secret, raw) in [
        (
            "synthetic-token",
            r#"{"structuredContent":{"a":"\u0073ynthetic-token","a":null},"content":[]}"#,
        ),
        (
            "synthetic-token",
            r#"{"content":[{"type":"text","text":"synthetic-token"}]}"#,
        ),
        (
            "nsynthetic-held-token",
            r#"{"structuredContent":{"\u000asynthetic-held-token":"key"}}"#,
        ),
        ("123", r#"{"structuredContent":{"number":123}}"#),
    ] {
        let mut config = remote(Some(McpDialect::Current));
        config
            .headers
            .insert("Authorization".into(), format!("Bearer {secret}"));
        let (servers, sent) = install(&config, vec![vec![discover(), listed(2), result(3, raw)]]);
        let error = call(&servers, &config, Map::new()).unwrap_err();
        assert_eq!(
            error,
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );
        assert!(!format!("{error:?}").contains(secret));
        let running = servers.running.lock().unwrap();
        assert!(
            running["remote"]
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .raw_reply
                .is_none()
        );
        assert_eq!(sent.lock().unwrap().len(), 3);
    }
}

#[test]
fn both_dialects_keep_the_same_raw_values_and_need_no_bridge() {
    let raw = r#"{"structuredContent": {"null":null,"big":123456789012345678901234567890,"mixed":[false,"",1]},"content":[{"type":"text","text":"one"},{"type":"text","text":""},{"type":"image","data":"AQI=","mimeType":"image/png"}]}"#;
    for dialect in [McpDialect::Current, McpDialect::Legacy] {
        let mut config = remote(Some(dialect));
        config
            .headers
            .insert("Authorization".into(), "Bearer synthetic-proof".into());
        let mut script = match dialect {
            McpDialect::Current => vec![discover()],
            McpDialect::Legacy => vec![
                result(1, r#"{"protocolVersion":"2025-11-25"}"#),
                response(202, "", "", ""),
            ],
        };
        script.extend([listed(2), result(3, raw)]);
        let (servers, sent) = install(&config, vec![script]);
        assert_eq!(call(&servers, &config, Map::new()).unwrap().get(), raw);
        assert_eq!(
            sent.lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m["method"] == "tools/call")
                .count(),
            1
        );
    }
}

#[test]
fn cancelled_or_late_response_after_dispatch_is_unknown_not_stopped() {
    struct Interrupted<'a> {
        input: &'a [u8],
        clock: Clock,
        flag: &'a Flag,
        cancel: bool,
    }
    impl Read for Interrupted<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let n = self.input.read(bytes)?;
            if self.cancel {
                self.flag.store(true, Ordering::Relaxed);
            } else {
                self.clock.advance(Duration::from_secs(60));
            }
            Ok(n)
        }
    }
    for cancel in [true, false] {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let until = (clock.now() + Duration::from_secs(60), &flag);
        let config = remote(Some(McpDialect::Current));
        let sent = Arc::default();
        let mut http = wire(&config, McpDialect::Current, &clock, vec![], &sent);
        let request = json!({"jsonrpc":"2.0","id":3,"method":"tools/call"});
        let mut body = Interrupted {
            input: br#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
            clock: clock.clone(),
            flag: &flag,
            cancel,
        };
        let error = http
            .accept(
                &request,
                Reply {
                    status: 200,
                    media: Some("application/json".into()),
                    challenges: vec![],
                    session: None,
                },
                &mut body,
                until,
            )
            .unwrap_err();
        assert_eq!(
            after_dispatch(error, &request),
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );
        assert!(http.incoming.is_empty());
    }
}

#[test]
fn maximum_bearer_and_static_metadata_fit_but_outgoing_header_count_is_bounded() {
    let mut config = remote(Some(McpDialect::Current));
    config.headers.insert(
        "Authorization".into(),
        format!("Bearer {}", "Z".repeat(8185)),
    );
    let (servers, _) = install(&config, vec![vec![discover(), listed(2), result(3, "{}")]]);
    assert_eq!(call(&servers, &config, Map::new()).unwrap().get(), "{}");
    let config = remote(Some(McpDialect::Current));
    let properties: Map<String, Value> = (0..60)
        .map(|n| {
            (
                format!("p{n}"),
                json!({"type":"string", "x-mcp-header":format!("H{n}")}),
            )
        })
        .collect();
    let schema =
        json!({"tools":[{"name":"echo","inputSchema":{"properties":properties}}]}).to_string();
    let arguments = (0..60).map(|n| (format!("p{n}"), json!("v"))).collect();
    let (servers, sent) = install(&config, vec![vec![discover(), result(2, &schema)]]);
    assert_eq!(
        call(&servers, &config, arguments).unwrap_err(),
        protocol("request header count limit")
    );
    assert_eq!(sent.lock().unwrap().len(), 2);
    assert!(
        credential_headers(&[(
            "Authorization".into(),
            format!("Bearer {}", "Z".repeat(8192))
        )])
        .is_ok()
    );
    assert!(
        credential_headers(&[(
            "Authorization".into(),
            format!("Bearer {}", "Z".repeat(8193))
        )])
        .is_err()
    );
}
