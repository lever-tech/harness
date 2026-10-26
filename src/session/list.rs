//! Reading sessions without taking them: the first record, the newest
//! settings, and the newest sessions for the picker.
use super::{HEADER_LIMIT, HISTORY_LIMIT, Header, LOG, Record, Settings, parse_header, reader};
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
    let log = reader(path)?;
    Ok((header_of(&log)?, settings(&log)))
}
fn header_of(log: &File) -> Result<Header> {
    let line = crate::file::line(&mut BufReader::new(log), HEADER_LIMIT + 1)?;
    if line.len() > HEADER_LIMIT || line.last() != Some(&b'\n') {
        return Err(Error::new("InvalidSession"));
    }
    parse_header(&line)
}

/// The newest `settings` record, read backward from the end, as far as a
/// log goes; `None` when there is none. Unchecked: the picker shows them and
/// a resume takes its profile from them.
fn settings(log: &File) -> Option<Settings> {
    const CHUNK: usize = 64 * 1024;
    let end = log.metadata().ok()?.len() as usize;
    let mark = b"\n{\"type\":\"settings\"";
    let (mut tail, mut start) = (Vec::new(), end);
    while start > 0 && end - start < HISTORY_LIMIT {
        let step = start.min(CHUNK);
        start -= step;
        let mut chunk = vec![0; step];
        log.read_exact_at(&mut chunk, start as u64).ok()?;
        // Whole lines after the chunk were searched already; only the line
        // the chunk cuts can still hold a mark that starts in it.
        chunk.extend_from_slice(&tail);
        tail = chunk;
        // Only marks that begin in the new chunk are new. A line without
        // its end is still being written.
        let found = (0..step).rev().filter(|&at| tail[at..].starts_with(mark));
        for at in found {
            let line = &tail[at + 1..];
            let Some(end) = line.iter().position(|&b| b == b'\n') else {
                continue;
            };
            return match json::parse(&line[..=end]).ok()? {
                Record::Settings(settings) => Some(settings),
                _ => None,
            };
        }
        if let Some(cut) = tail.iter().position(|&b| b == b'\n') {
            tail.truncate(cut + 1);
        }
    }
    None
}

/// One picker row.
pub struct Listing {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    /// When it began, unix milliseconds.
    pub created_ms: u64,
    /// The newest settings, if any were recorded.
    pub settings: Option<Settings>,
    /// A turn holds the session's log: another view is running it.
    pub busy: bool,
}
pub struct Inventory {
    pub entries: Vec<Listing>,
    /// Directories under the sessions root that could not be read (damaged,
    /// or not a session).
    pub unavailable: usize,
    /// Valid candidates beyond `limit`, newest first.
    pub hidden: usize,
}

/// Bounded, read-only session inventory for the picker, newest first, each
/// followed by its children, by name, and theirs; children never count
/// toward `limit`.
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
        list(&mut entries, &mut unavailable, id, path);
    }
    Ok(Inventory {
        entries,
        unavailable,
        hidden,
    })
}
/// One session's row, then its children's.
fn list(entries: &mut Vec<Listing>, unavailable: &mut usize, id: String, path: PathBuf) {
    let log = reader(&path);
    match log.and_then(|log| Ok((header_of(&log)?, settings(&log)))) {
        Ok((header, settings)) => entries.push(Listing {
            id: id.clone(),
            path: path.clone(),
            cwd: header.cwd,
            created_ms: header.created_ms,
            settings,
            busy: super::busy(&path),
        }),
        Err(_) => *unavailable += 1,
    }
    for (name, child) in super::children(&path) {
        list(entries, unavailable, format!("{id}/{name}"), child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_found_wherever_a_read_cuts_them() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("log");
        let record = Record::Settings(Settings {
            name: None,
            profile: "found".into(),
            effort: None,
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
            let found = settings(&File::open(&path).unwrap());
            assert_eq!(found.map(|s| s.profile), Some("found".into()));
        }
        // A settings line still being written is not one.
        std::fs::write(&path, format!("{{}}\n{}", line.trim_end())).unwrap();
        assert!(settings(&File::open(&path).unwrap()).is_none());
    }
}
