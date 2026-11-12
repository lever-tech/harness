//! What the tests of the daemon share: a directory, a session's opening,
//! and replies a model could give.
#![allow(dead_code)]

use lh_core::{
    conversation::{Message, Role},
    record::InputOrigin,
    time::{Moment, Wall},
    usage::Speed,
    wire::ModelResult,
};
use lh_daemon::{actor::Mail, log};
use lh_host::file::Directory;
use lh_session::{
    machine::{Config, Exchange, Input, Now, Sent},
    record::{Record, VERSION},
    retry::Budget,
};
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

pub const CLIENT: &str = "00000000000000aa";

/// A directory of the test's own, gone with it.
pub struct Dir(pub Directory);

impl Dir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        let name = format!(
            "lh-daemon-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);

        Self(Directory::create(&path).unwrap())
    }

    pub fn log(&self) -> PathBuf {
        self.0.path().join(log::NAME)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.path());
    }
}

pub fn opening() -> Vec<Record> {
    let records = json!([
        {"type": "session", "version": VERSION, "shell": ["sh", "-c"], "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "effort": null, "max_tokens": null, "instructions": "be brief",
         "tools": [{"name": "shell", "parameters": {"properties": {}}}],
         "extra_body": null, "cache_ttl": null},
    ]);

    serde_json::from_value(records).unwrap()
}

pub fn config() -> Config {
    Config {
        profile: "default".into(),
        auto: true,
        approver: true,
        policy: serde_json::from_value(json!({})).unwrap(),
        command_timeout_s: 60,
        retry: Budget::default(),
        ..Config::default()
    }
}

pub fn now(ms: u64) -> Now {
    Now {
        at: Moment::from_millis(ms),
        wall: Wall::from_millis(1_700_000_000_000 + ms),
    }
}

pub fn said(message: Message) -> Exchange {
    let reply = ModelResult {
        message,
        usage: None,
        speed: Speed::default(),
        replaced: Vec::new(),
    };

    Exchange {
        result: Ok(reply),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        status: 200,
        retry_after_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        sent: Sent {
            body_sha256: "0123456789abcdef".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

pub fn answer(text: &str) -> Exchange {
    said(Message::text(Role::Assistant, text.into()))
}

pub fn prompt(key: u64, text: &str) -> Mail {
    Mail::Input(Input::Prompt {
        client: CLIENT.into(),
        key,
        text: text.into(),
        origin: InputOrigin::View,
    })
}
