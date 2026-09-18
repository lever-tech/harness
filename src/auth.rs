//! Explicitly owned credentials. Refresh ambiguity requires a new login, not a retry.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
    http::{Client, Exchange, Request},
    json::{self, text},
    output,
    private::{self, Directory},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const ISSUER: &str = "https://auth.openai.com";
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const RECORD_LIMIT: usize = 32 * 1024;
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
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
        if self.account_id.is_empty()
            || self.account_id.len() > 256
            || !self
                .account_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::new("InvalidCredential"));
        }
        Ok(())
    }
    pub fn usable(&self) -> Result<bool> {
        Ok(self.expires_at > now()?.saturating_add(60))
    }
    pub fn headers(&self, accept: &str) -> Vec<(String, String)> {
        vec![
            ("accept".into(), accept.into()),
            (
                "authorization".into(),
                format!("Bearer {}", self.access_token),
            ),
            ("chatgpt-account-id".into(), self.account_id.clone()),
            ("originator".into(), "harness".into()),
        ]
    }
}
pub fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::new("InvalidClock"))?
        .as_secs())
}
pub fn token(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 8192 || !value.bytes().all(|b| b > 32 && b < 127) {
        Err(Error::new("InvalidCredential"))
    } else {
        Ok(())
    }
}
pub fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::new("RandomFailed"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub struct Store {
    dir: Directory,
    _lock: File,
}
impl Store {
    pub fn open(path: &Path, create: bool, flag: &Flag) -> Result<Self> {
        cancel::check(flag)?;
        if create {
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let dir = Directory::open(path)?;
        let lock = if create {
            match dir.file("lock", true, true) {
                Ok(file) => file,
                Err(e) if e.name() == "PathAlreadyExists" => dir.file("lock", false, true)?,
                Err(e) => return Err(e),
            }
        } else {
            dir.file("lock", false, true)?
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !private::lock(&lock, true)? {
            if Instant::now() >= deadline {
                return Err(Error::new("AuthBusy"));
            }
            cancel::sleep(flag, Duration::from_millis(5))?;
        }
        cancel::check(flag)?;
        Ok(Self { dir, _lock: lock })
    }
    fn load(&self) -> Result<Record> {
        let file = self
            .dir
            .file("credentials.json", false, false)
            .map_err(|e| {
                if e.name() == "FileNotFound" {
                    Error::new("LoginRequired")
                } else {
                    e
                }
            })?;
        let mut bytes = Vec::new();
        file.take((RECORD_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > RECORD_LIMIT {
            return Err(Error::new("CredentialLimit"));
        }
        let record: Record = json::parse(&bytes)?;
        record.validate()?;
        Ok(record)
    }
    pub fn save(&self, record: &Record) -> Result<()> {
        record.validate()?;
        let bytes = json::encode(record, RECORD_LIMIT - 1)?;
        let name = format!("credentials-{}.tmp", random()?);
        let mut file = self.dir.file(&name, true, true)?;
        let result: Result<()> = (|| {
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            self.dir.rename(&name, "credentials.json")?;
            self.dir.sync()
        })();
        let _ = self.dir.remove(&name);
        result
    }
}
pub fn from_tokens(bytes: &[u8], previous: Option<&Record>) -> Result<Record> {
    let tokens = json::value(bytes)?;
    let access_token = text(&tokens, "access_token")?;
    let claims = jwt(access_token)?;
    let identity = match tokens.get("id_token") {
        Some(value) => jwt(value.as_str().ok_or(Error::new("InvalidCredential"))?)?,
        None => claims.clone(),
    };
    let account_id = account(&identity)?.ok_or(Error::new("InvalidCredential"))?;
    if account(&claims)?.is_some_and(|a| a != account_id)
        || previous.is_some_and(|r| r.account_id != account_id)
    {
        return Err(Error::new("AuthAccountChanged"));
    }
    let refresh_token = match tokens.get("refresh_token") {
        Some(value) => value.as_str().ok_or(Error::new("InvalidCredential"))?,
        None => previous
            .map(|r| r.refresh_token.as_str())
            .ok_or(Error::new("InvalidCredential"))?,
    };
    let record = Record {
        version: 1,
        state: State::Ready,
        access_token: access_token.into(),
        refresh_token: refresh_token.into(),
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
    let bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| Error::new("InvalidCredential"))?;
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
pub fn post(
    client: &Client,
    url: &str,
    body: &[u8],
    content_type: &str,
    flag: &Flag,
    exchange: &mut Exchange,
) -> Result<Vec<u8>> {
    client.collect(
        url,
        Request {
            body: body.to_vec(),
            content_type,
            headers: &[("originator".into(), "harness".into())],
            response_limit: RECORD_LIMIT,
            timeout_ms: 30_000,
            ..Request::default()
        },
        flag,
        exchange,
    )
}
pub fn credential(client: &Client, path: &Path, flag: &Flag) -> Result<Record> {
    credential_at(client, path, flag, ISSUER)
}
fn credential_at(client: &Client, path: &Path, flag: &Flag, issuer: &str) -> Result<Record> {
    let store = Store::open(path, false, flag)?;
    let mut old = store.load()?;
    if old.state != State::Ready {
        return Err(Error::new("AuthRefreshUncertain"));
    }
    if old.usable()? {
        return Ok(old);
    }
    cancel::check(flag)?;
    let body = json::encode(
        &json!({"client_id":CLIENT_ID,"grant_type":"refresh_token","refresh_token":old.refresh_token}),
        RECORD_LIMIT,
    )?;
    old.state = State::Refreshing;
    store.save(&old)?;
    let mut exchange = Exchange::default();
    let bytes = post(
        client,
        &format!("{issuer}/oauth/token"),
        &body,
        "application/json",
        flag,
        &mut exchange,
    )
    .map_err(|e| {
        if e.name() == "Canceled" {
            e
        } else if matches!(exchange.status, 400 | 401 | 403) {
            Error::new("ReauthenticationRequired")
        } else {
            Error::new("AuthRefreshUncertain")
        }
    })?;
    let fresh = from_tokens(&bytes, Some(&old))?;
    if !fresh.usable()? {
        return Err(Error::new("InvalidCredential"));
    }
    store
        .save(&fresh)
        .map_err(|_| Error::new("AuthSaveUncertain"))?;
    Ok(fresh)
}
pub fn status(path: &Path, out: &mut dyn Write, flag: &Flag) -> Result<()> {
    let store = Store::open(path, false, flag)?;
    let record = store.load()?;
    output::json(
        out,
        &json!({"version":1,"type":"auth_status","state":record.state,"account_id":record.account_id,"expires_at":record.expires_at,"expired":record.expires_at<=now()?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
    #[test]
    fn private_atomic_store_and_redacted_status() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth");
        let flag = Flag::new(false);
        let store = Store::open(&path, true, &flag).unwrap();
        store.save(&record()).unwrap();
        assert_eq!(store.load().unwrap().account_id, "fixture");
        drop(store);
        let mut out = Vec::new();
        status(&path, &mut out, &flag).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("synthetic"));
        let store = Store::open(&path, false, &flag).unwrap();
        let mut uncertain = record();
        uncertain.state = State::Refreshing;
        store.save(&uncertain).unwrap();
        drop(store);
        assert_eq!(
            credential(&Client::new(None, false).unwrap(), &path, &flag)
                .err()
                .unwrap()
                .name(),
            "AuthRefreshUncertain"
        );
    }
    #[test]
    fn rejects_symlinks_and_shared_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth");
        let flag = Flag::new(false);
        let store = Store::open(&path, true, &flag).unwrap();
        store.save(&record()).unwrap();
        fs::set_permissions(
            path.join("credentials.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(store.load().is_err());
        fs::remove_file(path.join("credentials.json")).unwrap();
        symlink("lock", path.join("credentials.json")).unwrap();
        assert!(store.load().is_err());
    }

    fn grant(account: &str, expires: u64, refresh: &str) -> Vec<u8> {
        let claims =
            json!({"exp":expires,"https://api.openai.com/auth":{"chatgpt_account_id":account}});
        let jwt = format!(
            "synthetic.{}.signature",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        );
        serde_json::to_vec(&json!({"access_token":jwt,"refresh_token":refresh})).unwrap()
    }

    fn expired_store(path: &Path) {
        let store = Store::open(path, true, &Flag::new(false)).unwrap();
        let record = from_tokens(&grant("fixture", 1, "old-refresh"), None).unwrap();
        store.save(&record).unwrap();
    }

    #[test]
    fn rotation_marks_uncertainty_before_network_and_never_retries() {
        use crate::test_support::{Peer, response};
        for mode in ["success", "disconnected", "revoked", "changed-account"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("auth");
            expired_store(&path);
            let reply = match mode {
                "disconnected" => Vec::new(),
                "revoked" => {
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                }
                _ => response(
                    std::str::from_utf8(&grant(
                        if mode == "changed-account" {
                            "other"
                        } else {
                            "fixture"
                        },
                        9_999_999_999,
                        "new-refresh",
                    ))
                    .unwrap(),
                ),
            };
            let peer = Peer::start(vec![reply]);
            let client = Client::new(None, false).unwrap();
            let flag = Flag::new(false);
            let result = credential_at(&client, &path, &flag, &peer.url);
            assert_eq!(result.is_ok(), mode == "success", "{mode}");
            let store = Store::open(&path, false, &flag).unwrap();
            let saved = store.load().unwrap();
            assert_eq!(saved.state == State::Ready, mode == "success");
            drop(store);
            if mode != "success" {
                assert_eq!(
                    credential_at(&client, &path, &flag, &peer.url)
                        .err()
                        .unwrap()
                        .name(),
                    "AuthRefreshUncertain"
                );
            }
            let requests = peer.finish();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].head.starts_with("POST /oauth/token "));
            let request: Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(request["refresh_token"], "old-refresh");
        }
    }

    #[test]
    fn concurrent_refresh_owners_reload_the_winner() {
        use crate::test_support::{Peer, response};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth");
        expired_store(&path);
        let peer = Peer::start(vec![response(
            std::str::from_utf8(&grant("fixture", 9_999_999_999, "new-refresh")).unwrap(),
        )]);
        std::thread::scope(|scope| {
            let run = || {
                let client = Client::new(None, false).unwrap();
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
        use std::{net::TcpListener, os::unix::fs::PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth");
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
                crate::test_support::read_request(&mut stream);
                let record: Record =
                    json::parse(&fs::read(path.join("credentials.json")).unwrap()).unwrap();
                assert!(
                    record.state == State::Refreshing,
                    "marker must be visible before spending refresh token"
                );
                fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
                let response = crate::test_support::response(
                    std::str::from_utf8(&grant("fixture", 9_999_999_999, "new-refresh")).unwrap(),
                );
                stream.write_all(&response).unwrap();
            });
            let client = Client::new(None, false).unwrap();
            let result = credential_at(&client, path, &Flag::new(false), &issuer);
            peer.join().unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(result.err().unwrap().name(), "AuthSaveUncertain");
        });
        let store = Store::open(&path, false, &Flag::new(false)).unwrap();
        assert!(store.load().unwrap().state == State::Refreshing);
    }
}
