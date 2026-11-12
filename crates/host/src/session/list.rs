//! Reading sessions without taking them: the first record, the newest
//! settings, and the newest sessions for the picker.
#[path = "listing.rs"]
mod cache;

use super::physical::File;
use super::{HEADER_LIMIT, LOG, parse_header};
#[cfg(any(test, feature = "testing"))]
use super::{RECORD_LIMIT, reader};
#[cfg(any(test, feature = "testing"))]
use crate::file::Open;
use crate::file::{self, Directory};
use lh_core::error::{Error, Result};
#[cfg(any(test, feature = "testing"))]
use lh_core::json;
#[cfg(any(test, feature = "testing"))]
use lh_core::record::Record;
use lh_core::record::{Header, Settings};
use std::{
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

#[cfg(any(test, feature = "testing"))]
use std::os::unix::fs::FileExt;

/// The first record and the newest settings. Never validates or repairs the
/// rest of the log, so a damaged tail cannot hide a resumable header.
#[cfg(any(test, feature = "testing"))]
pub fn recorded(path: &Path) -> Result<(Header, Option<Settings>)> {
    let log = reader(path)?;
    Ok((header_of(&log)?, settings(&log)))
}
pub(super) fn header_of(log: &File) -> Result<Header> {
    let line = crate::file::line(
        &mut BufReader::new(log.take((HEADER_LIMIT + 1) as u64)),
        HEADER_LIMIT + 1,
    )?;
    if line.len() > HEADER_LIMIT || line.last() != Some(&b'\n') {
        return Err(Error::new("InvalidSession"));
    }
    parse_header(&line)
}

/// The newest `settings` record, read backward from the end, as far as a
/// log goes; `None` when there is none. Unchecked: the picker shows them and
/// a resume takes its profile from them.
#[cfg(any(test, feature = "testing"))]
fn settings(log: &File) -> Option<Settings> {
    match newest(log, &[SETTINGS]) {
        Some(Record::Settings(settings)) => Some(settings),
        _ => None,
    }
}

#[cfg(any(test, feature = "testing"))]
const SETTINGS: &[u8] = b"\n{\"type\":\"settings\"";
#[cfg(any(test, feature = "testing"))]
const STARTED: &[u8] = b"\n{\"type\":\"started\"";
#[cfg(any(test, feature = "testing"))]
const DONE: &[u8] = b"\n{\"type\":\"done\"";

/// The newest record whose line begins with any of `marks`, read backward
/// from the end, a chunk at a time, as far as a log goes. Only the record's
/// kind matters to callers, so what comes back is the newest one parsed.
#[cfg(any(test, feature = "testing"))]
fn newest(log: &File, marks: &[&[u8]]) -> Option<Record> {
    newest_at(log, marks).map(|(record, _)| record)
}
/// The record and its complete-line end boundary. Accounting appends after a
/// Done must not turn that old completion into new unseen work.
#[cfg(any(test, feature = "testing"))]
fn newest_at(log: &File, marks: &[&[u8]]) -> Option<(Record, u64)> {
    const CHUNK: usize = 64 * 1024;
    let mut start = log.metadata().ok()?.len();
    let mut line = Vec::new();
    let (mut complete, mut overlong, mut line_end) = (false, false, start);
    while start > 0 {
        let step = start.min(CHUNK as u64) as usize;
        start -= step as u64;
        let mut chunk = vec![0; step];
        log.read_exact_at(&mut chunk, start).ok()?;
        for (at, byte) in chunk.into_iter().enumerate().rev() {
            if byte == b'\n' {
                if complete && !overlong {
                    line.reverse();
                    if marks.iter().any(|mark| line.starts_with(&mark[1..])) {
                        // A malformed candidate must not hide older valid facts.
                        if let Ok(record) = json::parse(&line) {
                            return Some((record, line_end));
                        }
                    }
                }
                line.clear();
                complete = true;
                overlong = false;
                line_end = start + at as u64 + 1;
            } else if complete && !overlong {
                if line.len() == RECORD_LIMIT - 1 {
                    line.clear();
                    overlong = true;
                } else {
                    line.push(byte);
                }
            }
        }
    }
    None
}

/// The last real Done boundary a view showed, as a decimal log offset.
/// Warming and other metadata may advance the log without completing a turn.
pub const SEEN: &str = ".seen";

/// `path`'s newest turn ended and that exact completion has not been shown.
/// A cut last line, an active turn, or a warm-only append is not a completion.
#[cfg(any(test, feature = "testing"))]
pub fn unchecked(path: &Path) -> bool {
    let Ok(dir) = Directory::open(path) else {
        return false;
    };
    let Some((Record::Done { .. }, end)) = dir
        .file(LOG, Open::Read)
        .ok()
        .map(|log| File::new(log, &path.join(LOG), super::physical::Kind::Journal))
        .and_then(|log| newest_at(&log, &[STARTED, DONE]))
    else {
        return false;
    };
    let seen = dir.file(SEEN, Open::Read).ok().and_then(|file| {
        let file = File::new(file, &path.join(SEEN), super::physical::Kind::Marker);
        let mut text = String::new();
        file.take(32).read_to_string(&mut text).ok()?;
        text.parse::<u64>().ok()
    });
    seen != Some(end)
}

/// Record only the completion observed now, not a later append's mtime.
/// A missing or unwritable marker leaves the completion unchecked, and a log
/// this build does not read gets no marker at all.
pub fn checked(path: &Path, observed: u64) {
    if observed == 0 {
        return;
    }
    // Caller supplies the exact validated Done it folded. Never rescan for a
    // newer completion: it must remain unseen if it arrived after that frame.
    let _ = Directory::open(path)
        .and_then(|dir| file::replace_with(&dir, SEEN, &[observed.to_string().as_bytes()]));
}

/// One picker row.
pub struct Listing {
    pub id: String,
    pub path: PathBuf,
    /// When it began, unix milliseconds.
    pub created_ms: u64,
    pub modified_ms: u64,
    /// Whether the newest settings record is known: the scan found one, or
    /// exhausted the log with no uncertain line and found none.
    pub settings_known: bool,
    pub label: Option<String>,
    pub label_known: bool,
    pub complete: bool,
    /// Actual body bytes returned by this probe, excluding the independent header allowance.
    pub read_bytes: u64,
    pub header_read_bytes: u64,
    pub seen_read_bytes: u64,
    /// The newest valid settings record; `None` while unknown, and `None`
    /// once a certain scan found none.
    pub settings: Option<Settings>,
    /// The runtime reports active work (or a foreign writer holds the log).
    pub busy: bool,
    pub bytes: u64,
    /// Its newest turn ended, and no view has shown it since.
    pub done: bool,
}
pub struct Inventory {
    pub entries: Vec<Listing>,
    /// Directories under the sessions root that could not be read (damaged,
    /// or not a session).
    pub unavailable: usize,
    /// Recognized but incompatible formats, never counted as damaged.
    pub incompatible: usize,
    /// Valid candidates beyond `limit`, newest first.
    pub hidden: usize,
    /// Directory/node discovery was bounded; hidden is then a lower bound.
    pub limited: bool,
}

/// Bounded, read-only session inventory for the picker, newest first, each
/// followed by its children, by name, and theirs; children never count
/// toward `limit`.
pub fn inventory(sessions: &Path, limit: usize) -> Result<Inventory> {
    const DIRECTORY_LIMIT: usize = 1024;
    const DEPTH_LIMIT: usize = 16;
    let limit = limit.min(64);
    let mut candidates = Vec::new();
    let mut found = 0usize;
    let mut limited = false;
    for (index, entry) in std::fs::read_dir(sessions)?.enumerate() {
        if index == DIRECTORY_LIMIT {
            limited = true;
            break;
        }
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if super::is_removed(&path) {
            continue;
        }
        found += 1;
        let modified = std::fs::metadata(path.join(LOG))
            .and_then(|m| m.modified())
            .ok();
        candidates.push((modified, id, path));
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        candidates.truncate(limit);
    }
    let mut result = Inventory {
        entries: Vec::new(),
        unavailable: 0,
        incompatible: 0,
        hidden: found.saturating_sub(limit),
        limited,
    };
    let mut stack: Vec<_> = candidates
        .into_iter()
        .rev()
        .map(|(_, id, path)| (id, path, 0))
        .collect();
    let mut visited = 0;
    while let Some((id, path, depth)) = stack.pop() {
        if visited == cache::ROWS {
            result.limited = true;
            break;
        }
        visited += 1;
        match cache::row(id.clone(), path.clone()) {
            // A finished child is its parent's to read, not the user's: only
            // a session the user started waits for them.
            Ok(row) if depth > 0 => result.entries.push(Listing { done: false, ..row }),
            Ok(row) => result.entries.push(row),
            Err(error) if error.name() == "UnsupportedVersion" => result.incompatible += 1,
            Err(_) => result.unavailable += 1,
        }
        if depth == DEPTH_LIMIT {
            result.limited = true;
            continue;
        }
        let children = match std::fs::read_dir(path.join("agents")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                result.limited = true;
                continue;
            }
        };
        let mut next = Vec::new();
        for (index, child) in children.enumerate() {
            if index == DIRECTORY_LIMIT || next.len() + stack.len() + visited == cache::ROWS {
                result.limited = true;
                break;
            }
            let Ok(child) = child else {
                result.limited = true;
                continue;
            };
            if !child.file_type().is_ok_and(|f| f.is_dir()) {
                continue;
            }
            let Ok(name) = child.file_name().into_string() else {
                continue;
            };
            if !super::is_removed(&child.path()) {
                next.push((format!("{id}/{name}"), child.path(), depth + 1));
            }
        }
        next.sort_by(|a, b| b.0.cmp(&a.0));
        stack.extend(next);
    }
    let paths: Vec<_> = result.entries.iter().map(|row| row.path.clone()).collect();
    if !paths.is_empty() {
        let activity = crate::client::activity(sessions, &paths)?;
        for (row, busy) in result.entries.iter_mut().zip(activity) {
            row.busy = busy;
            row.done &= !busy;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory64_charges_every_directory_header_body_and_seen_read_physically() {
        use crate::session::physical::measured::{Counts, Observer};
        use serde_json::json;
        use std::{
            collections::BTreeMap,
            io::{BufWriter, Write},
        };

        const LOGS: usize = 64;
        const HEADER_BYTES: u64 = 512 * 1024 + 1;
        const BODY_BYTES: u64 = 2 * 1024 * 1024;
        const MARKER_BYTES: u64 = 32;
        const JOURNAL_BYTES: u64 = HEADER_BYTES + BODY_BYTES;
        const PER_LOG_BYTES: u64 = JOURNAL_BYTES + MARKER_BYTES;

        fn line(value: serde_json::Value) -> Vec<u8> {
            let mut bytes = serde_json::to_vec(&value).unwrap();
            bytes.push(b'\n');
            bytes
        }

        let tmp = lh_testkit::tempdir();
        let sessions = tmp.path().join("sessions");
        Directory::create(&sessions).unwrap();
        // Literal current-format conversation, not Journal/History output.
        // Four genuinely large logs defeat a whole-log listing replay; the
        // other sixty exercise complete facts/first-prompt and seen handling.
        let answer = |rows| {
            line(json!({"type":"message", "input":null,
            "message":{"role":"assistant", "content":"dense inventory text\n".repeat(rows)}}))
        };
        let small_answer = answer(512);
        let large_answer = answer(32 * 1024);
        let mut fixtures = Vec::with_capacity(LOGS);
        for index in 0..LOGS {
            let id = format!("literal-{index:02}");
            let path = sessions.join(&id);
            let directory = Directory::create(&path).unwrap();
            let large = index % 16 == 0;
            let mut log = BufWriter::new(directory.file(LOG, Open::New).unwrap());
            let mut written = 0u64;
            {
                let mut append = |bytes: &[u8]| {
                    log.write_all(bytes).unwrap();
                    written += bytes.len() as u64;
                };
                append(&line(
                    json!({"type":"session", "version":crate::session::VERSION,
                    "shell":["/bin/sh","-c"], "created_ms":index + 1}),
                ));
                append(&line(
                    json!({"type":"frame", "endpoint":"http://127.0.0.1:1/model",
                    "wire":"chat_completions", "model":"fixture", "instructions":"literal inventory",
                    "effort":null, "max_tokens":null, "tools":[], "extra_body":null, "cache_ttl":null}),
                ));
                append(&line(
                    json!({"type":"settings", "name":null, "profile":"fixture",
                    "effort":null, "shell":null}),
                ));
                for turn in 0..4 {
                    append(&line(
                        json!({"type":"started", "at_ms":turn + 1, "inputs":[]}),
                    ));
                    append(&line(json!({"type":"message", "input":null,
                    "message":{"role":"user", "content": if turn == 0 {
                        format!("FIRST TYPED PROMPT {id}")
                    } else {
                        format!("later prompt {id} {turn}")
                    }}})));
                    append(if large { &large_answer } else { &small_answer });
                    append(&line(
                        json!({"type":"done", "outcome":"completed", "error":null, "total_ms":1,"ended_unix_ms":0,"by_phase":{"queued":1}}),
                    ));
                }
            }
            log.flush().unwrap();
            assert_eq!(log.get_ref().metadata().unwrap().len(), written);
            if large {
                assert!(
                    written > JOURNAL_BYTES,
                    "a full replay must exceed the listing allowance"
                );
            }
            drop(log);
            let unseen = index % 2 == 0;
            let seen = if unseen {
                "0".into()
            } else {
                written.to_string()
            };
            file::replace_with(&directory, SEEN, &[seen.as_bytes()]).unwrap();
            fixtures.push((id, path, written, seen, large, unseen));
        }
        // Start below buffering, after fixture writes, and before the PUBLIC
        // inventory path. Per-directory observers include helper/marker reads.
        let total = Observer::new(&sessions);
        let observers: Vec<_> = fixtures
            .iter()
            .map(|(_, path, ..)| Observer::new(path))
            .collect();
        let inventory = inventory(&sessions, LOGS).unwrap();
        assert_eq!(inventory.entries.len(), LOGS);
        assert_eq!(
            (
                inventory.unavailable,
                inventory.incompatible,
                inventory.hidden
            ),
            (0, 0, 0)
        );
        assert!(!inventory.limited);
        let rows: BTreeMap<_, _> = inventory
            .entries
            .iter()
            .map(|row| (row.id.as_str(), row))
            .collect();
        assert_eq!(rows.len(), LOGS, "no duplicate can replace another fixture");
        let mut summed = Counts::default();
        let mut headers = 0;
        let mut bodies = 0;
        for ((id, path, bytes, seen, large, unseen), observed) in fixtures.iter().zip(&observers) {
            let row = rows[id.as_str()];
            assert_eq!(&row.path, path);
            assert_eq!(row.bytes, *bytes);
            assert!(!row.busy);
            assert_eq!(row.done, *unseen);
            if *large {
                assert!(!row.complete && !row.settings_known && !row.label_known);
                assert!(row.settings.is_none() && row.label.is_none());
            } else {
                assert!(row.complete && row.settings_known && row.label_known);
                assert_eq!(row.settings.as_ref().unwrap().profile, "fixture");
                let label = format!("FIRST TYPED PROMPT {id}");
                assert_eq!(row.label.as_deref(), Some(label.as_str()));
            }
            let actual = observed.counts();
            assert_eq!(actual.validation, 0, "{id}: {actual:?}");
            assert!(actual.reads > 0 && actual.journal > 0, "{id}: {actual:?}");
            assert!(actual.journal <= JOURNAL_BYTES, "{id}: {actual:?}");
            assert!(actual.markers <= MARKER_BYTES, "{id}: {actual:?}");
            assert_eq!(
                actual.markers,
                seen.len() as u64,
                "{id}: actual marker bytes"
            );
            assert!(actual.total() <= PER_LOG_BYTES, "{id}: {actual:?}");
            // Phase counters are not the budget oracle: first reconcile them
            // with independent physical Read/ReadAt totals, including rereads.
            assert_eq!(
                actual.journal,
                row.header_read_bytes + row.read_bytes,
                "{id}"
            );
            assert_eq!(actual.markers, row.seen_read_bytes, "{id}");
            assert!(
                row.header_read_bytes > 0 && row.header_read_bytes <= HEADER_BYTES,
                "{id}"
            );
            assert!(row.read_bytes <= BODY_BYTES, "{id}");
            headers += row.header_read_bytes;
            bodies += row.read_bytes;
            summed.validation += actual.validation;
            summed.journal += actual.journal;
            summed.markers += actual.markers;
            summed.reads += actual.reads;
        }
        let actual = total.counts();
        assert_eq!(
            actual, summed,
            "no root-level helper I/O escapes per-directory accounting"
        );
        assert_eq!(actual.journal, headers + bodies);
        assert!(headers <= LOGS as u64 * HEADER_BYTES);
        assert!(bodies <= LOGS as u64 * BODY_BYTES);
        assert!(actual.markers <= LOGS as u64 * MARKER_BYTES);
        assert!(actual.total() <= LOGS as u64 * PER_LOG_BYTES, "{actual:?}");
    }

    #[test]
    fn incompatible_versions_are_separate_from_malformed_sessions() {
        let tmp = lh_testkit::tempdir();
        for (name, version) in [
            ("old", serde_json::json!(13)),
            ("missing", serde_json::Value::Null),
            ("malformed", serde_json::json!("13")),
        ] {
            let dir = crate::file::Directory::create(&tmp.path().join(name)).unwrap();
            let mut header =
                serde_json::json!({"type":"session", "shell":["/bin/sh","-c"], "created_ms":0});
            if !version.is_null() {
                header["version"] = version;
            }
            crate::file::create_file(&dir.path().join(LOG), format!("{header}\n").as_bytes())
                .unwrap();
        }
        let inventory = inventory(tmp.path(), 8).unwrap();
        assert_eq!(inventory.incompatible, 1);
        assert_eq!(inventory.unavailable, 2);
        assert!(inventory.entries.is_empty());
    }
    #[test]
    fn a_newline_free_suffix_cannot_hide_older_facts_or_grow_line_carry_without_bound() {
        use std::io::Write;
        let tmp = lh_testkit::tempdir();
        let log = tmp.path().join(LOG);
        let header = serde_json::json!({"type":"session", "version":super::super::VERSION, "shell":["/bin/sh","-c"], "created_ms":0});
        crate::file::create_file(&log, format!("{header}\n{{\"type\":\"settings\",\"name\":null,\"profile\":\"found\",\"effort\":null,\"shell\":null}}\n").as_bytes()).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        for _ in 0..300 {
            file.write_all(&vec![b'x'; 64 * 1024]).unwrap();
        }
        assert_eq!(recorded(tmp.path()).unwrap().1.unwrap().profile, "found");
    }
    #[test]
    fn only_a_new_complete_done_marks_a_session_unseen() {
        use std::io::Write;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path();
        let log = path.join(LOG);
        let header = serde_json::json!({"type": "session", "version": super::super::VERSION,
            "shell": ["/bin/sh", "-c"], "created_ms": 0});
        crate::file::create_file(&log, format!("{header}\n").as_bytes()).unwrap();
        let append = |record: Record| {
            let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(file, "{}", serde_json::to_string(&record).unwrap()).unwrap();
        };
        assert!(!unchecked(path));
        append(Record::Started {
            inputs: Vec::new(),
            at_ms: 1,
        });
        assert!(!unchecked(path));
        append(Record::done(&Ok(lh_core::record::Outcome::Completed), 1));
        assert!(unchecked(path));
        checked(path, std::fs::metadata(&log).unwrap().len());
        assert!(!unchecked(path));
        let first = std::fs::read_to_string(path.join(SEEN)).unwrap();
        append(Record::Warm(lh_core::record::Warm {
            at_ms: 2,
            phase: lh_core::warming::Phase::Idle,
            source: first.parse().unwrap(),
            exchange: lh_core::record::Attempt {
                attempt: 1,
                body_sha256: "0123456789abcdef".into(),
                ..lh_core::record::Attempt::default()
            },
        }));
        assert!(!unchecked(path), "warm billing is not newly finished work");
        checked(path, first.parse().unwrap());
        assert_eq!(std::fs::read_to_string(path.join(SEEN)).unwrap(), first);
        append(Record::Started {
            inputs: Vec::new(),
            at_ms: 3,
        });
        assert!(!unchecked(path));
        let done =
            serde_json::to_vec(&Record::done(&Ok(lh_core::record::Outcome::Completed), 2)).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(&done).unwrap();
        assert!(!unchecked(path), "a torn Done has not completed a turn");
        file.write_all(b"\n").unwrap();
        assert!(unchecked(path));
        checked(path, std::fs::metadata(&log).unwrap().len());
        assert!(!unchecked(path));
        assert_ne!(std::fs::read_to_string(path.join(SEEN)).unwrap(), first);
    }

    #[test]
    fn settings_are_found_wherever_a_read_cuts_them() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("log");
        file::create_file(&path, &[]).unwrap();
        let record = Record::Settings(Settings {
            name: None,
            profile: "found".into(),
            effort: None,
            shell: None,
        });
        let line = format!("{}\n", serde_json::to_string(&record).unwrap());
        let chunk = 64 * 1024;
        let filler = |n: usize| format!("{}\n", "x".repeat(n.max(1) - 1));
        // After the settings: lines that put each byte of them on a cut, and
        // a single line longer than a read.
        let mut afters: Vec<String> = (chunk - 80..chunk + 8).map(filler).collect();
        afters.push(filler(3 * chunk + 5));
        afters.push(filler(100).repeat(2000));
        for after in afters {
            let body = format!("{{\"type\":\"session\"}}\n{line}{after}");
            std::fs::write(&path, body).unwrap();
            let log = File::open(&path).unwrap();
            let found = settings(&log);
            assert_eq!(found.map(|s| s.profile), Some("found".into()));
            assert_eq!(
                newest_at(&log, &[SETTINGS]).unwrap().1,
                ("{\"type\":\"session\"}\n".len() + line.len()) as u64
            );
        }
        // A settings line still being written is not one.
        std::fs::write(&path, format!("{{}}\n{}", line.trim_end())).unwrap();
        assert!(settings(&File::open(&path).unwrap()).is_none());
    }
}
