//! The same RPC/catalog owner over stdio and a finite, in-process wire.
use super::*;
use std::{
    collections::VecDeque,
    sync::mpsc::{Sender, channel},
};

struct Memory {
    clock: Clock,
    pages: Vec<Value>,
    result: String,
    incoming: VecDeque<Vec<u8>>,
    sent: Arc<Mutex<Vec<Value>>>,
    cancel: Option<Arc<Flag>>,
    blocked: Option<(Sender<()>, Receiver<()>)>,
    interleaved: bool,
    closed: bool,
}

impl Memory {
    fn new(clock: &Clock, pages: Vec<Value>, result: &str) -> Self {
        Self {
            clock: clock.clone(),
            pages,
            result: result.into(),
            incoming: VecDeque::new(),
            sent: Arc::default(),
            cancel: None,
            blocked: None,
            interleaved: false,
            closed: false,
        }
    }

    fn enqueue(&mut self, bytes: Vec<u8>) {
        assert!(self.incoming.len() < QUEUE);
        assert!(bytes.len() <= OUTPUT_LIMIT);
        self.incoming.push_back(bytes);
    }
}

impl Transport for Memory {
    fn send(&mut self, bytes: &[u8], _until: Until<'_>) -> Result<(), Failure> {
        let message: Value = serde_json::from_slice(bytes).unwrap();
        let mut sent = self.sent.lock().unwrap();
        assert!(sent.len() < 256);
        sent.push(message.clone());
        drop(sent);
        let id = &message["id"];
        let result = match message["method"].as_str() {
            Some("initialize") => json!({"protocolVersion":"2025-06-18"}).to_string(),
            Some("tools/list") => {
                let page = message["params"]["cursor"]
                    .as_str()
                    .unwrap_or("0")
                    .parse::<usize>()
                    .unwrap();
                self.pages[page].to_string()
            }
            Some("tools/call") => {
                if let Some(flag) = &self.cancel {
                    flag.store(true, Ordering::Release);
                    return Ok(());
                }
                if let Some((entered, release)) = &self.blocked {
                    entered.send(()).unwrap();
                    release.recv_timeout(lh_testkit::HANG).unwrap();
                }
                if self.interleaved {
                    self.enqueue(
                        br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#
                            .to_vec(),
                    );
                    self.enqueue(br#"{"jsonrpc":"2.0","id":"ping","method":"ping"}"#.to_vec());
                    self.enqueue(br#"{"jsonrpc":"2.0","id":999,"result":{"wrong":true}}"#.to_vec());
                }
                self.result.clone()
            }
            _ => return Ok(()),
        };
        self.enqueue(format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#).into_bytes());
        Ok(())
    }

    fn receive(&mut self, until: Until<'_>) -> Result<Vec<u8>, Failure> {
        if self.closed {
            return Err(Failure::Failed("closed".into()));
        }
        if let Some(bytes) = self.incoming.pop_front() {
            return Ok(bytes);
        }
        Err(stopped(&self.clock, until).unwrap_or(Failure::Timeout))
    }

    fn close(&mut self) {
        self.closed = true;
    }
}

fn install(servers: &Servers, name: &str, memory: Memory, launch: &Launch) {
    let mut server = Server::new(Box::new(memory), launch.settings(), &servers.clock);
    server
        .initialize((
            servers.clock.now() + Duration::from_secs(60),
            &Flag::new(false),
        ))
        .unwrap();
    let previous = servers
        .running
        .lock()
        .unwrap()
        .insert(name.into(), Arc::new(Mutex::new(Some(server))));
    assert!(previous.is_none());
}

fn catalog_with(pages: Vec<Value>) -> Result<Arc<Catalog>, Failure> {
    let fake = fixture("2025-06-18");
    install(
        &fake.servers,
        "memory",
        Memory::new(&fake.clock, pages, "{}"),
        &fake.launch(),
    );
    fake.servers.tools(
        "memory",
        &fake.launch(),
        true,
        (fake.until(), &Flag::new(false)),
    )
}

fn page(tools: Vec<Value>) -> Value {
    json!({"tools":tools})
}
fn tool(name: &str) -> Value {
    json!({"name":name,"description":"","inputSchema":{"type":"object"}})
}

#[test]
fn stdio_and_memory_share_catalog_and_exact_raw_results() {
    let fake = fixture("2025-06-18");
    let raw = r#"{"structuredContent":{ "z":12345678901234567890123,  "a" : [1, 2] },"content":[{"type":"text","text":"hello"}]}"#;
    let launch = fake.with(&[("LH_TEST_MCP_LIST", "1,1"), ("LH_TEST_MCP_RESULT", raw)]);
    let memory = Memory::new(&fake.clock, vec![page(vec![tool("t0_0")])], raw);
    install(&fake.servers, "memory", memory, &launch);
    let until = (fake.until(), &Flag::new(false));
    let stdio = fake.servers.tools("stdio", &launch, true, until).unwrap();
    let memory = fake.servers.tools("memory", &launch, true, until).unwrap();
    let fields = |catalog: &Catalog| {
        catalog
            .tools
            .iter()
            .map(|tool| {
                (
                    &tool.name,
                    &tool.description,
                    &tool.input_schema,
                    &tool.output_schema,
                    tool.schema_dropped,
                )
            })
            .map(|fields| format!("{fields:?}"))
            .collect::<Vec<_>>()
    };
    assert_eq!(fields(&stdio), fields(&memory));
    let arguments = Map::new();
    for name in ["stdio", "memory"] {
        let result = fake
            .servers
            .call_raw(name, &launch, ("t0_0", &arguments), until)
            .unwrap();
        assert_eq!(result.get().as_bytes(), raw.as_bytes());
        let fields: BTreeMap<String, Box<serde_json::value::RawValue>> =
            serde_json::from_str(result.get()).unwrap();
        assert_eq!(
            fields["structuredContent"].get(),
            "{ \"z\":12345678901234567890123,  \"a\" : [1, 2] }"
        );
    }
}

#[test]
fn ids_notifications_and_foreign_answers_share_one_rpc_owner() {
    let fake = fixture("2025-06-18");
    let mut memory = Memory::new(
        &fake.clock,
        vec![page(vec![tool("echo")])],
        r#"{"answer":true}"#,
    );
    memory.interleaved = true;
    let sent = memory.sent.clone();
    install(&fake.servers, "memory", memory, &fake.launch());
    let until = (fake.until(), &Flag::new(false));
    fake.servers
        .tools("memory", &fake.launch(), false, until)
        .unwrap();
    let result = fake
        .servers
        .call_raw("memory", &fake.launch(), ("echo", &Map::new()), until)
        .unwrap();
    assert_eq!(result.get(), r#"{"answer":true}"#);
    fake.servers
        .tools("memory", &fake.launch(), false, until)
        .unwrap();
    let sent = sent.lock().unwrap();
    let ids: Vec<_> = sent
        .iter()
        .filter(|message| {
            message["method"]
                .as_str()
                .is_some_and(|method| !method.starts_with("notifications/"))
        })
        .map(|message| message["id"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2), json!(3), json!(4)]);
    assert!(
        sent.iter()
            .any(|message| message["id"] == "ping" && message["result"] == json!({}))
    );
}

#[test]
fn a_call_cancelled_after_send_is_not_replayed() {
    let fake = fixture("2025-06-18");
    let flag = Arc::new(Flag::new(false));
    let mut memory = Memory::new(&fake.clock, vec![], "{}");
    memory.cancel = Some(flag.clone());
    let sent = memory.sent.clone();
    install(&fake.servers, "memory", memory, &fake.launch());
    let result = fake.servers.call_raw(
        "memory",
        &fake.launch(),
        ("echo", &Map::new()),
        (fake.until(), &flag),
    );
    assert_eq!(result.unwrap_err(), Failure::Cancelled);
    let sent = sent.lock().unwrap();
    assert_eq!(
        sent.iter()
            .filter(|message| message["method"] == "tools/call")
            .count(),
        1
    );
    let notices: Vec<_> = sent
        .iter()
        .filter(|message| message["method"] == "notifications/cancelled")
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["params"]["requestId"], 2);
}

#[test]
fn a_slow_server_does_not_delay_another_server() {
    let fake = fixture("2025-06-18");
    let (entered, blocked) = channel();
    let (release, wait) = channel();
    let mut slow = Memory::new(&fake.clock, vec![], "{}");
    slow.blocked = Some((entered, wait));
    install(&fake.servers, "slow", slow, &fake.launch());
    install(
        &fake.servers,
        "fast",
        Memory::new(&fake.clock, vec![], "{}"),
        &fake.launch(),
    );
    thread::scope(|scope| {
        scope.spawn(|| {
            fake.servers
                .call_raw(
                    "slow",
                    &fake.launch(),
                    ("echo", &Map::new()),
                    (fake.until(), &Flag::new(false)),
                )
                .unwrap()
        });
        blocked.recv_timeout(lh_testkit::HANG).unwrap();
        let (done, result) = channel();
        let fake = &fake;
        scope.spawn(move || {
            done.send(fake.servers.call_raw(
                "fast",
                &fake.launch(),
                ("echo", &Map::new()),
                (fake.until(), &Flag::new(false)),
            ))
            .unwrap()
        });
        let result = result.recv_timeout(lh_testkit::HANG);
        release.send(()).unwrap();
        assert_eq!(result.unwrap().unwrap().get(), "{}");
    });
}

#[test]
fn catalog_page_and_tool_limits_hold_at_the_bound_and_one_over() {
    for (pages, accepted) in [(PAGE_LIMIT, true), (PAGE_LIMIT + 1, false)] {
        let pages = (0..pages)
            .map(|index| {
                let mut page = page(vec![]);
                if index + 1 < pages {
                    page["nextCursor"] = (index + 1).to_string().into();
                }
                page
            })
            .collect();
        let result = catalog_with(pages);
        assert_eq!(result.is_ok(), accepted);
        if !accepted {
            assert_eq!(
                result.unwrap_err(),
                Failure::Failed("its tool list passed 64 pages".into())
            );
        }
    }
    for (count, accepted) in [(TOOL_LIMIT, true), (TOOL_LIMIT + 1, false)] {
        let result = catalog_with(vec![page(
            (0..count).map(|index| tool(&format!("t{index}"))).collect(),
        )]);
        assert_eq!(result.is_ok(), accepted);
        if accepted {
            assert_eq!(result.unwrap().tools.len(), TOOL_LIMIT);
        } else {
            assert_eq!(
                result.unwrap_err(),
                Failure::Failed("it lists more than 1024 tools".into())
            );
        }
    }
}

#[test]
fn schema_and_description_limits_hold_at_the_bound_and_one_over() {
    for extra in [0, 1] {
        let mut tool = tool("echo");
        tool["description"] = "d".repeat(DESCRIPTION_LIMIT + extra).into();
        let schema = json!("s".repeat(SCHEMA_LIMIT - 2 + extra));
        tool["inputSchema"] = schema.clone();
        tool["outputSchema"] = schema.clone();
        let result = catalog_with(vec![page(vec![tool])]).unwrap();
        let kept = &result.tools[0];
        assert_eq!(kept.schema_dropped, extra == 1);
        if extra == 0 {
            assert_eq!(kept.input_schema, schema);
            assert_eq!(kept.output_schema.as_ref(), Some(&schema));
            assert_eq!(kept.description.len(), DESCRIPTION_LIMIT);
        } else {
            assert_eq!(kept.input_schema, json!({}));
            assert_eq!(kept.output_schema, None);
            assert_eq!(kept.description.len(), DESCRIPTION_LIMIT + "…".len());
        }
    }
}

#[test]
fn catalog_bytes_hold_at_the_bound_and_one_over() {
    let mut tools = Vec::new();
    let mut left = CATALOG_LIMIT;
    while left > 0 {
        let mut next = tool(&format!("t{}", tools.len()));
        next["inputSchema"] = json!({});
        let count = (left - 2).min(DESCRIPTION_LIMIT);
        next["description"] = "d".repeat(count).into();
        left -= count + 2;
        tools.push(next);
    }
    let at = catalog_with(vec![page(tools.clone())]).unwrap();
    assert_eq!(at.dropped, 0);
    assert_eq!(
        at.tools
            .iter()
            .map(|tool| tool.description.len() + size(&tool.input_schema))
            .sum::<usize>(),
        CATALOG_LIMIT
    );
    let mut extra = tool("one_more_byte");
    extra["inputSchema"] = json!(0);
    tools.push(extra);
    let over = catalog_with(vec![page(tools)]).unwrap();
    assert_eq!(over.dropped, 1);
    assert_eq!(over.tools.len(), at.tools.len());
}
