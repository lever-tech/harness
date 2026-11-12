//! What a turn reports while it runs, what a run does, and what the session
//! authority publishes. The first two are one record in the shape a view and
//! `--json` read it, plus what the log never keeps; the third is the single
//! schema both front ends fold.
use crate::{
    authority,
    record::{Failure, Record},
    wire,
};
use serde::{Deserialize, Serialize};

/// Everything a turn reports. `--json` prints these one per line and the UI
/// draws them: each record as the log keeps it, and around them what the log
/// never keeps, streamed text, warnings, and compaction.
// A record is the common event and lives only until it is drawn or printed,
// so boxing it saves nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Status {
        status: Option<crate::status::Status>,
    },
    /// A model request starts, before any output arrives.
    Requested,
    /// The request's first output arrived: text, reasoning, or tool arguments.
    Generating,
    /// Streamed text, final once its message record arrives.
    Text {
        content: String,
    },
    Reasoning {
        content: String,
        /// Since the attempt began, when this delta arrived.
        elapsed_ms: u64,
    },
    Warning {
        content: String,
    },
    /// The text streamed so far is not kept: the retry starts the reply over.
    Dropped,
    /// A compaction prompt was sent; the reply that follows is its summary.
    Compacting,
    /// The end of compaction: the messages removed, or its failure. A failed
    /// log leaves already-written messages active instead of restoring history.
    Compacted {
        removed: usize,
        #[serde(flatten)]
        failure: Failure,
    },
    /// A `/` command ran outside a turn; `content` says what it did. The
    /// terminal UI shows it on its status line instead, so only the web client
    /// receives one.
    Note {
        content: String,
    },
    /// Replay no longer covers this view: discard displayed state before
    /// the bounded authoritative snapshot that follows.
    Reset,
    #[serde(untagged)]
    Record(Record),
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", content = "content", rename_all = "snake_case")]
pub enum Task {
    Prompt(String),
    /// Compact with this text, else the compaction prompt.
    Compact(Option<String>),
}
/// Where one client has read: the log's length and how many of the run's
/// live lines. The incarnation, the run, and `seen` beside it in `Snapshot`
/// are the rest of the identity a control names, so a client whose values no
/// longer match resets from a bounded snapshot rather than guessing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Cursor {
    pub log: u64,
    pub live: u64,
}

/// The bounded state a client starts from, and what a `Reset` carries: the
/// authority it is attached to, the run, the log boundary it has read, whether
/// a turn still runs, and where the client's own reading stopped.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Snapshot {
    pub incarnation: String,
    pub run: Option<u64>,
    pub seen: u64,
    pub busy: bool,
    pub status: Option<crate::status::Status>,
    pub cursor: Cursor,
    /// The session through `head.end`, folded as a replay folds it: a view
    /// adds only the records after it.
    #[serde(default)]
    pub head: Head,
}

/// A captured, edit-aware display interval and exact lifetime facts through
/// `end`. Its payload arrives in checked fragments; the descriptor alone never
/// means the seed is materialized. Trailing rowless warming records need no
/// replay: their totals are authoritative here.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Head {
    pub end: u64,
    pub open: bool,
    pub usage: crate::usage::UsageTotal,
    pub warming: crate::usage::UsageTotal,
    pub warm_requests: usize,
    /// Edit-aware display interval, explicitly materialized by Projection
    /// events before the captured end is resumable.
    pub first: u64,
    pub records: u64,
    /// Full display rank at captured end, including omitted rowless suffixes.
    pub total_records: u64,
    /// `[incarnation, end of the newest Edit]`: the only value that changes what
    /// a display index means. A client adopts it from a head; it never counts
    /// records to rebuild it.
    pub revision: [u64; 2],
}

/// What the session authority publishes: one schema for every front end. The
/// TUI folds it natively and the browser folds it over `/view`; `Unknown`
/// keeps a newer authority's event readable to an older client rather than
/// failing the stream.
///
/// The authority's identity travels with every control: an answer or a cancel
/// names the `incarnation`, `run`, and `seen` it saw, so a stale one is refused
/// rather than retargeted at a newer process, and a `Resolved` for another run
/// cannot clear this run's approval.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthorityEvent {
    UiSettings {
        keys: std::collections::BTreeMap<String, Vec<String>>,
        commands: std::collections::BTreeMap<String, String>,
    },
    /// Application-capable page offer. The complete generation is recipient-bound.
    Delivery {
        incarnation: String,
        recipient: String,
        generation: u64,
        entries: Vec<authority::Returned>,
    },

    Snapshot(Snapshot),
    /// One bounded redacted record fragment of the snapshot's declared
    /// display interval. No resumable cursor is published until that interval
    /// is fully materialized. Fragments never carry private messages.
    Projection {
        fragment: crate::projection::Fragment,
    },
    Recorded {
        at: u64,
        record: wire::Recorded,
    },
    /// One live line of the run writing it, at its offset. Reasoning text
    /// never arrives: `wire::redact` keeps the presence, not the payload.
    Live {
        at: u64,
        position: crate::projection::LivePosition,
        live: crate::Live,
    },
    /// What `/name`, `/profile`, or `/effort` now say. A change is also a
    /// logged record; this one tells a view without reading the log again.
    Settings(wire::RecordedSettings),
    /// The session's facts as its host last resolved them: the profile line,
    /// the shell, the colours, and whether every call is allowed.
    Meta {
        facts: crate::meta::Meta,
        #[serde(default)]
        auto: bool,
    },
    Approval {
        incarnation: String,
        run: u64,
        id: u64,
        tool_call_id: String,
        call: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    /// Another view answered, or cancellation closed this question.
    Resolved {
        incarnation: String,
        run: u64,
        id: u64,
    },
    /// An accepted input was not sent: the complete text comes back for
    /// editing, which is no permission to send it again.
    Returned {
        incarnation: String,
        sequence: u64,
        text: String,
    },
    /// The authority and run this view may control, never a permission grant.
    Control {
        incarnation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u64>,
        seen: u64,
    },
    /// What the authority holds right now: the run, whether it is busy, what
    /// the last run failed with, the warnings, the input that waits, and
    /// cache warming state with whole-history refresh accounting.
    Status {
        incarnation: String,
        /// Exact owner-applied History end, never an adapter cursor or EOF.
        end: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u64>,
        busy: bool,
        status: Option<crate::status::Status>,
        warming: crate::warming::Status,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<wire::Failed>,
        warnings: Vec<authority::Notice>,
        queued: Vec<authority::Receipt>,
        returned: Vec<authority::Returned>,
        /// The session's log is faulted until a run reopens it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        log_failed: bool,
    },
    /// One ephemeral line, which no file holds and a reset clears.
    Notice(authority::Notice),
    /// The stream's own state, which no authority event says.
    Transport {
        connected: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refused: Option<String>,
    },
    /// The replay no longer covers this view: discard what it kept, notices
    /// included, and start again from the bounded snapshot that follows.
    Reset {
        snapshot: Snapshot,
    },
    /// An event this build does not know, and one whose fields it cannot read,
    /// as the object that came: a view ignores it rather than failing the
    /// stream, and re-encodes it unchanged.
    #[serde(untagged)]
    Unknown(serde_json::Value),
}

/// What the wire promises, as tests: one tag per event, the identity a
/// control names, and the bounded state a reset starts from.
#[cfg(test)]
mod authority_events {
    use super::*;
    use crate::{
        authority::{Notice, Receipt, Returned as AuthorityReturned},
        live::Level,
        wire::Failed,
    };
    use serde_json::{Value, json};

    const SECRET: &str = "synthetic-secret-0123456789";

    /// The event `value` decodes to, which encodes back to exactly `value`.
    fn event(value: Value) -> AuthorityEvent {
        let event: AuthorityEvent = serde_json::from_value(value.clone()).unwrap();
        assert!(!matches!(event, AuthorityEvent::Unknown(_)), "{value}");
        assert_eq!(serde_json::to_value(&event).unwrap(), value);
        event
    }
    fn tagged(tag: &str, mut value: Value) -> Value {
        value["type"] = json!(tag);
        value
    }
    /// A bounded snapshot whose head has `end`, `first`, `records`, `total` and `revision`.
    fn snapshot(head: [u64; 5]) -> Value {
        let [end, first, records, total_records, revision] = head;
        let totals = json!({
            "prompt": 0, "completion": 0, "cached": 0,
            "cache_write": 0, "cache_write_1h": 0, "reasoning": 0,
            "last": null, "complete": true, "cost_usd": 0.0,
            "priced": false, "estimated": false, "unpriced": false,
            "encode": {"tokens": 0, "ms": 0, "measured": false},
            "decode": {"tokens": 0, "ms": 0, "measured": false},
        });
        json!({"incarnation": "incarnation-7", "run": 4, "seen": 40, "busy": true, "status": null,
            "cursor": {"log": 40, "live": 3},
            "head": {"end": end, "open": false, "usage": totals, "warming": totals,
                "warm_requests": 0, "first": first, "records": records,
                "total_records": total_records, "revision": [revision, revision + 3]}})
    }
    fn receipt() -> Receipt {
        Receipt {
            input: 0,
            client: "browser".into(),
            id: 2,
        }
    }
    /// A status holding every part a view reads, and a failure whose record and
    /// diagnostic both carry the secret.
    fn status() -> AuthorityEvent {
        let failure = crate::authority::Failure {
            run: 3,
            recorded: false,
            done: Some(Record::Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                at: Some(SECRET.into()),
                timing: crate::status::Timing {
                    ended_unix_ms: 10,
                    ..crate::status::Timing::queued(9)
                },
            }),
            outcome: None,
            error: Some("RemoteTurnFailed".into()),
            diagnostic: Some(crate::authority::Diagnostic {
                report: SECRET.into(),
                files: None,
            }),
        };
        let (receipt, text) = (receipt(), "unsent".into());
        AuthorityEvent::Status {
            status: None,
            incarnation: "incarnation-7".into(),
            end: Some(40),
            run: Some(3),
            busy: false,
            warming: crate::warming::Status::default(),
            failure: Some(Failed::of(&failure)),
            warnings: vec![Notice {
                seq: 11,
                level: Level::Warning,
                text: "lost the stream".into(),
            }],
            queued: vec![receipt.clone()],
            returned: vec![AuthorityReturned {
                receipt,
                text,
                fenced: false,
                sequence: 5,
            }],
            log_failed: true,
        }
    }

    #[test]
    fn every_event_names_itself_with_one_tag() {
        let cases = [
            event(tagged("snapshot", snapshot([0, 0, 0, 0, 0]))),
            event(json!({"type":"recorded","at":1,"record":{"type":"started","at_ms":7}})),
            event(
                json!({"type":"live","at":2,"position":{"end":0,"run":0,"start":0},
                "live":{"type":"state","name":"requested"}}),
            ),
            event(json!({"type":"settings","effort":null,"name":null,"profile":"work"})),
            event(
                json!({"type":"approval","call":"ls","id":9,"incarnation":"incarnation-7",
                "run":4,"tool_call_id":"call-1","why":"asks"}),
            ),
            event(json!({"type":"resolved","id":9,"incarnation":"incarnation-7","run":4})),
            event(
                json!({"type":"returned","incarnation":"incarnation-7","sequence":5,"text":"unsent"}),
            ),
            event(json!({"type":"control","incarnation":"incarnation-7","run":4,"seen":40})),
            status(),
            event(json!({"type":"notice","level":"warning","seq":11,"text":"lost the stream"})),
            event(json!({"type":"transport","connected":false,"retry_ms":500})),
            event(json!({"type":"reset","snapshot":snapshot([0, 0, 0, 0, 0])})),
        ];
        let tags = [
            "snapshot",
            "recorded",
            "live",
            "settings",
            "approval",
            "resolved",
            "returned",
            "control",
            "status",
            "notice",
            "transport",
            "reset",
        ];
        for (event, tag) in cases.into_iter().zip(tags) {
            let bytes = serde_json::to_string(&event).unwrap();
            let value: Value = serde_json::from_str(&bytes).unwrap();
            assert_eq!(value["type"], json!(tag));
            let back = serde_json::from_str::<AuthorityEvent>(&bytes).unwrap();
            assert_eq!(back, event);
        }
        // A control that names no run still says where it read to; a stale
        // resolved names the run it closed, not the one it found.
        event(json!({"type": "control", "incarnation": "i", "seen": 5}));
        event(json!({"type": "resolved", "incarnation": "i", "run": 4, "id": 9}));
    }

    #[test]
    fn a_snapshot_is_flat_and_a_reset_nests_the_same_bounded_state() {
        let bounded = snapshot([4096, 17, 19, 23, 5]);
        event(tagged("snapshot", bounded.clone()));
        event(json!({"type": "reset", "snapshot": bounded}));
        // A missing run is no run, and a client that read nothing starts at
        // 0. The head carries no tail: payload follows only in Projection
        // events.
        let mut idle = tagged("snapshot", bounded);
        (idle["run"], idle["busy"]) = (Value::Null, json!(false));
        event(idle);
        assert_eq!(Cursor::default(), Cursor { log: 0, live: 0 });
    }

    #[test]
    fn a_status_keeps_the_outcome_and_no_diagnostic_or_record() {
        let event = status();
        let bytes = serde_json::to_string(&event).unwrap();
        assert!(!bytes.contains(SECRET));
        assert!(!bytes.contains("diagnostic"));
        let back = serde_json::from_str::<AuthorityEvent>(&bytes).unwrap();
        assert_eq!(back, event);
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["warming"]["state"], json!("inactive"));
        // Spending is the snapshot head's and the records', never a status's.
        assert!(value.get("warming_usage").is_none());
        assert_eq!(value["failure"]["error"], json!("RemoteTurnFailed"));
        assert_eq!(value["failure"]["done"]["detail"], json!("boom"));
        assert_eq!(value["warnings"][0]["level"], json!("warning"));
        assert_eq!(value["queued"][0]["id"], json!(2));
        assert_eq!(value["returned"][0]["sequence"], json!(5));
        assert_eq!(value["returned"][0]["text"], json!("unsent"));
    }

    #[test]
    fn an_unknown_event_decodes_generically_and_keeps_its_body() {
        let body = json!({"type": "future_knob", "value": 7});
        let decoded: AuthorityEvent = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(decoded, AuthorityEvent::Unknown(body.clone()));
        // The object goes back out as it came, tag included; this build
        // invents none.
        assert_eq!(serde_json::to_value(&decoded).unwrap(), body);
        let bare = AuthorityEvent::Unknown(json!({"type": "future_knob"}));
        let bare = serde_json::to_value(bare).unwrap();
        assert_eq!(bare, json!({"type": "future_knob"}));
    }
}
