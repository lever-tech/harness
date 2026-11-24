use super::catalog::{
    CATALOG_LIMIT, DESCRIPTION_LIMIT, PAGE_LIMIT, SCHEMA_LIMIT, TOOL_LIMIT, cut, retain, size,
};
use super::describe::signature;
use super::rpc::reply;
use super::stdio::{DRAIN_LIMIT, DRAIN_PAGES, Incoming, LOG_LIMIT, keep, read};
use super::*;
use lh_testkit::{TempDir, joined, mcp_command, mcp_server, tempdir, until};
use std::{
    fs,
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[test]
fn a_server_restarts_for_its_directory_not_the_terminals_own_variables() {
    let launch = |pwd: &str, directory: &'static str| {
        let environment = [("PWD", pwd), ("TERM_SESSION_ID", pwd), ("PATH", "/bin")];
        let environment = environment.map(|(name, value)| (name.into(), value.into()));
        let directory = Some(Path::new(directory));
        let program = Path::new("/bin/server");
        let environment = environment.into();
        Launch {
            program,
            args: &[],
            environment,
            directory,
            logs: None,
        }
        .settings()
    };
    assert_eq!(launch("/a", "/a"), launch("/a/.", "/a"));
    assert_ne!(launch("/a", "/a"), launch("/a", "/b"));
}

/// The fake server, when a test runs this binary as one.
#[test]
fn server() {
    mcp_server();
}

struct Fixture {
    dir: TempDir,
    logs: Directory,
    command: Vec<String>,
    clock: Clock,
    servers: Servers,
}
fn fixture(version: &str) -> Fixture {
    let dir = tempdir();
    let clock = dir.path().join("clock");
    let received = dir.path().join("received");
    let command = mcp_command("mcp::tests::server", &received, &clock, version);
    let clock = Clock::test(Some(clock));
    let logs = Directory::open(dir.path()).unwrap();
    Fixture {
        logs,
        dir,
        command,
        servers: Servers::new(clock.clone()),
        clock,
    }
}
const ECHO: &str = r#"{"a":[1]}"#;
impl Fixture {
    fn stdio(&self, name: &str) -> Arc<Mutex<stdio::Stdio>> {
        let slot = self.servers.running.lock().unwrap()[name].clone();
        let server = slot.lock().unwrap();
        server.as_ref().unwrap().stdio.as_ref().unwrap().clone()
    }
    fn launch(&self) -> Launch<'_> {
        Launch {
            program: Path::new(&self.command[0]),
            args: &self.command[1..],
            environment: std::env::vars_os().collect(),
            directory: None,
            logs: Some(&self.logs),
        }
    }
    /// The launch with the extra variables `vars`.
    fn with(&self, vars: &[(&str, &str)]) -> Launch<'_> {
        let mut launch = self.launch();
        launch
            .environment
            .extend(vars.iter().map(|(n, v)| (n.into(), v.into())));
        launch
    }
    fn until(&self) -> Instant {
        self.clock.now() + Duration::from_secs(60)
    }
    fn tools_in(
        &self,
        launch: &Launch,
        fresh: bool,
        until: (Instant, &Flag),
    ) -> Result<Arc<Catalog>, Failure> {
        (self.servers).tools("fake", launch, fresh, until)
    }
    fn tools(&self) -> Result<Arc<Catalog>, Failure> {
        self.tools_in(&self.launch(), true, (self.until(), &Flag::new(false)))
    }
    /// How many tools the server lists as `PAGES,TOOLS` of them.
    fn listed(&self, list: &str) -> Result<usize, Failure> {
        let launch = self.with(&[("LH_TEST_MCP_LIST", list)]);
        let tools = self.tools_in(&launch, true, (self.until(), &Flag::new(false)));
        tools.map(|catalog| catalog.tools.len())
    }
    fn call_with(&self, tool: &str, flag: &Flag) -> Result<Value, Failure> {
        let arguments = json!({"a": [1]});
        let arguments = arguments.as_object().unwrap();
        let until = (self.until(), flag);
        let raw = (self.servers).call_raw("fake", &self.launch(), (tool, arguments), until)?;
        Ok(serde_json::from_str(raw.get()).unwrap())
    }
    fn call(&self, tool: &str) -> Result<(String, bool), Failure> {
        self.call_with(tool, &Flag::new(false)).map(test_text)
    }
    /// The text of `tool` called without arguments, on `launch`.
    fn call_in(&self, launch: &Launch, tool: &str) -> Result<(String, bool), Failure> {
        let (arguments, flag) = (Map::new(), Flag::new(false));
        let until = (self.until(), &flag);
        let raw = (self.servers).call_raw("fake", launch, (tool, &arguments), until)?;
        Ok(test_text(serde_json::from_str(raw.get()).unwrap()))
    }
    /// The text of `tool` called without arguments on server `name`.
    fn run(&self, name: &str, launch: &Launch, tool: &str) -> String {
        let (arguments, flag) = (Map::new(), Flag::new(false));
        let raw = (self.servers)
            .call_raw(name, launch, (tool, &arguments), (self.until(), &flag))
            .unwrap();
        test_text(serde_json::from_str(raw.get()).unwrap()).0
    }
    /// Each message the server read, in order.
    fn received(&self) -> Vec<Value> {
        lh_testkit::records(&self.dir.path().join("received"))
    }
    fn methods(&self) -> Vec<String> {
        let received = self.received().into_iter();
        received
            .map(|m| m["method"].as_str().unwrap_or("").into())
            .collect()
    }
    fn count(&self, method: &str) -> usize {
        self.methods().iter().filter(|m| *m == method).count()
    }
}

thread_local! {
    static HELPER_FAILURE: std::cell::Cell<Option<(&'static str, Option<libc::pid_t>)>> = const {
        std::cell::Cell::new(None)
    };
}
pub(crate) fn helper_failure(role: &str, pid: libc::pid_t) -> bool {
    HELPER_FAILURE.with(|failure| match failure.get() {
        Some((wanted, None)) if role == wanted => {
            failure.set(Some((wanted, Some(pid))));
            true
        }
        _ => false,
    })
}

#[path = "catalog.rs"]
mod catalog_tests;
#[path = "rpc.rs"]
mod rpc_tests;
#[path = "stdio.rs"]
mod stdio_tests;

fn incoming(bytes: Vec<u8>) -> Vec<Result<Value, String>> {
    let (sender, receiver) = mpsc::sync_channel(QUEUE);
    thread::spawn(move || read(Cursor::new(bytes), &sender));
    (receiver.iter())
        .map(|incoming| match incoming {
            Incoming::Messages { bytes } => {
                let (messages, batch) = rpc::messages(&bytes).unwrap();
                let mut messages = messages.into_iter().map(Value::Object);
                match batch {
                    true => Ok(Value::Array(messages.collect())),
                    false => Ok(messages.next().unwrap()),
                }
            }
            Incoming::Noise(why) => Err(why),
            Incoming::Oversized { .. } => Err("oversized".into()),
            Incoming::Broken(why) => Err(why),
        })
        .collect()
}

#[path = "transport.rs"]
mod transport;

/// Test-only extraction of joined text parts and `isError` from a `tools/call` JSON result.
fn test_text(result: Value) -> (String, bool) {
    let error = result.get("isError") == Some(&Value::Bool(true));
    let parts = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| {
            (part.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect::<Vec<_>>();
    (parts.join("\n"), error)
}
