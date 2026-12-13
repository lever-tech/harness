//! Real request construction and HTTP/JSON/SSE parsers, over finite bytes.
use super::*;
use lh_testkit::{Pieces, Rng};

type Sent = Arc<Mutex<Vec<(Value, Vec<(String, String)>)>>>;

pub(super) struct Transcript {
    responses: VecDeque<Vec<u8>>,
    sent: Sent,
}

impl Http {
    pub(super) fn scripted(
        &mut self,
        message: &Value,
        headers: &[(String, String)],
        until: Until<'_>,
    ) -> Result<(), Failure> {
        let script = self.transcript.as_mut().unwrap();
        script
            .sent
            .lock()
            .unwrap()
            .push((message.clone(), headers.to_vec()));
        let bytes = script
            .responses
            .pop_front()
            .ok_or_else(|| protocol("disconnected after dispatch; remote outcome unknown"))?;
        use crate::http::Headers as _;
        if bytes.len() > 64 * 1024 {
            let mut fixture = crate::http::fixture(BufReader::new(bytes.as_slice()))
                .map_err(|_| protocol("invalid HTTP response; remote outcome unknown"))?;
            let reply = reply_from_headers(fixture.status, |name| fixture.headers(name))?;
            self.accept(message, reply, &mut fixture, until)
        } else {
            let reader = BufReader::with_capacity(7, Pieces::new(&bytes, &mut Rng::new(29)));
            let mut fixture = crate::http::fixture(reader)
                .map_err(|_| protocol("invalid HTTP response; remote outcome unknown"))?;
            let reply = reply_from_headers(fixture.status, |name| fixture.headers(name))?;
            self.accept(message, reply, &mut fixture, until)
        }
    }
}

fn remote(dialect: Option<McpDialect>) -> RemoteMcp {
    RemoteMcp {
        url: "https://mcp.invalid/rpc".into(),
        allow_http: false,
        headers: BTreeMap::new(),
        dialect,
        credential_command: None,
        oauth: None,
    }
}
fn response(status: u16, media: &str, headers: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} Synthetic\r\nContent-Type: {media}\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}
fn result(id: u64, value: &str) -> Vec<u8> {
    response(
        200,
        "application/json",
        "",
        &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{value}}}"#),
    )
}
fn discover() -> Vec<u8> {
    result(
        1,
        r#"{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}"#,
    )
}
fn listed(id: u64) -> Vec<u8> {
    result(
        id,
        r#"{"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"tenant":{"type":"string","x-mcp-header":"Tenant"},"count":{"type":"integer","x-mcp-header":"Count"},"enabled":{"type":"boolean","x-mcp-header":"Enabled"}}}}]}"#,
    )
}
fn wire(
    config: &RemoteMcp,
    dialect: McpDialect,
    clock: &Clock,
    responses: Vec<Vec<u8>>,
    sent: &Sent,
) -> Http {
    let client = Arc::new(Client::with_environment(None, false, &[], clock.clone()).unwrap());
    let mut wire = Http::new(config, "remote", dialect, client).unwrap();
    wire.transcript = Some(Transcript {
        responses: responses.into(),
        sent: sent.clone(),
    });
    wire
}
fn install(config: &RemoteMcp, scripts: Vec<Vec<Vec<u8>>>) -> (Servers, Sent) {
    let (clock, sent) = (Clock::test(None), Arc::default());
    (serve(config, &clock, scripts, &sent, None), sent)
}
/// `server` installed as "remote".
fn servers_with(server: Server, clock: Clock) -> Servers {
    let servers = Servers::new(clock);
    let slot = Arc::new(Mutex::new(Some(server)));
    servers
        .running
        .lock()
        .unwrap()
        .insert("remote".into(), slot);
    servers
}
/// Connections answering `scripts` in turn, the first with `credentials`, installed as "remote".
fn serve(
    config: &RemoteMcp,
    clock: &Clock,
    scripts: Vec<Vec<Vec<u8>>>,
    sent: &Sent,
    mut credentials: Option<Box<dyn Credentials>>,
) -> Servers {
    let until = (clock.now() + Duration::from_secs(60), &Flag::new(false));
    let mut scripts = VecDeque::from(scripts);
    let server = Server::remote_with(config, until, clock, |dialect| {
        let mut http = wire(config, dialect, clock, scripts.pop_front().unwrap(), sent);
        if let Some(credentials) = credentials.take() {
            http.credentials(credentials);
        }
        Ok(Box::new(http))
    })
    .unwrap();
    servers_with(server, clock.clone())
}
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}
fn call(
    servers: &Servers,
    config: &RemoteMcp,
    args: Map<String, Value>,
) -> Result<Box<serde_json::value::RawValue>, Failure> {
    servers.call_raw(
        "remote",
        config,
        ("echo", &args),
        (
            servers.clock.now() + Duration::from_secs(60),
            &Flag::new(false),
        ),
    )
}

#[test]
fn current_metadata_and_json_sse_mixed_null_large_numbers_match_stdio() {
    let raw = r#"{"structuredContent":{ "n":123456789012345678901234567890,"null":null,"mixed":[1,"a",false,null]},"content":[{"type":"text","text":"unchanged"}]}"#;
    for sse in [false, true] {
        let body = format!(r#"{{"jsonrpc":"2.0","id":3,"result":{raw}}}"#);
        let answer = if sse {
            response(
                200,
                "text/event-stream; charset=utf-8",
                "",
                &format!("id: not-resumed\n\ndata: {body}\n\n"),
            )
        } else {
            response(200, "application/json", "", &body)
        };
        let mut config = remote(Some(McpDialect::Current));
        config
            .headers
            .insert("Authorization".into(), "Bearer synthetic".into());
        let (servers, sent) = install(&config, vec![vec![discover(), listed(2), answer]]);
        let args = json!({"tenant":" café ","count":12,"enabled":false})
            .as_object()
            .unwrap()
            .clone();
        let actual = call(&servers, &config, args).unwrap();
        assert_eq!(actual.get(), raw);
        let line = format!(r#"{{"jsonrpc":"2.0","id":3,"result":{raw}}}"#);
        assert_eq!(actual.get(), raw::replies(line.as_bytes())[0].1.get());
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        for (message, headers) in sent.iter() {
            assert_eq!(
                message["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
                dialect::CURRENT
            );
            assert_eq!(header(headers, "Mcp-Method"), message["method"].as_str());
            assert_eq!(header(headers, "Authorization"), Some("Bearer synthetic"));
            assert_eq!(header(headers, "Mcp-Session-Id"), None);
            assert_eq!(header(headers, "Last-Event-Id"), None);
        }
        assert_eq!(header(&sent[2].1, "Mcp-Name"), Some("echo"));
        assert_eq!(
            header(&sent[2].1, "Mcp-Param-Tenant"),
            Some("=?base64?IGNhZsOpIA==?=")
        );
        assert_eq!(header(&sent[2].1, "Mcp-Param-Count"), Some("12"));
        assert_eq!(header(&sent[2].1, "Mcp-Param-Enabled"), Some("false"));
    }
}

#[test]
fn legacy_initialize_ack_session_accepts_all_four_dates() {
    for version in VERSIONS {
        let init = response(
            200,
            "application/json",
            "Mcp-Session-Id: private-session\r\n",
            &format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"{version}"}}}}"#),
        );
        for status in [200, 202, 204] {
            let config = remote(Some(McpDialect::Legacy));
            let (servers, sent) = install(
                &config,
                vec![vec![
                    init.clone(),
                    response(status, "", "", ""),
                    listed(2),
                    result(3, "{}"),
                ]],
            );
            assert_eq!(call(&servers, &config, Map::new()).unwrap().get(), "{}");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 4);
            assert_eq!(sent[0].0["method"], "initialize");
            assert_eq!(header(&sent[0].1, "Mcp-Protocol-Version"), None);
            assert_eq!(sent[1].0["method"], "notifications/initialized");
            for (message, headers) in &sent[1..] {
                assert_eq!(header(headers, "Mcp-Session-Id"), Some("private-session"));
                assert_eq!(header(headers, "Mcp-Protocol-Version"), Some(version));
                assert!(message["params"].get("_meta").is_none());
            }
        }
    }
}

#[test]
fn auto_discovery_tries_each_once_never_using_a_tool_probe() {
    let config = remote(None);
    let unsupported = response(
        200,
        "application/json",
        "",
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"do not log me"}}"#,
    );
    let init = result(1, r#"{"protocolVersion":"2025-11-25"}"#);
    let (servers, sent) = install(
        &config,
        vec![
            vec![unsupported],
            vec![init, response(202, "", "", ""), listed(2), result(3, "{}")],
        ],
    );
    call(&servers, &config, Map::new()).unwrap();
    let methods: Vec<_> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|(v, _)| v["method"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        methods,
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
}

#[test]
fn session_change_and_expiry_fail_without_replay() {
    for answer in [
        response(
            200,
            "application/json",
            "Mcp-Session-Id: changed\r\n",
            r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        ),
        response(404, "application/json", "", ""),
    ] {
        let config = remote(Some(McpDialect::Legacy));
        let init = response(
            200,
            "application/json",
            "Mcp-Session-Id: held\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
        );
        let (servers, sent) = install(
            &config,
            vec![vec![init, response(202, "", "", ""), listed(2), answer]],
        );
        let error = call(&servers, &config, Map::new()).unwrap_err();
        assert_eq!(
            error,
            protocol("call failed after dispatch; remote outcome unknown; not replayed")
        );
        assert_eq!(sent.lock().unwrap().len(), 4);
    }
}

#[test]
fn disconnect_after_dispatch_is_unknown_and_not_replayed() {
    for answer in [Vec::new(), b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 99\r\n\r\n{\"jsonrpc\":\"2.0\"".to_vec()] {
        let config = remote(Some(McpDialect::Current));
        let (servers, sent) = install(&config, vec![vec![discover(), listed(2), answer]]);
        assert_eq!(call(&servers, &config, Map::new()).unwrap_err(), protocol("call failed after dispatch; remote outcome unknown; not replayed"));
        assert_eq!(sent.lock().unwrap().len(), 3);
    }
}

#[test]
fn routing_collisions_and_optional_fields_fail_before_dispatch() {
    for value in [json!({}), json!({"tenant":null})] {
        let mut config = remote(Some(McpDialect::Current));
        config
            .headers
            .insert("MCP-Param-TENANT".into(), "collision".into());
        let (servers, sent) = install(&config, vec![vec![discover(), listed(2)]]);
        assert_eq!(
            call(&servers, &config, value.as_object().unwrap().clone()).unwrap_err(),
            protocol("static and parameter headers collide")
        );
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
    let config = remote(Some(McpDialect::Current));
    let (servers, sent) = install(&config, vec![vec![discover(), listed(2), result(3, "{}")]]);
    call(
        &servers,
        &config,
        json!({"tenant":null}).as_object().unwrap().clone(),
    )
    .unwrap();
    assert_eq!(header(&sent.lock().unwrap()[2].1, "Mcp-Param-Tenant"), None);
}

#[test]
fn invalid_routing_stays_listed_but_cannot_run() {
    let config = remote(Some(McpDialect::Current));
    let invalid = result(
        2,
        r#"{"tools":[{"name":"echo","inputSchema":{"type":"object","items":{"type":"string","x-mcp-header":"Tenant"}}}]}"#,
    );
    let (servers, sent) = install(&config, vec![vec![discover(), invalid]]);
    let catalog = servers
        .tools(
            "remote",
            &config,
            false,
            (
                servers.clock.now() + Duration::from_secs(60),
                &Flag::new(false),
            ),
        )
        .unwrap();
    assert_eq!(catalog.tools[0].name, "echo");
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        protocol("tool has unusable routing schema")
    );
    assert_eq!(sent.lock().unwrap().len(), 2);
}

struct Refused(Arc<Mutex<Vec<String>>>);
impl Credentials for Refused {
    fn headers(&mut self, _until: Until<'_>) -> Result<Vec<(String, String)>, Failure> {
        Ok(Vec::new())
    }
    fn refused(&mut self, challenge: &str) {
        self.0.lock().unwrap().push(challenge.into());
    }
}

#[test]
fn unauthorized_passes_exact_challenges_and_only_says_sign_in() {
    let clock = Clock::test(None);
    let config = remote(None);
    let challenges: Arc<Mutex<Vec<String>>> = Arc::default();
    let sent = Arc::default();
    let answer = response(
        401,
        "application/json",
        "WWW-Authenticate: Bearer realm=\"Synthetic Realm\", error=\"invalid_token\"\r\nWWW-Authenticate: Other x=Y\r\n",
        "secret body",
    );
    let mut attempts = 0;
    let error = Server::remote_with(
        &config,
        (clock.now() + Duration::from_secs(60), &Flag::new(false)),
        &clock,
        |dialect| {
            attempts += 1;
            let mut http = wire(&config, dialect, &clock, vec![answer.clone()], &sent);
            http.credentials = Box::new(Refused(challenges.clone()));
            Ok(Box::new(http))
        },
    )
    .err()
    .unwrap();
    assert_eq!(error, Failure::Failed("sign in".into()));
    assert_eq!(attempts, 1);
    assert_eq!(
        *challenges.lock().unwrap(),
        [
            "Bearer realm=\"Synthetic Realm\", error=\"invalid_token\"",
            "Other x=Y"
        ]
    );
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[test]
fn response_and_event_limits_are_explicit() {
    let config = remote(Some(McpDialect::Current));
    let raw = format!(
        r#"{{"jsonrpc":"2.0","id":3,"result":{{"text":"{}"}}}}"#,
        "x".repeat(OUTPUT_LIMIT)
    );
    let notices = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/test\"}\n\n".repeat(1024);
    let tail = "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\n";
    let comment = format!(": {}\n", "c".repeat(4093));
    for (media, body) in [
        ("application/json", raw),
        ("text/event-stream", format!("{notices}{tail}")),
        (
            "text/event-stream",
            format!("data: {}\n\n", "x".repeat(OUTPUT_LIMIT)),
        ),
        (
            "text/event-stream",
            format!(
                "{}\n{tail}",
                comment.repeat(OUTPUT_LIMIT / comment.len() + 1)
            ),
        ),
    ] {
        let (servers, sent) = install(
            &config,
            vec![vec![discover(), listed(2), response(200, media, "", &body)]],
        );
        assert!(call(&servers, &config, Map::new()).is_err());
        assert_eq!(sent.lock().unwrap().len(), 3);
    }
}

#[test]
fn explicit_dialect_wins_and_failed_discovery_is_never_a_tool() {
    for chosen in [Some(McpDialect::Current), Some(McpDialect::Legacy), None] {
        let config = remote(chosen);
        let clock = Clock::test(None);
        let sent = Arc::default();
        let mut attempts = Vec::new();
        let error = Server::remote_with(
            &config,
            (clock.now() + Duration::from_secs(60), &Flag::new(false)),
            &clock,
            |dialect| {
                attempts.push(dialect);
                Ok(Box::new(wire(
                    &config,
                    dialect,
                    &clock,
                    vec![response(415, "", "", "")],
                    &sent,
                )))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error, Failure::Incompatible(Incompatibility::Http(415)));
        assert_eq!(
            attempts,
            chosen.map_or(vec![McpDialect::Current, McpDialect::Legacy], |d| vec![d])
        );
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .all(|(m, _)| m["method"] == "initialize" || m["method"] == "server/discover")
        );
    }
}

#[test]
fn media_ids_batches_redirects_and_input_requests_are_refused() {
    for answer in [
        response(
            307,
            "application/json",
            "Location: https://other.invalid/\r\n",
            "",
        ),
        response(200, "text/html", "", "private body"),
        result(999, "{}"),
        response(
            200,
            "application/json",
            "",
            r#"[{"jsonrpc":"2.0","id":3,"result":{}}]"#,
        ),
        response(
            200,
            "text/event-stream",
            "",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"sampling/createMessage\",\"id\":42}\n\n",
        ),
        result(3, r#"{"resultType":"input_required","inputRequests":[]}"#),
        result(3, r#"{"task":{"taskId":"unsupported"}}"#),
        response(
            200,
            "application/json",
            "Content-Type: text/event-stream\r\n",
            r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        ),
    ] {
        let config = remote(Some(McpDialect::Current));
        let (servers, sent) = install(&config, vec![vec![discover(), listed(2), answer]]);
        assert!(call(&servers, &config, Map::new()).is_err());
        assert_eq!(sent.lock().unwrap().len(), 3);
    }
}

#[test]
fn sse_returns_on_the_matching_response_without_waiting_for_eof() {
    struct Open<'a>(&'a [u8]);
    impl Read for Open<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(
                !self.0.is_empty(),
                "must not wait for SSE EOF after the response"
            );
            self.0.read(bytes)
        }
    }
    let config = remote(Some(McpDialect::Current));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let mut http = wire(&config, McpDialect::Current, &clock, Vec::new(), &sent);
    let request = json!({"jsonrpc":"2.0","id":1,"method":"server/discover"});
    let body = b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
    let reply = Reply {
        status: 200,
        media: Some("text/event-stream".into()),
        challenges: Vec::new(),
        session: None,
    };
    http.accept(
        &request,
        reply,
        &mut Open(body),
        (clock.now() + Duration::from_secs(60), &Flag::new(false)),
    )
    .unwrap();
    assert_eq!(http.incoming.len(), 1);
}

#[test]
fn elapsed_or_cancelled_operations_do_not_fetch_credentials_or_dispatch() {
    let config = remote(Some(McpDialect::Current));
    let clock = Clock::test(None);
    let sent = Arc::default();
    let mut http = wire(&config, McpDialect::Current, &clock, Vec::new(), &sent);
    struct NoHeaders;
    impl Credentials for NoHeaders {
        fn headers(&mut self, _until: Until<'_>) -> Result<Vec<(String, String)>, Failure> {
            panic!("credentials must remain dormant");
        }
        fn refused(&mut self, _challenge: &str) {
            panic!("no request was sent");
        }
    }
    http.credentials = Box::new(NoHeaders);
    for (deadline, flag, expected) in [
        (clock.now(), Flag::new(false), Failure::Timeout),
        (
            clock.now() + Duration::from_secs(1),
            Flag::new(true),
            Failure::Cancelled,
        ),
    ] {
        assert_eq!(
            http.send(
                br#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#,
                (deadline, &flag)
            ),
            Err(expected)
        );
        assert!(sent.lock().unwrap().is_empty());
    }
}

#[test]
fn request_body_and_combined_routing_header_budgets_stop_before_dispatch() {
    let config = remote(Some(McpDialect::Current));
    let properties: Map<String, Value> = (0..9)
        .map(|n| {
            (
                format!("p{n}"),
                json!({"type":"string", "x-mcp-header":format!("H{n}")}),
            )
        })
        .collect();
    let schema =
        json!({"tools":[{"name":"echo","inputSchema":{"properties":properties}}]}).to_string();
    for (arguments, reason) in [
        (
            json!({"too_big":"x".repeat(OUTPUT_LIMIT)})
                .as_object()
                .unwrap()
                .clone(),
            "request limit",
        ),
        (
            (0..9)
                .map(|n| (format!("p{n}"), json!("x".repeat(8192))))
                .collect(),
            "request header limit",
        ),
    ] {
        let (servers, sent) = install(&config, vec![vec![discover(), result(2, &schema)]]);
        assert_eq!(
            call(&servers, &config, arguments).unwrap_err(),
            protocol(reason)
        );
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
}

#[test]
fn a_tool_401_is_only_sign_in_and_session_headers_are_unambiguous() {
    let config = remote(Some(McpDialect::Current));
    let answer = response(
        401,
        "application/json",
        "WWW-Authenticate: Bearer error=\"invalid_token\"\r\n",
        "private body",
    );
    let (servers, sent) = install(&config, vec![vec![discover(), listed(2), answer]]);
    assert_eq!(
        call(&servers, &config, Map::new()).unwrap_err(),
        Failure::Failed("sign in".into())
    );
    assert_eq!(sent.lock().unwrap().len(), 3);

    let config = remote(Some(McpDialect::Legacy));
    let clock = Clock::test(None);
    for headers in [
        "Mcp-Session-Id: \r\n",
        "Mcp-Session-Id: a b\r\n",
        "Mcp-Session-Id: same\r\nMcp-Session-Id: same\r\n",
    ] {
        let sent = Arc::default();
        let answer = response(
            200,
            "application/json",
            headers,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
        );
        assert!(
            Server::remote_with(
                &config,
                (clock.now() + Duration::from_secs(60), &Flag::new(false)),
                &clock,
                |dialect| {
                    Ok(Box::new(wire(
                        &config,
                        dialect,
                        &clock,
                        vec![answer.clone()],
                        &sent,
                    )))
                }
            )
            .is_err()
        );
        assert_eq!(sent.lock().unwrap().len(), 1);
    }
}

#[path = "qualification.rs"]
mod qualification;

#[test]
fn rpc_errors_include_bounded_message_and_oauth_401_names_login_command() {
    let config = remote(Some(McpDialect::Current));
    let long = "m".repeat(1200);
    let rpc_err = response(
        200,
        "application/json",
        "",
        &format!(r#"{{"jsonrpc":"2.0","id":3,"error":{{"code":-32602,"message":"{long}"}}}}"#),
    );
    let (servers, _) = install(&config, vec![vec![discover(), listed(2), rpc_err]]);
    let err = call(&servers, &config, Map::new()).unwrap_err();
    let expected = format!("MCP: RPC error -32602: {}", "m".repeat(1024));
    assert_eq!(err, Failure::Failed(expected));

    let mut oauth_config = remote(Some(McpDialect::Current));
    oauth_config.oauth = Some(lh_config::layer::McpOAuth {
        issuer: "https://issuer.invalid".into(),
        client_id: Some("registered".into()),
        scopes: vec![],
        callback_port: 0,
    });
    let unauthorized = response(
        401,
        "application/json",
        "WWW-Authenticate: Bearer error=\"invalid_token\"\r\n",
        "private body",
    );
    let (servers, _) = install(
        &oauth_config,
        vec![vec![discover(), listed(2), unauthorized]],
    );
    assert_eq!(
        call(&servers, &oauth_config, Map::new()).unwrap_err(),
        Failure::Failed("sign in: run `lh mcp login remote`".into())
    );
}

#[test]
fn remote_mcp_uses_configured_proxy_ca_and_reuses_connection_across_dialect_fallback() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let proxy_url = format!("http://127.0.0.1:{port}");

    let server = std::thread::spawn(move || {
        let mut accepts = 0usize;
        let mut request_lines = Vec::new();
        let replies = [
            response(
                200,
                "application/json",
                "Connection: keep-alive\r\n",
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#,
            ),
            response(
                200,
                "application/json",
                "Connection: keep-alive\r\n",
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#,
            ),
            response(202, "application/json", "Connection: keep-alive\r\n", ""),
            response(
                200,
                "application/json",
                "Connection: close\r\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}}"#,
            ),
        ];
        let mut next = 0usize;
        while next < replies.len() {
            let (stream, _) = listener.accept().unwrap();
            accepts += 1;
            let mut reader = BufReader::new(stream);
            while next < replies.len() {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                request_lines.push(line);
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" || header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                reader.get_mut().write_all(&replies[next]).unwrap();
                reader.get_mut().flush().unwrap();
                next += 1;
            }
        }
        (accepts, request_lines)
    });

    let dir = lh_testkit::tempdir();
    let config_path = dir.path().join("config.json");
    let mut profile = lh_testkit::profile("m", "https://provider.invalid/v1");
    profile["model"]["provider"]["proxy_env"] = json!(true);
    lh_testkit::write(&config_path, lh_testkit::single(profile));
    let mut cfg = crate::config::Config::load(&config_path, None, None).unwrap();
    cfg.variables = Arc::new(crate::executor::Variables::new(vec![(
        "HTTP_PROXY".into(),
        proxy_url.into(),
    )]));

    let clock = Clock::test(None);
    let servers = Servers::configured(clock.clone(), &cfg);
    let mut target = remote(None);
    target.url = "http://origin.invalid/mcp".into();
    target.allow_http = true;
    let flag = Flag::new(false);
    let until = (clock.now() + Duration::from_secs(10), &flag);
    let catalog = servers.tools("proxied", &target, true, until).unwrap();
    assert_eq!(catalog.tools.len(), 1);
    assert_eq!(catalog.tools[0].name, "ping");

    let (accepts, request_lines) = server.join().unwrap();
    assert_eq!(
        accepts, 1,
        "dialect fallback must reuse the pooled connection"
    );
    assert_eq!(request_lines.len(), 4);
    assert!(
        request_lines
            .iter()
            .all(|line| line.starts_with("POST http://origin.invalid/mcp HTTP/1.1"))
    );

    // Invalid `ca_file` on the profile is respected (fails HTTP setup instead of being ignored).
    cfg.profile.ca_file = Some(dir.path().join("missing-ca.pem"));
    let bad_ca = Servers::configured(clock.clone(), &cfg);
    assert_eq!(
        bad_ca.tools("proxied", &target, true, until).unwrap_err(),
        protocol("HTTP setup failed")
    );
}

#[test]
fn rpc_error_message_is_sanitized_and_withheld_when_echoing_bearer_secret() {
    let config = remote(Some(McpDialect::Current));
    // Control, newline, ANSI escape, and bidi override characters are escaped.
    let dirty = response(
        200,
        "application/json",
        "",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"error\":{\"code\":-32602,\"message\":\"bad\\n\\r\\u001b[31m\\u202efield\"}}",
    );
    let (servers, _) = install(&config, vec![vec![discover(), listed(2), dirty]]);
    let Failure::Failed(reason) = call(&servers, &config, Map::new()).unwrap_err() else {
        panic!("expected Failure::Failed");
    };
    assert!(reason.starts_with("MCP: RPC error -32602: "), "{reason}");
    assert!(!reason.chars().any(text::moves), "unsanitized: {reason:?}");
    assert!(
        reason.contains("\\u{a}") && reason.contains("\\u{1b}") && reason.contains("\\u{202e}")
    );

    // An RPC error["message"] echoing the pinned Bearer token is withheld by guard::check
    // and never leaks through after_dispatch.
    let secret = "secret-bearer-token-echo-test";
    let clock = Clock::test(None);
    let sent = Arc::default();
    let echoed = response(
        200,
        "application/json",
        "",
        &format!(
            r#"{{"jsonrpc":"2.0","id":3,"error":{{"code":-32000,"message":"denied {secret}"}}}}"#
        ),
    );
    let credentials =
        credentials::Static(vec![("authorization".into(), format!("Bearer {secret}"))]);
    let responses = vec![discover(), listed(2), echoed];
    let servers = serve(
        &config,
        &clock,
        vec![responses],
        &sent,
        Some(Box::new(credentials)),
    );
    let Failure::Failed(reason) = call(&servers, &config, Map::new()).unwrap_err() else {
        panic!("expected Failure::Failed");
    };
    assert!(!reason.contains(secret), "secret leaked: {reason}");
    assert_eq!(
        reason,
        "MCP: call failed after dispatch; remote outcome unknown; not replayed"
    );
}

#[test]
fn mcp_session_id_and_media_type_validate_bounds_without_leaking_values() {
    let maximum = "s".repeat(crate::http::LINE_LIMIT);
    assert_eq!(
        mcp_session_id(std::iter::once(maximum.as_bytes())).unwrap(),
        Some(maximum)
    );
    assert_eq!(mcp_session_id(std::iter::empty()).unwrap(), None);

    let over = format!("secret-{}", "x".repeat(crate::http::LINE_LIMIT));
    for bad in [
        vec![b"".as_slice()],
        vec![b"secret with space".as_slice()],
        vec![b"secret\tvalue".as_slice()],
        vec![b"secret\x80value".as_slice()],
        vec![b"secret\xff".as_slice()],
        vec![over.as_bytes()],
        vec![b"secret-1".as_slice(), b"secret-1".as_slice()],
        vec![b"secret-1".as_slice(), b"secret-2".as_slice()],
    ] {
        let error = mcp_session_id(bad.into_iter()).unwrap_err();
        assert_eq!(error.name(), "InvalidResponse");
        assert!(!error.to_string().contains("secret"));
    }

    assert_eq!(
        media_type(std::iter::once(
            b"Application/JSON; charset=utf-8".as_slice()
        ))
        .as_deref(),
        Some("application/json")
    );
    assert_eq!(media_type(std::iter::empty()), None);
    assert_eq!(
        media_type(std::iter::once(b"application/\xff".as_slice())),
        None
    );
    assert_eq!(
        media_type([b"application/json".as_slice(), b"text/plain".as_slice()].into_iter()),
        None
    );
    assert_eq!(
        super::oauth::discovery::www_authenticate(
            [
                b"Bearer realm=\"a\"".as_slice(),
                b"Bearer \xff".as_slice(),
                b"Basic realm=\"b\"".as_slice()
            ]
            .into_iter()
        ),
        vec!["Bearer realm=\"a\"", "Basic realm=\"b\""]
    );
}
