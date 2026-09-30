//! ChatGPT device authorization. Endpoints are fixed outside unit tests.
use crate::{
    auth::{self, Store},
    cancel::{self, Flag},
    error::{Error, Result},
    http::{Client, Exchange},
    json::{self, text},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

pub fn login(path: &Path, out: &mut dyn Write, flag: &Flag) -> Result<()> {
    login_at(path, out, flag, auth::ISSUER)
}

// Private seam for an owned synthetic issuer; never selected by configuration.
fn login_at(path: &Path, out: &mut dyn Write, flag: &Flag, issuer: &str) -> Result<()> {
    let store = Store::open(path, true, flag)?;
    let client = Client::new(None, false)?;
    let deadline = Instant::now() + Duration::from_secs(900);
    let (code, verifier, redirect) = device(&client, out, flag, deadline, issuer)?;
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("grant_type", "authorization_code"),
            ("client_id", auth::CLIENT_ID),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
        ])
        .finish();
    let bytes = auth::post(
        &client,
        &format!("{issuer}/oauth/token"),
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        flag,
        &mut Exchange::default(),
    )?;
    let record = auth::from_tokens(&bytes, None)?;
    if !record.usable()? {
        return Err(Error::new("InvalidCredential"));
    }
    store
        .save(&record)
        .map_err(|_| Error::new("AuthSaveUncertain"))?;
    writeln!(
        out,
        "Login saved in the explicitly selected private auth directory."
    )?;
    out.flush()?;
    Ok(())
}
fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}
fn tick(flag: &Flag, deadline: Instant) -> Result<()> {
    cancel::check(flag)?;
    if Instant::now() >= deadline {
        return Err(Error::new("LoginTimeout"));
    }
    Ok(())
}
fn device(
    client: &Client,
    out: &mut dyn Write,
    flag: &Flag,
    deadline: Instant,
    issuer: &str,
) -> Result<(String, String, String)> {
    let body = json::encode(&json!({"client_id":auth::CLIENT_ID}), auth::RECORD_LIMIT)?;
    let reply = auth::post(
        client,
        &format!("{issuer}/api/accounts/deviceauth/usercode"),
        &body,
        "application/json",
        flag,
        &mut Exchange::default(),
    )?;
    let value = json::value(&reply)?;
    let device_id = text(&value, "device_auth_id")?;
    auth::token(device_id)?;
    if value.get("user_code").is_some() && value.get("usercode").is_some() {
        return Err(Error::new("InvalidAuthResponse"));
    }
    let user_code = if value.get("user_code").is_some() {
        text(&value, "user_code")?
    } else {
        text(&value, "usercode")?
    };
    if user_code.is_empty()
        || user_code.len() > 32
        || !user_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::new("InvalidAuthResponse"));
    }
    let interval = match value.get("interval") {
        None => 5,
        Some(v) => v
            .as_str()
            .ok_or(Error::new("InvalidAuthResponse"))?
            .parse::<u64>()
            .map_err(|_| Error::new("InvalidAuthResponse"))?,
    };
    if interval > 60 {
        return Err(Error::new("InvalidAuthResponse"));
    }
    writeln!(
        out,
        "Open {}/codex/device and enter {user_code}\nApprove only your own login. This code expires in 15 minutes.",
        issuer
    )?;
    out.flush()?;
    let body = json::encode(
        &json!({"device_auth_id":device_id,"user_code":user_code}),
        auth::RECORD_LIMIT,
    )?;
    loop {
        tick(flag, deadline)?;
        let mut exchange = Exchange::default();
        match auth::post(
            client,
            &format!("{issuer}/api/accounts/deviceauth/token"),
            &body,
            "application/json",
            flag,
            &mut exchange,
        ) {
            Ok(reply) => {
                let proof = json::value(&reply)?;
                let code = text(&proof, "authorization_code")?;
                auth::token(code)?;
                let verifier = text(&proof, "code_verifier")?;
                if !(43..=128).contains(&verifier.len())
                    || !verifier
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                    || challenge(verifier) != text(&proof, "code_challenge")?
                {
                    return Err(Error::new("InvalidPkce"));
                }
                return Ok((
                    code.into(),
                    verifier.into(),
                    format!("{issuer}/deviceauth/callback"),
                ));
            }
            Err(error) if error.name() == "HttpStatus" && matches!(exchange.status, 403 | 404) => {
                cancel::sleep(
                    flag,
                    Duration::from_secs(interval.max(1))
                        .min(deadline.saturating_duration_since(Instant::now())),
                )?;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    #[test]
    fn synthetic_device_login_polls_exchanges_and_saves_without_exporting_tokens() {
        use crate::test_support::{Peer, response};
        let verifier = "v".repeat(43);
        let claims = json!({"exp":9_999_999_999u64,"https://api.openai.com/auth":{"chatgpt_account_id":"fixture"}});
        let token = format!(
            "synthetic.{}.signature",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        );
        let start =
            json!({"device_auth_id":"synthetic-device","user_code":"ABCD-EFGH","interval":"0"});
        let proof = json!({"authorization_code":"synthetic-code","code_verifier":verifier,"code_challenge":challenge(&verifier)});
        let grant = json!({"access_token":token,"refresh_token":"synthetic-refresh"});
        let peer = Peer::start(vec![
            response(&start.to_string()),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            response(&proof.to_string()),
            response(&grant.to_string()),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        login_at(
            &tmp.path().join("auth"),
            &mut out,
            &Flag::new(false),
            &peer.url,
        )
        .unwrap();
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
        assert_eq!(requests.len(), 4);
        assert!(
            requests[0]
                .head
                .starts_with("POST /api/accounts/deviceauth/usercode ")
        );
        assert!(requests[3].head.starts_with("POST /oauth/token "));
        let form: HashMap<_, _> = url::form_urlencoded::parse(&requests[3].body)
            .into_owned()
            .collect();
        assert_eq!(form["code_verifier"], verifier);
        assert_eq!(form["code"], "synthetic-code");
        assert!(tmp.path().join("auth/credentials.json").is_file());
    }
}
