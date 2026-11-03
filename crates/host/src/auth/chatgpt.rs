//! A ChatGPT login: device authorization, then refresh. Refresh ambiguity
//! requires a new login, not a retry. Endpoints are fixed outside unit tests.
use super::token;
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    error::PathLabel,
    file::Store,
    http::{Client, Request, Unsent},
};
use lh_core::error::{Error, Result};
use lh_core::{base64, json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

const ISSUER: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const RECORD_LIMIT: usize = 32 * 1024;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
const FILE: &str = "credentials.json";
/// Names this client to the issuer and the backend.
const ORIGINATOR: &str = "harness";
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    state: State,
    access_token: String,
    refresh_token: String,
    account_id: String,
    expires_at: u64,
}
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Ready,
    Refreshing,
}
impl Record {
    fn validate(&self) -> Result<()> {
        if self.version != 1 || self.expires_at == 0 {
            return Err(Error::new("InvalidCredential"));
        }
        token(&self.access_token)?;
        token(&self.refresh_token)?;
        if !valid_account(&self.account_id) {
            return Err(Error::new("InvalidCredential"));
        }
        Ok(())
    }
    /// Whether the token still has a minute left.
    fn usable(&self, clock: &Clock) -> Result<bool> {
        let now = clock.wall_ms() / 1000;
        if now == 0 {
            return Err(Error::new("InvalidClock"));
        }
        Ok(self.expires_at > now.saturating_add(60))
    }
}
fn valid_account(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && (id.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
/// What the ChatGPT backend wants beside the key: this client's name and,
/// when the key's claims hold one, the account.
pub fn headers(key: Option<&str>) -> Vec<(String, String)> {
    let claims = key.and_then(|key| jwt(key).ok());
    let id = (claims.as_ref()).and_then(|claims| account(claims).ok().flatten());
    let account = id.filter(|id| valid_account(id));
    let mut headers = vec![("originator".into(), ORIGINATOR.into())];
    headers.extend(account.map(|id| ("chatgpt-account-id".into(), id.into())));
    headers
}
fn load(store: &Store) -> Result<Record> {
    let bytes = store
        .read(FILE, RECORD_LIMIT)?
        .ok_or(Error::new("LoginRequired"))?;
    let record: Record = json::parse(&bytes)?;
    record.validate()?;
    Ok(record)
}
fn save(store: &Store, record: &Record) -> Result<()> {
    record.validate()?;
    store.write(FILE, &json::encode(record, RECORD_LIMIT - 1)?)
}
/// Checks a token response and saves the record it gives.
fn keep(store: &Store, bytes: &[u8], previous: Option<&Record>, clock: &Clock) -> Result<Record> {
    let record = from_tokens(bytes, previous)?;
    if !record.usable(clock)? {
        return Err(Error::new("InvalidCredential"));
    }
    save(store, &record).map_err(|_| Error::new("AuthSaveUncertain"))?;
    Ok(record)
}
/// A token response. Other fields are the issuer's business.
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    id_token: Option<String>,
    refresh_token: Option<String>,
}
fn from_tokens(bytes: &[u8], previous: Option<&Record>) -> Result<Record> {
    let grant: Grant = json::parse(bytes)?;
    let claims = jwt(&grant.access_token)?;
    let identity = match &grant.id_token {
        Some(token) => jwt(token)?,
        None => claims.clone(),
    };
    let account_id = account(&identity)?.ok_or(Error::new("InvalidCredential"))?;
    if account(&claims)?.is_some_and(|a| a != account_id)
        || previous.is_some_and(|r| r.account_id != account_id)
    {
        return Err(Error::new("AuthAccountChanged"));
    }
    let refresh_token = (grant.refresh_token)
        .or_else(|| previous.map(|r| r.refresh_token.clone()))
        .ok_or(Error::new("InvalidCredential"))?;
    let record = Record {
        version: 1,
        state: State::Ready,
        access_token: grant.access_token,
        refresh_token,
        account_id: account_id.into(),
        expires_at: claims["exp"]
            .as_u64()
            .ok_or(Error::new("InvalidCredential"))?,
    };
    record.validate()?;
    Ok(record)
}
fn jwt(raw: &str) -> Result<Value> {
    token(raw)?;
    let parts: Vec<_> = raw.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(Error::new("InvalidCredential"));
    }
    let bytes = base64::decode(parts[1]).ok_or(Error::new("InvalidCredential"))?;
    let value = json::value(&bytes)?;
    if !value.is_object() {
        return Err(Error::new("InvalidCredential"));
    }
    Ok(value)
}
fn account(claims: &Value) -> Result<Option<&str>> {
    let Some(claim) = claims.get("https://api.openai.com/auth") else {
        return Ok(None);
    };
    if !claim.is_object() {
        return Err(Error::new("InvalidCredential"));
    }
    if claim
        .get("chatgpt_account_is_fedramp")
        .is_some_and(|v| v.as_bool() != Some(false))
    {
        return Err(Error::new("UnsupportedAuthRegion"));
    }
    claim
        .get("chatgpt_account_id")
        .map(|v| v.as_str().ok_or(Error::new("InvalidCredential")))
        .transpose()
}
/// One request to the issuer, connected and not yet sent. Its absolute
/// exchange limit is also capped by the device login's remaining lifetime.
fn connect<'a>(
    client: &'a Client,
    url: &str,
    body: &[u8],
    content_type: &str,
    flag: &'a Flag,
    until: Option<Instant>,
) -> Result<Unsent<'a>> {
    let end = client.clock().now() + EXCHANGE_TIMEOUT;
    let request = Request {
        deadline: Some(until.map_or(end, |until| until.min(end))),
        body,
        content_type,
        headers: &[("originator".into(), ORIGINATOR.into())],
        response_limit: RECORD_LIMIT,
        timeout_ms: EXCHANGE_TIMEOUT.as_millis() as u32,
    };
    client.connect(url, request, flag)
}
/// Whether `error` of `credential` is fixed only by a new login: none was
/// saved, the issuer refused the refresh, a refresh may have spent the
/// token, or the saved login is unusable.
pub fn relogin(error: &Error) -> bool {
    matches!(
        error.name(),
        "LoginRequired"
            | "ReauthenticationRequired"
            | "AuthRefreshUncertain"
            | "AuthSaveUncertain"
            | "AuthAccountChanged"
            | "InvalidCredential"
    )
}
/// A fresh access token, refreshed under the store's lock when it is close
/// to expiry.
pub fn credential(client: &Client, path: &Path, flag: &Flag) -> Result<String> {
    Ok(credential_at(client, path, flag, ISSUER)?.access_token)
}
fn credential_at(client: &Client, path: &Path, flag: &Flag, issuer: &str) -> Result<Record> {
    // No store is no login yet.
    let store =
        Store::open(path, false, flag, client.clock()).map_err(|error| match error.name() {
            Error::FILE_NOT_FOUND => Error::new("LoginRequired").path(path),
            _ => error,
        })?;
    let mut old = load(&store)?;
    if old.state != State::Ready {
        return Err(Error::new("AuthRefreshUncertain"));
    }
    if old.usable(client.clock())? {
        return Ok(old);
    }
    cancel::check(flag)?;
    let body = json::encode(
        &json!({"client_id":CLIENT_ID,"grant_type":"refresh_token","refresh_token":old.refresh_token}),
        RECORD_LIMIT,
    )?;
    // A refresh token may be spent once the request leaves, so the marker
    // goes down first; a connection that fails spends nothing.
    let url = format!("{issuer}/oauth/token");
    let unsent = connect(client, &url, &body, "application/json", flag, None)?;
    old.state = State::Refreshing;
    save(&store, &old)?;
    let bytes = (unsent.send())
        .and_then(|reply| match reply.status {
            400 | 401 | 403 => Err(Error::new("ReauthenticationRequired")),
            _ => reply.body(),
        })
        .map_err(|e| match e.name() {
            Error::CANCELLED | "ReauthenticationRequired" => e,
            _ => Error::new("AuthRefreshUncertain"),
        })?;
    keep(&store, &bytes, Some(&old), client.clock())
}

pub fn login(client: &Client, path: &Path, out: &mut dyn Write, flag: &Flag) -> Result<()> {
    login_at(client, path, out, flag, ISSUER)
}

// Private seam for an owned synthetic issuer; never selected by configuration.
fn login_at(
    client: &Client,
    path: &Path,
    out: &mut dyn Write,
    flag: &Flag,
    issuer: &str,
) -> Result<()> {
    // A directory that cannot take the login fails before the user is asked
    // to approve one: unsafe permissions or no write access. The lock is
    // not taken here (M6F3).
    Store::prepare(path, true)?;
    let deadline = client.clock().now() + Duration::from_secs(900);
    let authorization = device(client, out, flag, deadline, issuer);
    // A successful answer at the boundary is not a still-valid approval.
    // This also names the overall expiry when transport reached it first.
    tick(flag, client.clock(), deadline)?;
    let (code, verifier) = authorization?;
    let redirect = format!("{issuer}/deviceauth/callback");
    let body = lh_core::url::form(&[
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect),
    ]);
    let exchanged = connect(
        client,
        &format!("{issuer}/oauth/token"),
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        flag,
        Some(deadline),
    )
    .and_then(|request| request.send()?.body());
    tick(flag, client.clock(), deadline)?;
    let bytes = exchanged?;
    // The lock is held only to save: a token for a running session never
    // waits on the user approving a login.
    let store = Store::open(path, true, flag, client.clock())?;
    tick(flag, client.clock(), deadline)?;
    keep(&store, &bytes, None, client.clock())?;
    writeln!(out, "Login saved in {}", path.display())?;
    out.flush()?;
    Ok(())
}
fn challenge(verifier: &str) -> String {
    base64::encode(&crate::file::sha256(verifier.as_bytes()))
}
fn tick(flag: &Flag, clock: &Clock, deadline: Instant) -> Result<()> {
    cancel::check(flag)?;
    if clock.now() >= deadline {
        return Err(Error::new("LoginTimeout"));
    }
    Ok(())
}
/// Shows a user code, then polls until the user approves it.
/// Returns the authorization code and its PKCE verifier.
fn device(
    client: &Client,
    out: &mut dyn Write,
    flag: &Flag,
    deadline: Instant,
    issuer: &str,
) -> Result<(String, String)> {
    let deviceauth = |path: &str, body: &[u8]| {
        let url = format!("{issuer}/api/accounts/deviceauth/{path}");
        connect(client, &url, body, "application/json", flag, Some(deadline))?.send()
    };
    let body = json::encode(&json!({"client_id":CLIENT_ID}), RECORD_LIMIT)?;
    let start: UserCode = json::parse(&deviceauth("usercode", &body)?.body()?)?;
    let interval = start.interval()?;
    writeln!(
        out,
        "Open {issuer}/codex/device and enter {}\nApprove only your own login. This code expires in 15 minutes.",
        start.user_code
    )?;
    out.flush()?;
    let body = json::encode(
        &json!({"device_auth_id":start.device_auth_id,"user_code":start.user_code}),
        RECORD_LIMIT,
    )?;
    loop {
        tick(flag, client.clock(), deadline)?;
        match deviceauth("token", &body) {
            Ok(reply) if !waits(reply.status) => {
                return json::parse::<Proof>(&reply.body()?)?.verified();
            }
            Err(error) if !transient(&error) => return Err(error),
            _ => {}
        }
        let clock = client.clock();
        let left = deadline.saturating_duration_since(clock.now());
        clock.sleep(flag, Duration::from_secs(interval.max(1)).min(left))?;
    }
}
/// A poll answer that says try again: not approved yet (403, 404), too
/// soon (429), or the issuer's own trouble (5xx).
fn waits(status: u16) -> bool {
    matches!(status, 403 | 404 | 429 | 500..=599)
}
/// A failure of the network on the way, which the next poll may not meet.
fn transient(error: &Error) -> bool {
    matches!(
        error.name(),
        "LookupFailed" | "ConnectFailed" | "TransportFailed" | "RequestTimeout"
    )
}
/// The device code response; `usercode` is an older spelling.
#[derive(Deserialize)]
struct UserCode {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    /// Seconds between polls, as text.
    interval: Option<String>,
}
impl UserCode {
    /// Checks the response and returns the poll interval in seconds.
    fn interval(&self) -> Result<u64> {
        let invalid = || Error::new("InvalidAuthResponse");
        token(&self.device_auth_id)?;
        let interval = match &self.interval {
            None => 5,
            Some(text) => text.parse().map_err(|_| invalid())?,
        };
        let code = &self.user_code;
        let code_ok = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
        if code.is_empty() || code.len() > 32 || !code.bytes().all(code_ok) || interval > 60 {
            return Err(invalid());
        }
        Ok(interval)
    }
}
/// The approved login: an authorization code and its PKCE pair.
#[derive(Deserialize)]
struct Proof {
    authorization_code: String,
    code_verifier: String,
    code_challenge: String,
}
impl Proof {
    /// The code and verifier, once the verifier matches its challenge.
    fn verified(self) -> Result<(String, String)> {
        token(&self.authorization_code)?;
        let verifier = &self.code_verifier;
        let verifier_ok = |b: u8| b.is_ascii_alphanumeric() || b"-._~".contains(&b);
        if !(43..=128).contains(&verifier.len())
            || !verifier.bytes().all(verifier_ok)
            || challenge(verifier) != self.code_challenge
        {
            return Err(Error::new("InvalidPkce"));
        }
        Ok((self.authorization_code, self.code_verifier))
    }
}

#[cfg(test)]
mod tests {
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
    /// The state of the saved login.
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
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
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
        let start =
            json!({"device_auth_id":"synthetic-device","user_code":"ABCD-EFGH","interval":"0"});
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
            let result =
                credential_at(&client(Clock::test(None)), path, &Flag::new(false), &issuer);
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
        let start =
            json!({"device_auth_id":"synthetic-device","user_code":"ABCD-EFGH","interval":"0"});
        let proof = json!({"authorization_code":"synthetic-code","code_verifier":verifier,"code_challenge":challenge(&verifier)});
        let grant = json!({"access_token":token,"refresh_token":"synthetic-refresh"});
        let status = |code: &str| {
            format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .into_bytes()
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
}
