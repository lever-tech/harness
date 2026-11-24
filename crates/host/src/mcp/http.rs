//! One bounded HTTP exchange per send. No redirects, retries or stream resume.
use super::*;
use crate::http::{Client, Headers as _, Request};
use lh_config::layer::{McpDialect, RemoteMcp, mcp_headers, mcp_url};
use lh_core::error::Error;
use lh_wire::sse::Events;
use std::collections::VecDeque;

/// Bounded retired tokens/sessions still guarded after rotation (total secrets <= 65).
const RETIRED_LIMIT: usize = 16;

pub(super) struct Http {
    client: Arc<Client>,
    url: String,
    oauth_server: Option<String>,
    dialect: McpDialect,
    version: String,
    session: Option<String>,
    credentials: Box<dyn Credentials>,
    pinned: Option<Vec<(String, String)>>,
    identity: Option<Identity>,
    retired: VecDeque<String>,
    routing: BTreeMap<String, Result<Vec<routing::Annotation>, Failure>>,
    incoming: VecDeque<Vec<u8>>,
    routing_bytes: usize,
    #[cfg(test)]
    transcript: Option<Transcript>,
    closed: bool,
}

struct Reply {
    status: u16,
    media: Option<String>,
    challenges: Vec<String>,
    session: Option<String>,
}

impl Http {
    pub(super) fn new(
        remote: &RemoteMcp,
        name: &str,
        dialect: McpDialect,
        client: Arc<Client>,
    ) -> Result<Self, Failure> {
        mcp_url(&remote.url, remote.allow_http).map_err(|_| protocol("invalid destination"))?;
        mcp_headers(&remote.headers).map_err(|_| protocol("invalid static headers"))?;
        let credentials = credentials::Static(
            remote
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        Ok(Self {
            client,
            url: remote.url.clone(),
            oauth_server: remote.oauth.as_ref().map(|_| name.into()),
            dialect,
            version: match dialect {
                McpDialect::Current => dialect::CURRENT,
                McpDialect::Legacy => VERSIONS[0],
            }
            .into(),
            session: None,
            credentials: Box::new(credentials),
            pinned: None,
            identity: None,
            retired: VecDeque::new(),
            routing: BTreeMap::new(),
            incoming: VecDeque::new(),
            routing_bytes: 0,
            #[cfg(test)]
            transcript: None,
            closed: false,
        })
    }

    pub(super) fn credentials(&mut self, credentials: Box<dyn Credentials>) {
        self.credentials = credentials;
    }

    fn prepare(
        &mut self,
        bytes: &[u8],
        until: Until<'_>,
    ) -> Result<Option<(Value, Headers)>, Failure> {
        if let Some(stop) = stopped(self.client.clock(), until) {
            return Err(stop);
        }
        if self.closed {
            return Err(protocol("transport closed"));
        }
        if bytes.len() > OUTPUT_LIMIT {
            return Err(protocol("request limit"));
        }
        let mut message: Value =
            serde_json::from_slice(bytes).map_err(|_| protocol("invalid request"))?;
        let method = message["method"].as_str().unwrap_or("").to_owned();
        if method.starts_with("tasks/") || message["params"].get("task").is_some() {
            return Err(protocol("tasks and input workflows unsupported"));
        }
        if self.dialect == McpDialect::Current && message.get("method").is_some() {
            if message.get("params").is_none() {
                message["params"] = json!({});
            }
            dialect::metadata(&mut message["params"]);
        }
        let (creds, reinitialized) = self.acquire_credentials(&method, until)?;
        if reinitialized && method == "notifications/initialized" {
            return Ok(None);
        }
        let headers = self.request_headers(&message, &method, creds)?;
        if let Some(stop) = stopped(self.client.clock(), until) {
            return Err(stop);
        }
        Ok(Some((message, headers)))
    }

    fn retire(&mut self, secret: String) {
        if secret.is_empty() || self.retired.iter().any(|held| held == &secret) {
            return;
        }
        if self.retired.len() == RETIRED_LIMIT {
            self.retired.pop_front();
        }
        self.retired.push_back(secret);
    }

    fn acquire_credentials(
        &mut self,
        method: &str,
        until: Until<'_>,
    ) -> Result<(Headers, bool), Failure> {
        let (headers, identity) = self.credentials.acquire(until)?;
        credential_headers(&headers)?;
        let Some(held) = self.pinned.as_ref() else {
            self.pinned = Some(headers.clone());
            self.identity = identity;
            return Ok((headers, false));
        };
        let (held_auth, held_rest) = split_headers(held);
        let (next_auth, next_rest) = split_headers(&headers);
        if held_rest != next_rest {
            return Err(protocol("credentials changed; start a new operation"));
        }
        if held_auth == next_auth && self.identity == identity {
            self.pinned = Some(headers.clone());
            return Ok((headers, false));
        }
        let retired_token = if held_auth != next_auth {
            let Some(old_token) = bearer_token(held_auth) else {
                return Err(protocol("credentials changed; start a new operation"));
            };
            if bearer_token(next_auth).is_none() {
                return Err(protocol("credentials changed; start a new operation"));
            }
            Some(old_token.to_owned())
        } else {
            None
        };
        let same_identity = self.identity.is_some() && self.identity == identity;
        if let Some(token) = retired_token {
            self.retire(token);
        }
        self.pinned = Some(headers.clone());
        self.identity = identity;
        if !same_identity {
            if let Some(session) = self.session.take() {
                self.retire(session);
            }
            if self.dialect == McpDialect::Legacy && method != "initialize" {
                self.reinitialize(&headers, until)?;
                return Ok((headers, true));
            }
        }
        Ok((headers, false))
    }

    fn reinitialize(
        &mut self,
        creds: &[(String, String)],
        until: Until<'_>,
    ) -> Result<(), Failure> {
        self.version = VERSIONS[0].into();
        let init = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": VERSIONS[0],
                "capabilities": {},
                "clientInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")},
            }
        });
        let headers = self.request_headers(&init, "initialize", creds.to_vec())?;
        self.dispatch(&init, &headers, until)?;
        self.incoming.pop_back();
        let ack = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });
        let headers = self.request_headers(&ack, "notifications/initialized", creds.to_vec())?;
        self.dispatch(&ack, &headers, until)?;
        Ok(())
    }

    fn request_headers(
        &self,
        message: &Value,
        method: &str,
        mut headers: Vec<(String, String)>,
    ) -> Result<Vec<(String, String)>, Failure> {
        if method == "tools/call" {
            let name = message["params"]["name"]
                .as_str()
                .ok_or_else(|| protocol("missing tool name"))?;
            let annotations = self
                .routing
                .get(name)
                .ok_or_else(|| protocol("tool needs a catalog before dispatch"))?;
            let annotations = annotations
                .as_ref()
                .map_err(|_| protocol("tool has unusable routing schema"))?;
            routing::validate(annotations, &headers)?;
            let arguments = message["params"]["arguments"]
                .as_object()
                .ok_or_else(|| protocol("invalid arguments"))?;
            headers.extend(routing::parameter_headers(annotations, arguments)?);
        }
        headers.push((
            "accept".into(),
            "application/json, text/event-stream".into(),
        ));
        // The initialize POST has not negotiated a legacy version yet.
        if method != "initialize" {
            headers.push(("mcp-protocol-version".into(), self.version.clone()));
        }
        if self.dialect == McpDialect::Current {
            headers.push(("mcp-method".into(), routing::header_value(method)));
            if let Some(name) = message["params"]["name"].as_str() {
                headers.push(("mcp-name".into(), routing::header_value(name)));
            }
        }
        if let Some(session) = &self.session {
            headers.push(("mcp-session-id".into(), session.clone()));
        }
        if headers.len() > 59 {
            return Err(protocol("request header count limit"));
        }
        if headers
            .iter()
            .map(|(k, v)| k.len() + v.len() + 4)
            .sum::<usize>()
            > 64 * 1024
        {
            return Err(protocol("request header limit"));
        }
        Ok(headers)
    }

    fn accept(
        &mut self,
        request: &Value,
        reply: Reply,
        body: &mut impl Read,
        until: Until<'_>,
    ) -> Result<(), Failure> {
        self.accepted(request, &reply)?;
        if request.get("id").is_none() {
            let mut byte = [0];
            if body
                .read(&mut byte)
                .map_err(|_| protocol("notification response failed"))?
                != 0
            {
                return Err(protocol("notification response was not empty"));
            }
            return Ok(());
        }
        if reply.status != 200 {
            return Err(protocol("empty response to request"));
        }
        match reply.media.as_deref() {
            Some("application/json") => self.read_json(request, body, until),
            Some("text/event-stream") => self.read_sse(request, body, until),
            _ => Err(protocol("expected explicit JSON or SSE media type")),
        }
    }

    fn accepted(&mut self, request: &Value, reply: &Reply) -> Result<(), Failure> {
        if reply.status == 401 {
            if reply.challenges.is_empty() {
                self.credentials.refused("");
            }
            for challenge in &reply.challenges {
                self.credentials.refused(challenge);
            }
            return Err(credentials::sign_in(self.oauth_server.as_deref()));
        }
        if matches!(reply.status, 400 | 404 | 406 | 415) {
            return Err(Failure::Incompatible(Incompatibility::Http(reply.status)));
        }
        if !matches!(reply.status, 200 | 202 | 204) {
            return Err(protocol(&format!(
                "HTTP status {}; not replayed",
                reply.status
            )));
        }
        let method = request["method"].as_str().unwrap_or("");
        if self.dialect == McpDialect::Current && reply.session.is_some() {
            return Err(protocol("session header on current dialect"));
        }
        if let Some(session) = &reply.session {
            match (&self.session, method) {
                (None, "initialize") => self.session = Some(session.clone()),
                (Some(held), _) if held == session => {}
                _ => return Err(protocol("session changed; not replayed")),
            }
        }
        Ok(())
    }

    fn read_json(
        &mut self,
        request: &Value,
        body: &mut impl Read,
        until: Until<'_>,
    ) -> Result<(), Failure> {
        let mut bytes = Vec::new();
        body.take((OUTPUT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| protocol("response interrupted; remote outcome unknown"))?;
        if bytes.len() > OUTPUT_LIMIT {
            return Err(protocol("response limit; remote outcome unknown"));
        }
        if let Some(stop) = stopped(self.client.clock(), until) {
            return Err(stop);
        }
        if !self.publish(request, bytes, until)? {
            return Err(protocol("JSON response was only a notification"));
        }
        Ok(())
    }

    fn read_sse(
        &mut self,
        request: &Value,
        body: &mut impl Read,
        until: Until<'_>,
    ) -> Result<(), Failure> {
        let mut events = Events::new(
            BufReader::new(Limited {
                body,
                left: OUTPUT_LIMIT,
            }),
            OUTPUT_LIMIT,
        );
        for _ in 0..1024 {
            let Some(event) = events
                .event()
                .map_err(|_| protocol("invalid or oversized SSE event"))?
            else {
                break;
            };
            if !event.name.is_empty() && event.name != "message" {
                return Err(protocol("unsupported SSE event"));
            }
            if event.data.is_empty() {
                continue;
            }
            if let Some(stop) = stopped(self.client.clock(), until) {
                return Err(stop);
            }
            if self.publish(request, event.data, until)? {
                return Ok(());
            }
        }
        Err(protocol(
            "SSE ended without response or passed event limit; remote outcome unknown",
        ))
    }

    fn publish(
        &mut self,
        request: &Value,
        bytes: Vec<u8>,
        until: Until<'_>,
    ) -> Result<bool, Failure> {
        let message: Value =
            serde_json::from_slice(&bytes).map_err(|_| protocol("invalid JSON response"))?;
        let secrets = self.pinned.iter().flatten().filter_map(|(name, value)| {
            if value.is_empty() {
                return None;
            }
            let value = if name.eq_ignore_ascii_case("authorization") {
                value
                    .split_once(' ')
                    .map_or(value.as_str(), |(_, token)| token.trim_start())
            } else {
                value.as_str()
            };
            if value.is_empty() {
                return None;
            }
            Some(Some(value))
        });
        let mut secrets: Vec<_> = secrets.collect();
        secrets.push(self.session.as_deref());
        secrets.extend(self.retired.iter().map(|secret| Some(secret.as_str())));
        guard::check(&bytes, &message, &secrets, self.client.clock(), until).map_err(|error| match error.name() {
            Error::CANCELLED => Failure::Cancelled,
            "RequestTimeout" => Failure::Timeout,
            _ => protocol("response withheld because it contains a credential or passed inspection limits"),
        })?;
        let object = message
            .as_object()
            .ok_or_else(|| protocol("invalid response envelope"))?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(protocol("invalid response envelope"));
        }
        if object.contains_key("method") {
            if object.contains_key("id") {
                return Err(protocol("server requests and input workflows unsupported"));
            }
            self.incoming.push_back(bytes);
            return Ok(false);
        }
        if object.get("id") != request.get("id")
            || object.contains_key("error") == object.contains_key("result")
        {
            return Err(protocol("response ID or envelope mismatch"));
        }
        if let Some(error) = object.get("error") {
            let code = error["code"]
                .as_i64()
                .ok_or_else(|| protocol("invalid RPC error"))?;
            if code == -32601 {
                return Err(Failure::Incompatible(Incompatibility::UnknownMethod));
            }
            let words = error
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|words| !words.is_empty())
                .map(|words| text::escape(text::prefix(words, 1024), &[]));
            let detail = match words {
                Some(words) => format!("RPC error {code}: {}", text::prefix(&words, 1024)),
                None => format!("RPC error {code}"),
            };
            return Err(protocol(&detail));
        }
        let result = &message["result"];
        if result
            .get("resultType")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "complete")
            || result.get("inputRequests").is_some()
            || result.get("task").is_some()
        {
            return Err(protocol("tasks and input workflows unsupported"));
        }
        if request["method"] == "initialize" {
            let version = result["protocolVersion"]
                .as_str()
                .filter(|v| VERSIONS.contains(v))
                .ok_or(Failure::Incompatible(Incompatibility::Version))?;
            self.version = version.into();
        }
        if request["method"] == "tools/list" {
            if request["params"].get("cursor").is_none() {
                self.routing.clear();
                self.routing_bytes = 0;
            }
            if let Some(tools) = result["tools"].as_array() {
                for tool in tools {
                    if self.routing.len() >= catalog::TOOL_LIMIT {
                        return Err(protocol("routing tool limit"));
                    }
                    if let Some(name) = tool["name"].as_str() {
                        let schema = &tool["inputSchema"];
                        let annotations = if catalog::size(schema) > catalog::SCHEMA_LIMIT {
                            Err(protocol("routing schema limit"))
                        } else {
                            routing::annotations(schema)
                        };
                        let bytes =
                            name.len() + annotations.as_ref().map_or(0, |a| routing::bytes(a));
                        if self.routing_bytes + bytes > catalog::CATALOG_LIMIT {
                            return Err(protocol("routing catalog limit"));
                        }
                        if self.routing.contains_key(name) {
                            return Err(protocol("duplicate tool name"));
                        }
                        self.routing_bytes += bytes;
                        self.routing.insert(name.into(), annotations);
                    }
                }
            }
        }
        self.incoming.push_back(bytes);
        Ok(true)
    }
}

impl Transport for Http {
    fn send(&mut self, bytes: &[u8], until: Until<'_>) -> Result<(), Failure> {
        let result = self.exchange(bytes, until);
        if result.is_err() {
            self.close();
        }
        result
    }

    fn receive(&mut self, until: Until<'_>) -> Result<Vec<u8>, Failure> {
        if self.closed {
            return Err(protocol("transport closed"));
        }
        if let Some(bytes) = self.incoming.pop_front() {
            return Ok(bytes);
        }
        Err(stopped(self.client.clock(), until).unwrap_or(Failure::Timeout))
    }

    fn close(&mut self) {
        self.closed = true;
        self.incoming.clear();
    }
}

impl Http {
    fn exchange(&mut self, bytes: &[u8], until: Until<'_>) -> Result<(), Failure> {
        let Some((message, headers)) = self.prepare(bytes, until)? else {
            return Ok(());
        };
        self.dispatch(&message, &headers, until)
    }

    fn dispatch(
        &mut self,
        message: &Value,
        headers: &[(String, String)],
        until: Until<'_>,
    ) -> Result<(), Failure> {
        if let Some(stop) = stopped(self.client.clock(), until) {
            return Err(stop);
        }
        let body = serde_json::to_vec(message).map_err(|_| protocol("request encoding failed"))?;
        if body.len() > OUTPUT_LIMIT {
            return Err(protocol("request limit"));
        }
        let remaining = until.0.saturating_duration_since(self.client.clock().now());
        let options = Request {
            body: &body,
            headers,
            timeout_ms: remaining.as_millis().clamp(1, u128::from(u32::MAX)) as u32,
            deadline: Some(until.0),
            response_limit: OUTPUT_LIMIT,
            ..Request::default()
        };
        #[cfg(test)]
        if self.transcript.is_some() {
            return self
                .scripted(message, headers, until)
                .map_err(|error| after_dispatch(error, message));
        }
        let client = self.client.clone();
        let unsent = client
            .connect(&self.url, options, until.1)
            .map_err(before_dispatch)?;
        let mut response = unsent
            .send()
            .map_err(|_| protocol("disconnected after dispatch; remote outcome unknown"))?;
        let reply = reply_from_headers(response.status, |name| response.headers(name))?;
        self.accept(message, reply, &mut response, until)
            .map_err(|error| after_dispatch(error, message))
    }
}

/// Normalized `content-type` media type (without parameters), rejecting
/// duplicate `content-type` headers.
pub(super) fn media_type<'a>(mut values: impl Iterator<Item = &'a [u8]>) -> Option<String> {
    let first = std::str::from_utf8(values.next()?).ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(first.split(';').next()?.trim().to_ascii_lowercase())
}

/// Private routing state for an external MCP adapter: one nonempty,
/// visible-ASCII value within the line budget. Reject even identical
/// duplicates; never include the value in an error.
fn mcp_session_id<'a>(
    mut values: impl Iterator<Item = &'a [u8]>,
) -> lh_core::error::Result<Option<String>> {
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some()
        || value.is_empty()
        || value.len() > crate::http::LINE_LIMIT
        || !value.iter().all(u8::is_ascii_graphic)
    {
        return Err(lh_core::error::Error::new("InvalidResponse"));
    }
    Ok(Some(String::from_utf8_lossy(value).into_owned()))
}

fn reply_from_headers<'a, F, I>(status: u16, headers: F) -> Result<Reply, Failure>
where
    F: Fn(&'static str) -> I,
    I: Iterator<Item = &'a [u8]>,
{
    Ok(Reply {
        status,
        media: media_type(headers("content-type")),
        challenges: super::oauth::discovery::www_authenticate(headers("www-authenticate")),
        session: if status == 401 {
            None
        } else {
            mcp_session_id(headers("mcp-session-id"))
                .map_err(|_| protocol("invalid session header"))?
        },
    })
}

fn split_headers(headers: &[(String, String)]) -> (Option<&str>, Vec<(&str, &str)>) {
    let mut auth = None;
    let mut rest = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("authorization") {
            auth = Some(value.as_str());
        } else {
            rest.push((name.as_str(), value.as_str()));
        }
    }
    rest.sort_unstable();
    (auth, rest)
}

fn bearer_token(value: Option<&str>) -> Option<&str> {
    let (scheme, token) = value?.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && credentials::access_token(token).is_ok() {
        Some(token)
    } else {
        None
    }
}

/// Static metadata may occupy 32 fields, plus the acquired bearer credential.
fn credential_headers(headers: &[(String, String)]) -> Result<(), Failure> {
    let mut fields: BTreeMap<_, _> = headers.iter().cloned().collect();
    if fields.len() != headers.len() {
        return Err(protocol("duplicate credential headers"));
    }
    let auth: Vec<_> = fields
        .keys()
        .filter(|n| n.eq_ignore_ascii_case("authorization"))
        .cloned()
        .collect();
    if auth.len() > 1 {
        return Err(protocol("duplicate credential headers"));
    }
    if let Some(name) = auth.first() {
        let value = fields.remove(name).expect("present");
        if value.len() > 8199 || !value.bytes().all(|b| (32..127).contains(&b)) {
            return Err(protocol("invalid credential headers"));
        }
    }
    mcp_headers(&fields).map_err(|_| protocol("invalid credential headers"))
}

fn before_dispatch(error: Error) -> Failure {
    match error.name() {
        Error::CANCELLED => Failure::Cancelled,
        "RequestTimeout" => Failure::Timeout,
        _ => protocol("connection failed before dispatch"),
    }
}

pub(super) fn protocol(reason: &str) -> Failure {
    Failure::Failed(format!("MCP: {reason}"))
}

/// A body budget shared across every SSE event, including comments and priming.
struct Limited<'a, R> {
    body: &'a mut R,
    left: usize,
}
impl<R: Read> Read for Limited<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let wanted = bytes.len().min(self.left.saturating_add(1));
        let count = self.body.read(&mut bytes[..wanted])?;
        if count > self.left {
            return Err(io::Error::other("MCP response limit"));
        }
        self.left -= count;
        Ok(count)
    }
}

fn after_dispatch(error: Failure, message: &Value) -> Failure {
    if message["method"] != "tools/call" {
        return error;
    }
    match error {
        Failure::Incompatible(Incompatibility::UnknownMethod) => {
            Failure::Failed(Incompatibility::UnknownMethod.message())
        }
        Failure::Failed(reason)
            if reason == "sign in"
                || reason.starts_with("sign in:")
                || reason.starts_with("MCP: RPC error ") =>
        {
            Failure::Failed(reason)
        }
        _ => protocol("call failed after dispatch; remote outcome unknown; not replayed"),
    }
}

#[cfg(test)]
use tests::Transcript;
#[cfg(test)]
#[path = "tests/http.rs"]
mod tests;
