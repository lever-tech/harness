//! Synthetic command output; no child process, shell startup or real vault.
use super::*;
use crate::cancel::Flag;
use std::time::Duration;

fn native(clock: &Clock, output: Vec<Result<Vec<u8>>>) -> Native {
    Native {
        static_headers: vec![("X-Tenant".into(), "synthetic-public".into())],
        source: Source::Command {
            command: Argv::try_from(vec!["must-not-run".into()]).unwrap(),
            context: Context {
                state: None,
                directory: "/must-not-exist".into(),
                environment: Vec::new(),
                ca_file: None,
                proxy_env: false,
            },
            cached: None,
        },
        oauth_server: None,
        clock: clock.clone(),
        printed: Some(output.into()),
    }
}
#[test]
fn credential_command_is_cached_until_refused_then_runs_again() {
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let until = (clock.now() + Duration::from_secs(1), &flag);
    let mut credential = native(
        &clock,
        vec![
            Ok(b"  synthetic-one\n".to_vec()),
            Ok(b"synthetic-two\r\n".to_vec()),
        ],
    );
    assert_eq!(
        credential.headers(until).unwrap()[1].1,
        "Bearer synthetic-one"
    );
    assert_eq!(
        credential.headers(until).unwrap()[1].1,
        "Bearer synthetic-one"
    );
    assert_eq!(credential.printed.as_ref().unwrap().len(), 1);
    credential.refused("Bearer realm=synthetic");
    assert_eq!(
        credential.headers(until).unwrap()[1].1,
        "Bearer synthetic-two"
    );
    assert!(credential.printed.as_ref().unwrap().is_empty());
}
#[test]
fn exit_five_is_login_required_and_all_failure_details_are_suppressed() {
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let until = (clock.now() + Duration::from_secs(1), &flag);
    let error = Error::new("McpCredentialCommandFailed")
        .with(Fact::Detail("exit", "5".into()))
        .with(Fact::Reason("synthetic-secret-output".into()));
    let mut credential = native(&clock, vec![Err(error)]);
    assert_eq!(
        credential.headers(until),
        Err(Failure::Failed("sign in".into()))
    );
    let mut credential = native(
        &clock,
        vec![Err(Error::new("McpCredentialCommandFailed")
            .with(Fact::Reason("synthetic-secret-output".into())))],
    );
    assert_eq!(
        credential.headers(until),
        Err(Failure::Failed("MCP credentials unavailable".into()))
    );
}
#[test]
fn credentials_are_bounded_cancelled_and_never_read_early() {
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let mut credential = native(&clock, Vec::new());
    assert_eq!(
        credential.headers((clock.now(), &flag)),
        Err(Failure::Timeout)
    );
    let flag = Flag::new(true);
    assert_eq!(
        credential.headers((clock.now() + Duration::from_secs(1), &flag)),
        Err(Failure::Cancelled)
    );
    assert!(token_output(Ok(vec![b'x'; 8195])).is_err());
    assert!(access_token(&"x".repeat(8192)).is_ok());
    for invalid in ["", "=", "has spaces", "bad\nline", "quote\"", "back\\slash"] {
        assert!(access_token(invalid).is_err());
    }
    for valid in ["abc._~+/123-==", "a"] {
        assert!(access_token(valid).is_ok());
    }
}

#[test]
fn oauth_login_required_names_lh_mcp_login_command() {
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let until = (clock.now() + Duration::from_secs(1), &flag);
    let state = lh_testkit::tempdir();
    let remote = RemoteMcp {
        url: "https://resource.invalid/mcp".into(),
        allow_http: false,
        headers: std::collections::BTreeMap::new(),
        dialect: None,
        credential_command: None,
        oauth: Some(lh_config::layer::McpOAuth {
            issuer: "https://issuer.invalid".into(),
            client_id: Some("registered".into()),
            scopes: vec![],
            callback_port: 0,
        }),
    };
    let context = Context {
        state: Some(state.path().into()),
        directory: state.path().into(),
        environment: Vec::new(),
        ca_file: None,
        proxy_env: false,
    };
    let client = context.client(&clock).unwrap();
    let mut credential = make(&remote, Some(&context), "slack", client, &clock).unwrap();
    assert_eq!(
        credential.headers(until),
        Err(Failure::Failed("sign in: run `lh mcp login slack`".into()))
    );
}

#[test]
fn mcp_login_uses_profile_ca_file_before_opening_callback() {
    let dir = lh_testkit::tempdir();
    let config_path = dir.path().join("config.json");
    let bad_ca = dir.path().join("missing-ca.pem");
    let mut profile = lh_testkit::profile("m", "https://provider.invalid/v1");
    profile["model"]["provider"]["ca_file"] = serde_json::json!(bad_ca.to_str().unwrap());
    profile["mcp"] = serde_json::json!(["servers/slack"]);
    lh_testkit::write(
        &config_path,
        serde_json::json!({
            "default": "fixture",
            "servers": {
                "slack": {
                    "url": "https://resource.invalid/mcp",
                    "oauth": {"issuer": "https://issuer.invalid", "client_id": "registered"}
                }
            },
            "profiles": {"fixture": profile},
        }),
    );
    let mut cfg = crate::config::Config::load(&config_path, None, None).unwrap();
    cfg.variables = std::sync::Arc::new(crate::executor::Variables::new(vec![(
        "XDG_STATE_HOME".into(),
        dir.path().as_os_str().to_os_string(),
    )]));
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let until = (clock.now() + Duration::from_secs(5), &flag);
    let error = crate::mcp::login(&cfg, "slack", &clock, until, &mut std::io::sink())
        .expect_err("missing ca_file must fail mcp::login");
    assert_ne!(error.name(), "OAuthCallbackUnavailable");
}
