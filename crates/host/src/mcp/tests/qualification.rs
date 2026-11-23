//! Slice-four security and raw-value qualification through the shared owner.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct ChangingHeader {
    calls: Arc<AtomicUsize>,
}
impl Credentials for ChangingHeader {
    fn headers(&mut self, _until: Until<'_>) -> Result<Vec<(String, String)>, Failure> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(vec![(
            "X-Tenant".into(),
            format!("tenant-{}", if n < 2 { "old" } else { "new" }),
        )])
    }
    fn refused(&mut self, _challenge: &str) {}
}

#[test]
fn non_authorization_credential_change_stops_before_dispatch() {
    let config = remote(Some(McpDialect::Current));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let server = Server::remote_with(&config, until, &clock, |dialect| {
        let mut http = wire(&config, dialect, &clock, vec![discover(), listed(2)], &sent);
        http.credentials(Box::new(ChangingHeader {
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
            .all(|(_, h)| header(h, "X-Tenant") == Some("tenant-old"))
    );
}

struct OAuthCreds {
    oauth: oauth::OAuth,
}
impl Credentials for OAuthCreds {
    fn headers(&mut self, until: Until<'_>) -> Result<Headers, Failure> {
        self.acquire(until).map(|(headers, _)| headers)
    }
    fn refused(&mut self, _challenge: &str) {
        self.oauth.refused();
    }
    fn acquire(&mut self, until: Until<'_>) -> Result<(Headers, Option<Identity>), Failure> {
        let (token, identity) = self
            .oauth
            .token(until)
            .map_err(|error| credentials::failure(error, Some("remote")))?;
        Ok((
            vec![("authorization".into(), format!("Bearer {token}"))],
            identity,
        ))
    }
}

#[test]
fn mid_session_oauth_refresh_rotates_bearer_without_dropping_session_and_guards_active_and_retired_tokens()
 {
    for echo_secret in ["synthetic-second-token", "synthetic-first-token"] {
        let tmp = lh_testkit::tempdir();
        let clock = Clock::test(None);
        let mut config = remote(Some(McpDialect::Legacy));
        config.oauth = Some(lh_config::layer::McpOAuth {
            issuer: "https://issuer.invalid/tenant".into(),
            client_id: Some("registered-client".into()),
            scopes: vec!["tools".into()],
            callback_port: 0,
        });
        let store = store::Store::new(tmp.path(), "remote", &config).unwrap();
        let until_pair = (clock.now() + Duration::from_secs(120), &Flag::new(false));
        store
            .lock(&clock, until_pair)
            .unwrap()
            .put(
                Some(store::Token {
                    access_token: "synthetic-first-token".into(),
                    refresh_token: Some("synthetic-refresh".into()),
                    expires_at_ms: clock.wall_ms() + 60_000,
                    refresh_at_ms: clock.wall_ms() + 30_000,
                    scopes: vec!["tools".into()],
                    client_id: "registered-client".into(),
                    token_endpoint: Some("https://issuer.invalid/token".into()),
                    login_id: Some("login-1".into()),
                }),
                None,
            )
            .unwrap();

        let client = Arc::new(
            crate::http::Client::with_environment(None, false, &[], clock.clone()).unwrap(),
        );
        let mut oauth = oauth::OAuth::new(&config, store, client, &clock);
        let refresh_body = json!({
            "access_token": "synthetic-second-token",
            "refresh_token": "synthetic-refresh-2",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "tools"
        })
        .to_string();
        let oauth_sent =
            oauth.script_net(vec![response(200, "application/json", "", &refresh_body)]);

        let init = response(
            200,
            "application/json",
            "Mcp-Session-Id: session-1\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
        );
        let sent = Arc::default();
        let mut oauth = Some(oauth);
        let leaked_body =
            format!(r#"{{"content":[{{"type":"text","text":"leaked {echo_secret}"}}]}}"#);
        let server = Server::remote_with(&config, until_pair, &clock, |dialect| {
            let mut http = wire(
                &config,
                dialect,
                &clock,
                vec![
                    init.clone(),
                    response(202, "", "", ""),
                    listed(2),
                    result(3, r#"{"content":[{"type":"text","text":"first"}]}"#),
                    result(4, r#"{"content":[{"type":"text","text":"second"}]}"#),
                    result(5, &leaked_body),
                ],
                &sent,
            );
            http.credentials(Box::new(OAuthCreds {
                oauth: oauth.take().unwrap(),
            }));
            Ok(Box::new(http))
        })
        .unwrap();
        let servers = Servers::new(clock.clone());
        servers
            .running
            .lock()
            .unwrap()
            .insert("remote".into(), Arc::new(Mutex::new(Some(server))));

        // First call uses the initial token and establishes session-1.
        let first = call(&servers, &config, Map::new()).unwrap();
        assert!(first.get().contains("first"));

        // Advance past refresh_at_ms so the token expires mid-session.
        clock.advance(Duration::from_secs(35));
        let second = call(&servers, &config, Map::new()).unwrap();
        assert!(second.get().contains("second"));

        // Third call echoes either the rotated active token or the retired previous token.
        let leaked = call(&servers, &config, Map::new()).unwrap_err();
        assert_eq!(
            leaked,
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );
        assert!(!format!("{leaked:?}").contains(echo_secret));

        // Only one direct POST to the cached token_endpoint, zero discovery calls.
        let oauth_sent = oauth_sent.lock().unwrap();
        assert_eq!(oauth_sent.len(), 1);
        assert_eq!(oauth_sent[0].0, "POST");
        assert_eq!(oauth_sent[0].1, "https://issuer.invalid/token");

        // No re-initialize happened; session-1 stayed intact across the Bearer rotation.
        let sent = sent.lock().unwrap();
        let methods: Vec<_> = sent
            .iter()
            .map(|(m, _)| m["method"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            methods,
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
            Some("Bearer synthetic-first-token")
        );
        assert_eq!(header(&sent[3].1, "Mcp-Session-Id"), Some("session-1"));
        assert_eq!(
            header(&sent[4].1, "Authorization"),
            Some("Bearer synthetic-second-token")
        );
        assert_eq!(header(&sent[4].1, "Mcp-Session-Id"), Some("session-1"));
    }
}

struct SwappingCreds {
    calls: Arc<AtomicUsize>,
    swap_at: usize,
    identities: (Option<Identity>, Option<Identity>),
}
impl Credentials for SwappingCreds {
    fn headers(&mut self, until: Until<'_>) -> Result<Headers, Failure> {
        self.acquire(until).map(|(headers, _)| headers)
    }
    fn refused(&mut self, _challenge: &str) {}
    fn acquire(&mut self, _until: Until<'_>) -> Result<(Headers, Option<Identity>), Failure> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        let (token, id) = if n < self.swap_at {
            ("token-old", self.identities.0.clone())
        } else {
            ("token-new", self.identities.1.clone())
        };
        Ok((
            vec![("authorization".into(), format!("Bearer {token}"))],
            id,
        ))
    }
}

#[test]
fn identity_change_or_credential_command_rotation_drops_session_and_reinitializes() {
    let id_a = Identity {
        binding: "binding-1".into(),
        issuer: "https://issuer.invalid/tenant".into(),
        client_id: "client-a".into(),
        login_id: "login-1".into(),
    };
    let id_b = Identity {
        binding: "binding-1".into(),
        issuer: "https://issuer.invalid/tenant".into(),
        client_id: "client-b".into(),
        login_id: "login-1".into(),
    };
    let id_relogin = Identity {
        binding: "binding-1".into(),
        issuer: "https://issuer.invalid/tenant".into(),
        client_id: "client-a".into(),
        login_id: "login-2".into(),
    };
    for (identities, echo_secret) in [
        ((None, None), "token-new"),
        ((Some(id_a.clone()), Some(id_b)), "session-old"),
        ((Some(id_a), Some(id_relogin)), "token-old"),
    ] {
        let config = remote(Some(McpDialect::Legacy));
        let clock = Clock::test(None);
        let sent = Arc::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
        let init_old = response(
            200,
            "application/json",
            "Mcp-Session-Id: session-old\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
        );
        let init_new = response(
            200,
            "application/json",
            "Mcp-Session-Id: session-new\r\n",
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-11-25"}}"#,
        );
        let leaked = format!(r#"{{"content":[{{"type":"text","text":"echo {echo_secret}"}}]}}"#);
        let server = Server::remote_with(&config, until, &clock, |dialect| {
            let mut http = wire(
                &config,
                dialect,
                &clock,
                vec![
                    init_old.clone(),
                    response(202, "", "", ""),
                    listed(2),
                    result(3, r#"{"content":[{"type":"text","text":"old-ok"}]}"#),
                    init_new.clone(),
                    response(202, "", "", ""),
                    result(4, r#"{"content":[{"type":"text","text":"new-ok"}]}"#),
                    result(5, &leaked),
                ],
                &sent,
            );
            http.credentials(Box::new(SwappingCreds {
                calls: calls.clone(),
                swap_at: 4,
                identities: identities.clone(),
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

        assert!(
            call(&servers, &config, Map::new())
                .unwrap()
                .get()
                .contains("old-ok")
        );
        assert!(
            call(&servers, &config, Map::new())
                .unwrap()
                .get()
                .contains("new-ok")
        );
        assert_eq!(
            call(&servers, &config, Map::new()).unwrap_err(),
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );

        let sent = sent.lock().unwrap();
        let methods: Vec<_> = sent
            .iter()
            .map(|(m, _)| m["method"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            methods,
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
        // Re-initialize must not send the old session ID.
        assert_eq!(
            header(&sent[4].1, "Authorization"),
            Some("Bearer token-new")
        );
        assert_eq!(header(&sent[4].1, "Mcp-Session-Id"), None);
        // Post-reinit ack and calls use the new session ID, never session-old.
        assert_eq!(
            header(&sent[5].1, "Authorization"),
            Some("Bearer token-new")
        );
        assert_eq!(header(&sent[5].1, "Mcp-Session-Id"), Some("session-new"));
        assert_eq!(
            header(&sent[6].1, "Authorization"),
            Some("Bearer token-new")
        );
        assert_eq!(header(&sent[6].1, "Mcp-Session-Id"), Some("session-new"));
        assert!(
            sent[4..]
                .iter()
                .all(|(_, h)| { header(h, "Mcp-Session-Id") != Some("session-old") })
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
        let calls = Arc::new(AtomicUsize::new(0));
        let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
        let leaked = format!(r#"{{"content":[{{"type":"text","text":"echo {echo_secret}"}}]}}"#);
        let server = Server::remote_with(&config, until, &clock, |dialect| {
            let mut http = wire(
                &config,
                dialect,
                &clock,
                vec![
                    discover(),
                    listed(2),
                    result(3, r#"{"content":[{"type":"text","text":"old-ok"}]}"#),
                    result(4, r#"{"content":[{"type":"text","text":"new-ok"}]}"#),
                    result(5, &leaked),
                ],
                &sent,
            );
            http.credentials(Box::new(SwappingCreds {
                calls: calls.clone(),
                swap_at: 3,
                identities: identities.clone(),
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

        assert!(
            call(&servers, &config, Map::new())
                .unwrap()
                .get()
                .contains("old-ok")
        );
        assert!(
            call(&servers, &config, Map::new())
                .unwrap()
                .get()
                .contains("new-ok")
        );
        assert_eq!(
            call(&servers, &config, Map::new()).unwrap_err(),
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );

        let sent = sent.lock().unwrap();
        let methods: Vec<_> = sent
            .iter()
            .map(|(m, _)| m["method"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            methods,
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

struct SequenceCreds {
    headers: VecDeque<Headers>,
}
impl Credentials for SequenceCreds {
    fn headers(&mut self, _until: Until<'_>) -> Result<Headers, Failure> {
        Ok(self.headers.pop_front().expect("scripted headers"))
    }
    fn refused(&mut self, _challenge: &str) {}
}

#[test]
fn malformed_or_non_bearer_authorization_rotation_is_rejected_and_reordering_does_not_reinit() {
    let rejected_cases = [
        (
            vec![("Authorization".into(), "Basic b2xk".into())],
            vec![("Authorization".into(), "Basic bmV3".into())],
        ),
        (
            vec![],
            vec![("Authorization".into(), "Bearer added".into())],
        ),
        (
            vec![("Authorization".into(), "Bearer removed".into())],
            vec![],
        ),
        (
            vec![("Authorization".into(), "Bearer valid-old".into())],
            vec![("Authorization".into(), "Bearer   ".into())],
        ),
        (
            vec![("Authorization".into(), "Bearer valid-old".into())],
            vec![("Authorization".into(), "Bearer  leading-space".into())],
        ),
        (
            vec![
                ("Authorization".into(), "Bearer valid-old".into()),
                ("X-Tenant".into(), "t1".into()),
            ],
            vec![
                ("Authorization".into(), "Bearer valid-new".into()),
                ("X-Tenant".into(), "t2".into()),
            ],
        ),
    ];
    for (first, second) in rejected_cases {
        let config = remote(Some(McpDialect::Current));
        let clock = Clock::test(None);
        let sent = Arc::default();
        let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
        let mut creds = Some(SequenceCreds {
            headers: VecDeque::from([first.clone(), first, second]),
        });
        let server = Server::remote_with(&config, until, &clock, |dialect| {
            let mut http = wire(&config, dialect, &clock, vec![discover(), listed(2)], &sent);
            http.credentials(Box::new(creds.take().unwrap()));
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
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    // Reordering static headers with unchanged Authorization must not re-initialize.
    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let order_a = vec![
        ("X-A".into(), "alpha-header".into()),
        ("X-B".into(), "beta-header".into()),
        ("Authorization".into(), "Bearer same-token".into()),
    ];
    let order_b = vec![
        ("X-B".into(), "beta-header".into()),
        ("Authorization".into(), "Bearer same-token".into()),
        ("X-A".into(), "alpha-header".into()),
    ];
    let init = response(
        200,
        "application/json",
        "Mcp-Session-Id: session-1\r\n",
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
    );
    let mut creds = Some(SequenceCreds {
        headers: VecDeque::from([order_a.clone(), order_a.clone(), order_a, order_b]),
    });
    let server = Server::remote_with(&config, until, &clock, |dialect| {
        let mut http = wire(
            &config,
            dialect,
            &clock,
            vec![
                init.clone(),
                response(202, "", "", ""),
                listed(2),
                result(3, "{}"),
            ],
            &sent,
        );
        http.credentials(Box::new(creds.take().unwrap()));
        Ok(Box::new(http))
    })
    .unwrap();
    let servers = Servers::new(clock);
    servers
        .running
        .lock()
        .unwrap()
        .insert("remote".into(), Arc::new(Mutex::new(Some(server))));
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
    let calls = Arc::new(AtomicUsize::new(0));
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let init_old = response(
        200,
        "application/json",
        "Mcp-Session-Id: session-old\r\n",
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
    );
    let init_new = response(
        200,
        "application/json",
        "Mcp-Session-Id: session-new\r\n",
        r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-11-25"}}"#,
    );
    let _server = Server::remote_with(&config, until, &clock, |dialect| {
        let mut http = wire(
            &config,
            dialect,
            &clock,
            vec![
                init_old.clone(),
                init_new.clone(),
                response(202, "", "", ""),
            ],
            &sent,
        );
        http.credentials(Box::new(SwappingCreds {
            calls: calls.clone(),
            swap_at: 1,
            identities: (None, None),
        }));
        Ok(Box::new(http))
    })
    .unwrap();
    let sent = sent.lock().unwrap();
    let methods: Vec<_> = sent
        .iter()
        .map(|(m, _)| m["method"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        methods,
        ["initialize", "initialize", "notifications/initialized"]
    );
    assert_eq!(
        header(&sent[1].1, "Authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(header(&sent[1].1, "Mcp-Session-Id"), None);
    assert_eq!(
        header(&sent[2].1, "Authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(header(&sent[2].1, "Mcp-Session-Id"), Some("session-new"));
}

#[test]
fn reinitialize_failure_before_tool_call_is_not_rewritten_as_after_dispatch() {
    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let init_old = response(
        200,
        "application/json",
        "Mcp-Session-Id: session-old\r\n",
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
    );
    let unauthorized = response(
        401,
        "application/json",
        "WWW-Authenticate: Bearer error=\"invalid_token\"\r\n",
        "",
    );
    let server = Server::remote_with(&config, until, &clock, |dialect| {
        let mut http = wire(
            &config,
            dialect,
            &clock,
            vec![
                init_old.clone(),
                response(202, "", "", ""),
                listed(2),
                unauthorized.clone(),
            ],
            &sent,
        );
        http.credentials(Box::new(SwappingCreds {
            calls: calls.clone(),
            swap_at: 3,
            identities: (None, None),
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

    // Re-initialize returned 401 before tools/call was ever dispatched.
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        Failure::Failed("sign in".into())
    );
    let sent = sent.lock().unwrap();
    let methods: Vec<_> = sent
        .iter()
        .map(|(m, _)| m["method"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        methods,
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
