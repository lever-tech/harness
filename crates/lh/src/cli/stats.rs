//! Usage, cost, cache, latency, and speed analytics across sessions (`lh stats`).
//!
//! Shared by CLI (`lh stats`), `lh serve` (`GET /api/stats`), and TUI (`/stats`).
use super::{Invocation, state_dir};
use lh_client::stats::{GroupBy, StatsFilter, parse_time_bound, render_text};
use lh_core::error::{Error, Fact, Result};
use lh_core::time::Wall;
use lh_host::output;
use std::io::Write;

pub(crate) fn now() -> Wall {
    lh_host::clock::Clock::default().wall()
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
            lh_client::stats::parse_purpose(text)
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
        let _ = lh_daemon::stats::collect(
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

    let report = lh_daemon::stats::collect(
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
