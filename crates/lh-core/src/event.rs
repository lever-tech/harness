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
    /// A model request is starting, before any output has arrived.
    Requested,
    /// The request's first output arrived: text, reasoning, or tool arguments.
    Generating,
    /// Streamed text. It is final once its message record arrives.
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
    /// log can leave already-written messages active instead of restoring history.
    Compacted {
        removed: usize,
        #[serde(flatten)]
        failure: Failure,
    },
    /// A `/` command ran outside a turn; `content` says what it did. The
    /// terminal UI shows this on its status line instead, so only the web
    /// client receives one.
    Note {
        content: String,
    },
    /// A call waiting for the user's answer, which the web client gives
    /// over HTTP: `id` is what its answer names, and `call` is the command,
    /// the MCP call, or the message to a child, as it is shown.
    Approval {
        incarnation: String,
        run: u64,
        id: u64,
        tool_call_id: String,
        call: String,
        why: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    /// The exact authority/run this view may control; never a permission
    /// grant. Stale actions are refused rather than retargeted.
    Control {
        incarnation: String,
        run: Option<u64>,
        /// Exact log boundary preceding this control observation.
        seen: u64,
    },
    /// An accepted input was not sent. Restore the complete text for editing;
    /// this disposition is not permission to retry it automatically.
    Returned {
        incarnation: String,
        sequence: u64,
        text: String,
    },
    /// Another view answered or cancellation closed this pending question.
    Resolved {
        id: u64,
    },
    /// Replay no longer covers this view: discard displayed state before
    /// the bounded authoritative snapshot that follows.
    Reset,
    #[serde(untagged)]
    Record(Record),
}

/// What a run does.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", content = "content", rename_all = "snake_case")]
pub enum Task {
    /// Answer a prompt.
    Prompt(String),
    /// Compact with this text, else the compaction prompt.
    Compact(Option<String>),
}
/// Where one client has read: the log's length and how far into the live file
/// of the run. The incarnation, the run, and `seen` beside it in `Snapshot`
/// are the rest of the identity a control names, so a client whose values no
/// longer match resets from a bounded snapshot instead of guessing.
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
    pub cursor: Cursor,
    /// The session through `head.end`, folded as a replay folds it: a view
    /// adds only the records after it.
    #[serde(default)]
    pub head: Head,
}

/// What the log holds through `end`, as one fold of all of it says: the
/// bounded tail a view shows, how many messages fell out before it, whether
/// a turn is open, and the whole log's spending, which no bounded tail can
/// add up.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Head {
    pub end: u64,
    pub skipped: usize,
    pub open: bool,
    pub usage: crate::usage::UsageTotal,
    pub warming: crate::usage::UsageTotal,
    pub warm_requests: usize,
    pub tail: Vec<wire::Recorded>,
}
impl Head {
    /// The head of `history`, folded with its tail kept, through log length
    /// `end`: what of the tail a view may see, and every total.
    pub fn of(history: &crate::history::History, end: u64) -> Self {
        Self {
            end,
            skipped: history.skipped,
            open: history.open,
            usage: history.usage.clone(),
            warming: history.warming.clone(),
            warm_requests: history.warm_requests,
            tail: (history.tail.iter())
                .filter_map(wire::Recorded::from_record)
                .collect(),
        }
    }
}

/// What the session authority publishes: one schema for every front end. The
/// TUI folds it natively and the browser folds it over `/view`; `Unknown`
/// keeps a newer authority's event readable to an older client instead of
/// failing the stream.
///
/// The authority's identity travels with every control: an answer or a cancel
/// names the `incarnation`, `run`, and `seen` it saw, so a stale one is refused
/// rather than retargeted at a newer process, and a `Resolved` for another run
/// cannot clear this run's approval.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthorityEvent {
    /// The bounded state a client starts from; the fields are `Snapshot`'s.
    Snapshot(Snapshot),
    /// One log record, at its log offset.
    Recorded { at: u64, record: wire::Recorded },
    /// One live line of the run writing it, at its offset. Reasoning text
    /// never arrives: `wire::redact` keeps the presence, not the payload.
    Live { at: u64, live: crate::Live },
    /// What `/name`, `/profile`, or `/effort` now say. A change is also a
    /// logged record; this one tells a view without reading the log again.
    Settings(wire::RecordedSettings),
    /// The session's facts as its host last resolved them: the profile line,
    /// the environment, the colours, and whether every call is allowed.
    Meta {
        facts: crate::meta::Meta,
        #[serde(default)]
        auto: bool,
    },
    /// A call waits for an answer, in this run, at this question.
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u64>,
        busy: bool,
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
    Reset { snapshot: Snapshot },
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
        live::{Level, Phase},
        wire::{Failed, Recorded, RecordedSettings},
    };
    use serde_json::json;

    const SECRET: &str = "synthetic-secret-0123456789";

    fn cursor() -> Cursor {
        Cursor { log: 40, live: 3 }
    }
    fn snapshot() -> Snapshot {
        Snapshot {
            incarnation: "incarnation-7".into(),
            run: Some(4),
            seen: 40,
            busy: true,
            cursor: cursor(),
            head: Head::default(),
        }
    }
    fn notice() -> Notice {
        Notice {
            seq: 11,
            level: Level::Warning,
            text: "lost the stream".into(),
        }
    }
    fn receipt(queued: bool) -> Receipt {
        Receipt {
            client: "browser".into(),
            id: 2,
            run: 4,
            queued,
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
                ms: 9,
                at_ms: Some(10),
            }),
            outcome: None,
            error: Some("RemoteTurnFailed".into()),
            diagnostic: Some(crate::authority::Diagnostic {
                report: SECRET.into(),
                files: None,
            }),
        };
        AuthorityEvent::Status {
            run: Some(3),
            busy: false,
            warming: crate::warming::Status::default(),
            failure: Some(Failed::of(&failure)),
            warnings: vec![notice()],
            queued: vec![receipt(true)],
            returned: vec![AuthorityReturned {
                receipt: receipt(false),
                text: "unsent".into(),
                sequence: 5,
            }],
            log_failed: true,
        }
    }

    #[test]
    fn every_event_names_itself_with_one_tag() {
        let cases = vec![
            (AuthorityEvent::Snapshot(snapshot()), "snapshot"),
            (
                AuthorityEvent::Recorded {
                    at: 1,
                    record: Recorded::Started { at_ms: 7 },
                },
                "recorded",
            ),
            (
                AuthorityEvent::Live {
                    at: 2,
                    live: crate::Live::State {
                        name: Phase::Requested,
                    },
                },
                "live",
            ),
            (
                AuthorityEvent::Settings(RecordedSettings {
                    name: None,
                    profile: "work".into(),
                    effort: None,
                }),
                "settings",
            ),
            (
                AuthorityEvent::Approval {
                    incarnation: "incarnation-7".into(),
                    run: 4,
                    id: 9,
                    tool_call_id: "call-1".into(),
                    call: "ls".into(),
                    why: "asks".into(),
                    child: None,
                },
                "approval",
            ),
            (
                AuthorityEvent::Resolved {
                    incarnation: "incarnation-7".into(),
                    run: 4,
                    id: 9,
                },
                "resolved",
            ),
            (
                AuthorityEvent::Returned {
                    incarnation: "incarnation-7".into(),
                    sequence: 5,
                    text: "unsent".into(),
                },
                "returned",
            ),
            (
                AuthorityEvent::Control {
                    incarnation: "incarnation-7".into(),
                    run: Some(4),
                    seen: 40,
                },
                "control",
            ),
            (status(), "status"),
            (AuthorityEvent::Notice(notice()), "notice"),
            (
                AuthorityEvent::Transport {
                    connected: false,
                    retry_ms: Some(500),
                    refused: None,
                },
                "transport",
            ),
            (
                AuthorityEvent::Reset {
                    snapshot: snapshot(),
                },
                "reset",
            ),
        ];
        assert_eq!(cases.len(), 12);
        for (event, tag) in cases {
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["type"], json!(tag));
            assert_eq!(
                serde_json::from_value::<AuthorityEvent>(value).unwrap(),
                event
            );
        }
        // An unknown event keeps the tag it came with; this build invents none.
        assert_eq!(
            serde_json::to_value(AuthorityEvent::Unknown(json!({"type": "future_knob"}))).unwrap(),
            json!({"type": "future_knob"})
        );
    }

    #[test]
    fn a_control_and_a_resolved_keep_the_identity_they_name() {
        let control = AuthorityEvent::Control {
            incarnation: "incarnation-7".into(),
            run: Some(4),
            seen: 40,
        };
        let resolved = AuthorityEvent::Resolved {
            incarnation: "incarnation-7".into(),
            run: 4,
            id: 9,
        };
        for event in [control, resolved] {
            let bytes = serde_json::to_string(&event).unwrap();
            assert_eq!(
                serde_json::from_str::<AuthorityEvent>(&bytes).unwrap(),
                event
            );
        }
        // A control that names no run still says where it read to.
        assert_eq!(
            serde_json::to_value(AuthorityEvent::Control {
                incarnation: "i".into(),
                run: None,
                seen: 5,
            })
            .unwrap(),
            json!({"type": "control", "incarnation": "i", "seen": 5})
        );
        // A stale resolved names the run it closed, not the one it found.
        assert_eq!(
            serde_json::to_value(AuthorityEvent::Resolved {
                incarnation: "i".into(),
                run: 4,
                id: 9,
            })
            .unwrap(),
            json!({"type": "resolved", "incarnation": "i", "run": 4, "id": 9})
        );
    }

    #[test]
    fn a_snapshot_is_flat_and_a_reset_nests_the_same_bounded_state() {
        let bounded = json!({
            "incarnation": "incarnation-7",
            "run": 4,
            "seen": 40,
            "busy": true,
            "cursor": {"log": 40, "live": 3},
            "head": serde_json::to_value(Head::default()).unwrap(),
        });
        let flat = serde_json::to_value(AuthorityEvent::Snapshot(snapshot())).unwrap();
        assert_eq!(flat["type"], json!("snapshot"));
        let mut rest = flat.clone();
        rest.as_object_mut().unwrap().remove("type");
        assert_eq!(rest, bounded);
        let reset = serde_json::to_value(AuthorityEvent::Reset {
            snapshot: snapshot(),
        })
        .unwrap();
        assert_eq!(reset["type"], json!("reset"));
        assert_eq!(reset["snapshot"], bounded);
        // A missing run is no run, and a client that read nothing starts at 0.
        let idle = Snapshot {
            run: None,
            busy: false,
            ..snapshot()
        };
        let mut value = serde_json::to_value(AuthorityEvent::Snapshot(idle)).unwrap();
        let head = value.as_object_mut().unwrap().remove("head").unwrap();
        assert_eq!(head["end"], json!(0));
        assert_eq!(head["tail"], json!([]));
        assert_eq!(
            value,
            json!({
                "type": "snapshot",
                "incarnation": "incarnation-7",
                "run": null,
                "seen": 40,
                "busy": false,
                "cursor": {"log": 40, "live": 3},
            })
        );
        assert_eq!(Cursor::default(), Cursor { log: 0, live: 0 });
    }

    #[test]
    fn a_status_keeps_the_outcome_and_no_diagnostic_or_record() {
        let event = status();
        let bytes = serde_json::to_string(&event).unwrap();
        assert!(!bytes.contains(SECRET));
        assert!(!bytes.contains("diagnostic"));
        assert_eq!(
            serde_json::from_str::<AuthorityEvent>(&bytes).unwrap(),
            event
        );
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
        let decoded: AuthorityEvent =
            serde_json::from_str(r#"{"type":"future_knob","value":7}"#).unwrap();
        assert_eq!(
            decoded,
            AuthorityEvent::Unknown(json!({"type": "future_knob", "value": 7}))
        );
        // The object goes back out as it came, tag included.
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            json!({"type": "future_knob", "value": 7})
        );
    }
}
