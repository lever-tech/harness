//! Shared JSON-RPC lifecycle, synchronized per server, above the wire seam.
use super::*;

impl Servers {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            context: None,
            client: Mutex::new(None),
            running: Mutex::default(),
        }
    }

    /// Bind lazy credential and HTTP client setup to the submitting profile's host environment.
    pub fn configured(clock: Clock, config: &crate::config::Config) -> Self {
        let mut servers = Self::new(clock);
        servers.context = Some(credentials::Context::from_config(config));
        servers
    }

    /// Shared HTTP client configured with this profile's `ca_file`, `proxy_env`, and variables.
    pub fn client(&self) -> lh_core::error::Result<Arc<crate::http::Client>> {
        let mut slot = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        let client = match &self.context {
            Some(context) => context.client(&self.clock)?,
            None => Arc::new(crate::http::Client::with_environment(
                None,
                false,
                &[],
                self.clock.clone(),
            )?),
        };
        *slot = Some(client.clone());
        Ok(client)
    }

    /// Drops all idle keep-alive connections held by this server set's HTTP
    /// client, if one has been created.
    pub fn clear_pool(&self) {
        let slot = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = slot.as_ref() {
            client.clear_pool();
        }
    }

    /// Whether `name` currently holds an initialized, healthy server connection.
    pub fn is_healthy(&self, name: &str) -> bool {
        let slot = {
            let map = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(name).cloned()
        };
        let Some(slot) = slot else {
            return false;
        };
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        held.as_ref().is_some_and(|server| server.healthy)
    }

    pub fn tools<'a>(
        &self,
        name: &str,
        launch: impl Into<Target<'a>>,
        fresh: bool,
        until: Until<'_>,
    ) -> Result<Arc<Catalog>, Failure> {
        self.with(name, launch, until, |server| {
            let cached = if fresh { None } else { server.tools.clone() };
            let catalog = match cached {
                Some(catalog) => catalog,
                None => {
                    let catalog = Arc::new(server.list(until)?);
                    if !server.changed {
                        server.tools = Some(catalog.clone());
                    }
                    catalog
                }
            };
            if let Some(stop) = stopped(&self.clock, until) {
                return Err(stop);
            }
            Ok(catalog)
        })
    }

    pub(super) fn with<'a, T>(
        &self,
        name: &str,
        launch: impl Into<Target<'a>>,
        until: Until<'_>,
        run: impl FnOnce(&mut Server) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let launch = launch.into();
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        let slot = {
            let mut map = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            map.entry(name.into()).or_default().clone()
        };
        let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        if let Some(server) = held.as_mut() {
            server.read();
            if !server.healthy || server.launch != launch.settings() {
                *held = None;
            }
        }
        if held.is_none() {
            let started = match launch {
                Target::Stdio(launch) => Server::start(name, launch, until, &self.clock),
                Target::Http(remote) => self
                    .client()
                    .map_err(|_| http::protocol("HTTP setup failed"))
                    .and_then(|client| {
                        Server::remote(
                            remote,
                            name,
                            self.context.as_ref(),
                            client,
                            until,
                            &self.clock,
                        )
                    }),
            };
            match started {
                Ok(server) => *held = Some(server),
                Err(error) => {
                    let mut map = self.running.lock().unwrap_or_else(PoisonError::into_inner);
                    if Arc::strong_count(&slot) == 2
                        && map.get(name).is_some_and(|entry| Arc::ptr_eq(entry, &slot))
                    {
                        map.remove(name);
                    }
                    return Err(error);
                }
            }
        }
        run(held.as_mut().expect("started"))
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        let map = self
            .running
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let mut guards: Vec<_> = map
            .values()
            .map(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner))
            .collect();
        shutdown(
            guards.iter_mut().filter_map(|slot| slot.as_mut()),
            &self.clock,
        );
    }
}

impl Server {
    pub(super) fn new(transport: Box<dyn Transport>, launch: Settings, clock: &Clock) -> Self {
        Self {
            launch,
            transport: Some(transport),
            clock: clock.clone(),
            next: 0,
            raw_reply: None,
            tools: None,
            changed: false,
            healthy: true,
            #[cfg(test)]
            stdio: None,
        }
    }

    pub(super) fn initialize(&mut self, until: Until<'_>) -> Result<(), Failure> {
        let server = self;
        let params = json!({
            "protocolVersion": VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")},
        });
        // An answer lh cannot read whole is no start: it is stopped with
        // the rest of a partial start, and reported as the server's own
        // fault rather than as a kept output, so nothing says it still runs.
        let reply =
            server
                .request("initialize", params, until)
                .map_err(|failure| match failure {
                    Failure::Oversized(_) => Failure::Failed(format!(
                        "its answer to initialize was past the {} MiB lh keeps",
                        OUTPUT_LIMIT / (1024 * 1024)
                    )),
                    failure => failure,
                })?;
        let version = reply.get("protocolVersion").and_then(Value::as_str);
        if !version.is_some_and(|version| VERSIONS.contains(&version)) {
            let version = version.map_or("no version".into(), |v| {
                format!("{:?}", text::prefix(v, 64))
            });
            return Err(Failure::Failed(format!(
                "it speaks MCP {version}; lh speaks {}",
                VERSIONS.join(", ")
            )));
        }
        server.transport.as_mut().expect("open").send(
            &line(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            until,
        )?;
        Ok(())
    }

    pub(super) fn tool_request(
        &mut self,
        tool: &str,
        arguments: &Map<String, Value>,
        until: Until<'_>,
    ) -> Result<Value, Failure> {
        if matches!(self.launch, Settings::Http(_)) && self.tools.is_none() {
            self.tools = Some(Arc::new(self.list(until)?));
        }
        self.request(
            "tools/call",
            json!({"name":tool,"arguments":arguments}),
            until,
        )
    }

    pub(super) fn request(
        &mut self,
        method: &str,
        params: Value,
        until: Until<'_>,
    ) -> Result<Value, Failure> {
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        self.raw_reply = None;
        self.next += 1;
        let id = Value::from(self.next);
        let bytes = line(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let sent = self.transport.as_mut().expect("open").send(&bytes, until);
        if let Err(error) = sent {
            return Err(self.end(method, &id, error));
        }
        loop {
            let received = self.transport.as_mut().expect("open").receive(until);
            let answer = match received {
                Ok(bytes) => self.message(&bytes, Some(&id)),
                Err(Failure::Oversized(bytes))
                    if oversized_id(&bytes).is_some_and(|stale| stale != id) =>
                {
                    None
                }
                Err(error) => return Err(self.end(method, &id, error)),
            };
            if let Some(stop) = stopped(&self.clock, until) {
                return Err(self.end(method, &id, stop));
            }
            if let Some(message) = answer {
                return reply(message);
            }
        }
    }

    fn message(&mut self, bytes: &[u8], id: Option<&Value>) -> Option<Map<String, Value>> {
        match messages(bytes) {
            Some((messages, batch)) => {
                if let Some(id) = id {
                    self.raw_reply = raw::replies(bytes)
                        .into_iter()
                        .find(|(asked, _)| asked == id)
                        .map(|(_, result)| result);
                }
                self.answer(messages, batch, id)
            }
            None => None,
        }
    }

    fn end(&mut self, method: &str, id: &Value, error: Failure) -> Failure {
        match error {
            Failure::Cancelled if method != "initialize" => {
                self.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id,"reason":"cancelled by the user"}}));
                Failure::Cancelled
            }
            Failure::Cancelled | Failure::Timeout => {
                self.stop();
                error
            }
            error @ (Failure::Failed(_) | Failure::Incompatible(_)) => {
                self.healthy = false;
                error
            }
            other => other,
        }
    }

    fn read(&mut self) {
        let flag = Flag::new(false);
        for _ in 0..QUEUE {
            let Some(wire) = self.transport.as_mut() else {
                return;
            };
            match wire.receive((self.clock.now(), &flag)) {
                Ok(bytes) => {
                    self.message(&bytes, None);
                }
                Err(Failure::Timeout) => break,
                Err(Failure::Oversized(_)) => {}
                Err(_) => {
                    self.healthy = false;
                    break;
                }
            }
        }
    }

    pub(super) fn send(&mut self, message: Value) {
        if let Some(wire) = self.transport.as_mut() {
            let _ = wire.send(&line(&message), (self.clock.now(), &Flag::new(false)));
        }
    }

    pub(super) fn stop(&mut self) {
        let clock = self.clock.clone();
        shutdown([self], &clock);
    }
    /// Answers the server's requests among `messages`: `ping`, and "method
    /// not found" for anything else, in one batch if they came in one.
    /// Notifications and stray replies need nothing. Returns the reply to
    /// request `id`, if it is among them.
    fn answer(
        &mut self,
        messages: Vec<Map<String, Value>>,
        batch: bool,
        id: Option<&Value>,
    ) -> Option<Map<String, Value>> {
        let (mut answers, mut found) = (Vec::new(), None);
        for message in messages {
            // The list changed: the next use lists again, so a tool its
            // server withdrew stops being described and called.
            if message.get("method").and_then(Value::as_str)
                == Some("notifications/tools/list_changed")
            {
                self.tools = None;
                self.changed = true;
            }
            let Some(method) = message.get("method") else {
                if found.is_none() && id.is_some() && message.get("id") == id {
                    found = Some(message);
                }
                continue;
            };
            let Some(asked) = message.get("id") else {
                continue;
            };
            answers.push(match method.as_str() {
                Some("ping") => json!({"jsonrpc": "2.0", "id": asked, "result": {}}),
                _ => {
                    json!({"jsonrpc": "2.0", "id": asked, "error": {"code": -32601, "message": "Method not found"}})
                }
            });
        }
        match batch {
            true if !answers.is_empty() => self.send(Value::Array(answers)),
            true => {}
            false => answers.into_iter().for_each(|answer| self.send(answer)),
        }
        found
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Close all wires before draining any: one grace period for the whole batch.
fn shutdown<'a>(servers: impl IntoIterator<Item = &'a mut Server>, clock: &Clock) {
    let mut servers: Vec<_> = servers.into_iter().collect();
    for server in &mut servers {
        if let Some(wire) = server.transport.as_mut() {
            wire.close();
        }
    }
    let deadline = clock.now() + GRACE;
    let flag = Flag::new(false);
    loop {
        let mut waiting = false;
        for server in &mut servers {
            if !server.healthy {
                continue;
            }
            let Some(wire) = server.transport.as_mut() else {
                continue;
            };
            match wire.receive((server.clock.now(), &flag)) {
                Ok(_) | Err(Failure::Oversized(_)) | Err(Failure::Timeout) => waiting = true,
                Err(_) => server.healthy = false,
            }
        }
        if !waiting || clock.now() >= deadline {
            break;
        }
        let _ = clock.sleep(&flag, Duration::from_millis(5));
    }
    for server in servers {
        server.healthy = false;
        server.transport = None;
    }
}

pub(super) fn messages(bytes: &[u8]) -> Option<(Vec<Map<String, Value>>, bool)> {
    let object = |value| match value {
        Value::Object(message) => Some(message),
        _ => None,
    };
    match serde_json::from_slice(bytes) {
        Ok(Value::Array(batch)) if !batch.is_empty() => batch
            .into_iter()
            .map(object)
            .collect::<Option<_>>()
            .map(|messages| (messages, true)),
        Ok(value) => object(value).map(|message| (vec![message], false)),
        Err(_) => None,
    }
}
/// Why lh stops: the flag is set, or the deadline passed.
pub(super) fn stopped(clock: &Clock, (deadline, flag): Until<'_>) -> Option<Failure> {
    if cancel::check(flag).is_err() {
        Some(Failure::Cancelled)
    } else if clock.now() >= deadline {
        Some(Failure::Timeout)
    } else {
        None
    }
}
pub(super) fn line(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}
pub(super) fn reply(mut message: Map<String, Value>) -> Result<Value, Failure> {
    if let Some(error) = message.remove("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let words = error.get("message").and_then(Value::as_str).unwrap_or("");
        let words = text::prefix(words, 1024);
        return Err(Failure::Failed(format!(
            "it answered error {code}: {words}"
        )));
    }
    match message.remove("result") {
        Some(result @ Value::Object(_)) => Ok(result),
        _ => Err(Failure::Failed("it answered without a result".into())),
    }
}
/// Passes on what each line of `stdout` is: its messages, one or a batch, a
/// line that is no message, an oversized one kept short, or why the stream
/// broke, until it ends or lh stops taking them.
/// The `id` an oversized message names, from the part kept: the first `"id"`
/// key and the value it holds. `None` when the kept prefix does not hold it
/// whole, as a batch's member or a line cut inside a string or an object; a
/// number cut short still reads, as one smaller than it was. A server that
/// writes a result field named `id` before the message's own makes lh read
/// the wrong one: an answer naming another id is skipped, so the cost is a
/// deadline. One that names none is taken for this request's, because a
/// line cut short cannot be told apart from a batch's last member.
pub(super) fn oversized_id(prefix: &[u8]) -> Option<Value> {
    let at = prefix.windows(4).position(|window| window == b"\"id\"")?;
    let rest = (prefix[at + 4..]).trim_ascii_start();
    let rest = rest.strip_prefix(b":")?;
    let rest = rest.trim_ascii_start();
    (serde_json::Deserializer::from_slice(rest).into_iter::<Value>())
        .next()?
        .ok()
}
