//! Loopback authorization-code receiver, bound to state, issuer and redirect.
use super::*;
use crate::clock::Wake;
use lh_core::{
    error::{Error, Result},
    url::Url,
};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::AsRawFd,
};
const CALLBACK_LIMIT: usize = 16 * 1024;

fn decode(text: &str) -> Result<String> {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hi = bytes.next().and_then(|b| (b as char).to_digit(16));
                let lo = bytes.next().and_then(|b| (b as char).to_digit(16));
                out.push(
                    (hi.zip(lo)
                        .map(|(h, l)| h * 16 + l)
                        .ok_or(Error::new("OAuthCallbackInvalid"))?) as u8,
                );
            }
            b => out.push(b),
        }
    }
    String::from_utf8(out).map_err(|_| Error::new("OAuthCallbackInvalid"))
}
pub(super) fn callback_params(
    target: &str,
    state: &str,
    meta: &discovery::Metadata,
) -> Result<String> {
    let query = target
        .strip_prefix("/callback?")
        .ok_or(Error::new("OAuthCallbackInvalid"))?;
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        let (k, v) = pair
            .split_once('=')
            .ok_or(Error::new("OAuthCallbackInvalid"))?;
        if params.insert(decode(k)?, decode(v)?).is_some() {
            return Err(Error::new("OAuthCallbackInvalid"));
        }
    }
    if params.get("state").map(String::as_str) != Some(state)
        || params
            .get("iss")
            .is_some_and(|issuer| issuer != &meta.issuer)
        || meta.authorization_response_iss_parameter_supported && !params.contains_key("iss")
    {
        return Err(Error::new("OAuthCallbackInvalid"));
    }
    if params.contains_key("error") {
        return Err(Error::new("Denied"));
    }
    let code = params
        .remove("code")
        .filter(|c| !c.is_empty() && c.len() <= 8192 && !c.chars().any(char::is_control))
        .ok_or(Error::new("OAuthCallbackInvalid"))?;
    Ok(code)
}
fn wait(fd: i32, wake: &Wake, clock: &Clock, until: Until<'_>) -> Result<()> {
    check(clock, until)?;
    clock.wait_on(
        wake,
        &[fd, until.1.wake_fd()?],
        Some(clock.moment_at(until.0)),
    );
    check(clock, until)
}
pub(super) fn callback(
    listener: &TcpListener,
    redirect: &str,
    state: &str,
    meta: &discovery::Metadata,
    clock: &Clock,
    until: Until<'_>,
) -> Result<String> {
    let host = Url::parse(redirect)?.authority();
    let wake = Wake::new()?;
    for _ in 0..8 {
        let mut stream = loop {
            wait(listener.as_raw_fd(), &wake, clock, until)?;
            match listener.accept() {
                Ok((stream, peer)) if peer.ip().is_loopback() => break stream,
                Ok(_) => return Err(Error::new("OAuthCallbackInvalid")),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => return Err(Error::new("OAuthCallbackInvalid")),
            }
        };
        stream.set_nonblocking(true)?;
        let request_until = (until.0.min(clock.now() + Duration::from_secs(10)), until.1);
        let head = callback_head(&mut stream, &wake, clock, request_until)?;
        let target = callback_target(&head, &host)?;
        if target == "/favicon.ico" {
            let _ = stream
                .write(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            continue;
        }
        let code = callback_params(target, state, meta);
        let reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 37\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to lh to see the login result.\n";
        // Best-effort fixed response; no reflection and no credential bytes.
        let _ = stream.write(reply);
        return code;
    }
    Err(Error::new("OAuthCallbackLimit"))
}
fn callback_head(
    stream: &mut TcpStream,
    wake: &Wake,
    clock: &Clock,
    until: Until<'_>,
) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    loop {
        wait(stream.as_raw_fd(), wake, clock, until)?;
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            _ => return Err(Error::new("OAuthCallbackInvalid")),
        }
        if head.len() > CALLBACK_LIMIT {
            return Err(Error::new("OAuthCallbackLimit"));
        }
        if head.ends_with(b"\r\n\r\n") {
            return Ok(head);
        }
    }
}

/// The same bounded HTTP validation for a local or SSH-forwarded callback.
pub(super) fn callback_target<'a>(head: &'a [u8], host: &str) -> Result<&'a str> {
    if head.len() > CALLBACK_LIMIT {
        return Err(Error::new("OAuthCallbackLimit"));
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    if request.parse(head) != Ok(httparse::Status::Complete(head.len()))
        || request.method != Some("GET")
        || request.version != Some(1)
        || request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("host"))
            .count()
            != 1
        || !request
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("host") && h.value == host.as_bytes())
        || request.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("transfer-encoding")
                || h.name.eq_ignore_ascii_case("content-length") && h.value != b"0"
        })
    {
        return Err(Error::new("OAuthCallbackInvalid"));
    }
    request.path.ok_or(Error::new("OAuthCallbackInvalid"))
}
