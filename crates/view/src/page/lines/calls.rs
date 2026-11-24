//! Call labels and facts come from their arguments, policy and result, never a clock.
use super::format;
use lh_core::{
    argv::SHELL_NAME,
    conversation::{
        self, AgentAction, AgentArguments, Arguments, Call, McpArguments, Skip, Status, Tool,
    },
    error::Result,
    policy::{self, Action},
};
use lh_front::{Line, line::Style, width::columns};
use lh_session::history::Called;

/// The word a call goes by when it runs no command: it reads one value.
const LOAD: &str = "load";

/// The gate the log recorded for the call: what policy said of it, and what
/// the person answered. A call nothing decided yet has none.
fn gate(called: &Called) -> Option<Result<Option<Skip>>> {
    let decided = called.decision.as_ref()?;

    Some(policy::skip_reason(decided.decision, decided.approval))
}

/// The recorded gate lets this call run and its tool still owes the result.
/// The log decides one call at a time, before dispatch.
pub(in crate::page) fn going(called: &Called) -> bool {
    called.result.is_none() && matches!(gate(called), Some(Ok(None)))
}

/// What the log says a call did not do, where it did not run: the reason it
/// was skipped. A call that ran, and one whose gate has not refused it, has
/// none: a call still waiting for the person has not been skipped yet.
pub(super) fn skipped(called: &Called) -> Option<Skip> {
    if let Some(result) = called.result.as_ref().and_then(|said| said.result.as_ref()) {
        return (result.status == Status::Skipped).then(|| result.reason.unwrap_or(Skip::NotRun));
    }

    // Nothing ran, and only a refusal says nothing will. Rules that could
    // not be read run nothing at all.
    match gate(called) {
        Some(Err(_)) => Some(Skip::NotRun),
        Some(Ok(Some(reason @ (Skip::Denied | Skip::Declined)))) => Some(reason),
        Some(Ok(Some(_) | None)) | None => None,
    }
}

/// Whether a call that ran ended other than by a known clean exit.
pub(super) fn failed(called: &Called) -> bool {
    skipped(called).is_none()
        && called.result.as_ref().is_some_and(|said| {
            said.result
                .as_ref()
                .is_none_or(|result| result.status != Status::Exited || result.exit_code != Some(0))
        })
}

/// A call's request in two parts: what it acts on, which may be several
/// lines, and what it asks beside that, which never is.
fn request(tool: &Tool) -> (String, String) {
    match tool {
        Tool::Shell(args) => shell(args),
        Tool::Mcp(args) => mcp(args),
        Tool::Agent(args) => agent(args),
    }
}

/// The command a shell runs, or the word for reading one value whole, then
/// what the command reads and where its output goes.
fn shell(args: &Arguments) -> (String, String) {
    let what = args.command.clone().unwrap_or_else(|| LOAD.into());
    let mut asks = String::new();

    // With a command the named value is its stdin; alone, the call is that
    // read, so the name follows the word instead of a redirect.
    match (&args.command, &args.load) {
        (Some(_), Some(load)) => asks = format!(" < {load:?}"),
        (None, Some(load)) => asks = format!(" {load:?}"),
        (Some(_), None) | (None, None) => {}
    }
    asks += &output(args.store.as_deref(), args.view, args.timeout);

    (what, asks)
}

/// An MCP call asks a server for a tool, and reads its arguments from either
/// the reply or a stored value: the core says so in one line.
fn mcp(args: &McpArguments) -> (String, String) {
    let what = conversation::mcp_line(
        &args.server,
        args.tool.as_deref(),
        args.arguments.as_ref(),
        args.load.as_deref(),
    );

    (what, output(args.store.as_deref(), false, args.timeout))
}

/// A child is told what to do in the core's own words; a send also reads one
/// value into its prompt.
fn agent(args: &AgentArguments) -> (String, String) {
    let what = conversation::agent_text(&args.action);
    let mut asks = String::new();

    if let AgentAction::Send {
        load: Some(load), ..
    } = &args.action
    {
        asks = format!(" < {load:?}");
    }
    asks += &output(args.store.as_deref(), false, None);

    (what, asks)
}

/// Where a call puts its whole output instead of reading it, whether its
/// stdout is a file to look at, and the time it allowed itself.
fn output(store: Option<&str>, view: bool, timeout: Option<u32>) -> String {
    let mut text = String::new();

    if let Some(store) = store {
        text += &format!(" → {store:?}");
    }
    if view {
        text += " · view";
    }
    if let Some(timeout) = timeout {
        text += &format!(
            " · timeout {}",
            format::duration(u64::from(timeout) * 1000, false)
        );
    }

    text
}

/// Returns the whole tool label without display clipping or execution facts.
fn label(tool: &Tool) -> String {
    let (what, asks) = request(tool);

    what + &asks
}

/// A shell a profile named: its name says where a command runs. The one
/// of every default says nothing.
fn named_call(call: &Call) -> Option<&str> {
    let name = call.function.name.as_str();
    let shell = matches!(call.tool(true), Ok(Tool::Shell(_)));

    (shell && name != SHELL_NAME).then_some(name)
}

fn named(called: &Called) -> Option<&str> {
    named_call(called.call())
}

/// What a person is asked leave for: the call whole, and where it would run.
pub(super) fn asked_call(call: &Call) -> String {
    let text = call
        .tool(true)
        .as_ref()
        .map(label)
        .unwrap_or_else(|_| call.function.name.clone());

    match named_call(call) {
        Some(name) => format!("{name} {text}"),
        None => text,
    }
}

/// Returns the full call label and recorded result, without policy or timing facts.
pub(super) fn source(called: &Called) -> String {
    let mut text = called
        .call()
        .tool(true)
        .as_ref()
        .map(label)
        .unwrap_or_else(|_| called.call().function.name.clone());

    if let Some(result) = &called.result {
        text.push('\n');
        text.push_str(result.content.as_deref().unwrap_or_default());
    }
    text
}

/// What a call asks for in one row: a shell named where the command runs
/// somewhere else, the first line of what it acts on, then what it asks
/// beside that. The rest of a long request is its detail's to show.
fn asked_line(called: &Called) -> Line {
    let name = &called.call().function.name;
    // A call no tool could read still says what it is, and its arguments are
    // its body's to show.
    let (what, asks) = match called.call().tool(true) {
        Ok(tool) => request(&tool),
        Err(_) => (name.clone(), String::new()),
    };
    let first = what.lines().next().unwrap_or_default();
    let said = match named(called) {
        Some(name) => Line::new(Style::Muted, &format!("{name} ")).and(Style::Text, first.into()),
        None => Line::new(Style::Text, first),
    };

    match asks.is_empty() {
        true => said,
        false => said.and(Style::Muted, asks),
    }
}

/// The call in one line, with no width: what it ran, and how it ended.
pub(super) fn statement(called: &Called) -> String {
    let tool = called.call().tool(true);
    let said = match &tool {
        // A child is told what to do in the core's own words, which may be long.
        Ok(Tool::Agent(_)) => tool.as_ref().map(label).unwrap_or_default(),
        _ => asked_line(called).text(),
    };
    let facts = facts(called);

    match facts.is_empty() {
        true => said,
        false => format!("{said} · {facts}"),
    }
}

/// Clip the command, keeping recorded facts on the right or wrapped below it.
pub(super) fn head(called: &Called, width: usize) -> Vec<Line> {
    let name = &called.call().function.name;
    let tool = called.call().tool(true);

    if matches!(&tool, Ok(Tool::Agent(_))) {
        let text = tool.as_ref().map(label).unwrap_or_else(|_| name.clone());
        let mut lines = format::text(&text, Style::Text, width);

        // A child's action fills the row: how it ended stands below it.
        lines.extend(format::text(&state(called), Style::Muted, width));

        return lines;
    }

    let said = asked_line(called);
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

/// What a call's result says happened, where it is anything but a clean
/// exit; and what the gate said of a call nothing ran.
fn state(called: &Called) -> String {
    // A child is no process: its code says whether it answered at all, and
    // what it did not do is its own text.
    let child = matches!(called.call().tool(true), Ok(Tool::Agent(_)));
    let result = called.result.as_ref().and_then(|said| said.result.as_ref());
    let Some(result) = result else {
        return match gate(called) {
            Some(Ok(Some(reason))) => unrun(Some(reason)).into(),
            Some(Err(_)) => unrun(None).into(),
            _ => String::new(),
        };
    };

    match (result.status, result.reason) {
        (Status::Exited, _) if result.exit_code == Some(0) => String::new(),
        (Status::Exited, _) if child => "failed".into(),
        (Status::Exited, _) => result
            .exit_code
            .map_or_else(|| "exited".into(), |code| format!("exit {code}")),
        (Status::Signaled, _) => result
            .signal
            .map_or_else(|| "signaled".into(), |signal| format!("signal {signal}")),
        (Status::Timeout, _) => "timeout".into(),
        (Status::Cancelled, _) => "cancelled".into(),
        (Status::Interrupted, _) => "interrupted, may have run".into(),
        (Status::Skipped, reason) => unrun(reason).into(),
        (Status::Failed | Status::Limit, _) => {
            result.error.clone().unwrap_or_else(|| "failed".into())
        }
        (Status::Edited, _) => "edited".into(),
    }
}

/// A state needing attention, followed by execution time when it was measured.
fn facts(called: &Called) -> String {
    let mut parts = Vec::new();
    let state = state(called);
    if !state.is_empty() {
        parts.push(state);
    }

    let elapsed = called
        .result
        .as_ref()
        .and_then(|said| said.result.as_ref())
        .and_then(|result| result.elapsed_ms)
        .filter(|ms| *ms >= 100);
    if let Some(ms) = elapsed {
        parts.push(format::duration(ms, false));
    }
    parts.join(" · ")
}

/// How a call that did not run is said in one word.
fn unrun(reason: Option<Skip>) -> &'static str {
    match reason {
        Some(Skip::ApprovalRequired) => "needs approval",
        Some(Skip::Denied | Skip::Declined) => "denied",
        _ => "not run",
    }
}

/// What a call holds below its head: why policy asked, the request whole
/// where the head clipped it, then exactly the tool text retained for the
/// model. Each piece is the log's own text.
fn pieces(called: &Called) -> Vec<String> {
    let mut pieces = Vec::new();
    if let Some(decision) = &called.decision
        && matches!(decision.decision, Some(Action::Ask | Action::Deny))
        && let Some(why) = &decision.why
    {
        pieces.push(why.clone());
    }

    // The headline may have clipped what was requested. Retain it in
    // the open call, before the result, when it carries extra detail.
    let call = called.call();
    let details = match call.tool(true) {
        Ok(tool) => {
            let (what, extra) = request(&tool);
            let arguments =
                matches!(&tool, Tool::Mcp(args) if args.arguments.is_some() || args.load.is_some());

            (!extra.is_empty() || what.contains('\n') || arguments).then(|| what + &extra)
        }
        Err(_) => {
            let arguments = call.function.arguments.trim();
            (!arguments.is_empty() && arguments != "{}").then(|| arguments.to_owned())
        }
    };
    if let Some(details) = details {
        pieces.push(format!("request · {details}"));
    }
    if let Some(result) = &called.result {
        if let Some(content) = result
            .content
            .as_deref()
            .filter(|content| !content.is_empty())
        {
            pieces.push(content.to_owned());
        }
        for file in &result.files {
            pieces.push(format!("attached · {}", file.label()));
        }
    }
    pieces
}

/// The policy reason, the arguments no tool could read, then exactly the tool
/// text retained for the model, wrapped to a width.
pub(super) fn body(called: &Called, width: usize) -> Vec<Line> {
    pieces(called)
        .into_iter()
        .flat_map(|piece| format::text(&piece, Style::Muted, width))
        .collect()
}

/// The same pieces with no width, for a surface that places its own.
pub(super) fn detail(called: &Called) -> String {
    pieces(called).join("\n")
}

/// The whole request formatted for approval review: real shell newlines,
/// pretty JSON for MCP arguments, the full prompt for an agent send, and raw
/// arguments as a fallback when parsing fails.
pub(super) fn review_call(call: &Call) -> String {
    match call.tool(true) {
        Ok(Tool::Shell(args)) => {
            let (what, asks) = shell(&args);

            if asks.is_empty() {
                what
            } else if what.contains('\n') {
                format!("{what}\n{}", asks.trim())
            } else {
                what + &asks
            }
        }

        Ok(Tool::Mcp(args)) => {
            let mut head = args.server;

            if let Some(tool) = args.tool {
                head = head + " " + &tool;
            }
            if let Some(load) = args.load {
                head += &format!(" < {load:?}");
            }
            head += &output(args.store.as_deref(), false, args.timeout);

            match args.arguments {
                Some(arguments) => {
                    let value = serde_json::Value::Object(arguments);
                    let pretty =
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());

                    format!("{head}\n{pretty}")
                }
                None => head,
            }
        }

        Ok(Tool::Agent(args)) => match args.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                load,
            } => {
                let mut head = match profile {
                    Some(profile) => format!("{name} ({profile})"),
                    None => name,
                };

                if let Some(load) = load {
                    head += &format!(" < {load:?}");
                }
                head += &output(args.store.as_deref(), false, None);

                format!("{head}\n{prompt}")
            }
            AgentAction::Wait { names, timeout } => {
                let what = conversation::agent_text(&AgentAction::Wait { names, timeout });
                let asks = output(args.store.as_deref(), false, timeout);

                what + &asks
            }
            action @ AgentAction::Stop { .. } => {
                let (what, asks) = agent(&AgentArguments {
                    action,
                    store: args.store,
                });

                what + &asks
            }
        },

        Err(_) => call.function.arguments.clone(),
    }
}
