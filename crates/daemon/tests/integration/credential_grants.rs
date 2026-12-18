//! No credential effects for an unoffered configured remote server.
use super::common::now;
use lh_core::conversation::McpArguments;
use lh_daemon::{
    actor::{Actor, Mail, Workers},
    open,
    workers::Host,
};
use lh_host::{clock::Clock, config::Config, executor::Variables, file::Directory};
use lh_session::machine::{Input, Job, McpCall, ToolRequest};
use lh_testkit::{profile, tempdir, write};
use serde_json::json;
use std::sync::Arc;

#[test]
fn profile_grant_precedes_the_first_credential_or_remote_effect() {
    for source in [
        json!({"credential_command":["must-not-run"]}),
        json!({"oauth":{"issuer":"https://issuer.invalid","client_id":"registered"}}),
    ] {
        let root = tempdir();
        let path = root.path().join("config.json");
        let mut remote = json!({"url":"https://resource.invalid/rpc"});
        remote
            .as_object_mut()
            .unwrap()
            .extend(source.as_object().unwrap().clone());
        write(
            &path,
            json!({
                "default": "fixture",
                "servers": {"private": remote},
                "profiles": {"fixture": profile("m", "https://provider.invalid")},
            }),
        );
        let mut config = Config::load(&path, None, None).unwrap();
        config.variables = Arc::new(Variables::new(vec![(
            "XDG_STATE_HOME".into(),
            root.path().join("state").into_os_string(),
        )]));
        let clock = Clock::test(None);
        let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
        let host = Host::new(config, None, root.path(), &opening[0], clock);
        assert!(!root.path().join("state").exists());
        let (mut actor, mailbox) = Actor::create(
            &Directory::open(root.path()).unwrap(),
            &opening,
            machine,
            host,
            now(0),
        )
        .unwrap();
        let grant = actor.machine().state().grant().unwrap().clone();
        let request = ToolRequest::Mcp(McpCall {
            tool_call_id: "private-call".into(),
            arguments: Arc::new(McpArguments {
                server: "private".into(),
                tool: None,
                arguments: None,
                from: None,
                schema: false,
                timeout: None,
                store: None,
            }),
        });
        let back = actor.handle();
        actor.workers().run(
            Job {
                grant,
                request,
                ordinal: 0,
                loads: vec![],
            },
            back,
        );
        let Mail::Input(Input::Ran { ran, .. }) = mailbox.recv_timeout(lh_testkit::HANG).unwrap()
        else {
            panic!("one terminal refusal");
        };
        assert!(ran.unwrap_err().contains("unknown server"));
        assert!(!root.path().join("state").exists());
    }
}
