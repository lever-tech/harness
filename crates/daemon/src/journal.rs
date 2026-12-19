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
    file::{self, Directory, Open},
};
use lh_session::protocol::{Down, Event, Recalled, Up};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};

pub const NAME: &str = "journal.jsonl";

/// Journal files larger than this are compacted to the last `TAIL` bytes on
/// daemon startup, under the exclusive state-directory lock.
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// How far back from its end the journal is read for prompts, and how much
/// of the tail is kept when compacting an oversized journal.
pub const TAIL: u64 = 8 * 1024 * 1024;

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

struct Kept {
    dir: Directory,
    file: Mutex<File>,
    clock: Clock,
}

/// The journal of one owner. The default keeps nothing. A handle to it is as
/// good as the journal itself: every line of it goes through one file.
#[derive(Default, Clone)]
pub struct Journal {
    kept: Option<Arc<Kept>>,
}

impl Journal {
    /// Compacts `journal.jsonl` to its last `TAIL` bytes (starting on a whole
    /// line) when it exceeds `MAX_BYTES`. Call on daemon startup while holding
    /// the exclusive state-directory lock, before `Journal::open`.
    pub fn cap(state: &Directory) {
        let Ok(mut file) = state.file(NAME, Open::Read) else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        if meta.len() <= MAX_BYTES {
            return;
        }

        let Ok(tail) = read_tail(&mut file, meta.len()) else {
            return;
        };
        let _ = file::replace_with(state, NAME, &[&tail]);
    }

    /// The journal in the state directory, begun if there is none. Where
    /// it cannot be opened nothing is kept, and nothing else changes.
    pub fn open(state: &Directory, clock: Clock) -> Self {
        let kept = state.try_clone().ok().and_then(|dir| {
            let file = dir.file(NAME, Open::Either).ok()?;
            Some(Arc::new(Kept {
                dir,
                file: Mutex::new(file),
                clock,
            }))
        });

        Self { kept }
    }

    /// Keeps `line`, the message `up` as `client` sent it, when it asks
    /// for something to be done.
    pub fn took(&self, client: &str, up: &Up, line: &[u8]) {
        let Some(kept) = &self.kept else {
            return;
        };
        if looks(up) {
            return;
        }

        // An upload is the person's own bytes: the journal keeps what it
        // was, never the base64 that carried it.
        if let Up::Upload {
            session,
            name,
            data,
            ..
        } = up
        {
            let normal = serde_json::json!({
                "type": "upload",
                "session": session,
                "name": name,
                "bytes": carried(data),
            });

            // A string and a count make a line of JSON, so what cannot be
            // kept is nothing: the journal is never what stops a session,
            // and the base64 is never what it falls back to.
            let Ok(line) = serde_json::to_vec(&normal) else {
                return;
            };

            keep(&kept.file, &kept.clock, client, "up", &line);
            return;
        }

        keep(&kept.file, &kept.clock, client, "up", line);
    }

    /// Keeps `text` as a prompt nobody sent: one dropped from a draft before
    /// it was sent, or one the owner holds no more because another save said
    /// nothing of it. Nothing a person typed is dropped without a copy here.
    pub fn unsent(&self, client: &str, session: &str, text: &str) {
        let Some(kept) = &self.kept else {
            return;
        };
        if text.is_empty() {
            return;
        }

        let up = Up::Unsent {
            session: session.to_owned(),
            text: text.to_owned(),
        };
        let Ok(line) = serde_json::to_vec(&up) else {
            return;
        };

        keep(&kept.file, &kept.clock, client, "up", &line);
    }

    /// Keeps `down`, what `client` is told, when it says that something
    /// could not be done.
    pub fn told(&self, client: &str, down: &Down) {
        let Some(kept) = &self.kept else {
            return;
        };
        if !refuses(down) {
            return;
        }

        if let Ok(line) = serde_json::to_vec(down) {
            keep(&kept.file, &kept.clock, client, "down", &line);
        }
    }

    /// Keeps a fault of the protocol itself: a line that was no message, or
    /// one that could not be read whole. `client` is the one that sent it,
    /// where the connection was greeted first.
    pub fn fault(&self, client: Option<&str>, error: &Error) {
        let Some(kept) = &self.kept else {
            return;
        };
        if let Ok(reason) = serde_json::to_vec(&error.report(false)) {
            keep(
                &kept.file,
                &kept.clock,
                client.unwrap_or(UNIDENTIFIED),
                "fault",
                &reason,
            );
        }
    }

    /// The prompts written before, the newest first, each once: those a
    /// session took, and those dropped from a draft before one did.
    ///
    /// Opens a separate read-only file handle via the held directory fd so
    /// recall never contends with the write mutex held by `took`/`told`/`fault`.
    pub fn prompts(&self) -> Vec<Recalled> {
        let mut seen = BTreeSet::new();
        let mut bytes = 0;

        let lines = self.tail();
        let lines = lines.split(|byte| *byte == b'\n').rev();
        let prompts = lines.filter_map(|line| match serde_json::from_slice(line) {
            Ok(Entry {
                up: Up::Prompt { text, .. },
            }) => Some(Recalled::sent(text)),
            Ok(Entry {
                up: Up::Unsent { text, .. },
            }) => Some(Recalled { text, unsent: true }),
            _ => None,
        });

        prompts
            .filter(|prompt| seen.insert(prompt.text.clone()))
            .take(PROMPTS)
            .take_while(|prompt| {
                bytes += prompt.text.len();
                bytes <= BYTES
            })
            .collect()
    }

    /// The end of the journal, from where a line begins.
    fn tail(&self) -> Vec<u8> {
        let Some(kept) = &self.kept else {
            return Vec::new();
        };
        let Ok(mut file) = kept.dir.file(NAME, Open::Read) else {
            return Vec::new();
        };
        let Ok(length) = file.seek(SeekFrom::End(0)) else {
            return Vec::new();
        };

        read_tail(&mut file, length).unwrap_or_default()
    }
}

/// Reads at most `TAIL` bytes from the end of `file`, trimmed to the first
/// complete line when starting mid-file.
fn read_tail(file: &mut File, length: u64) -> io::Result<Vec<u8>> {
    let mut tail = Vec::new();
    let from = length.saturating_sub(TAIL);

    file.seek(SeekFrom::Start(from))?;
    file.take(TAIL).read_to_end(&mut tail)?;

    // Begun in the middle of a line, that line is not one.
    if from > 0 {
        let whole = tail.iter().position(|byte| *byte == b'\n');

        tail.drain(..whole.map_or(tail.len(), |at| at + 1));
    }
    Ok(tail)
}

/// Writes one line: when, who, and the message `line` under `name`. The
/// line is JSON whatever `client` holds: it is written as a string of it,
/// never trusted to be one already.
fn keep(file: &Mutex<File>, clock: &Clock, client: &str, name: &str, line: &[u8]) {
    let at = clock.wall().millis();
    let client = serde_json::Value::from(client);
    let head = format!(r#"{{"at":{at},"client":{client},"{name}":"#);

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
    match down {
        Down::Failed { .. } => true,
        Down::Event { event, .. } => matches!(event, Event::Fault(_)),
        _ => false,
    }
}

/// The bytes `data`, standard base64, carries: what the line that replaces
/// an upload's says, without holding any of them.
fn carried(data: &str) -> usize {
    let padding = data.len() - data.trim_end_matches('=').len();

    (data.len() / 4 * 3).saturating_sub(padding.min(2))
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
            | Up::Models { .. }
            | Up::Loadable { .. }
            | Up::Recall { .. }
            // What is typed and not sent is kept beside its session, whole:
            // a journal line for every pause would hold a person's draft
            // twice, and this is not where the person's unsent text lives.
            | Up::Draft { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prompts_does_not_contend_with_write_lock() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let journal = Journal::open(&state, Clock::test(None));

        let prompt = Up::Prompt {
            tag: 1,
            session: "s1".into(),
            key: 1,
            text: "remembered".into(),
            load: Vec::new(),
            files: Vec::new(),
        };
        let line = serde_json::to_vec(&prompt).unwrap();
        journal.took("0123456789abcdef", &prompt, &line);

        // Holding the write mutex must not block `prompts()`.
        let _guard = journal.kept.as_ref().unwrap().file.lock().unwrap();
        assert_eq!(journal.prompts(), vec![Recalled::sent("remembered")]);
    }

    #[test]
    fn a_line_is_json_whatever_its_client_is_called() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let journal = Journal::open(&state, Clock::test(None));
        let client = "a\"b\\c\nd";

        journal.unsent(client, "s1", "typed");

        let kept = String::from_utf8(fs::read(state.path().join(NAME)).unwrap()).unwrap();
        assert_eq!(kept.matches('\n').count(), 1, "one line: {kept:?}");
        let entry: serde_json::Value = serde_json::from_str(kept.trim_end()).unwrap();
        assert_eq!(entry["client"], client);
        assert_eq!(entry["up"]["text"], "typed");
    }

    #[test]
    fn an_upload_is_kept_without_a_byte_of_it() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let journal = Journal::open(&state, Clock::test(None));
        let png = b"\x89PNG\r\n\x1a\nthe bytes";
        let data = lh_core::base64::standard(png);
        let upload = Up::Upload {
            tag: 3,
            session: "s1".into(),
            name: "shot.png".into(),
            data: data.clone(),
        };
        let line = serde_json::to_vec(&upload).unwrap();
        journal.took("0123456789abcdef", &upload, &line);

        let kept = String::from_utf8(fs::read(state.path().join(NAME)).unwrap()).unwrap();
        assert!(!kept.contains("\"data\""), "{kept}");
        assert!(
            !kept.contains(&data),
            "no base64 reaches the journal: {kept}"
        );
        assert!(!kept.contains("iVBORw0KGgo"), "{kept}");

        // What it was is still said: which session, which file, how much.
        let entry: serde_json::Value = serde_json::from_str(kept.trim_end()).unwrap();
        assert_eq!(
            entry["up"],
            serde_json::json!({
                "type": "upload",
                "session": "s1",
                "name": "shot.png",
                "bytes": png.len(),
            })
        );
    }

    #[test]
    fn cap_leaves_at_limit_and_compacts_over_limit_to_tail_on_line_boundary() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let path = state.path().join(NAME);

        // Exactly at MAX_BYTES: untouched.
        let exact = vec![b'a'; MAX_BYTES as usize];
        file::create_file(&path, &exact).unwrap();
        Journal::cap(&state);
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES);

        // Over MAX_BYTES: compacted to <= TAIL, starting on a whole line and
        // preserving the newest prompt at the end.
        let padding_line = format!(
            r#"{{"at":1,"client":"0123456789abcdef","up":{{"type":"did","what":"{}"}}}}"#,
            "x".repeat(4000)
        ) + "\n";
        let mut big = Vec::with_capacity(MAX_BYTES as usize + 8192);
        while (big.len() as u64) <= MAX_BYTES {
            big.extend_from_slice(padding_line.as_bytes());
        }
        let prompt = Up::Prompt {
            tag: 1,
            session: "s1".into(),
            key: 99,
            text: "survives-cap".into(),
            load: Vec::new(),
            files: Vec::new(),
        };
        let prompt_line = format!(
            r#"{{"at":2,"client":"0123456789abcdef","up":{}}}"#,
            serde_json::to_string(&prompt).unwrap()
        ) + "\n";
        big.extend_from_slice(prompt_line.as_bytes());

        file::replace_with(&state, NAME, &[&big]).unwrap();
        assert!(fs::metadata(&path).unwrap().len() > MAX_BYTES);

        Journal::cap(&state);

        let after = fs::read(&path).unwrap();
        assert!(after.len() as u64 <= TAIL);
        assert!(after.starts_with(b"{\"at\":"));
        assert!(after.ends_with(prompt_line.as_bytes()));

        let journal = Journal::open(&state, Clock::test(None));
        assert_eq!(journal.prompts(), vec![Recalled::sent("survives-cap")]);
    }

    #[test]
    fn cap_drains_to_empty_when_tail_contains_no_newline() {
        let dir = lh_testkit::tempdir();
        let state = Directory::create(&dir.path().join("state")).unwrap();
        let path = state.path().join(NAME);

        let no_newlines = vec![b'x'; MAX_BYTES as usize + 1];
        file::create_file(&path, &no_newlines).unwrap();

        Journal::cap(&state);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    }
}
