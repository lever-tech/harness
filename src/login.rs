//! Browser PKCE and device authorization. Endpoints are fixed outside unit tests.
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
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

#[derive(Clone, Copy)]
pub enum Method {
    Browser,
    Device,
}
impl Method {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "browser" => Ok(Self::Browser),
            "device" => Ok(Self::Device),
            _ => Err(Error::new("InvalidLoginMethod")),
        }
    }
}
pub fn login(path: &Path, out: &mut dyn Write, flag: &Flag, method: Method) -> Result<()> {
    login_at(path, out, flag, method, auth::ISSUER)
}

// Private seam for an owned synthetic issuer; never selected by configuration.
fn login_at(
    path: &Path,
    out: &mut dyn Write,
    flag: &Flag,
    method: Method,
    issuer: &str,
) -> Result<()> {
    let store = Store::open(path, true, flag)?;
    let client = Client::new(None, false)?;
    let deadline = Instant::now() + Duration::from_secs(900);
    let (code, verifier, redirect) = match method {
        Method::Browser => browser(out, flag, deadline, issuer)?,
        Method::Device => device(&client, out, flag, deadline, issuer)?,
    };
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
fn browser(
    out: &mut dyn Write,
    flag: &Flag,
    deadline: Instant,
    issuer: &str,
) -> Result<(String, String, String)> {
    let listener = match TcpListener::bind(("127.0.0.1", 1455)) {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(("127.0.0.1", 1457))?
        }
        Err(e) => return Err(e.into()),
    };
    listener.set_nonblocking(true)?;
    let host = format!("localhost:{}", listener.local_addr()?.port());
    let redirect = format!("http://{host}/auth/callback");
    let state = auth::random()?;
    let verifier = auth::random()?;
    let mut authorize = url::Url::parse(&format!("{issuer}/oauth/authorize"))
        .map_err(|_| Error::new("InvalidIssuer"))?;
    authorize.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", auth::CLIENT_ID),
        ("redirect_uri", &redirect),
        ("scope", "openid profile email offline_access"),
        ("code_challenge", &challenge(&verifier)),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("state", &state),
        ("originator", "harness"),
    ]);
    writeln!(
        out,
        "Open this private URL in a browser on this machine (15-minute limit):\n{authorize}\nApprove only your own login. No browser is launched."
    )?;
    out.flush()?;
    let code = await_callback(&listener, &host, &state, flag, deadline)?;
    Ok((code, verifier, redirect))
}
fn tick(flag: &Flag, deadline: Instant) -> Result<()> {
    cancel::check(flag)?;
    if Instant::now() >= deadline {
        return Err(Error::new("LoginTimeout"));
    }
    Ok(())
}
fn await_callback(
    listener: &TcpListener,
    host: &str,
    state: &str,
    flag: &Flag,
    deadline: Instant,
) -> Result<String> {
    let mut requests = 0;
    loop {
        tick(flag, deadline)?;
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                cancel::sleep(flag, Duration::from_millis(5))?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        requests += 1;
        if requests > 32 {
            return Err(Error::new("CallbackLimit"));
        }
        stream.set_nonblocking(true)?;
        let code = read_callback(&mut stream, host, state, flag, deadline);
        let (status, body) = if code.is_ok() {
            (
                "200 OK",
                "Authorization received. Check the terminal for the saved-login result.\n",
            )
        } else {
            (
                "400 Bad Request",
                "Login rejected. Return to the terminal.\n",
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut bytes = response.as_bytes();
        while !bytes.is_empty() {
            tick(flag, deadline)?;
            match stream.write(bytes) {
                Ok(0) => return Err(Error::new("CallbackWriteFailed")),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    cancel::sleep(flag, Duration::from_millis(5))?
                }
                Err(e) => return Err(e.into()),
            }
        }
        match code {
            Ok(Some(code)) => return Ok(code),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }
}
fn read_callback(
    stream: &mut TcpStream,
    host: &str,
    state: &str,
    flag: &Flag,
    deadline: Instant,
) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        tick(flag, deadline)?;
        match stream.read(&mut buffer) {
            Ok(0) => return Err(Error::new("InvalidCallback")),
            Ok(n) => {
                if bytes.len() + n > 8192 {
                    return Err(Error::new("CallbackLimit"));
                }
                bytes.extend_from_slice(&buffer[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                cancel::sleep(flag, Duration::from_millis(5))?;
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        if let httparse::Status::Complete(used) = request
            .parse(&bytes)
            .map_err(|_| Error::new("InvalidCallback"))?
        {
            if used != bytes.len() || request.method != Some("GET") {
                return Err(Error::new("InvalidCallback"));
            }
            let mut hosts = 0;
            for header in request.headers.iter() {
                if header.name.eq_ignore_ascii_case("host") {
                    hosts += 1;
                    if header.value != host.as_bytes() {
                        return Err(Error::new("InvalidCallback"));
                    }
                }
                if header.name.eq_ignore_ascii_case("transfer-encoding")
                    || (header.name.eq_ignore_ascii_case("content-length") && header.value != b"0")
                {
                    return Err(Error::new("InvalidCallback"));
                }
            }
            if hosts != 1 {
                return Err(Error::new("InvalidCallback"));
            }
            let target = request.path.ok_or(Error::new("InvalidCallback"))?;
            return target
                .strip_prefix("/auth/callback?")
                .map(|query| callback_code(query, state))
                .transpose();
        }
    }
}
fn callback_code(query: &str, state: &str) -> Result<String> {
    if query.len() > 8192 || query.contains('#') {
        return Err(Error::new("InvalidCallback"));
    }
    let bytes = query.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return Err(Error::new("InvalidCallback"));
        }
    }
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(bytes) {
        if !value.bytes().all(|b| (32..127).contains(&b) && b != b'#')
            || params
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(Error::new("InvalidCallback"));
        }
    }
    let received = params.get("state").ok_or(Error::new("InvalidAuthState"))?;
    if !bool::from(received.as_bytes().ct_eq(state.as_bytes())) {
        return Err(Error::new("InvalidAuthState"));
    }
    if params.contains_key("error") {
        return Err(Error::new("AuthApprovalDenied"));
    }
    let code = params.remove("code").ok_or(Error::new("InvalidCallback"))?;
    auth::token(&code)?;
    Ok(code)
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
    #[test]
    fn callback_state_duplicates_and_escapes() {
        assert_eq!(
            callback_code("state=expected&code=a%2Bb", "expected").unwrap(),
            "a+b"
        );
        for query in [
            "state=bad&code=a",
            "state=expected&code=a&%63ode=b",
            "state=expected&error=denied",
            "state=expected&code=%",
            "state=expected&code=%00",
            "code=a",
        ] {
            assert!(callback_code(query, "expected").is_err());
        }
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
    #[test]
    fn idle_callback_cancels_and_times_out() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            await_callback(
                &listener,
                "unused",
                "state",
                &Flag::new(true),
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap_err()
            .name(),
            "Canceled"
        );
        assert_eq!(
            await_callback(
                &listener,
                "unused",
                "state",
                &Flag::new(false),
                Instant::now() + Duration::from_millis(10)
            )
            .unwrap_err()
            .name(),
            "LoginTimeout"
        );
    }

    #[test]
    fn callback_http_checks_host_method_body_and_redaction() {
        for (request, accepted) in [
            (
                "GET /auth/callback?state=expected&code=synthetic-secret HTTP/1.1\r\nHost: localhost:1455\r\n\r\n",
                true,
            ),
            (
                "GET /auth/callback?state=expected&code=synthetic-secret HTTP/1.1\r\nHost: wrong\r\n\r\n",
                false,
            ),
            (
                "GET /auth/callback?state=expected&code=synthetic-secret HTTP/1.1\r\nHost: localhost:1455\r\nHost: localhost:1455\r\n\r\n",
                false,
            ),
            (
                "POST /auth/callback?state=expected&code=synthetic-secret HTTP/1.1\r\nHost: localhost:1455\r\n\r\n",
                false,
            ),
            (
                "GET /auth/callback?state=expected&code=synthetic-secret HTTP/1.1\r\nHost: localhost:1455\r\nContent-Length: 1\r\n\r\nx",
                false,
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::scope(|scope| {
                let peer = scope.spawn(move || {
                    let mut stream = TcpStream::connect(address).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream.write_all(request.as_bytes()).unwrap();
                    let mut reply = String::new();
                    stream.read_to_string(&mut reply).unwrap();
                    assert!(!reply.contains("synthetic-secret"));
                });
                let result = await_callback(
                    &listener,
                    "localhost:1455",
                    "expected",
                    &Flag::new(false),
                    Instant::now() + Duration::from_secs(2),
                );
                assert_eq!(result.is_ok(), accepted);
                peer.join().unwrap();
            });
        }
    }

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
            Method::Device,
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
