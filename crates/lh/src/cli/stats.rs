//! Usage, cost, cache, latency, and speed analytics across sessions (`lh stats`).
//!
//! Shared by CLI (`lh stats`), `lh serve` (`GET /api/stats`), and TUI (`/stats`).
use super::{Invocation, state_dir};
use lh_core::time::Wall;
use lh_core::{
    error::{Error, Fact, Result},
    record::Purpose,
    usage::Billings,
};
use lh_host::output;
use lh_session::stats::{
    Aggregator, AttemptRow, GroupBy, StatsFilter, StatsReport, parse_time_bound, render_text,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::Path,
};

const MAX_AGENT_DEPTH: usize = 16;

pub(crate) fn now() -> Wall {
    lh_host::clock::Clock::default().wall()
}

pub(crate) fn parse_purpose(text: &str) -> std::result::Result<Purpose, String> {
    match text {
        "reply" => Ok(Purpose::Reply),
        "summary" => Ok(Purpose::Summary),
        "warm" => Ok(Purpose::Warm),
        other => Err(format!(
            "unknown purpose {other:?}; expected reply, summary, or warm"
        )),
    }
}

/// Scans the session logs under `state_dir`, nested child agents included,
/// and produces one `StatsReport`, its ages counted back from `now`. Every
/// session is under `sessions/`; a put-away root is marked, and is left out
/// when `include_archived` is false.
pub(crate) fn collect(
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
        if !include_archived && dir.join(lh_daemon::registry::archive::MARKER).is_file() {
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
    let log_path = dir.join(lh_daemon::log::NAME);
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

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let state = state_dir(invocation)?;
    let billings = super::setup::billings(invocation)?;
    let now = now();

    let since_ms = match invocation.get("since") {
        Some(text) => parse_time_bound(text, now, false)
            .map_err(|reason| Error::new("InvalidArgument").with(Fact::Reason(reason)))?,
        None => None,
    };
    let until_ms = match invocation.get("until") {
        Some(text) => parse_time_bound(text, now, true)
            .map_err(|reason| Error::new("InvalidArgument").with(Fact::Reason(reason)))?,
        None => None,
    };
    let group_by = match invocation.get("group-by") {
        Some(text) => GroupBy::parse(text)
            .map_err(|reason| Error::new("InvalidArgument").with(Fact::Reason(reason)))?,
        None => GroupBy::Model,
    };
    let purpose = match invocation.get("purpose") {
        Some(text) => Some(
            parse_purpose(text)
                .map_err(|reason| Error::new("InvalidArgument").with(Fact::Reason(reason)))?,
        ),
        None => None,
    };

    // The grammar holds `--json` and `--jsonl` to one of the two.
    let json_out = invocation.has("json");
    let jsonl_out = invocation.has("jsonl");

    // The range as the person gave it, for the report's own title: a bound
    // with no word of its own is all time.
    let range = match (since_ms, until_ms) {
        (Some(_), _) => invocation.get("since").map(str::to_owned),
        (None, Some(_)) => invocation.get("until").map(|text| format!("until {text}")),
        (None, None) => None,
    };
    let filter = StatsFilter {
        since_ms,
        until_ms,
        range,
        model: invocation.get("model").map(str::to_owned),
        provider: invocation.get("provider").map(str::to_owned),
        profile: invocation.get("profile").map(str::to_owned),
        purpose,
        group_by,
    };
    let include_archived = !invocation.has("active-only");

    if jsonl_out {
        let mut write_err: Option<Error> = None;
        let _ = collect(
            &state,
            filter,
            &billings,
            include_archived,
            now,
            &mut |row| {
                if write_err.is_some() {
                    return;
                }
                match serde_json::to_string(row) {
                    Ok(line) => {
                        if let Err(err) = writeln!(out, "{line}") {
                            write_err = Some(Error::from(err));
                        }
                    }
                    Err(err) => {
                        write_err =
                            Some(Error::new("InvalidJson").with(Fact::Reason(err.to_string())));
                    }
                }
            },
        )?;
        if let Some(err) = write_err {
            return Err(err);
        }
        out.flush()?;
        return Ok(0);
    }

    let report = collect(
        &state,
        filter,
        &billings,
        include_archived,
        now,
        &mut |_| {},
    )?;
    if json_out {
        let value = serde_json::to_value(&report)
            .map_err(|err| Error::new("InvalidJson").with(Fact::Reason(err.to_string())))?;
        output::json(out, &value)?;
    } else {
        // A window is as wide as it is; what is piped reads at the width a
        // page has, and the table drops what does not fit there.
        let width = output::columns().unwrap_or(80);
        output::text(out, &render_text(&report, width))?;
    }
    Ok(0)
}
