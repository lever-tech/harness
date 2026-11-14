//! Call labels and facts come from their arguments, policy and result, never a clock.
use super::format;
use lh_core::{
    argv::SHELL_NAME,
    conversation::{self, Skip, Status, Tool},
    policy::Action,
};
use lh_front::{Line, line::Style, width::columns};
use lh_session::history::Called;

/// Whether a recorded result is anything other than a known clean exit.
pub(super) fn failed(called: &Called) -> bool {
    called.result.as_ref().is_some_and(|said| {
        said.result
            .as_ref()
            .is_none_or(|result| result.status != Status::Exited || result.exit_code != Some(0))
    })
}

/// Returns the whole tool label without display clipping or execution facts.
fn label(tool: Tool) -> String {
    match tool {
        Tool::Shell(args) => args.command.unwrap_or_else(|| "load".into()),
        Tool::Agent(args) => conversation::agent_text(&args.action),
        Tool::Mcp(args) => args.tool.map_or(args.server.clone(), |tool| {
            format!("{} {tool}", args.server)
        }),
    }
}

/// A shell a profile named: its name says where a command runs. The one
/// of every default says nothing.
fn named(called: &Called) -> Option<&str> {
    let name = called.call().function.name.as_str();
    let shell = matches!(called.call().tool(true), Ok(Tool::Shell(_)));

    (shell && name != SHELL_NAME).then_some(name)
}

/// What a person is asked leave for: the call whole, and where it would run.
pub(super) fn asked(called: &Called) -> String {
    let text = source(called);

    match named(called) {
        Some(name) => format!("{name} {text}"),
        None => text,
    }
}

/// Returns the full call label and recorded result, without policy or timing facts.
pub(super) fn source(called: &Called) -> String {
    let mut text = called
        .call()
        .tool(true)
        .map(label)
        .unwrap_or_else(|_| called.call().function.name.clone());

    if let Some(result) = &called.result {
        text.push('\n');
        text.push_str(result.content.as_deref().unwrap_or_default());
    }
    text
}

/// Clip the command, keeping recorded facts on the right or wrapped below it.
pub(super) fn head(called: &Called, width: usize) -> Vec<Line> {
    let name = &called.call().function.name;
    let tool = called.call().tool(true);
    let agent = matches!(&tool, Ok(Tool::Agent(_)));

    let label = tool.map(label).unwrap_or_else(|_| name.clone());
    if agent {
        return format::text(&label, Style::Text, width);
    }
    let first = label.split('\n').next().unwrap_or_default();
    let said = match named(called) {
        Some(name) => Line::new(Style::Muted, &format!("{name} ")).and(Style::Text, first.into()),
        None => Line::new(Style::Text, first),
    };

    let facts = facts(called);
    let fact_line = Line::new(Style::Muted, &facts);
    let fact_width = columns(&fact_line.text());
    if fact_width > width {
        let mut lines = vec![said.clip(width)];
        lines.extend(format::text(&facts, Style::Muted, width));
        return lines;
    }

    let facts = fact_line;
    let room = width.saturating_sub(fact_width + usize::from(fact_width > 0));
    let mut line = said.clip(if fact_width == 0 { width } else { room });

    if fact_width > 0 {
        let gap = width.saturating_sub(columns(&line.text()) + fact_width);
        line = line
            .and(Style::Muted, " ".repeat(gap))
            .and(Style::Muted, facts.text());
    }
    vec![line]
}

/// A state needing attention, followed by execution time when it was measured.
fn facts(called: &Called) -> String {
    let result = called.result.as_ref().and_then(|said| said.result.as_ref());
    let Some(result) = result else {
        return match called
            .decision
            .as_ref()
            .and_then(|decision| decision.decision)
        {
            Some(Action::Ask) => "needs approval".into(),
            Some(Action::Deny) => "denied".into(),
            _ => String::new(),
        };
    };

    let state = match (result.status, result.reason) {
        (Status::Exited, _) if result.exit_code == Some(0) => String::new(),
        (Status::Exited, _) => result
            .exit_code
            .map_or_else(|| "exited".into(), |code| format!("exit {code}")),
        (Status::Signaled, _) => result
            .signal
            .map_or_else(|| "signaled".into(), |signal| format!("signal {signal}")),
        (Status::Timeout, _) => "timeout".into(),
        (Status::Cancelled, _) => "cancelled".into(),
        (Status::Interrupted, _) => "interrupted, may have run".into(),
        (Status::Skipped, Some(Skip::Denied | Skip::Declined)) => "denied".into(),
        (Status::Skipped, Some(Skip::ApprovalRequired)) => "needs approval".into(),
        (Status::Skipped, _) => "not run".into(),
        (Status::Failed | Status::Limit, _) => {
            result.error.clone().unwrap_or_else(|| "failed".into())
        }
        (Status::Edited, _) => "edited".into(),
    };
    let mut parts = Vec::new();
    if !state.is_empty() {
        parts.push(state);
    }
    if let Some(ms) = result.elapsed_ms {
        parts.push(format::duration(ms, false));
    }
    parts.join(" · ")
}

/// The policy reason, then exactly the tool text retained for the model.
pub(super) fn body(called: &Called, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    if let Some(decision) = &called.decision
        && matches!(decision.decision, Some(Action::Ask | Action::Deny))
        && let Some(why) = &decision.why
    {
        lines.extend(format::text(why, Style::Muted, width));
    }
    if let Some(said) = &called.result {
        lines.extend(format::text(
            said.content.as_deref().unwrap_or_default(),
            Style::Muted,
            width,
        ));
    }
    lines
}
