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
            },
            cached: None,
        },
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
