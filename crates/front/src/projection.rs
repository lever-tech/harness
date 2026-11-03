//! Concrete browser/native projections. No terminal frame or hand-built JSON.
use crate::{
    line::{self, Line, Style},
    state::Token,
};
use lh_core::{policy::Approval, projection::LiveSource};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Act {
    Open {
        id: u64,
    },
    Cancel {
        incarnation: String,
        run: u64,
    },
    Answer {
        incarnation: String,
        run: u64,
        id: u64,
        choice: Approval,
    },
    Session {
        id: Option<String>,
    },
    Pick {
        revision: u64,
        index: usize,
        take: bool,
    },
    Latest,
    Jump {
        start: bool,
    },
    Send,
    SendNow {
        incarnation: String,
        run: u64,
    },
    Transcript,
}
#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub s: Style,
    pub t: String,
}
pub fn runs(line: &Line) -> Vec<Run> {
    line.0
        .iter()
        .map(|(s, t)| Run {
            s: *s,
            t: t.clone(),
        })
        .collect()
}
#[derive(Clone, Debug, Serialize)]
pub struct DocRow {
    pub id: u64,
    #[serde(flatten)]
    pub kind: Kind,
    pub runs: Vec<Run>,
    pub links: Vec<line::Link>,
    pub space: line::Spacing,
    pub origin: Option<line::Origin>,
    pub part: line::Part,
    pub action: Option<Act>,
    pub fold: bool,
    /// This row continues the logical row before it, as `grid::continues` reports.
    pub joins: bool,
    pub revision: Option<[u64; 2]>,
    pub live_source: Option<LiveSource>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Cell {
    pub column: usize,
    pub offset: usize,
    pub total: usize,
    pub runs: Vec<Run>,
    pub links: Vec<line::Link>,
}
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    User,
    Paragraph,
    Heading {
        level: u8,
    },
    List {
        depth: u8,
        ordered: bool,
        marker: String,
    },
    Quote,
    Rule,
    FenceOpen {
        lang: Option<String>,
        lang_source: std::ops::Range<usize>,
    },
    FenceBody,
    FenceClose,
    Table {
        header: bool,
        cells: Vec<Cell>,
    },
    Call {
        tool: line::Tool,
        status: line::CallStatus,
        artifact: Option<String>,
    },
    Output,
    Note {
        level: lh_core::live::Level,
    },
    Queued {
        ordinal: Option<usize>,
    },
}
impl DocRow {
    pub fn new(row: &line::Row) -> Self {
        use line::RowKind as K;
        let kind = match &row.kind {
            K::User => Kind::User,
            K::Paragraph => Kind::Paragraph,
            K::Heading { level } => Kind::Heading { level: *level },
            K::List {
                depth,
                ordered,
                marker,
            } => Kind::List {
                depth: *depth,
                ordered: *ordered,
                marker: marker.clone(),
            },
            K::Quote => Kind::Quote,
            K::Rule => Kind::Rule,
            K::FenceOpen { lang } => Kind::FenceOpen {
                lang: lang
                    .start
                    .checked_sub(row.part.start as usize)
                    .zip(lang.end.checked_sub(row.part.start as usize))
                    .and_then(|(a, b)| row.line.text().get(a..b).map(str::to_owned)),
                lang_source: lang.clone(),
            },
            K::FenceBody => Kind::FenceBody,
            K::FenceClose => Kind::FenceClose,
            K::Table { header, cells } => Kind::Table {
                header: *header,
                cells: cells
                    .iter()
                    .map(|c| Cell {
                        column: c.column,
                        offset: c.offset,
                        total: c.total,
                        runs: runs(&c.line),
                        links: c.links.clone(),
                    })
                    .collect(),
            },
            K::Call {
                tool,
                status,
                artifact,
            } => Kind::Call {
                tool: *tool,
                status: *status,
                artifact: artifact.clone(),
            },
            K::Output => Kind::Output,
            K::Note { level } => Kind::Note { level: *level },
            K::Queued { ordinal } => Kind::Queued { ordinal: *ordinal },
        };
        Self {
            id: row.id,
            kind,
            runs: runs(&row.line),
            links: row.links.clone(),
            space: row.space,
            origin: row.origin,
            part: row.part,
            action: None,
            fold: false,
            joins: false,
            revision: None,
            live_source: None,
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Doc {
    pub schema: u32,
    pub r#gen: u64,
    pub first_changed: Option<u64>,
    pub window_first: u64,
    pub detached: bool,
    /// The window has an older or a newer seam a page may read from.
    pub older: bool,
    pub newer: bool,
    pub live_gen: u64,
    pub earlier: Option<String>,
    pub rows: Vec<DocRow>,
    pub live: Option<Vec<DocRow>>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Target {
    pub incarnation: String,
    pub run: Option<u64>,
    pub seen: u64,
}
#[derive(Clone, Debug, Serialize)]
pub struct Prompt {
    pub conflict: bool,
    pub changed: bool,
    pub revision: u64,
    pub text: Option<String>,
    pub cursor: usize,
    pub limit: usize,
}
#[derive(Clone, Debug, Serialize)]
pub struct Choice {
    pub label: String,
    pub action: Act,
}
#[derive(Clone, Debug, Serialize)]
pub struct Ask {
    pub id: u64,
    pub run: u64,
    pub further: usize,
    pub further_label: String,
    pub lines: Vec<Vec<Run>>,
    pub stale: bool,
    pub explanation: String,
    pub choices: Vec<Choice>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Session {
    pub program: String,
    pub title: String,
    pub version: String,
    pub id: String,
    pub name: Option<String>,
    pub head: String,
    pub shell: String,
    pub compact_at: Option<u64>,
    pub auto: bool,
    pub http: bool,
    pub colors: Option<BTreeMap<String, String>>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Turn {
    pub busy: bool,
    pub elapsed_ms: u64,
}
#[derive(Clone, Debug, Serialize)]
pub struct Usage {
    /// The turn's count, `None` when the combined token count cannot be represented.
    pub turn: Option<u64>,
    pub total: Option<u64>,
    pub label: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct Queue {
    /// The number of queued messages. Their bodies are projected once, as
    /// logical queued rows in `Doc.live`.
    pub count: usize,
}
#[derive(Clone, Debug, Serialize)]
pub struct Labels {
    pub send: &'static str,
    pub latest: &'static str,
    pub skip: &'static str,
    pub copy: &'static str,
    pub copied: &'static str,
    pub copy_failed: &'static str,
    pub save: &'static str,
    pub transcript: &'static str,
    pub prompt: &'static str,
    pub status: &'static str,
    pub picker: &'static str,
    pub approval: &'static str,
    pub reconnecting: &'static str,
    pub connected: &'static str,
    pub finished: &'static str,
    pub waiting: &'static str,
    pub unavailable: &'static str,
}
impl Default for Labels {
    fn default() -> Self {
        Self {
            send: "send",
            latest: "latest message",
            skip: "skip to input",
            copy: "copy",
            copied: "copied",
            copy_failed: "copy failed",
            save: "save",
            transcript: "conversation",
            prompt: "message",
            status: "session status",
            picker: "choices",
            approval: "approval",
            reconnecting: "reconnecting…",
            connected: "connected",
            finished: "turn finished",
            waiting: "a call waits for your answer",
            unavailable: "the page is unavailable; reopen the private startup link",
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct DeliveryAck {
    pub incarnation: String,
    pub recipient: String,
    pub generation: u64,
}
#[derive(Clone, Debug, Serialize)]
pub struct Ui {
    pub presentation: Option<crate::view::Presentation>,
    pub schema: u32,
    pub r#gen: u64,
    pub title: String,
    pub banner: Vec<Vec<Run>>,
    pub identity: Target,
    pub session: Session,
    pub turn: Turn,
    pub status: Vec<Token>,
    pub message: String,
    pub connection: bool,
    pub usage: Usage,
    pub prompt: Prompt,
    pub queued: Queue,
    pub approval: Option<Ask>,
    pub pick: Option<crate::pick::PickView>,
    pub delivery_ack: Option<DeliveryAck>,
    /// The send button's semantic action at this projected boundary.
    pub send: Act,
    pub can_send: bool,
    pub labels: Labels,
    pub bound: Vec<lh_core::keys::Key>,
    pub announce: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Packet {
    pub commands: Vec<crate::Cmd>,
    pub doc: Doc,
    pub ui: Ui,
}
