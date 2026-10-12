//! Reading sessions without taking them: the first record, the newest
//! settings, and the newest sessions for the picker.
use super::{HEADER_LIMIT, Header, LOG, RECORD_LIMIT, Record, Settings, parse_header, shared};
use crate::{
    error::{Error, Result},
    json,
};
use std::{
    fs::File,
    io::BufReader,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

/// The first record and the newest settings. Never validates or repairs the
/// rest of the log, so a damaged tail cannot hide a resumable header.
pub fn recorded(path: &Path) -> Result<(Header, Option<Settings>)> {
    let log = shared(path)?.1;
    Ok((header_of(&log)?, settings(&log)))
}
fn header_of(log: &File) -> Result<Header> {
    let line = crate::file::line(&mut BufReader::new(log), HEADER_LIMIT + 1)?;
    if line.len() > HEADER_LIMIT || line.last() != Some(&b'\n') {
        return Err(Error::new("InvalidSession"));
    }
    parse_header(&line)
}

/// The newest `settings` or `started` record's settings, read backward from
/// the end, at most a record's size; `None` when none is found there.
/// Unchecked: the picker shows them and a resume takes its profile from them.
fn settings(log: &File) -> Option<Settings> {
    const CHUNK: usize = 64 * 1024;
    let end = log.metadata().ok()?.len() as usize;
    let marks: [&[u8]; 2] = [b"\n{\"type\":\"settings\"", b"\n{\"type\":\"started\""];
    let (mut tail, mut start) = (Vec::new(), end);
    while start > 0 && end - start < RECORD_LIMIT {
        let step = start.min(CHUNK);
        start -= step;
        let mut chunk = vec![0; step];
        log.read_exact_at(&mut chunk, start as u64).ok()?;
        chunk.extend_from_slice(&tail);
        tail = chunk;
        // Only marks that begin in the new chunk are new.
        let found = (0..step)
            .rev()
            .find(|&at| marks.iter().any(|m| tail[at..].starts_with(m)));
        let Some(at) = found else { continue };
        let line = &tail[at + 1..];
        let line = &line[..=line.iter().position(|&b| b == b'\n')?];
        return match json::parse(line).ok()? {
            Record::Settings(settings) | Record::Started { settings, .. } => Some(settings),
            _ => None,
        };
    }
    None
}

/// One picker row. Deliberately not a full `Header`: instructions are bounded
/// but large, and a bounded list must not retain one copy per session.
pub struct Listing {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
    /// When it began, unix milliseconds.
    pub created_ms: u64,
    /// The newest settings, if any were recorded.
    pub settings: Option<Settings>,
}
pub struct Inventory {
    pub entries: Vec<Listing>,
    /// Directories under the sessions root that could not be read (busy,
    /// damaged, or not a session).
    pub unavailable: usize,
    /// Valid candidates beyond `limit`, newest first.
    pub hidden: usize,
}

/// Bounded, read-only session inventory for the picker, newest first.
pub fn inventory(sessions: &Path, limit: usize) -> Result<Inventory> {
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(sessions)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        let modified = std::fs::metadata(path.join(LOG))
            .and_then(|metadata| metadata.modified())
            .ok();
        candidates.push((modified, id, path));
    }
    candidates.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let hidden = candidates.len().saturating_sub(limit);
    candidates.truncate(limit);
    let mut entries = Vec::new();
    let mut unavailable = 0;
    for (_, id, path) in candidates {
        let log = shared(&path).map(|(_, log)| log);
        match log.and_then(|log| Ok((header_of(&log)?, settings(&log)))) {
            Ok((header, settings)) => entries.push(Listing {
                id,
                path,
                cwd: settings.as_ref().map_or(header.cwd, |s| s.cwd.clone()),
                model: header.model,
                created_ms: header.created_ms,
                settings,
            }),
            Err(_) => unavailable += 1,
        }
    }
    Ok(Inventory {
        entries,
        unavailable,
        hidden,
    })
}

/// A session ID names one directory under the sessions root, never a path.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !matches!(id, "." | "..")
        && !id.contains(['/', '\\'])
        && !id.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_ids_are_single_directory_names() {
        assert!(valid_id("a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY"));
        assert!(valid_id("session-1"));
        for id in ["", ".", "..", "a/b", "a\\b", "a\nb", "a\0b"] {
            assert!(!valid_id(id), "{id:?}");
        }
        assert!(!valid_id(&"x".repeat(129)));
    }
}
