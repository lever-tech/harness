//! Read-only legacy history, retained for integration regressions, and session ids.
pub mod id;

use crate::{
    cancel::{self, Flag},
    file::{self, Directory, Open},
};
use lh_core::{
    error::{Error, Fact, Result},
    history::History,
    json,
    record::Header,
};
use serde_json::Value;
use std::{
    io::{BufReader, Read},
    path::Path,
};

const LOG: &str = "conversation.jsonl";
const VERSION: u64 = 20;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
const HEADER_LIMIT: usize = 512 * 1024;

/// What of a log loads: the history of its records and their size.
struct Scan {
    history: History,
    bytes: u64,
}
impl Scan {
    /// Applies one line, or fails and changes nothing. A line longer than a
    /// record comes cut, so the size check fails.
    fn line(&mut self, line: &[u8]) -> Result<()> {
        let count = line.len();
        if count
            > if self.history.header().is_none() {
                HEADER_LIMIT
            } else {
                RECORD_LIMIT
            }
        {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::new(Error::INCOMPLETE_RECORD));
        }
        match self.history.header() {
            None => {
                let limit = self.history.limit();
                self.history = History::new(parse_header(line)?);
                self.history.set_limit(limit);
            }
            Some(_) => {
                let record = json::parse(line)?;
                self.history.check(&record)?;
                let end = self
                    .bytes
                    .checked_add(count as u64)
                    .ok_or(Error::new("LogOffsetOverflow"))?;
                self.history.commit_source(
                    record,
                    lh_core::projection::Source {
                        start: self.bytes,
                        end,
                        slot: 0,
                    },
                );
            }
        }
        self.bytes = self
            .bytes
            .checked_add(count as u64)
            .ok_or_else(|| Error::new("LogOffsetOverflow"))?;
        Ok(())
    }
}
/// The whole log, which must load but for a last line a crash cut short or a
/// writer is still writing. An output file it names is checked only when
/// read. `keep` keeps the tail of records, up to `limit` messages (`None`
/// keeps `REPLAY_LIMIT`). What a writer appends after the read began is left out.
fn replay(input: impl Read, keep: bool, limit: Option<usize>, flag: &Flag) -> Result<Scan> {
    let mut reader = BufReader::new(input);
    let mut scan = Scan {
        history: History::keeping(limit),
        bytes: 0,
    };
    loop {
        cancel::check(flag)?;
        let limit = if scan.history.header().is_none() {
            HEADER_LIMIT
        } else {
            RECORD_LIMIT
        };
        let line = file::line(&mut reader, limit + 1)?;
        if line.is_empty() {
            break;
        }
        scan.history.keep = keep;
        match scan.line(&line) {
            Err(error)
                if error.name() == Error::INCOMPLETE_RECORD && scan.history.header().is_some() =>
            {
                scan.history.torn = true;
            }
            result => result?,
        }
    }
    // An empty log is no session yet.
    if scan.history.header().is_none() {
        return Err(Error::new("InvalidSession"));
    }
    Ok(scan)
}
/// Decode and validate a session header without loading or changing a log.
fn parse_header(line: &[u8]) -> Result<Header> {
    let mut value = json::value(line)?;
    let object = value.as_object_mut().ok_or(Error::new("InvalidSession"))?;
    if object.remove("type").as_ref().and_then(Value::as_str) != Some("session") {
        return Err(Error::new("InvalidSession"));
    }
    let version = object
        .remove("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| Error::new("InvalidSession"))?;
    if version != VERSION {
        let mut error = Error::new("UnsupportedVersion");
        error = error.with(Fact::Detail("found", version.to_string()));
        error = error.with(Fact::Detail(
            "next",
            format!("format {version}: open with the previous lh build"),
        ));
        return Err(error.with(Fact::Detail("expected", VERSION.to_string())));
    }
    let header: Header = serde_json::from_value(value)?;
    header.validate()?;
    Ok(header)
}

/// Validated, read-only snapshot, with the tail of records to show. Never
/// creates or repairs a session.
pub fn history(path: &Path, flag: &Flag) -> Result<History> {
    history_with(path, None, flag)
}
fn history_with(path: &Path, limit: Option<usize>, flag: &Flag) -> Result<History> {
    let log = Directory::open(path)?.file(LOG, Open::Read)?;
    // The empty log a turn makes before its header is no session yet, to a
    // reader as much as no log is.
    if log.metadata()?.len() == 0 {
        return Err(Error::new(Error::FILE_NOT_FOUND));
    }
    let scan = replay((&log).take(log.metadata()?.len()), true, limit, flag)?;
    Ok(scan.history)
}
#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::{
        conversation::{Message, Role},
        record::{Attempt, Frame, REPLAY_LIMIT, Record, Warm},
        wire::Wire,
    };
    use lh_testkit::tempdir;
    use serde_json::json;
    use std::io::Write;

    fn header() -> Header {
        Header {
            shell: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        }
    }
    /// The header line of format `version`, as JSON.
    fn header_line(version: u64) -> Value {
        let mut value = serde_json::to_value(header()).unwrap();
        value["type"] = "session".into();
        value["version"] = version.into();
        value
    }
    fn frame() -> Frame {
        Frame {
            endpoint: "http://127.0.0.1:1/model".into(),
            wire: Wire::ChatCompletions,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "fixture instructions\n".into(),
            tools: vec![json!({"name": "shell"})],
            extra_body: None,
            cache_ttl: None,
        }
    }
    fn flag() -> Flag {
        Flag::new(false)
    }
    fn fresh() -> (lh_testkit::TempDir, std::path::PathBuf, std::fs::File) {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let dir = Directory::create(&path).unwrap();
        let mut log = dir.file(LOG, Open::New).unwrap();
        writeln!(log, "{}", header_line(VERSION)).unwrap();
        append(&mut log, Record::Frame(frame()));
        (tmp, path, log)
    }
    fn append(log: &mut std::fs::File, record: Record) {
        serde_json::to_writer(&mut *log, &record).unwrap();
        writeln!(log).unwrap();
    }
    fn text(log: &mut std::fs::File, role: Role, text: &str) {
        append(
            log,
            Record::Message {
                input: None,
                message: Message::text(role, text.into()),
            },
        );
    }
    fn read(path: &Path) -> Result<History> {
        history(path, &flag())
    }
    fn warm() -> Warm {
        let usage = json!({"prompt_tokens": 20, "completion_tokens": 1, "cost": 0.125});
        Warm {
            at_ms: 0,
            phase: lh_core::warming::Phase::Idle,
            source: 0,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(lh_core::usage::Usage::parse(&usage).unwrap()),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        }
    }
    #[test]
    fn bounded_tail_does_not_drop_authoritative_messages() {
        let (_tmp, path, mut session) = fresh();
        for n in 0..(REPLAY_LIMIT + 1) {
            text(&mut session, Role::User, &format!("q{n}"));
            text(&mut session, Role::Assistant, &format!("a{n}"));
        }
        drop(session);
        let messages = |history: &History| {
            (history.tail.iter())
                .filter(|record| matches!(record, Record::Message { .. }))
                .count()
        };
        let all = history_with(&path, Some(usize::MAX), &flag()).unwrap();
        assert_eq!(all.messages.len(), 2 * (REPLAY_LIMIT + 1) + 1);
        assert_eq!(messages(&all), 2 * (REPLAY_LIMIT + 1));
        assert_eq!(all.skipped, 0);
        let web = read(&path).unwrap();
        assert_eq!(messages(&web), REPLAY_LIMIT);
        assert_eq!(web.skipped, 2 * (REPLAY_LIMIT + 1) - REPLAY_LIMIT);
    }

    #[test]
    fn warm_only_appends_advance_log_boundaries_and_keep_full_lifetime_accounting() {
        let (_tmp, path, mut session) = fresh();
        let source = session.metadata().unwrap().len();
        for at_ms in 0..2 {
            append(
                &mut session,
                Record::Warm(Warm {
                    at_ms,
                    source,
                    ..warm()
                }),
            );
        }
        drop(session);
        for limit in [None, Some(usize::MAX)] {
            let history = history_with(&path, limit, &flag()).unwrap();
            assert_eq!((history.warm_requests, history.warming.prompt), (2, 40));
            assert_eq!(history.usage, lh_core::usage::UsageTotal::default());
            assert_eq!(
                (history.tail.len(), history.turns, history.open),
                (3, 0, false)
            );
        }
    }

    #[test]
    fn the_saved_launcher_is_required_has_unambiguous_program_paths_and_counts_toward_the_limit() {
        let mut value = header_line(VERSION);
        let parse = |value: &Value| parse_header(&serde_json::to_vec(value).unwrap());
        for shell in [json!(["ssh", "-T", "box"]), json!(["/bin/sh", "-c"])] {
            value["shell"] = shell.clone();
            let parsed = parse(&value).unwrap();
            assert_eq!(serde_json::to_value(parsed.shell).unwrap(), shell);
        }
        for invalid in [
            json!([]),
            json!([""]),
            json!(["./shell"]),
            json!(["bin/sh"]),
            json!(["/bin/../bin/sh"]),
            json!(["/bin/./sh"]),
            json!(["/bin/sh", "bad\0arg"]),
            json!(["bad\0program"]),
            json!(null),
            json!("sh"),
            json!({"program":"sh","args":[]}),
        ] {
            value["shell"] = invalid.clone();
            assert!(parse(&value).is_err(), "{invalid}");
        }
        // No record names a directory: a header that still has one is unknown.
        value["shell"] = json!(["/bin/sh", "-c"]);
        value["cwd"] = json!("/srv/project");
        assert!(parse(&value).is_err());
        value.as_object_mut().unwrap().remove("cwd");
        value.as_object_mut().unwrap().remove("shell");
        assert!(parse(&value).is_err());

        // Header decoding retains the same launcher byte bound as validation.
        let saved = header();
        let room = lh_core::argv::LAUNCHER_LIMIT - saved.shell.bytes();
        for bytes in [room, room + 1] {
            let mut saved = saved.clone();
            saved.shell.args.push("a".repeat(bytes));
            let mut value = serde_json::to_value(saved).unwrap();
            value["type"] = "session".into();
            value["version"] = VERSION.into();
            assert_eq!(parse(&value).is_ok(), bytes == room);
        }
    }
}
