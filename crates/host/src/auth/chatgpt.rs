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
        let now = clock.wall().millis() / 1000;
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
/// Whether a login was saved in `path`; whether it still holds is not asked.
pub fn saved(path: &Path) -> bool {
    path.join(FILE).is_file()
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
    include!("chatgpt/tests_0.rs");
}
