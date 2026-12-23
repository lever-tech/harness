//! The logs of every session under a state directory, read for a report of
//! usage. It takes no lock: a log being written is read as far as it goes.
use lh_client::stats::{Aggregator, AttemptRow, StatsFilter, StatsReport};
use lh_core::{error::Result, time::Wall, usage::Billings};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    path::Path,
};

/// How deep agents of agents are followed.
const MAX_AGENT_DEPTH: usize = 16;

/// Scans the session logs under `state_dir`, nested child agents included,
/// and produces one `StatsReport`, its ages counted back from `now`. Every
/// session is under `sessions/`; a put-away root is marked, and is left out
/// when `include_archived` is false.
pub fn collect(
    state_dir: &Path,
    filter: StatsFilter,
    billings: &Billings,
    include_archived: bool,
    now: Wall,
    emit_row: &mut dyn FnMut(&AttemptRow),
) -> Result<StatsReport> {
    let mut agg = Aggregator::new(filter, billings.clone());
    let root = state_dir.join("sessions");
    if !root.is_dir() {
        return Ok(agg.finish(now));
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(agg.finish(now));
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let dir = entry.path();
        if !include_archived && dir.join(crate::registry::archive::MARKER).is_file() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        scan_session(&dir, &id, 0, &mut agg, emit_row);
    }
    Ok(agg.finish(now))
}

fn scan_session(
    dir: &Path,
    id: &str,
    depth: usize,
    agg: &mut Aggregator,
    emit_row: &mut dyn FnMut(&AttemptRow),
) {
    let log_path = dir.join(crate::log::NAME);
    if let Ok(file) = File::open(&log_path) {
        let mut cursor = agg.session(id.to_owned());
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        cursor.line(trimmed, emit_row);
                    }
                }
                Err(_) => break,
            }
        }
    }

    if depth >= MAX_AGENT_DEPTH {
        return;
    }
    let agents_dir = dir.join("agents");
    let Ok(entries) = fs::read_dir(&agents_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let child = entry.file_name().to_string_lossy().into_owned();
        let child_id = format!("{id}/{child}");
        scan_session(&entry.path(), &child_id, depth + 1, agg, emit_row);
    }
}
