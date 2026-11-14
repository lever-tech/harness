//! The words of each session block, borrowed from the owner's mirror.
mod calendar;
mod calls;
mod format;
mod index;
pub mod live;

use super::Key;
use crate::outline::Content;
use lh_core::conversation::Message;
use lh_front::{Line, line::Style};
use lh_session::{
    history::{End, Id, Kind},
    protocol::Mirror,
};
use std::collections::BTreeMap;

/// Local calendar information, supplied by the surface rather than read here.
#[derive(Clone, Copy, Debug, Default)]
pub struct Env {
    pub utc_offset_seconds: i32,
}

/// One indexed, immutable view of the mirror for an outline layout.
pub struct Lines<'a> {
    mirror: &'a Mirror,
    env: &'a Env,
    nodes: BTreeMap<Id, index::Entry<'a>>,
    between: BTreeMap<Id, index::Counts>,
    queued: BTreeMap<u64, &'a str>,
    /// What the block of the sessions beneath this one says.
    agents: &'a str,
}

impl<'a> Lines<'a> {
    /// Index nodes and queued prompts once, before the outline asks for lines.
    pub fn new(mirror: &'a Mirror, env: &'a Env) -> Self {
        let index = index::nodes(mirror.history().nodes());

        Self {
            mirror,
            env,
            nodes: index.nodes,
            between: index.between,
            queued: mirror
                .glance
                .queue
                .iter()
                .map(|input| (input.id, Message::written(&input.text, input.own)))
                .collect(),
            agents: "",
        }
    }

    /// With what [`Key::Agents`] says.
    pub fn beneath(mut self, agents: &'a str) -> Self {
        self.agents = agents;
        self
    }

    /// What a block is, in a word: who said it, or what was done.
    pub fn kind(&self, key: &Key) -> &'static str {
        let id = match key {
            Key::Thinking => return "thought",
            Key::Saying => return "answer",
            Key::Queued(_) => return "queued",
            Key::Agents => return "agents",
            Key::Between(_) | Key::Footer(_) => return "",
            Key::Node(id) => id,
        };

        match self.nodes.get(id).map(|entry| &entry.node.kind) {
            Some(Kind::User(_)) => "you",
            Some(Kind::Text(_)) => "answer",
            Some(Kind::Thought(_)) => "thought",
            Some(Kind::Call(_)) => "call",
            Some(Kind::Failure(_)) => "failed",
            Some(Kind::Edit(_) | Kind::Note(_)) => "note",
            Some(Kind::Work | Kind::Rewind { .. } | Kind::Turn(_)) | None => "",
        }
    }

    /// Returns recorded text without wrapping, clipping, markdown rendering or display facts.
    pub fn source(&self, key: &Key) -> String {
        let id = match key {
            Key::Thinking => return self.mirror.stream.reasoning.clone(),
            Key::Saying => return self.mirror.stream.text.clone(),
            Key::Queued(id) => return self.queued.get(id).copied().unwrap_or_default().into(),
            Key::Agents => return self.agents.into(),
            // A list is copied as what is in it.
            Key::Between(_) => return String::new(),
            Key::Footer(_) => {
                return self
                    .head(key, 200)
                    .into_iter()
                    .chain(self.body(key, 200))
                    .map(|line| line.text())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            Key::Node(id) => id,
        };
        let Some(entry) = self.nodes.get(id) else {
            return String::new();
        };

        match &entry.node.kind {
            Kind::User(said) | Kind::Text(said) | Kind::Note(said) => {
                said.content.clone().unwrap_or_default()
            }
            Kind::Thought(said) => said.reasoning.clone().unwrap_or_default(),
            Kind::Edit(edited) => edited.summary().unwrap_or_default().into(),
            Kind::Failure(tried) => {
                let mut text = tried.error.clone().unwrap_or_default();
                if let Some(detail) = tried.detail.as_ref().filter(|detail| !detail.is_empty()) {
                    text.push('\n');
                    text.push_str(detail);
                }
                text
            }
            Kind::Call(called) => calls::source(called),
            Kind::Work | Kind::Rewind { .. } | Kind::Turn(_) => String::new(),
        }
    }

    /// Render the recorded node's head without searching its ancestry.
    fn node(&self, id: &Id, width: usize) -> Vec<Line> {
        let Some(entry) = self.nodes.get(id) else {
            return Vec::new();
        };

        let text = match &entry.node.kind {
            Kind::User(said) => {
                let (written, along) = parts(said);
                let mut lines = format::text(written, Style::Prompt, width);

                // What went with it is its detail: here, how much it is.
                if let Some(along) = along {
                    let amount = crate::page::count(along.lines().count(), "line");
                    let note = format!("sent along · {amount}");

                    lines.extend(format::text(&note, Style::Muted, width));
                }
                return lines;
            }
            Kind::Text(said) => {
                return format::markdown(said.content.as_deref().unwrap_or_default(), width);
            }
            Kind::Note(said) => said.content.clone().unwrap_or_default(),
            Kind::Thought(_) => "thought".into(),
            Kind::Call(called) => return calls::head(called, width),
            Kind::Failure(tried) => {
                let mut facts = vec![tried.error.as_deref().unwrap_or("UnknownError").to_owned()];
                if tried.http_status != 0 {
                    facts.push(tried.http_status.to_string());
                }
                if entry.retried {
                    facts.push("retried".into());
                }
                facts.join(" · ")
            }
            Kind::Edit(edited) => format::edit(edited),
            Kind::Work => entry.counts.summary(),
            Kind::Rewind { .. } => {
                let turns = crate::page::count(entry.counts.turns, "turn");
                format!("rewound · {turns} left behind")
            }
            Kind::Turn(_) => return Vec::new(),
        };

        format::text(&text, Style::Muted, width)
    }
}

/// A prompt in its two parts: what its sender wrote, and the text of
/// the files sent along with it, when there were any.
fn parts(said: &Message) -> (&str, Option<&str>) {
    let whole = said.content.as_deref().unwrap_or_default();
    let written = Message::written(whole, said.own);

    let along = &whole[written.len()..];
    let along = said.own.map(|_| along.trim_start_matches('\n'));

    (written, along)
}

impl Content<Key> for Lines<'_> {
    type Line = Line;

    /// A block's visible text, clipped or wrapped to the outline's content width.
    fn head(&self, key: &Key, width: usize) -> Vec<Line> {
        match key {
            Key::Node(id) => self.node(id, width),
            Key::Footer(id) => {
                let Some(index::Entry { node, .. }) = self.nodes.get(id) else {
                    return Vec::new();
                };
                let Kind::Turn(turn) = &node.kind else {
                    return Vec::new();
                };
                format::footer(turn, self.env, width)
            }
            Key::Thinking => format::text("thinking", Style::Muted, width),
            Key::Saying => format::markdown(&self.mirror.stream.text, width),
            Key::Queued(id) => self.queued.get(id).map_or_else(Vec::new, |text| {
                format::text(&format!("queued · {text}"), Style::Muted, width)
            }),
            Key::Between(id) => self.between.get(id).map_or_else(Vec::new, |counts| {
                format::text(&counts.summary(), Style::Muted, width)
            }),
            Key::Agents => format::text(self.agents, Style::Muted, width),
        }
    }

    /// An unfolded block's detail, retaining the same source and width bound.
    fn body(&self, key: &Key, width: usize) -> Vec<Line> {
        if *key == Key::Thinking {
            return format::text(&self.mirror.stream.reasoning, Style::Muted, width);
        }

        let id = match key {
            Key::Node(id) | Key::Footer(id) => id,
            _ => return Vec::new(),
        };
        let Some(entry) = self.nodes.get(id) else {
            return Vec::new();
        };

        match &entry.node.kind {
            Kind::User(said) => {
                let (_, along) = parts(said);

                format::text(along.unwrap_or_default(), Style::Muted, width)
            }
            Kind::Thought(said) => format::text(
                said.reasoning.as_deref().unwrap_or_default(),
                Style::Muted,
                width,
            ),
            Kind::Call(called) => calls::body(called, width),
            Kind::Failure(tried) => format::text(
                tried.detail.as_deref().unwrap_or_default(),
                Style::Muted,
                width,
            ),
            Kind::Edit(edited) => format::markdown(edited.summary().unwrap_or_default(), width),
            Kind::Turn(turn) if matches!(key, Key::Footer(_)) => {
                let End::Done(done) = &turn.end else {
                    return Vec::new();
                };
                format::ledger(turn, done, self.env, width)
            }
            _ => Vec::new(),
        }
    }
}
