//! Slice-four security and raw-value qualification through the shared owner.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

type Acquired = Result<(Headers, Option<Identity>), Failure>;
struct Scripted<F>(F);
impl<F: FnMut(Until<'_>) -> Acquired + Send> Credentials for Scripted<F> {
    fn headers(&mut self, until: Until<'_>) -> Result<Headers, Failure> {
        self.acquire(until).map(|(headers, _)| headers)
    }
    fn refused(&mut self, _challenge: &str) {}
    fn acquire(&mut self, until: Until<'_>) -> Acquired {
        (self.0)(until)
    }
}
fn scripted(acquire: impl FnMut(Until<'_>) -> Acquired + Send + 'static) -> Box<dyn Credentials> {
    Box::new(Scripted(acquire))
}
fn bearer(token: &str) -> Headers {
    vec![("authorization".into(), format!("Bearer {token}"))]
}
/// `token-old` with the first identity for `swap_at` acquisitions, then `token-new` with the second.
fn swapping(
    swap_at: usize,
    identities: (Option<Identity>, Option<Identity>),
) -> Box<dyn Credentials> {
    let mut calls = 0;
    scripted(move |_| {
        calls += 1;
        Ok(match calls <= swap_at {
            true => (bearer("token-old"), identities.0.clone()),
            false => (bearer("token-new"), identities.1.clone()),
        })
    })
}
fn sequence(headers: Vec<Headers>) -> Box<dyn Credentials> {
    let mut headers = VecDeque::from(headers);
    scripted(move |_| Ok((headers.pop_front().expect("scripted headers"), None)))
}
fn initialized(id: u64, session: &str) -> Vec<u8> {
    let body =
        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2025-11-25"}}}}"#);
    response(
        200,
        "application/json",
        &format!("Mcp-Session-Id: {session}\r\n"),
        &body,
    )
}
fn acked() -> Vec<u8> {
    response(202, "", "", "")
}
fn methods(sent: &[(Value, Headers)]) -> Vec<&str> {
    sent.iter()
        .map(|(m, _)| m["method"].as_str().unwrap())
        .collect()
}
fn unknown() -> Failure {
    protocol("call failed after dispatch; remote outcome unknown; not replayed")
}
fn calls_contain(servers: &Servers, config: &RemoteMcp, text: &str) {
    let reply = call(servers, config, Map::new()).unwrap();
    assert!(reply.get().contains(text), "{}", reply.get());
}

#[test]
fn non_authorization_credential_change_stops_before_dispatch() {
    let config = remote(Some(McpDialect::Current));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let credentials = scripted(move |_| {
        let tenant = match counted.fetch_add(1, Ordering::Relaxed) < 2 {
            true => "tenant-old",
            false => "tenant-new",
        };
        Ok((vec![("X-Tenant".into(), tenant.into())], None))
    });
    let servers = serve(
        &config,
        &clock,
        vec![vec![discover(), listed(2)]],
        &sent,
        Some(credentials),
    );
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        protocol("credentials changed; start a new operation")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|(_, h)| header(h, "X-Tenant") == Some("tenant-old"))
    );
}

#[test]
fn mid_session_oauth_refresh_rotates_bearer_without_dropping_session_and_guards_active_and_retired_tokens()
 {
    for echo_secret in ["synthetic-second-token", "synthetic-access"] {
        let tmp = lh_testkit::tempdir();
        let clock = Clock::test(None);
        let mut config = remote(Some(McpDialect::Legacy));
        config.oauth = oauth::tests::remote().oauth;
        let token = oauth::tests::token(&clock, true);
        let refreshed = oauth::tests::refreshed("synthetic-second-token");
        let (_, mut oauth, oauth_sent) =
            oauth::tests::seeded(tmp.path(), &config, &clock, token, vec![refreshed]);
        let credentials = scripted(move |until| {
            let (token, identity) = oauth
                .token(until)
                .map_err(|error| credentials::failure(error, Some("remote")))?;
            Ok((bearer(&token), Some(identity)))
        });
        let sent = Arc::default();
        let leaked_body =
            format!(r#"{{"content":[{{"type":"text","text":"leaked {echo_secret}"}}]}}"#);
        let responses = vec![
            initialized(1, "session-1"),
            acked(),
            listed(2),
            result(3, r#"{"content":[{"type":"text","text":"first"}]}"#),
            result(4, r#"{"content":[{"type":"text","text":"second"}]}"#),
            result(5, &leaked_body),
        ];
        let servers = serve(&config, &clock, vec![responses], &sent, Some(credentials));

        // The first call uses the initial token and establishes session-1.
        calls_contain(&servers, &config, "first");

        // Past refresh_at_ms the token refreshes mid-session.
        clock.advance(Duration::from_secs(35));
        calls_contain(&servers, &config, "second");

        // The third call echoes either the rotated active token or the retired previous token.
        let leaked = call(&servers, &config, Map::new()).unwrap_err();
        assert_eq!(leaked, unknown());
        assert!(!format!("{leaked:?}").contains(echo_secret));

        // One direct POST to the cached token_endpoint, no discovery.
        let oauth_sent = oauth_sent.lock().unwrap();
        assert_eq!(oauth_sent.len(), 1);
        assert_eq!(oauth_sent[0].1, oauth::tests::ENDPOINT);

        // No re-initialize: session-1 stayed intact across the Bearer rotation.
        let sent = sent.lock().unwrap();
        assert_eq!(
            methods(&sent),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call",
                "tools/call",
                "tools/call",
            ]
        );
        assert_eq!(
            header(&sent[3].1, "Authorization"),
            Some("Bearer synthetic-access")
        );
        assert_eq!(header(&sent[3].1, "Mcp-Session-Id"), Some("session-1"));
        assert_eq!(
            header(&sent[4].1, "Authorization"),
            Some("Bearer synthetic-second-token")
        );
        assert_eq!(header(&sent[4].1, "Mcp-Session-Id"), Some("session-1"));
    }
}

#[test]
fn identity_change_or_credential_command_rotation_drops_session_and_reinitializes() {
    let identity = |client_id: &str, login_id: &str| Identity {
        binding: "binding-1".into(),
        issuer: "https://issuer.invalid/tenant".into(),
        client_id: client_id.into(),
        login_id: login_id.into(),
    };
    for (identities, echo_secret) in [
        ((None, None), "token-new"),
        (
            (
                Some(identity("client-a", "login-1")),
                Some(identity("client-b", "login-1")),
            ),
            "session-old",
        ),
        (
            (
                Some(identity("client-a", "login-1")),
                Some(identity("client-a", "login-2")),
            ),
            "token-old",
        ),
    ] {
        let config = remote(Some(McpDialect::Legacy));
        let clock = Clock::test(None);
        let sent = Arc::default();
        let leaked = format!(r#"{{"content":[{{"type":"text","text":"echo {echo_secret}"}}]}}"#);
        let responses = vec![
            initialized(1, "session-old"),
            acked(),
            listed(2),
            result(3, r#"{"content":[{"type":"text","text":"old-ok"}]}"#),
            initialized(0, "session-new"),
            acked(),
            result(4, r#"{"content":[{"type":"text","text":"new-ok"}]}"#),
            result(5, &leaked),
        ];
        let servers = serve(
            &config,
            &clock,
            vec![responses],
            &sent,
            Some(swapping(4, identities)),
        );

        calls_contain(&servers, &config, "old-ok");
        calls_contain(&servers, &config, "new-ok");
        assert_eq!(call(&servers, &config, Map::new()).unwrap_err(), unknown());

        let sent = sent.lock().unwrap();
        assert_eq!(
            methods(&sent),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call",
                "initialize",
                "notifications/initialized",
                "tools/call",
                "tools/call",
            ]
        );
        // Re-initialize must not send the old session ID; later requests use the new one.
        for (i, session) in [
            (4, None),
            (5, Some("session-new")),
            (6, Some("session-new")),
        ] {
            assert_eq!(
                header(&sent[i].1, "Authorization"),
                Some("Bearer token-new")
            );
            assert_eq!(header(&sent[i].1, "Mcp-Session-Id"), session);
        }
        assert!(
            sent[4..]
                .iter()
                .all(|(_, h)| header(h, "Mcp-Session-Id") != Some("session-old"))
        );
    }
}

#[test]
fn current_dialect_bearer_rotation_succeeds_without_initialize_and_guards_old_and_new_tokens() {
    let id = Identity {
        binding: "binding-1".into(),
        issuer: "https://issuer.invalid/tenant".into(),
        client_id: "client-a".into(),
        login_id: "login-1".into(),
    };
    for (identities, echo_secret) in [
        ((Some(id.clone()), Some(id)), "token-new"),
        ((None, None), "token-old"),
    ] {
        let config = remote(Some(McpDialect::Current));
        let clock = Clock::test(None);
        let sent = Arc::default();
        let leaked = format!(r#"{{"content":[{{"type":"text","text":"echo {echo_secret}"}}]}}"#);
        let responses = vec![
            discover(),
            listed(2),
            result(3, r#"{"content":[{"type":"text","text":"old-ok"}]}"#),
            result(4, r#"{"content":[{"type":"text","text":"new-ok"}]}"#),
            result(5, &leaked),
        ];
        let servers = serve(
            &config,
            &clock,
            vec![responses],
            &sent,
            Some(swapping(3, identities)),
        );

        calls_contain(&servers, &config, "old-ok");
        calls_contain(&servers, &config, "new-ok");
        assert_eq!(call(&servers, &config, Map::new()).unwrap_err(), unknown());

        let sent = sent.lock().unwrap();
        assert_eq!(
            methods(&sent),
            [
                "server/discover",
                "tools/list",
                "tools/call",
                "tools/call",
                "tools/call",
            ]
        );
        assert_eq!(
            header(&sent[2].1, "Authorization"),
            Some("Bearer token-old")
        );
        assert_eq!(
            header(&sent[3].1, "Authorization"),
            Some("Bearer token-new")
        );
    }
}

#[test]
fn malformed_or_non_bearer_authorization_rotation_is_rejected_and_reordering_does_not_reinit() {
    let auth = |value: &str| ("Authorization".to_owned(), value.to_owned());
    let tenant = |value: &str| ("X-Tenant".to_owned(), value.to_owned());
    let rejected_cases = [
        (vec![auth("Basic b2xk")], vec![auth("Basic bmV3")]),
        (vec![], vec![auth("Bearer added")]),
        (vec![auth("Bearer removed")], vec![]),
        (vec![auth("Bearer valid-old")], vec![auth("Bearer   ")]),
        (
            vec![auth("Bearer valid-old")],
            vec![auth("Bearer  leading-space")],
        ),
        (
            vec![auth("Bearer valid-old"), tenant("t1")],
            vec![auth("Bearer valid-new"), tenant("t2")],
        ),
    ];
    for (first, second) in rejected_cases {
        let config = remote(Some(McpDialect::Current));
        let clock = Clock::test(None);
        let sent = Arc::default();
        let credentials = sequence(vec![first.clone(), first, second]);
        let servers = serve(
            &config,
            &clock,
            vec![vec![discover(), listed(2)]],
            &sent,
            Some(credentials),
        );
        assert_eq!(
            call(&servers, &config, Map::new()).unwrap_err(),
            protocol("credentials changed; start a new operation")
        );
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    // Reordering static headers with unchanged Authorization must not re-initialize.
    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let a = ("X-A".to_owned(), "alpha-header".to_owned());
    let b = ("X-B".to_owned(), "beta-header".to_owned());
    let order_a = vec![a.clone(), b.clone(), auth("Bearer same-token")];
    let order_b = vec![b, auth("Bearer same-token"), a];
    let credentials = sequence(vec![order_a.clone(), order_a.clone(), order_a, order_b]);
    let responses = vec![
        initialized(1, "session-1"),
        acked(),
        listed(2),
        result(3, "{}"),
    ];
    let servers = serve(&config, &clock, vec![responses], &sent, Some(credentials));
    assert_eq!(call(&servers, &config, Map::new()).unwrap().get(), "{}");
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert_eq!(header(&sent[3].1, "Mcp-Session-Id"), Some("session-1"));
}

#[test]
fn rotation_between_initialize_and_ack_reinitializes_without_duplicate_ack() {
    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let responses = vec![
        initialized(1, "session-old"),
        initialized(0, "session-new"),
        acked(),
    ];
    serve(
        &config,
        &clock,
        vec![responses],
        &sent,
        Some(swapping(1, (None, None))),
    );
    let sent = sent.lock().unwrap();
    assert_eq!(
        methods(&sent),
        ["initialize", "initialize", "notifications/initialized"]
    );
    for (i, session) in [(1, None), (2, Some("session-new"))] {
        assert_eq!(
            header(&sent[i].1, "Authorization"),
            Some("Bearer token-new")
        );
        assert_eq!(header(&sent[i].1, "Mcp-Session-Id"), session);
    }
}

#[test]
fn reinitialize_failure_before_tool_call_is_not_rewritten_as_after_dispatch() {
    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let unauthorized = response(
        401,
        "application/json",
        "WWW-Authenticate: Bearer error=\"invalid_token\"\r\n",
        "",
    );
    let responses = vec![
        initialized(1, "session-old"),
        acked(),
        listed(2),
        unauthorized,
    ];
    let servers = serve(
        &config,
        &clock,
        vec![responses],
        &sent,
        Some(swapping(3, (None, None))),
    );

    // Re-initialize returned 401 before tools/call was ever dispatched.
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        Failure::Failed("sign in".into())
    );
    assert_eq!(
        methods(&sent.lock().unwrap()),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "initialize",
        ]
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
        assert_eq!(error, unknown());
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
        assert_eq!(after_dispatch(error, &request), unknown());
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
