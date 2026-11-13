//! The owner's list, printed once or followed without taking a terminal.
use super::{Invocation, config_path, resolve};
use lh_core::error::{Error, Result};
use lh_daemon::client::{self, Launch};
use lh_front::{line::safe, width::columns};
use lh_host::{clock::Clock, config, output};
use lh_session::{
    protocol::Down,
    roster::{self, Brief},
};
use std::{collections::BTreeMap, io::Write, path::PathBuf};

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let result = list(invocation, out);

    match result {
        Err(error) if error.name() == "BrokenPipe" && output::Stdout::closed() => Ok(0),
        result => result,
    }
}

/// Keeps one current brief per id; updates never accumulate a history.
fn list(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let state = invocation
        .get("state-dir")
        .map(PathBuf::from)
        .map_or_else(config::state_root, Ok)?;
    let mut launch = Launch::current()?;
    if invocation.has("config") {
        launch.config = Some(config_path(invocation)?);
    }

    let mut connection = client::connect_or_start_with(&state, &launch)?;
    let mut briefs: BTreeMap<_, _> = resolve::watch(&mut connection)?
        .into_iter()
        .map(|brief| (brief.id.clone(), brief))
        .collect();
    let clock = Clock::from_env();
    let json = invocation.has("json");
    print(out, &briefs, None, json, clock.wall_ms())?;

    if !invocation.has("watch") {
        return Ok(0);
    }

    loop {
        let down = connection
            .events
            .recv()
            .map_err(|_| Error::new("DaemonClosed"))?;
        if let Down::Briefs { briefs: changed } = down {
            for brief in changed {
                let id = brief.id.clone();
                briefs.insert(id.clone(), brief);
                print(out, &briefs, Some(&briefs[&id]), json, clock.wall_ms())?;
            }
        }
    }
}

/// Prints shared rows, padding by display columns rather than UTF-8 bytes.
fn print(
    out: &mut dyn Write,
    briefs: &BTreeMap<String, Brief>,
    changed: Option<&Brief>,
    json: bool,
    now: u64,
) -> Result<()> {
    if json {
        let listed = match changed {
            Some(brief) => vec![brief],
            None => roster::list(briefs.values(), None)
                .into_iter()
                .map(|(_, brief)| brief)
                .collect(),
        };
        for brief in listed {
            output::json(out, brief)?;
        }
        return Ok(());
    }

    let rows = match changed {
        Some(brief) => vec![lh_view::roster::row(briefs, brief, None, now)],
        None => lh_view::roster::rows(briefs, None, now),
    };

    let name = rows
        .iter()
        .map(|row| columns(&row.name))
        .max()
        .unwrap_or(0)
        .min(32);
    let about = rows
        .iter()
        .map(|row| columns(&row.about))
        .max()
        .unwrap_or(0);
    let aside = rows
        .iter()
        .map(|row| columns(&row.aside))
        .max()
        .unwrap_or(0);

    // What is of any length comes last, so the columns before it line up.
    for row in rows {
        let name_pad = " ".repeat(name.saturating_sub(columns(&row.name)));
        let about_pad = " ".repeat(about.saturating_sub(columns(&row.about)));
        let aside_pad = " ".repeat(aside.saturating_sub(columns(&row.aside)));
        let line = format!(
            "{}{name_pad}  {}{about_pad}  {}{aside_pad}  {}",
            row.name,
            row.about,
            row.aside,
            safe(&row.detail)
        );

        writeln!(out, "{}", line.trim_end())?;
    }
    out.flush()?;
    Ok(())
}
