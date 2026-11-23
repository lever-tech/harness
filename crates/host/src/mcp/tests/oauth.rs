//! Offline OAuth exchanges and private token files only.
use super::*;
use lh_testkit::tempdir;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub(crate) type Sent = Arc<Mutex<Vec<(String, String, Vec<(String, String)>, Vec<u8>)>>>;
pub(super) struct Script {
    replies: VecDeque<Vec<u8>>,
    sent: Sent,
}
impl Script {
    pub(super) fn exchange(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<net::Response> {
        self.sent
            .lock()
            .unwrap()
            .push((method.into(), url.into(), headers.into(), body.into()));
        net::Response::fixture(&self.replies.pop_front().expect("bounded transcript"))
    }
}

fn remote() -> RemoteMcp {
    RemoteMcp {
        url: "https://resource.invalid/mcp".into(),
        allow_http: false,
        headers: std::collections::BTreeMap::from([("X-Tenant".into(), "synthetic-tenant".into())]),
        dialect: None,
        credential_command: None,
        oauth: Some(lh_config::layer::McpOAuth {
            issuer: "https://issuer.invalid/tenant".into(),
            client_id: Some("registered-client".into()),
            scopes: vec!["tools".into()],
            callback_port: 0,
        }),
    }
}
fn response(status: u16, headers: &str, body: Value) -> Vec<u8> {
    let body = body.to_string();
    format!("HTTP/1.1 {status} Synthetic\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}",body.len()).into_bytes()
}
fn metadata() -> Value {
    json!({"issuer":"https://issuer.invalid/tenant", "authorization_endpoint":"https://issuer.invalid/authorize", "token_endpoint":"https://issuer.invalid/token", "registration_endpoint":"https://issuer.invalid/register", "code_challenge_methods_supported":["S256"], "response_types_supported":["code"], "grant_types_supported":["authorization_code","refresh_token"], "authorization_response_iss_parameter_supported":true})
}
fn discovery_replies() -> Vec<Vec<u8>> {
    vec![
        response(
            401,
            "WWW-Authenticate: Bearer resource_metadata=\"https://resource.invalid/.well-known/prm\", scope=\"tools\"\r\n",
            json!({}),
        ),
        response(
            200,
            "",
            json!({"resource":"https://resource.invalid/mcp", "authorization_servers":["https://issuer.invalid/tenant"]}),
        ),
        response(200, "", metadata()),
    ]
}
pub(crate) fn script(net: &mut net::Network, replies: Vec<Vec<u8>>) -> Sent {
    let sent = Arc::default();
    net.script = Some(Script {
        replies: replies.into(),
        sent: Arc::clone(&sent),
    });
    sent
}
fn token(clock: &Clock, fresh: bool) -> Token {
    Token {
        access_token: "synthetic-access".into(),
        refresh_token: Some("synthetic-refresh".into()),
        expires_at_ms: clock.wall_ms() + 60_000,
        refresh_at_ms: clock.wall_ms() + if fresh { 30_000 } else { 0 },
        scopes: vec!["tools".into()],
        client_id: "registered-client".into(),
        token_endpoint: None,
        login_id: Some("synthetic-login-id".into()),
    }
}
fn until(clock: &Clock) -> (std::time::Instant, crate::cancel::Flag) {
    (
        clock.now() + Duration::from_secs(60),
        crate::cancel::Flag::new(false),
    )
}

#[test]
fn dormant_profiles_run_nothing_and_token_files_are_private_atomic_and_bound() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let _oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    assert!(!tmp.path().join("mcp").exists());
    let held = store.lock(&clock, (end, &flag)).unwrap();
    let generation = held.put(Some(token(&clock, true)), None).unwrap();
    assert_eq!(held.read().unwrap().unwrap().generation, generation);
    assert!(held.put(None, None).is_err());
    assert_eq!(
        std::fs::metadata(tmp.path().join("mcp/credentials"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(tmp.path().join("mcp/credentials/server.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        !std::fs::read_dir(tmp.path().join("mcp/credentials"))
            .unwrap()
            .any(|p| p.unwrap().file_name().to_string_lossy().ends_with(".tmp"))
    );
    drop(held);
    let mut other = remote.clone();
    other.url = "https://other.invalid/mcp".into();
    assert_eq!(
        Store::new(tmp.path(), "server", &other)
            .unwrap()
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .err()
            .unwrap()
            .name(),
        "LoginRequired"
    );
}

#[test]
fn refresh_tombstones_before_exchange_and_never_reuses_a_spent_refresh() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(token(&clock, false)), None)
        .unwrap();
    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = discovery_replies();
    replies.push(response(
        400,
        "",
        json!({"error":"invalid_grant","secret":"synthetic-refresh"}),
    ));
    let sent = script(&mut oauth.net, replies);
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    assert!(
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .is_none()
    );
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 4);
    assert!(
        String::from_utf8_lossy(&sent[3].3)
            .contains("resource=https%3A%2F%2Fresource.invalid%2Fmcp")
    );
    assert_eq!(sent[0].2[3], ("X-Tenant".into(), "synthetic-tenant".into()));
    assert!(
        sent[1..]
            .iter()
            .all(|(_, _, headers, _)| headers.is_empty())
    );
}

#[test]
fn concurrent_refresh_and_refusal_use_generations_not_stale_snapshots() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let old = store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(token(&clock, false)), None)
        .unwrap();
    let mut first = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = discovery_replies();
    replies.push(response(200,"",json!({"access_token":"synthetic-new-access","refresh_token":"rotated-refresh","token_type":"Bearer","expires_in":3600,"scope":"tools"})));
    let sent = script(&mut first.net, replies);
    assert_eq!(first.token((end, &flag)).unwrap().0, "synthetic-new-access");
    let mut second = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let no_network = script(&mut second.net, vec![]);
    assert_eq!(
        second.token((end, &flag)).unwrap().0,
        "synthetic-new-access"
    );
    store.refuse(&old).unwrap();
    assert!(
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .is_some()
    );
    assert_eq!(sent.lock().unwrap().len(), 4);
    assert!(no_network.lock().unwrap().is_empty());
    second.refused();
    assert_eq!(
        first.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
}

#[test]
fn pkce_state_issuer_and_resource_bind_the_browser_exchange() {
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let mut net = net::Network::new(test_client(&clock), &clock);
    script(&mut net, discovery_replies());
    let meta = discovery::discover(
        &remote,
        remote.oauth.as_ref().unwrap(),
        &mut net,
        (end, &flag),
    )
    .unwrap();
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let url = authorization(
        &remote,
        &meta,
        "registered-client",
        "http://127.0.0.1:3210/callback",
        verifier,
        "expected-state",
    );
    assert!(url.contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    assert!(url.contains("resource=https%3A%2F%2Fresource.invalid%2Fmcp"));
    assert_eq!(browser::callback_params("/callback?state=expected-state&iss=https%3A%2F%2Fissuer.invalid%2Ftenant&code=synthetic-code","expected-state",&meta).unwrap(),"synthetic-code");
    for target in [
        "/callback?state=wrong&code=c",
        "/callback?state=expected-state&code=c",
        "/callback?state=expected-state&iss=https://wrong.invalid&code=c",
        "/callback?state=expected-state&state=expected-state&code=c",
        "/callback?state=%ZZ&code=c",
    ] {
        assert!(browser::callback_params(target, "expected-state", &meta).is_err());
    }
}

#[test]
fn discovery_cannot_change_resource_issuer_or_challenge_origin() {
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    for replies in [
        vec![response(
            401,
            "WWW-Authenticate: Bearer resource_metadata=\"https://other.invalid/prm\"\r\n",
            json!({}),
        )],
        vec![
            response(200, "", json!({})),
            response(
                200,
                "",
                json!({"resource":"https://other.invalid/mcp","authorization_servers":["https://issuer.invalid/tenant"]}),
            ),
        ],
        {
            let mut r = discovery_replies();
            let mut wrong = metadata();
            wrong["issuer"] = json!("https://other.invalid");
            r[2] = response(200, "", wrong);
            r
        },
    ] {
        let mut net = net::Network::new(test_client(&clock), &clock);
        script(&mut net, replies);
        assert!(
            discovery::discover(
                &remote,
                remote.oauth.as_ref().unwrap(),
                &mut net,
                (end, &flag)
            )
            .is_err()
        );
    }
}

#[test]
fn failed_save_never_uses_the_fresh_token_and_keeps_the_tombstone() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(token(&clock, false)), None)
        .unwrap();
    store
        .fail_save
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = discovery_replies();
    replies.push(response(200,"",json!({"access_token":"must-not-use-fresh-token", "token_type":"Bearer", "expires_in":3600})));
    let sent = script(&mut oauth.net, replies);
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "InjectedSaveFailure"
    );
    assert!(
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .is_none()
    );
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    assert_eq!(sent.lock().unwrap().len(), 4);
}

#[test]
fn public_registration_is_one_bounded_exchange_and_rejects_client_secrets() {
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let remote = remote();
    for secret in [false, true] {
        let mut net = net::Network::new(test_client(&clock), &clock);
        let mut registered = json!({"client_id":"synthetic-registered", "token_endpoint_auth_method":"none", "redirect_uris":["http://127.0.0.1:1234/callback"]});
        if secret {
            registered["client_secret"] = json!("must-not-accept");
        }
        let mut replies = discovery_replies();
        replies.push(response(201, "", registered));
        let sent = script(&mut net, replies);
        let meta = discovery::discover(
            &remote,
            remote.oauth.as_ref().unwrap(),
            &mut net,
            (end, &flag),
        )
        .unwrap();
        let got = token::registration(
            &mut net,
            &meta,
            "http://127.0.0.1:1234/callback",
            (end, &flag),
        );
        assert_eq!(got.is_ok(), !secret);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[3].1, "https://issuer.invalid/register");
        assert!(sent[3].2.is_empty());
    }
}

#[test]
fn store_locks_follow_the_operation_deadline_and_never_follow_token_symlinks() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let held = store.lock(&clock, (end, &flag)).unwrap();
    assert_eq!(
        store
            .lock(&clock, (clock.now() + Duration::from_millis(10), &flag))
            .err()
            .unwrap()
            .name(),
        "RequestTimeout"
    );
    drop(held);
    let target = tmp.path().join("outside");
    std::fs::write(&target, b"do not read").unwrap();
    std::os::unix::fs::symlink(&target, tmp.path().join("mcp/credentials/server.json")).unwrap();
    assert!(store.lock(&clock, (end, &flag)).unwrap().read().is_err());
}

#[test]
fn headless_forwarded_callback_requires_the_exact_loopback_host_and_bounded_get() {
    let target =
        "/callback?state=expected&iss=https%3A%2F%2Fissuer.invalid%2Ftenant&code=synthetic-code";
    let valid =
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:3210\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(
        browser::callback_target(valid.as_bytes(), "127.0.0.1:3210").unwrap(),
        target
    );
    for invalid in [
        valid.replace("GET ", "POST "),
        valid.replace("127.0.0.1:3210", "localhost:3210"),
        valid.replace("Content-Length: 0", "Content-Length: 1"),
        valid.replace("Content-Length: 0", "Transfer-Encoding: chunked"),
        valid.replace("Content-Length: 0", "Host: 127.0.0.1:3210"),
        "x".repeat(16 * 1024 + 1),
    ] {
        assert!(browser::callback_target(invalid.as_bytes(), "127.0.0.1:3210").is_err());
    }
}

#[test]
fn oauth_response_and_token_lifetime_limits_are_explicit() {
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let oversized = response(200, "", json!({"padding":"x".repeat(32*1024)}));
    assert!(net::Response::fixture(&oversized).is_err());
    for value in [
        json!({"access_token":"a","token_type":"Bearer","expires_in":0}),
        json!({"access_token":"a","token_type":"Bearer","expires_in":31_536_001}),
        json!({"access_token":"a","token_type":"Basic","expires_in":3600}),
        json!({"access_token":"a","token_type":"Bearer","expires_in":3600,"scope":"wrong"}),
    ] {
        let mut net = net::Network::new(test_client(&clock), &clock);
        script(&mut net, vec![response(200, "", value)]);
        assert!(
            token::grant(
                &mut net,
                "https://issuer.invalid/token",
                "",
                "registered",
                None,
                &["tools".into()],
                None,
                (end, &flag),
            )
            .is_err()
        );
    }
}

#[test]
fn authorization_code_login_saves_before_use_and_logout_supersedes_a_pending_login() {
    for superseded in [false, true] {
        let tmp = tempdir();
        let remote = remote();
        let clock = Clock::test(None);
        let (end, flag) = until(&clock);
        let store = Store::new(tmp.path(), "server", &remote).unwrap();
        let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
        let mut replies = discovery_replies();
        replies.push(response(200,"",json!({"access_token":"synthetic-login-token","refresh_token":"synthetic-login-refresh","token_type":"Bearer","expires_in":3600})));
        let sent = script(&mut oauth.net, replies);
        let mut private_ui = Vec::new();
        let result = oauth.login_with(
            "http://127.0.0.1:3210/callback",
            (end, &flag),
            &mut private_ui,
            |url, state, meta| {
                assert_eq!(state.len(), 43);
                assert!(url.contains("code_challenge_method=S256"));
                if superseded {
                    store.lock(&clock, (end, &flag))?.clear()?;
                }
                browser::callback_params(
                    &format!(
                        "/callback?{}",
                        form(&[
                            ("code", "synthetic-code"),
                            ("state", state),
                            ("iss", "https://issuer.invalid/tenant")
                        ])
                    ),
                    state,
                    meta,
                )
            },
        );
        let held = store.lock(&clock, (end, &flag)).unwrap();
        if superseded {
            assert_eq!(result.unwrap_err().name(), "OAuthLoginSuperseded");
            assert!(held.read().unwrap().unwrap().token.is_none());
            assert_eq!(sent.lock().unwrap().len(), 3);
        } else {
            result.unwrap();
            let saved = held.read().unwrap().unwrap().token.unwrap();
            assert_eq!(saved.access_token, "synthetic-login-token");
            assert_eq!(
                saved.token_endpoint.as_deref(),
                Some("https://issuer.invalid/token")
            );
            assert!(saved.login_id.is_some());
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 4);
            let body = String::from_utf8_lossy(&sent[3].3);
            assert!(body.contains("grant_type=authorization_code"));
            assert!(body.contains("code_verifier="));
            assert!(body.contains("resource=https%3A%2F%2Fresource.invalid%2Fmcp"));
        }
        assert!(
            !String::from_utf8(private_ui)
                .unwrap()
                .contains("synthetic-login-token")
        );
    }
}

#[test]
fn capability_advertisements_are_not_a_prerequisite_for_code_and_s256() {
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let mut replies = discovery_replies();
    let mut meta = metadata();
    for field in [
        "code_challenge_methods_supported",
        "response_types_supported",
        "grant_types_supported",
    ] {
        meta.as_object_mut().unwrap().remove(field);
    }
    replies[2] = response(200, "", meta);
    let mut net = net::Network::new(test_client(&clock), &clock);
    script(&mut net, replies);
    let meta = discovery::discover(
        &remote,
        remote.oauth.as_ref().unwrap(),
        &mut net,
        (end, &flag),
    )
    .unwrap();
    let url = authorization(
        &remote,
        &meta,
        "registered-client",
        "http://127.0.0.1:3210/callback",
        "verifier",
        "state",
    );
    assert!(url.contains("response_type=code"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(!url.contains("client_secret"));
}

#[test]
fn cached_token_endpoint_reuses_endpoint_without_discovery() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut cached = token(&clock, false);
    cached.token_endpoint = Some("https://issuer.invalid/token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(cached), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let sent = script(
        &mut oauth.net,
        vec![response(
            200,
            "",
            json!({
                "access_token": "synthetic-refreshed",
                "refresh_token": "synthetic-next-refresh",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "tools"
            }),
        )],
    );
    let (access, identity) = oauth.token((end, &flag)).unwrap();
    assert_eq!(access, "synthetic-refreshed");
    assert_eq!(
        identity,
        Some(super::super::Identity {
            binding: store.binding.clone(),
            issuer: "https://issuer.invalid/tenant".into(),
            client_id: "registered-client".into(),
            login_id: "synthetic-login-id".into(),
        })
    );
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "POST");
    assert_eq!(sent[0].1, "https://issuer.invalid/token");
    assert!(sent[0].2.is_empty());

    let saved = store
        .lock(&clock, (end, &flag))
        .unwrap()
        .read()
        .unwrap()
        .unwrap()
        .token
        .unwrap();
    assert_eq!(
        saved.token_endpoint.as_deref(),
        Some("https://issuer.invalid/token")
    );
}

#[test]
fn cached_token_endpoint_falls_back_to_discovery_only_on_404_or_405() {
    for status in [404, 405] {
        let tmp = tempdir();
        let remote = remote();
        let clock = Clock::test(None);
        let (end, flag) = until(&clock);
        let store = Store::new(tmp.path(), "server", &remote).unwrap();
        let mut stale = token(&clock, false);
        stale.token_endpoint = Some("https://issuer.invalid/old-token".into());
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .put(Some(stale), None)
            .unwrap();

        let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
        let mut replies = vec![response(status, "", json!({}))];
        replies.extend(discovery_replies());
        replies.push(response(
            200,
            "",
            json!({
                "access_token": "synthetic-recovered",
                "refresh_token": "synthetic-recovered-refresh",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "tools"
            }),
        ));
        let sent = script(&mut oauth.net, replies);
        assert_eq!(oauth.token((end, &flag)).unwrap().0, "synthetic-recovered");

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[0].0, "POST");
        assert_eq!(sent[0].1, "https://issuer.invalid/old-token");
        assert_eq!(sent[4].0, "POST");
        assert_eq!(sent[4].1, "https://issuer.invalid/token");

        let saved = store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .unwrap();
        assert_eq!(
            saved.token_endpoint.as_deref(),
            Some("https://issuer.invalid/token")
        );
    }

    // Non-404/405 errors (e.g. 400 invalid_grant) must not re-discover or retry.
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut cached = token(&clock, false);
    cached.token_endpoint = Some("https://issuer.invalid/token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(cached), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let sent = script(
        &mut oauth.net,
        vec![response(400, "", json!({"error": "invalid_grant"}))],
    );
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert!(
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .is_none()
    );
}

#[test]
fn token_endpoint_validation_rejects_insecure_or_malformed_urls() {
    let clock = Clock::test(None);
    let oversized = format!("https://issuer.invalid/{}", "a".repeat(4096));
    for invalid in [
        "http://issuer.invalid/token",
        "https://issuer.invalid/token?query=1",
        "not-a-url",
        oversized.as_str(),
    ] {
        let mut t = token(&clock, true);
        t.token_endpoint = Some(invalid.into());
        assert!(t.validate().is_err());
    }
    let mut t = token(&clock, true);
    t.token_endpoint = Some("https://issuer.invalid/token".into());
    assert!(t.validate().is_ok());
}

#[test]
fn cached_token_endpoint_network_error_does_not_rediscover_and_keeps_tombstone() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut cached = token(&clock, false);
    cached.token_endpoint = Some("https://issuer.invalid/token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(cached), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    // Malformed HTTP fixture triggers a transport/parse error before any status check.
    let sent = script(&mut oauth.net, vec![b"not-http".to_vec()]);
    assert!(oauth.token((end, &flag)).is_err());
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert!(
        store
            .lock(&clock, (end, &flag))
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .token
            .is_none()
    );
}

#[test]
fn cached_token_endpoint_404_same_endpoint_or_double_404_fails_without_loop() {
    // Same endpoint returned by discovery -> LoginRequired without a duplicate POST.
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut cached = token(&clock, false);
    cached.token_endpoint = Some("https://issuer.invalid/token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(cached), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = vec![response(404, "", json!({}))];
    replies.extend(discovery_replies());
    let sent = script(&mut oauth.net, replies);
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    assert_eq!(sent.lock().unwrap().len(), 4);

    // Different endpoint returned by discovery also returns 405 -> LoginRequired, no loop.
    let tmp = tempdir();
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut stale = token(&clock, false);
    stale.token_endpoint = Some("https://issuer.invalid/old-token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(stale), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = vec![response(404, "", json!({}))];
    replies.extend(discovery_replies());
    replies.push(response(405, "", json!({})));
    let sent = script(&mut oauth.net, replies);
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "LoginRequired"
    );
    assert_eq!(sent.lock().unwrap().len(), 5);
}

#[test]
fn cached_token_endpoint_404_transient_discovery_failure_restores_unconsumed_refresh() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let mut stale = token(&clock, false);
    stale.token_endpoint = Some("https://issuer.invalid/old-token".into());
    store
        .lock(&clock, (end, &flag))
        .unwrap()
        .put(Some(stale), None)
        .unwrap();

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let sent = script(
        &mut oauth.net,
        vec![response(404, "", json!({})), response(500, "", json!({}))],
    );
    assert_eq!(
        oauth.token((end, &flag)).unwrap_err().name(),
        "OAuthDiscoveryFailed"
    );
    assert_eq!(sent.lock().unwrap().len(), 2);

    let restored = store
        .lock(&clock, (end, &flag))
        .unwrap()
        .read()
        .unwrap()
        .unwrap()
        .token
        .expect("refresh token restored when 404 + discovery failed");
    assert_eq!(restored.refresh_token.as_deref(), Some("synthetic-refresh"));
    assert_eq!(restored.token_endpoint, None);
}

#[test]
fn legacy_token_without_endpoint_or_login_id_deserializes_and_caches_endpoint_on_refresh() {
    let tmp = tempdir();
    let remote = remote();
    let clock = Clock::test(None);
    let (end, flag) = until(&clock);
    let store = Store::new(tmp.path(), "server", &remote).unwrap();
    let dir = tmp.path().join("mcp/credentials");
    std::fs::create_dir_all(&dir).unwrap();
    let legacy = json!({
        "binding": store.binding,
        "generation": "legacy-gen",
        "token": {
            "access_token": "legacy-access",
            "refresh_token": "legacy-refresh",
            "expires_at_ms": clock.wall_ms() + 60_000,
            "refresh_at_ms": clock.wall_ms(),
            "scopes": ["tools"],
            "client_id": "registered-client"
        }
    });
    std::fs::write(dir.join("server.json"), legacy.to_string()).unwrap();

    let record = store
        .lock(&clock, (end, &flag))
        .unwrap()
        .read()
        .unwrap()
        .unwrap();
    let loaded = record.token.unwrap();
    assert_eq!(loaded.token_endpoint, None);
    assert_eq!(loaded.login_id, None);

    let mut oauth = OAuth::new(&remote, store.clone(), test_client(&clock), &clock);
    let mut replies = discovery_replies();
    replies.push(response(
        200,
        "",
        json!({
            "access_token": "migrated-access",
            "refresh_token": "migrated-refresh",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "tools"
        }),
    ));
    let sent = script(&mut oauth.net, replies);
    let (access, identity) = oauth.token((end, &flag)).unwrap();
    assert_eq!(access, "migrated-access");
    assert_eq!(identity, None);
    assert_eq!(sent.lock().unwrap().len(), 4);

    let saved = store
        .lock(&clock, (end, &flag))
        .unwrap()
        .read()
        .unwrap()
        .unwrap()
        .token
        .unwrap();
    assert_eq!(
        saved.token_endpoint.as_deref(),
        Some("https://issuer.invalid/token")
    );
}

fn test_client(clock: &Clock) -> Arc<Client> {
    Arc::new(Client::with_environment(None, false, &[], clock.clone()).unwrap())
}
