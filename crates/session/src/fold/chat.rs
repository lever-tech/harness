//! The chat: the turns on the path to where the conversation stands.
//!
//! A context is what requests send, and an edit or a refresh may leave
//! nearly all of the conversation out of it. The chat is what was said and
//! done whatever the context holds: every turn on the way to where the
//! conversation stands ([`Rewinds`]). `lh_core::chat` says how it reads.
use super::State;
use lh_client::{
    path::Rewinds,
    record::{Entry, Outcome, Seq, Source},
};
use lh_core::{
    chat::{self, Item, Progress, Turn},
    conversation::{Message, ToolResult},
};
use std::{collections::BTreeMap, ops::Range};

/// What a record put into a turn.
#[derive(Clone, Copy)]
enum Part {
    /// A message: what somebody sent, a reply, a result.
    Message,
    /// A note that told the conversation a child's turn ended.
    Told,
    /// A refresh began the next context.
    Refreshed,
}

#[derive(Clone)]
struct Held {
    number: u64,
    from: Seq,
    parts: Vec<(Seq, Part)>,
    /// The record that ended it, and how.
    ended: Option<(Seq, &'static str)>,
}

#[derive(Default)]
pub(super) struct Chat {
    /// Every turn of the log, those a rewind left as well.
    turns: Vec<Held>,
    rewinds: Rewinds,
}

impl Chat {
    pub(super) fn started(&mut self, seq: Seq, number: u64) {
        self.turns.push(Held {
            number,
            from: seq,
            parts: Vec::new(),
            ended: None,
        });
    }

    /// Record `seq` wrote `message` into the running turn. A note that
    /// delivers nothing says what the session works with, which is no part
    /// of the chat.
    pub(super) fn message(&mut self, seq: Seq, message: &Message, delivers: bool) {
        let part = match message {
            Message::Note(_) if delivers => Part::Told,
            Message::Note(_) => return,
            _ => Part::Message,
        };

        self.part(seq, part);
    }

    pub(super) fn refreshed(&mut self, seq: Seq) {
        self.part(seq, Part::Refreshed);
    }

    fn part(&mut self, seq: Seq, part: Part) {
        if let Some(turn) = self.turns.last_mut()
            && turn.ended.is_none()
        {
            turn.parts.push((seq, part));
        }
    }

    pub(super) fn done(&mut self, seq: Seq, outcome: Outcome) {
        let how = match outcome {
            Outcome::Completed => "completed",
            Outcome::ApprovalRequired => "stopped for an approval",
            Outcome::Cancelled => "cancelled",
            Outcome::Failed => "failed",
        };

        if let Some(turn) = self.turns.last_mut() {
            turn.ended = Some((seq, how));
        }
    }

    /// The path is again what it was after record `to`.
    pub(super) fn rewound(&mut self, seq: Seq, to: Seq) {
        self.rewinds.push(seq, to);
    }

    /// The turns a reader is shown: those on the path in which something was
    /// said or done. A turn that only refreshed the context has nothing to
    /// read, and one the path left before its end stops there.
    fn shown(&self) -> Vec<Held> {
        let path = self.rewinds.path(Seq::MAX);
        let on = |seq: Seq| path.iter().any(|span: &Range<Seq>| span.contains(&seq));
        let said = |(_, part): &(Seq, Part)| !matches!(part, Part::Refreshed);

        (self.turns.iter())
            .filter(|turn| on(turn.from))
            .map(|turn| {
                let mut turn = turn.clone();

                turn.parts.retain(|(seq, _)| on(*seq));
                if let Some((seq, how)) = &mut turn.ended
                    && !on(*seq)
                {
                    *how = "rewound";
                }
                turn
            })
            .filter(|turn| turn.parts.iter().any(said))
            .collect()
    }
}

/// Where the last message somebody sent is among `turns`: the turn that has
/// it, how many parts of that turn come before it, and its record.
fn last_sent(turns: &[Held], typed: impl Fn(Seq) -> bool) -> Option<(usize, usize, Seq)> {
    for (at, turn) in turns.iter().enumerate().rev() {
        for (index, (seq, part)) in turn.parts.iter().enumerate().rev() {
            if matches!(part, Part::Message) && typed(*seq) {
                return Some((at, index, *seq));
            }
        }
    }

    None
}

impl State {
    /// What the chat reads as: its overview, or turn `number` whole. `None`
    /// where the path has no such turn.
    pub fn chat(&self, number: Option<u64>) -> Option<String> {
        let shown = self.chat.shown();

        let Some(number) = number else {
            let turns: Vec<_> = shown.iter().map(|turn| self.turn_of(turn, ..)).collect();

            return Some(chat::overview(&turns, chat::OVERVIEW));
        };

        let held = shown.iter().find(|turn| turn.number == number)?;

        Some(chat::turn(&self.turn_of(held, ..)))
    }

    /// The numbers of the turns the chat has, the oldest first.
    pub fn chat_turns(&self) -> Vec<u64> {
        self.chat.shown().iter().map(|turn| turn.number).collect()
    }

    /// The context a refresh begins: what the session works with, then
    /// where the conversation is. Where the conversation ends on an answer
    /// nothing is unfinished, and that is all of it. Where it does not, the
    /// last message somebody sent follows as it was sent.
    pub fn refresh(&self) -> Vec<Entry> {
        let (text, keep) = self.refreshed();
        let note = |text: String| Entry::New(Box::new(Message::note(text)));

        let mut entries = Vec::new();

        entries.extend(self.note_in(keep).map(note));
        entries.push(note(text));
        entries.extend(keep.map(Entry::Keep));

        entries
    }

    /// What a refresh writes, and the message it keeps.
    fn refreshed(&self) -> (String, Option<Source>) {
        let shown = self.chat.shown();
        let typed = |seq| self.message_at(seq).is_some_and(Message::typed);
        let settled = (chat::refreshed(None), None);

        let Some((at, index, seq)) = last_sent(&shown, typed) else {
            return settled;
        };

        let held = &shown[at];
        let mut before = self.turn_of(held, ..index).items;
        let mut after = self.turn_of(held, index + 1..).items;

        for later in &shown[at + 1..] {
            after.extend(self.turn_of(later, ..).items);
        }

        let answered = |item: &Item<'_>| matches!(item, Item::Answer(_));
        let called = |item: &Item<'_>| matches!(item, Item::Call { .. });
        let last = after
            .iter()
            .rev()
            .find(|item| answered(item) || called(item));

        if last.is_some_and(answered) {
            return settled;
        }

        let keep = Some(Source::record(seq));
        let worked = |item: &Item<'_>| !matches!(item, Item::Sent { .. } | Item::Refreshed);

        // A message that begins a turn nothing was done for yet interrupts
        // no task: it is the next thing asked.
        if index == 0 && !after.iter().any(worked) {
            return (chat::refreshed(None), keep);
        }

        before.extend(after);

        let progress = Progress {
            from: held.number,
            to: shown.last().map_or(held.number, |turn| turn.number),
            calls: before.iter().filter(|item| called(item)).count(),
        };

        (chat::refreshed(Some(&progress)), keep)
    }

    fn message_at(&self, seq: Seq) -> Option<&Message> {
        let (message, _) = self.messages.get(&Source::record(seq))?;

        Some(message)
    }

    /// The parts of `held` in `range` as a reader takes them. A part of a
    /// turn that stops short has not ended.
    fn turn_of(&self, held: &Held, range: impl std::ops::RangeBounds<usize>) -> Turn<'_> {
        let whole = matches!(range.end_bound(), std::ops::Bound::Unbounded);
        let parts = &held.parts[(range.start_bound().cloned(), range.end_bound().cloned())];

        let mut results: BTreeMap<&str, &ToolResult> = BTreeMap::new();

        for (seq, _) in &held.parts {
            if let Some(Message::Tool(tool)) = self.message_at(*seq) {
                results.insert(&tool.tool_call_id, &tool.result);
            }
        }

        let mut items = Vec::new();

        for (seq, part) in parts {
            let message = self.message_at(*seq);

            match (part, message) {
                (Part::Refreshed, _) => items.push(Item::Refreshed),
                (Part::Told, Some(Message::Note(text))) => items.push(Item::Told(text)),
                (Part::Message, Some(Message::User(user))) => {
                    let text = Message::written(&user.content, user.own);

                    items.push(Item::Sent {
                        text,
                        files: user.files.iter().map(|file| file.called()).collect(),
                        attached: user.content.len() - text.len(),
                    });
                }
                (Part::Message, Some(Message::Assistant(reply))) => {
                    let said = reply.content.as_deref().map(str::trim).unwrap_or_default();

                    // What a reply showed before it broke off is no answer.
                    let answer = reply.tool_calls.is_empty() && !self.broken(Source::record(*seq));

                    if !said.is_empty() && !answer {
                        items.push(Item::Said(said));
                    }

                    for (index, call) in reply.tool_calls.iter().enumerate() {
                        let Some(ordinal) = self.names.site(Source::record(*seq), index) else {
                            continue;
                        };

                        items.push(Item::Call {
                            ordinal,
                            tool: &call.function.name,
                            arguments: &call.function.arguments,
                            result: results.get(call.id.as_str()).copied(),
                        });
                    }

                    if !said.is_empty() && answer {
                        items.push(Item::Answer(said));
                    }
                }
                _ => {}
            }
        }

        Turn {
            number: held.number,
            items,
            ended: held.ended.filter(|_| whole).map(|(_, how)| how),
        }
    }
}
