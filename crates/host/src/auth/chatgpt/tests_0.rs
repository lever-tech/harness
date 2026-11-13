use super::*;
use lh_testkit::{Peer, TempDir, response};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

fn record() -> Record {
    Record {
        version: 1,
        state: State::Ready,
        access_token: "synthetic-access".into(),
        refresh_token: "synthetic-refresh".into(),
        account_id: "fixture".into(),
        expires_at: u64::MAX,
    }
}
/// A new directory and the login store path in it.
fn auth() -> (TempDir, PathBuf) {
    let tmp = lh_testkit::tempdir();
    let path = tmp.path().join("auth");
    (tmp, path)
}
fn store(path: &Path, create: bool) -> Store {
    Store::open(path, create, &Flag::new(false), &Clock::test(None)).unwrap()
}
fn client(clock: Clock) -> Client {
    Client::new(None, false, clock).unwrap()
}
fn state(path: &Path) -> State {
    load(&store(path, false)).unwrap().state
}
fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn private_atomic_store_uncertain_refresh_and_no_symlinks_or_shared_modes() {
    use std::os::unix::fs::symlink;
    let (_tmp, path) = auth();
    let store = store(&path, true);
    save(&store, &record()).unwrap();
    assert_eq!(load(&store).unwrap().account_id, "fixture");
    let uncertain = Record {
        state: State::Refreshing,
        ..record()
    };
    save(&store, &uncertain).unwrap();
    drop(store);
    let error = credential(&client(Clock::test(None)), &path, &Flag::new(false)).err();
    assert_eq!(error.unwrap().name(), "AuthRefreshUncertain");
    let store = self::store(&path, false);
    save(&store, &record()).unwrap();
    mode(&path.join("credentials.json"), 0o644);
    assert!(load(&store).is_err());
    fs::remove_file(path.join("credentials.json")).unwrap();
    symlink("lock", path.join("credentials.json")).unwrap();
    assert!(load(&store).is_err());
}

#[test]
fn a_wait_for_the_store_lock_ends_on_cancel() {
    let (_tmp, path) = auth();
    let held = store(&path, true);
    let flag = std::sync::Arc::new(Flag::new(false));
    let setter = flag.clone();
    // The cancel lands only once the opener found the lock held and
    // waits: the test clock stands still, so nothing else ends the wait.
    crate::file::store_wait::on(&path, move || {
        setter.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let waited = Store::open(&path, false, &flag, &Clock::test(None));
    assert_eq!(waited.err().unwrap().name(), "Cancelled");
    assert!(flag.load(std::sync::atomic::Ordering::Relaxed), "it waited");
    drop(held);
}

fn grant(account: &str, expires: u64, refresh: &str) -> Vec<u8> {
    let claims =
        json!({"exp":expires,"https://api.openai.com/auth":{"chatgpt_account_id":account}});
    let jwt = format!(
        "synthetic.{}.signature",
        base64::encode(&serde_json::to_vec(&claims).unwrap())
    );
    serde_json::to_vec(&json!({"access_token":jwt,"refresh_token":refresh})).unwrap()
}
/// A token reply for `account`, with a far expiry and a new refresh token.
fn granted(account: &str) -> Vec<u8> {
    response(std::str::from_utf8(&grant(account, 9_999_999_999, "new-refresh")).unwrap())
}
fn expired_store(path: &Path) {
    let record = from_tokens(&grant("fixture", 1, "old-refresh"), None).unwrap();
    save(&store(path, true), &record).unwrap();
}

#[test]
fn rotation_marks_uncertainty_before_network_and_never_retries() {
    for mode in ["success", "disconnected", "revoked", "changed-account"] {
        let (_tmp, path) = auth();
        expired_store(&path);
        let reply = match mode {
            "disconnected" => Vec::new(),
            "revoked" => {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
            "changed-account" => granted("other"),
            _ => granted("fixture"),
        };
        let peer = Peer::start(vec![reply]);
        let client = client(Clock::test(None));
        let flag = Flag::new(false);
        let result = credential_at(&client, &path, &flag, &peer.url);
        assert_eq!(result.is_ok(), mode == "success", "{mode}");
        assert_eq!(state(&path) == State::Ready, mode == "success");
        if mode != "success" {
            let again = credential_at(&client, &path, &flag, &peer.url);
            assert_eq!(again.err().unwrap().name(), "AuthRefreshUncertain");
        }
        let requests = peer.finish();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].head.starts_with("POST /oauth/token "));
        let request: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(request["refresh_token"], "old-refresh");
    }
}

#[test]
fn a_refresh_that_never_connects_can_be_tried_again() {
    let (_tmp, path) = auth();
    expired_store(&path);
    // A port nothing listens on: the request never leaves.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client = client(Clock::test(None));
    for _ in 0..2 {
        let result = credential_at(&client, &path, &Flag::new(false), &issuer);
        assert_eq!(result.err().unwrap().name(), "ConnectFailed");
    }
    assert!(state(&path) == State::Ready);
}

#[test]
fn refresh_deadline_releases_the_store_and_preserves_uncertainty() {
    use std::sync::{Arc, atomic::Ordering};
    for cancelled in [false, true] {
        let (_tmp, path) = auth();
        expired_store(&path);
        let clock = Clock::test(None);
        let timer = clock.clone();
        let flag = Arc::new(Flag::new(false));
        let setter = flag.clone();
        let peer = Peer::serve(1, move |_, stream| {
            if cancelled {
                setter.store(true, Ordering::Relaxed);
            }
            timer.advance(EXCHANGE_TIMEOUT);
            let _ = stream.write_all(&granted("fixture"));
        });
        let error = credential_at(&client(clock), &path, &flag, &peer.url)
            .err()
            .unwrap();
        let expected = if cancelled {
            "Cancelled"
        } else {
            "AuthRefreshUncertain"
        };
        assert_eq!(error.name(), expected);
        assert_eq!(peer.finish().len(), 1, "no ambiguous refresh retry");
        assert!(state(&path) == State::Refreshing);
    }
}

fn device_replies() -> [Vec<u8>; 3] {
    let verifier = "v".repeat(43);
    let start = json!({"device_auth_id":"synthetic-device","user_code":"ABCD-EFGH","interval":"0"});
    let proof = json!({"authorization_code":"synthetic-code","code_verifier":verifier,"code_challenge":challenge(&verifier)});
    let tokens = grant("fixture", 9_999_999_999, "synthetic-refresh");
    [
        response(&start.to_string()),
        response(&proof.to_string()),
        response(std::str::from_utf8(&tokens).unwrap()),
    ]
}

#[test]
fn every_login_exchange_has_a_finite_absolute_deadline() {
    for phase in 0..3 {
        let (_tmp, path) = auth();
        let clock = Clock::test(None);
        let timer = clock.clone();
        let [start, proof, tokens] = device_replies();
        // Device polling may retry a transient timeout, unlike a token
        // exchange. Only the next poll's timely proof may be accepted.
        let replies = match phase {
            1 => vec![start, proof.clone(), proof, tokens],
            _ => vec![start, proof, tokens],
        };
        let requests = if phase == 1 { 4 } else { phase + 1 };
        let peer = Peer::serve(requests, move |n, stream| {
            if n == phase {
                timer.advance(EXCHANGE_TIMEOUT);
            }
            let _ = stream.write_all(&replies[n]);
        });
        let result = login_at(
            &client(clock),
            &path,
            &mut Vec::new(),
            &Flag::new(false),
            &peer.url,
        );
        if phase == 1 {
            result.unwrap();
            assert!(path.join(FILE).is_file(), "a later timely poll may succeed");
        } else {
            assert_eq!(
                result.unwrap_err().name(),
                "RequestTimeout",
                "phase {phase}"
            );
            assert!(
                !path.join(FILE).exists(),
                "expired tokens must not be saved"
            );
        }
        assert_eq!(peer.finish().len(), requests);
    }
}

#[test]
fn login_expiry_caps_poll_and_final_exchange_success_at_the_boundary() {
    // Time passes while the code is displayed, outside an HTTP exchange.
    struct ApprovalWait(Clock, bool);
    impl Write for ApprovalWait {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if std::mem::take(&mut self.1) {
                self.0.advance(Duration::from_secs(890));
            }
            Ok(())
        }
    }
    for phase in [1, 2] {
        let (_tmp, path) = auth();
        let clock = Clock::test(None);
        let timer = clock.clone();
        let replies = device_replies();
        let peer = Peer::serve(phase + 1, move |n, stream| {
            if n == phase {
                timer.advance(Duration::from_secs(10));
            }
            let _ = stream.write_all(&replies[n]);
        });
        let mut out = ApprovalWait(clock.clone(), true);
        let error = login_at(
            &client(clock),
            &path,
            &mut out,
            &Flag::new(false),
            &peer.url,
        )
        .unwrap_err();
        assert_eq!(error.name(), "LoginTimeout", "phase {phase}");
        assert!(
            !path.join(FILE).exists(),
            "late success must not save a login"
        );
        assert_eq!(peer.finish().len(), phase + 1);
    }
}

#[test]
fn concurrent_refresh_owners_reload_the_winner() {
    let (_tmp, path) = auth();
    expired_store(&path);
    let peer = Peer::start(vec![granted("fixture")]);
    std::thread::scope(|scope| {
        let run = || {
            let client = client(Clock::test(None));
            let result = credential_at(&client, &path, &Flag::new(false), &peer.url).unwrap();
            assert_eq!(result.refresh_token, "new-refresh");
        };
        let first = scope.spawn(run);
        let second = scope.spawn(run);
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(peer.finish().len(), 1);
}

#[test]
fn refresh_marker_precedes_request_and_save_failure_stays_uncertain() {
    use std::{io::Write, net::TcpListener, time::Duration};
    let (_tmp, path) = auth();
    expired_store(&path);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    std::thread::scope(|scope| {
        let path = &path;
        let peer = scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            lh_testkit::read_request(&mut stream);
            let record: Record =
                json::parse(&fs::read(path.join("credentials.json")).unwrap()).unwrap();
            let visible = record.state == State::Refreshing;
            assert!(
                visible,
                "marker must be visible before spending refresh token"
            );
            mode(path, 0o500);
            stream.write_all(&granted("fixture")).unwrap();
        });
        let result = credential_at(&client(Clock::test(None)), path, &Flag::new(false), &issuer);
        peer.join().unwrap();
        mode(path, 0o700);
        assert_eq!(result.err().unwrap().name(), "AuthSaveUncertain");
    });
    assert!(state(&path) == State::Refreshing);
}

/// A directory that cannot take the login fails before the device flow
/// starts: the issuer here would refuse the connection.
#[test]
fn login_checks_its_directory_before_asking_for_approval() {
    let tmp = lh_testkit::tempdir();
    let client = client(Clock::test(None));
    let login = |path: &Path| {
        let mut out = Vec::new();
        let flag = Flag::new(false);
        let error = login_at(&client, path, &mut out, &flag, "http://127.0.0.1:1").unwrap_err();
        assert!(out.is_empty(), "no code was shown");
        error.name().to_owned()
    };
    let open = tmp.path().join("open");
    fs::create_dir(&open).unwrap();
    mode(&open, 0o777);
    assert_eq!(login(&open), "UnsafePermissions");
    let sealed = tmp.path().join("sealed");
    fs::create_dir(&sealed).unwrap();
    mode(&sealed, 0o500);
    assert_eq!(login(&sealed.join("auth")), "AccessDenied");
    mode(&sealed, 0o700);
    assert!(!sealed.join("auth").exists());
}

#[test]
fn synthetic_device_login_polls_exchanges_and_saves_without_exporting_tokens() {
    use std::{
        io::Write,
        sync::{atomic::Ordering, mpsc},
    };
    let verifier = "v".repeat(43);
    let claims = json!({"exp":9_999_999_999u64,"https://api.openai.com/auth":{"chatgpt_account_id":"fixture"}});
    let token = format!(
        "synthetic.{}.signature",
        base64::encode(&serde_json::to_vec(&claims).unwrap())
    );
    let start = json!({"device_auth_id":"synthetic-device","user_code":"ABCD-EFGH","interval":"0"});
    let proof = json!({"authorization_code":"synthetic-code","code_verifier":verifier,"code_challenge":challenge(&verifier)});
    let grant = json!({"access_token":token,"refresh_token":"synthetic-refresh"});
    let status = |code: &str| {
        format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
    };
    // Not yet, too soon, the issuer's trouble, and a dropped connection
    // all wait for the next poll.
    let replies = [
        response(&start.to_string()),
        status("404 Not Found"),
        status("429 Too Many Requests"),
        status("503 Service Unavailable"),
        Vec::new(),
        response(&proof.to_string()),
        response(&grant.to_string()),
    ];
    let (tmp, path) = auth();
    // A saved login: a running session's token is served while the user
    // has yet to approve the new one.
    save(&store(&path, true), &record()).unwrap();
    let (told, served) = mpsc::channel();
    let polled = path.clone();
    let peer = Peer::serve(replies.len(), move |n, stream| {
        if n == 1 {
            // Only a lock regression needs the watchdog. Completion wakes
            // it immediately; unwinding drops the sender and also wakes it.
            // The scope joins it on success, error, and panic before replying.
            let flag = Flag::new(false);
            let token = std::thread::scope(|scope| {
                let (finished, done) = mpsc::channel::<()>();
                let cancel = &flag;
                scope.spawn(move || {
                    let waited = done.recv_timeout(Duration::from_secs(2));
                    if matches!(waited, Err(mpsc::RecvTimeoutError::Timeout)) {
                        cancel.store(true, Ordering::Relaxed);
                    }
                });
                let token = credential_at(
                    &client(Clock::test(None)),
                    &polled,
                    &flag,
                    "http://127.0.0.1:1",
                );
                let _ = finished.send(());
                token
            });
            told.send(token.map(|r| r.access_token)).unwrap();
        }
        let _ = stream.write_all(&replies[n]);
    });
    let mut out = Vec::new();
    login_at(
        &client(Clock::test(None)),
        &path,
        &mut out,
        &Flag::new(false),
        &peer.url,
    )
    .unwrap();
    assert_eq!(served.recv().unwrap().unwrap(), "synthetic-access");
    let text = String::from_utf8(out).unwrap();
    for secret in [
        token.as_str(),
        verifier.as_str(),
        "synthetic-code",
        "synthetic-refresh",
    ] {
        assert!(!text.contains(secret));
    }
    let requests = peer.finish();
    assert_eq!(requests.len(), 7);
    assert!(
        requests[0]
            .head
            .starts_with("POST /api/accounts/deviceauth/usercode ")
    );
    assert!(requests[6].head.starts_with("POST /oauth/token "));
    // The values are plain characters, which form encoding leaves as is.
    let body = String::from_utf8(requests[6].body.clone()).unwrap();
    let form: std::collections::HashMap<_, _> = body
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .collect();
    assert_eq!(form["code_verifier"], verifier);
    assert_eq!(form["code"], "synthetic-code");
    assert!(tmp.path().join("auth/credentials.json").is_file());
}
