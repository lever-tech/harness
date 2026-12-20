//! The conversation as a reader with little room takes it in.
//!
//! A log holds everything said and done, and nearly all of its bytes are
//! what calls gave back. Whoever goes on with the work needs first what was
//! asked and what was answered, then what was done, and what a call gave
//! only where it matters. So the chat reads at three depths, each naming
//! the next: the overview (`/chat`) has every turn's messages, cut to a
//! budget; a turn (`/chat/N`) has its messages whole and a line for each
//! call; a call's number gives its output.
//!
//! A refresh writes the overview into the context it begins, in place of
//! the messages it leaves out. No model writes any of it: the text is the
//! record, cut, so it costs no request, cannot fail and says nothing the
//! log does not.
use crate::{conversation::ToolResult, text, tool::Builtin};
use serde_json::Value;
use std::fmt::Write;

/// The most bytes the overview has. Of 180 compactions measured, the
/// overview with every message at its first cut was under this in 151, and
/// lost part of a user's message in 10.
pub const OVERVIEW: usize = 24_000;
/// The most lines of work a refresh shows: the calls nearest to it.
const WORK: usize = 30;
/// The most bytes of a command or a remark that a line of work shows.
const LINE: usize = 110;
/// The most bytes of a command that a line of a turn shows.
const WIDE: usize = 160;
/// The most bytes of the last reasoning a refresh shows.
const THOUGHT: usize = 600;
/// A text this much over its cut is left whole: the mark would save nothing.
const SLACK: usize = 60;

/// A turn of the chat: what was sent, and all that answering it took.
pub struct Turn<'a> {
    pub number: u64,
    pub items: Vec<Item<'a>>,
    /// How it ended, where it has: nothing while it runs.
    pub ended: Option<&'static str>,
}

/// One thing said or done in a turn, in the order of the log.
pub enum Item<'a> {
    /// What somebody sent: the prompt, or a message while the turn ran.
    Sent {
        text: &'a str,
        /// The files sent along that the model looks at, as a list calls them.
        files: Vec<&'a str>,
        /// The bytes of text that files sent along added after `text`.
        attached: usize,
    },
    /// A reply's readable reasoning.
    Thought(&'a str),
    /// What a reply said beside its calls.
    Said(&'a str),
    Call {
        /// Its place among every call of the session: what `read` takes.
        ordinal: usize,
        tool: &'a str,
        arguments: &'a str,
        result: Option<&'a ToolResult>,
    },
    /// A reply that made no call: what the model answered.
    Answer(&'a str),
    /// What the harness told the conversation: a child's turn that ended.
    Told(&'a str),
    /// The context was refreshed here.
    Refreshed,
}

/// How much of each message a turn shows in the overview: the bytes kept
/// at the start and at the end of what was sent, and of what was answered.
struct Detail {
    sent: (usize, usize),
    answer: (usize, usize),
}

/// From the most to the least. An answer keeps more of its end than of its
/// start: the end is where it asks, and the next message answers that.
const DETAIL: [Detail; 5] = [
    Detail {
        sent: (3000, 1000),
        answer: (800, 1600),
    },
    Detail {
        sent: (1400, 400),
        answer: (300, 500),
    },
    Detail {
        sent: (1400, 400),
        answer: (0, 300),
    },
    Detail {
        sent: (600, 200),
        answer: (0, 0),
    },
    Detail {
        sent: (240, 0),
        answer: (0, 0),
    },
];

/// The detail the newest answer starts at, and every other turn.
const NEWEST: usize = 0;
const OLDER: usize = 1;

const REFRESHED: &str = "Context was refreshed";
const LEFT: &str =
    "the earlier messages are no longer in view, and the workspace is as the work left it.";
const WHOLE: &str = "replies shortened (`read` of `/chat/N` gives turn N whole)";
const RECORDS: &str = "The records say what was so when they were written: check the workspace before relying on one.";

/// What a context begins with when a refresh leaves a task unfinished:
/// the conversation before the message the context keeps.
pub fn before(turns: &[Turn<'_>]) -> String {
    let head = format!("{REFRESHED} while this task was in progress: {LEFT}");

    if turns.is_empty() {
        return head;
    }

    let chat = overview(turns, OVERVIEW);

    format!("{head} The conversation before the message below, {WHOLE}:\n\n{chat}")
}

/// What follows the message a refresh keeps: the work done for it so far,
/// the calls nearest to the refresh, and where the rest is. `items` are
/// those of turn `number` after that message. Nothing where nothing was
/// done for it yet: the message itself says what is asked.
pub fn after(number: u64, items: &[Item<'_>]) -> Option<String> {
    let mut out = work(number, items);

    if out.is_empty() {
        return None;
    }

    let _ = write!(out, "The task continues from here. {RECORDS}");

    Some(out)
}

/// What a context is when a refresh finds no task in progress: the whole
/// conversation, and nothing kept but a message nothing was done for yet.
pub fn settled(turns: &[Turn<'_>]) -> String {
    if turns.is_empty() {
        return format!("{REFRESHED}: {LEFT}");
    }

    let chat = overview(turns, OVERVIEW);

    format!("{REFRESHED}: {LEFT} The conversation so far, {WHOLE}:\n\n{chat}\n\n{RECORDS}")
}

/// `/chat`: every turn's messages, within `budget` bytes. The newest answer
/// has the most of its text, and the oldest turns lose theirs first: what
/// was answered before what was sent. Past the least detail the middle
/// turns are left out, and a line says which.
pub fn overview(turns: &[Turn<'_>], budget: usize) -> String {
    let answered = |turn: &&Turn<'_>| {
        turn.items
            .iter()
            .any(|item| matches!(item, Item::Answer(_)))
    };
    let newest = turns.iter().rev().find(answered).map(|turn| turn.number);

    let mut levels: Vec<usize> = turns
        .iter()
        .map(|turn| match Some(turn.number) == newest {
            true => NEWEST,
            false => OLDER,
        })
        .collect();
    let mut briefs: Vec<String> = turns
        .iter()
        .zip(&levels)
        .map(|(turn, level)| brief(turn, &DETAIL[*level]))
        .collect();

    let size = |briefs: &[String]| {
        let text: usize = briefs.iter().map(String::len).sum();

        text + 2 * briefs.len().saturating_sub(1)
    };
    let floor = DETAIL.len() - 1;

    while size(&briefs) > budget {
        // The oldest turn at the most detail goes down a level; the newest
        // answer only once every other turn is at the least.
        let older = (0..turns.len()).filter(|at| levels[*at] >= OLDER && levels[*at] < floor);
        let lowest = older.clone().map(|at| levels[at]).min();
        let next = match lowest {
            Some(level) => older.clone().find(|at| levels[*at] == level),
            None => (0..turns.len()).find(|at| levels[*at] < floor),
        };

        let Some(at) = next else {
            break;
        };

        levels[at] += 1;
        briefs[at] = brief(&turns[at], &DETAIL[levels[at]]);
    }

    if size(&briefs) <= budget {
        return briefs.join("\n\n");
    }

    ends(turns, &briefs, budget)
}

/// The first turn and the newest that fit `budget` with it, where even the
/// least detail of every turn does not: the turns between are named.
fn ends(turns: &[Turn<'_>], briefs: &[String], budget: usize) -> String {
    let gap = |from: u64, to: u64| {
        format!("[… turns {from} to {to} are not shown: `/chat/N` gives each …]")
    };
    let widest = gap(u64::MAX, u64::MAX).len() + 4;

    let mut used = briefs[0].len() + widest;
    let mut from = briefs.len();

    while from > 1 && used + briefs[from - 1].len() + 2 <= budget {
        from -= 1;
        used += briefs[from].len() + 2;
    }

    let mut parts = vec![text::prefix(&briefs[0], budget.saturating_sub(widest)).to_owned()];

    if from > 1 {
        parts.push(gap(turns[1].number, turns[from - 1].number));
    }
    parts.extend(briefs[from..].iter().cloned());

    parts.join("\n\n")
}

/// A turn in the overview: each message it has, cut to `detail`, and how
/// many calls an answer took.
fn brief(turn: &Turn<'_>, detail: &Detail) -> String {
    let number = turn.number;
    let whole = format!("/chat/{number}");
    let mut lines = Vec::new();
    let mut calls = 0;
    let mut sent = 0;
    let mut open = true;

    for item in &turn.items {
        match item {
            Item::Sent {
                text,
                files,
                attached,
            } => {
                let who = match sent {
                    0 => "user",
                    _ => "user (while working)",
                };
                let mut line = format!("[{number}] {who}: {}", cut(text, detail.sent, &whole));

                line.push_str(&along(files, *attached, " (", ")"));

                lines.push(line);
                sent += 1;
                calls = 0;
                open = true;
            }
            Item::Call { .. } => calls += 1,
            Item::Answer(text) => {
                let took = match calls {
                    0 => String::new(),
                    1 => " (1 call)".into(),
                    calls => format!(" ({calls} calls)"),
                };

                lines.push(format!(
                    "[{number}] assistant{took}: {}",
                    cut(text, detail.answer, &whole)
                ));
                calls = 0;
                open = false;
            }
            Item::Thought(_) | Item::Said(_) | Item::Told(_) | Item::Refreshed => {}
        }
    }

    if open {
        let how = match turn.ended {
            Some(ended) => format!("{ended} after {}, no answer", counted(calls)),
            None => format!("{} so far", counted(calls)),
        };

        lines.push(format!("[{number}] {how}"));
    }

    lines.join("\n")
}

/// `/chat/N`: the turn's messages whole, and a line for each call with its
/// number, what it ran and how it ended. Reasoning and what calls gave
/// stay where they are: the log has the one, a call's number the other.
pub fn turn(turn: &Turn<'_>) -> String {
    let number = turn.number;
    let mut out = String::new();
    let mut sent = 0;
    let mut last = None;

    for item in &turn.items {
        match item {
            Item::Sent {
                text,
                files,
                attached,
            } => {
                let who = match sent {
                    0 => "user",
                    _ => "user (while working)",
                };
                let _ = writeln!(out, "[{number}] {who}:\n{}", text.trim());

                out.push_str(&along(files, *attached, "", "\n"));

                sent += 1;
            }
            Item::Call { .. } => {
                let _ = writeln!(out, "{}", call(item, WIDE, &mut last));
            }
            Item::Said(text) => {
                let _ = writeln!(out, "assistant: {}", text.trim());
            }
            Item::Answer(text) => {
                let _ = writeln!(out, "[{number}] assistant:\n{}", text.trim());
            }
            Item::Told(text) => {
                let _ = writeln!(out, "harness: {}", line(text, WIDE));
            }
            Item::Refreshed => out.push_str("— context refreshed —\n"),
            Item::Thought(_) => {}
        }
    }

    if let Some(ended) = turn.ended
        && !matches!(turn.items.last(), Some(Item::Answer(_)))
    {
        let _ = writeln!(out, "[{number}] {ended}");
    }

    out
}

/// The work a refresh shows of turn `number`: how many calls `items` made,
/// a line for each of the last, what the model said between them, and the
/// reasoning it ended on. Nothing where nothing was said or done.
fn work(number: u64, items: &[Item<'_>]) -> String {
    let mut lines = Vec::new();
    let mut calls = 0;
    let mut last = None;
    let mut thought = None;

    for item in items {
        match item {
            Item::Call { .. } => {
                calls += 1;
                lines.push((true, call(item, LINE, &mut last)));
            }
            Item::Said(text) => {
                lines.push((false, format!("      said: {}", line(text, 3 * LINE))))
            }
            Item::Answer(text) => {
                lines.push((false, format!("      answered: {}", line(text, 3 * LINE))));
            }
            Item::Told(text) => lines.push((false, format!("      harness: {}", line(text, LINE)))),
            Item::Refreshed => lines.push((false, "      — context refreshed —".into())),
            Item::Thought(text) => thought = Some(*text),
            Item::Sent { .. } => {}
        }
    }

    if lines.is_empty() {
        return String::new();
    }

    let shown = &lines[lines.len().saturating_sub(WORK)..];
    let listed = shown.iter().filter(|(is_call, _)| *is_call).count();
    let which = match listed == calls {
        true => String::new(),
        false => format!(", the last {listed} below"),
    };

    let mut out = match calls {
        0 => format!(
            "Said for the message above before the refresh \
             (`read` of `/chat/{number}` gives it whole):\n"
        ),
        calls => format!(
            "Work for the message above before the refresh: {}{which} \
             (`read` of `/chat/{number}` lists them all, `read` of a call's number gives its output).\n",
            counted(calls)
        ),
    };

    for (_, text) in shown {
        let _ = writeln!(out, "{text}");
    }

    if let Some(thought) = thought {
        let _ = writeln!(
            out,
            "Last reasoning recorded:\n{}",
            end(thought.trim(), THOUGHT)
        );
    }

    out
}

/// A call's line: its number, what it ran within `width` bytes, and how it
/// ended. A command that begins by changing to the directory the call
/// before it changed to says `…` for that, so the line has what differs.
fn call(item: &Item<'_>, width: usize, last: &mut Option<String>) -> String {
    let Item::Call {
        ordinal,
        tool,
        arguments,
        result,
    } = item
    else {
        return String::new();
    };

    let ran = ran(tool, arguments, last);

    let how = match result {
        Some(result) => {
            let mut how = result.headline();

            if let Some(seconds) = result.elapsed_ms.map(|ms| ms / 1000).filter(|s| *s >= 10) {
                let _ = write!(how, ", {seconds}s");
            }

            let _ = write!(how, ", {}", size(result.output_bytes));

            how
        }
        None => "no result".into(),
    };

    format!("{ordinal:>4}  {}  → {how}", line(&ran, width))
}

/// What a call ran, as its arguments say it: a command and what it read,
/// a server's tool, a message to a child. `last` is the directory the
/// command before it changed to, and becomes the one this changes to.
fn ran(tool: &str, arguments: &str, last: &mut Option<String>) -> String {
    let before = last.take();

    let Ok(Value::Object(given)) = serde_json::from_str::<Value>(arguments) else {
        return format!("{tool} {arguments}");
    };
    let word = |name: &str| given.get(name).and_then(Value::as_str).unwrap_or_default();

    match Builtin::named(tool) {
        Some(Builtin::Mcp) => format!("mcp {} {}", word("server"), word("tool")),
        Some(Builtin::Agent) => {
            format!(
                "agent {} {}: {}",
                word("action"),
                word("name"),
                word("prompt")
            )
        }
        None => {
            // `load` is what `read` was called, and old logs say it.
            let read = match given.get("read").or_else(|| given.get("load")) {
                Some(Value::String(name)) => name.clone(),
                Some(Value::Array(names)) => {
                    let names: Vec<_> = names.iter().filter_map(Value::as_str).collect();

                    names.join(",")
                }
                _ => String::new(),
            };
            let shell = match tool {
                "shell" => String::new(),
                other => format!("{other}: "),
            };

            let command = match moved(word("command")) {
                Some((directory, rest)) => {
                    *last = Some(directory.to_owned());

                    match before.as_deref() == Some(directory) {
                        true => format!("… {rest}"),
                        false => word("command").to_owned(),
                    }
                }
                None => word("command").to_owned(),
            };

            match (read.as_str(), command.as_str()) {
                ("", command) => format!("{shell}{command}"),
                (read, "") => format!("{shell}read {read}"),
                (read, command) => format!("{shell}read {read} | {command}"),
            }
        }
    }
}

/// The directory a command first changes to, and the rest of it.
fn moved(command: &str) -> Option<(&str, &str)> {
    let rest = command.strip_prefix("cd ")?;
    let (directory, rest) = rest.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("&&").or_else(|| rest.strip_prefix(';'))?;

    Some((directory, rest.trim_start()))
}

/// `text` on one line of at most `limit` bytes, safe to print.
fn line(text: &str, limit: usize) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    let joined = text::escape(&words.join(" "), &[]);

    if joined.len() <= limit {
        return joined;
    }

    format!("{}…", text::prefix(&joined, limit))
}

/// `text` with at most `keep.0` bytes of its start and `keep.1` of its end,
/// and between them how much is left out and where the whole is.
fn cut(text: &str, keep: (usize, usize), whole: &str) -> String {
    let text = text.trim();
    let (head, tail) = keep;

    if text.len() <= head + tail + SLACK {
        return text.to_owned();
    }

    if head + tail == 0 {
        return format!("[{}: {whole}]", size(text.len()));
    }

    let left = size(text.len() - head - tail);
    let start = text::prefix(text, head).trim_end();
    let finish = end(text, tail);

    format!("{start}\n[… {left} cut: {whole} …]\n{finish}")
        .trim()
        .to_owned()
}

/// The longest end of `text` within `limit` bytes.
fn end(text: &str, limit: usize) -> &str {
    let mut start = text.len().saturating_sub(limit);

    while !text.is_char_boundary(start) {
        start += 1;
    }

    text[start..].trim_start()
}

/// What was sent along with a message, between `open` and `close`:
/// nothing where nothing was.
fn along(files: &[&str], attached: usize, open: &str, close: &str) -> String {
    let mut parts = Vec::new();

    if !files.is_empty() {
        parts.push(format!("files: {}", files.join(", ")));
    }

    if attached > 0 {
        parts.push(format!("{} of attached text", size(attached)));
    }

    match parts.is_empty() {
        true => String::new(),
        false => format!("{open}{}{close}", parts.join("; ")),
    }
}

fn counted(calls: usize) -> String {
    match calls {
        1 => "1 call".into(),
        calls => format!("{calls} calls"),
    }
}

fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests;
