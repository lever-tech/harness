//! Reading sessions without taking them: the first record alone, and the
//! newest sessions for the picker.
use super::{HEADER_LIMIT, Header, LOG, Meta, parse_header, read_line, shared};
use crate::error::{Error, Result};
use std::{
    io::BufReader,
    path::{Path, PathBuf},
};

/// Read only the first record. Never validates or repairs the rest of the log,
/// so a damaged tail cannot hide a resumable header from the picker.
pub fn header(path: &Path) -> Result<Header> {
    let (_dir, log) = shared(path)?;
    let (count, line) = read_line(&mut BufReader::new(log), HEADER_LIMIT)?;
    if count == 0 || count > HEADER_LIMIT || line.last() != Some(&b'\n') {
        return Err(Error::new("InvalidSession"));
    }
    parse_header(&line)
}

/// Where the session at `path` works: where `:cd` last moved it, else where
/// it began.
pub fn cwd(path: &Path) -> Result<PathBuf> {
    let header = header(path)?;
    Ok(Meta::load(path)
        .and_then(|meta| meta.cwd)
        .unwrap_or(header.cwd))
}

/// One picker row. Deliberately not a full `Header`: instructions are bounded
/// but large, and a bounded list must not retain one copy per session. The
/// name and start come from the session's own small record, so a row costs
/// one bounded read beside the header's.
pub struct Listing {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
    /// The session's own name, as `:name` set it.
    pub name: Option<String>,
    /// When it began, unix milliseconds.
    pub created_ms: Option<u64>,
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
        match header(&path) {
            Ok(header) => {
                // An unreadable record is no name and no date, never an
                // unavailable session: the log is what makes one.
                let (name, created_ms, cwd) = match Meta::load(&path) {
                    Some(meta) => (meta.name, meta.created_ms, meta.cwd),
                    None => (None, None, None),
                };
                entries.push(Listing {
                    id,
                    path,
                    cwd: cwd.unwrap_or(header.cwd),
                    model: header.model,
                    name,
                    created_ms,
                });
            }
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
