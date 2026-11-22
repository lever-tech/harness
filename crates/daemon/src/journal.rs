//! What people did, as it came, and what they were told could not be.
//!
//! Each message that asks the owner for more than a look is kept as one
//! line of `journal.jsonl` in the state directory: when it came, from which
//! client, and the message itself, unchanged, as `up`. So is each answer
//! that says no, as `down`: what was refused, what failed, a session that
//! stopped on a fault. A client also says what the person did in it that
//! asks the owner for nothing (`did`: a command run, a session shown),
//! and that is kept the same way. A session's log is what the session
//! went through; this is what the person did, across all of them, and
//! what came of it that no log holds. The prompts written before are recalled from it,
//! and how a person works can be read from it. A connection that breaks
//! the protocol is closed without an answer, and that reason is kept too,
//! as `fault`.
//!
//! Nothing waits on it or fails for it: a line that cannot be written is
//! not, and one that no longer reads as a message is passed over.
use lh_core::error::Error;
use lh_host::{
    clock::Clock,
    file::{Directory, Open},
};
use lh_session::protocol::{Down, Event, Up};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::Mutex,
};

const NAME: &str = "journal.jsonl";

/// How far back from its end the journal is read for prompts.
const TAIL: u64 = 8 * 1024 * 1024;

/// The most prompts recalled, and the most bytes of them.
pub const PROMPTS: usize = 512;
const BYTES: usize = 256 * 1024;
/// Who a fault is kept for when the connection broke before it said which
/// client it was.
const UNIDENTIFIED: &str = "(unidentified)";

/// One line, as far as recall reads it.
#[derive(Deserialize)]
struct Entry {
    up: Up,
}

/// The journal of one owner. The default keeps nothing.
#[derive(Default)]
pub struct Journal {
    kept: Option<(Mutex<File>, Clock)>,
}

impl Journal {
    /// The journal in the state directory, begun if there is none. Where
    /// it cannot be opened nothing is kept, and nothing else changes.
    pub fn open(state: &Directory, clock: Clock) -> Self {
        let file = state.file(NAME, Open::Either).ok();

        Self {
            kept: file.map(|file| (Mutex::new(file), clock)),
        }
    }

    /// Keeps `line`, the message `up` as `client` sent it, when it asks
    /// for something to be done.
    pub fn took(&self, client: &str, up: &Up, line: &[u8]) {
        let Some((file, clock)) = &self.kept else {
            return;
        };
        if looks(up) {
            return;
        }

        keep(file, clock, client, "up", line);
    }

    /// Keeps `down`, what `client` is told, when it says that something
    /// could not be done.
    pub fn told(&self, client: &str, down: &Down) {
        let Some((file, clock)) = &self.kept else {
            return;
        };
        if !refuses(down) {
            return;
        }

        if let Ok(line) = serde_json::to_vec(down) {
            keep(file, clock, client, "down", &line);
        }
    }

    /// Keeps a fault of the protocol itself: a line that was no message, or
    /// one that could not be read whole. `client` is the one that sent it,
    /// where the connection was greeted first.
    pub fn fault(&self, client: Option<&str>, error: &Error) {
        let Some((file, clock)) = &self.kept else {
            return;
        };
        if let Ok(reason) = serde_json::to_vec(&error.report(false)) {
            keep(
                file,
                clock,
                client.unwrap_or(UNIDENTIFIED),
                "fault",
                &reason,
            );
        }
    }

    /// The prompts written before, the newest first, each once.
    pub fn prompts(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut bytes = 0;

        let lines = self.tail();
        let lines = lines.split(|byte| *byte == b'\n').rev();
        let prompts = lines.filter_map(|line| match serde_json::from_slice(line) {
            Ok(Entry {
                up: Up::Prompt { text, .. },
            }) => Some(text),
            _ => None,
        });

        prompts
            .filter(|text| seen.insert(text.clone()))
            .take(PROMPTS)
            .take_while(|text| {
                bytes += text.len();
                bytes <= BYTES
            })
            .collect()
    }

    /// The end of the journal, from where a line begins.
    fn tail(&self) -> Vec<u8> {
        let mut tail = Vec::new();
        let Some((file, _)) = &self.kept else {
            return tail;
        };
        let Ok(mut file) = file.lock() else {
            return tail;
        };

        let length = file.seek(SeekFrom::End(0)).unwrap_or(0);
        let from = length.saturating_sub(TAIL);

        if file.seek(SeekFrom::Start(from)).is_err() || file.read_to_end(&mut tail).is_err() {
            return Vec::new();
        }

        // Begun in the middle of a line, that line is not one.
        if from > 0 {
            let whole = tail.iter().position(|byte| *byte == b'\n');

            tail.drain(..whole.map_or(tail.len(), |at| at + 1));
        }
        tail
    }
}

/// Writes one line: when, who, and the message `line` under `name`.
fn keep(file: &Mutex<File>, clock: &Clock, client: &str, name: &str, line: &[u8]) {
    let at = clock.wall_ms();
    let head = format!(r#"{{"at":{at},"client":"{client}","{name}":"#);

    let mut entry = head.into_bytes();
    entry.extend_from_slice(line);
    entry.extend_from_slice(b"}\n");

    // Whole or not at all: one write, at the end.
    if let Ok(mut file) = file.lock()
        && file.seek(SeekFrom::End(0)).is_ok()
    {
        let _ = file.write_all(&entry);
    }
}

/// Whether `down` says that something could not be done.
fn refuses(down: &Down) -> bool {
    let event = match down {
        Down::Failed { .. } => return true,
        Down::Event { event, .. } => event,
        _ => return false,
    };

    matches!(event, Event::Refused { .. } | Event::Fault(_))
}

/// Whether `up` only looks: it asks to be shown something, and nothing is
/// different for it. What a later version adds is kept until it is named
/// here.
fn looks(up: &Up) -> bool {
    matches!(
        up,
        Up::Hello { .. }
            | Up::Watch
            | Up::Subscribe { .. }
            | Up::Leave { .. }
            | Up::Read { .. }
            | Up::Profiles { .. }
            | Up::Loadable { .. }
            | Up::Recall
    )
}
