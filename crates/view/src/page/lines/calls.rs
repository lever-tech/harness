//! Call labels and facts come from their arguments, policy and result, never a clock.
use super::{STATEMENT_MOST, format, trimmed_block};
use lh_core::{
    argv::SHELL_NAME,
    conversation::{
        self, AgentAction, AgentArguments, Arguments, Call, McpArguments, Skip, Status, Tool,
        ToolResult,
    },
    error::Result,
    policy::{self, Action},
};
use lh_front::{
    Line,
    line::{Style, safe},
    width::columns,
};
use lh_session::history::Called;

/// The word a call goes by when it runs no command: it reads one value.
const READ: &str = "read";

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
    let what = args.command.clone().unwrap_or_else(|| READ.into());
    let mut asks = String::new();

    // With a command the named value is its stdin; alone, the call is that
    // read, so the name follows the word instead of a redirect.
    match (&args.command, &args.read) {
        (Some(_), Some(read)) => asks = format!(" < {read:?}"),
        (None, Some(read)) => asks = format!(" {read:?}"),
        (Some(_), None) | (None, None) => {}
    }
    asks += &output(args.store.as_deref(), args.view, args.timeout);

    (what, asks)
}

/// What an MCP call asks beside its request: the tool's schema instead of a
/// call, where its whole output goes, and the time it allowed itself.
fn mcp_extra(args: &McpArguments) -> String {
    let mut asks = String::new();

    if args.schema {
        asks += " · schema";
    }
    asks += &output(args.store.as_deref(), false, args.timeout);

    asks
}

/// An MCP call asks a server for a tool, and reads its arguments from either
/// the reply or a stored value: the core says so in one line.
fn mcp(args: &McpArguments) -> (String, String) {
    let what = conversation::mcp_line(
        &args.server,
        args.tool.as_deref(),
        args.arguments.as_ref(),
        args.from.as_deref(),
    );

    (what, mcp_extra(args))
}

/// The input, output, and timeout suffix of an agent call.
fn agent_extra(args: &AgentArguments) -> String {
    let mut asks = String::new();
    let timeout = match &args.action {
        AgentAction::Send { attach, .. } => {
            if let Some(attach) = attach {
                asks = format!(" < {attach:?}");
            }
            None
        }
        AgentAction::Wait { timeout, .. } => *timeout,
        AgentAction::Stop { .. } | AgentAction::Status { .. } => None,
    };

    asks += &output(args.store.as_deref(), false, timeout);
    asks
}

/// A child is told what to do in the core's own words; a send also reads one
/// value into its prompt, and a wait carries its timeout.
fn agent(args: &AgentArguments) -> (String, String) {
    (conversation::agent_text(&args.action), agent_extra(args))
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
fn named_shell<'a>(name: &'a str, tool: &Tool) -> Option<&'a str> {
    (matches!(tool, Tool::Shell(_)) && name != SHELL_NAME).then_some(name)
}

/// What a person is asked leave for, in the two parts of `request`: what
/// the call acts on (a shell's command whole), and what it asks beside
/// that. A call no tool can read is its arguments as the model wrote them,
/// so that nothing of what it would do is hidden.
pub fn asked(call: &Call) -> (String, String) {
    match call.tool(true) {
        Ok(tool) => request(&tool),
        Err(_) => (call.function.arguments.clone(), String::new()),
    }
}

/// A call in one row, as the timeline shows it where it stands before one:
/// its tool, then what it asks for, on one line.
pub fn one_row(call: &Call) -> String {
    let (what, asks) = asked(call);
    let text = collapse_lines(&format!("{what}{asks}"));

    match text.is_empty() {
        true => call.function.name.clone(),
        false => format!("{}: {text}", call.function.name),
    }
}

/// How a call the timeline stands before went, in a word: `ok` where it
/// exited cleanly, and what its result says otherwise. A call with no result
/// says nothing.
pub fn went(result: Option<&ToolResult>) -> String {
    let Some(result) = result else {
        return String::new();
    };

    match (result.status, result.reason) {
        (Status::Exited, _) => match result.exit_code {
            Some(code) if code != 0 => format!("exit {code}"),
            _ => "ok".into(),
        },
        (Status::Skipped, Some(Skip::Denied)) => "denied".into(),
        (Status::Skipped, Some(Skip::Declined)) => "declined".into(),
        (Status::Skipped, Some(Skip::ApprovalRequired)) => "asks".into(),
        (Status::Skipped, Some(Skip::NotRun | Skip::Invalid)) => "not run".into(),
        (Status::Skipped, None) => "not run".into(),
        (Status::Signaled, _) => "signaled".into(),
        (Status::Timeout, _) => "timed out".into(),
        (Status::Cancelled, _) => "cancelled".into(),
        (Status::Limit, _) => "over the limit".into(),
        (Status::Failed, _) => "failed".into(),
        (Status::Interrupted, _) => "interrupted".into(),
        (Status::Edited, _) => "edited".into(),
    }
}

/// What a person is asked leave for in one line: where it would run, and
/// the call whole.
pub(super) fn asked_call(call: &Call) -> String {
    let name = call.function.name.as_str();
    let (what, asks) = asked(call);
    let text = what + &asks;

    match call.tool(true) {
        Ok(tool) => match named_shell(name, &tool) {
            Some(shell) => format!("{shell} {text}"),
            None => text,
        },
        Err(_) => format!("{name} {text}"),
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

    if let Some(content) = called
        .result
        .as_ref()
        .and_then(|result| result.content.as_deref())
        .map(trimmed_block)
        .filter(|content| !content.is_empty())
    {
        text.push('\n');
        text.push_str(content);
    }
    text
}

/// Collapses line breaks into single spaces for a single-line preview.
fn collapse_lines(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a call asks for in one row: a shell named where the command runs
/// somewhere else, a single-line preview of what it acts on, then what it asks
/// beside that. The rest of a long request is its detail's to show.
///
/// The span of the preview is named beside the row when one is: it is the
/// only part of that row a copy reads.
fn asked_line(called: &Called) -> (Line, Option<usize>) {
    let name = &called.call().function.name;
    let tool = called.call().tool(true);
    // A call no tool could read still says what it is, and its arguments are
    // its body's to show.
    let (what, asks) = match &tool {
        Ok(tool) => request(tool),
        Err(_) => (name.clone(), String::new()),
    };
    let preview = match &tool {
        Ok(Tool::Agent(_)) => collapse_lines(&what),
        _ => what
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .to_owned(),
    };
    let shell = tool.as_ref().ok().and_then(|tool| named_shell(name, tool));
    let (said, asked) = match (shell, preview.is_empty()) {
        // Nothing of what it asks for is drawn: the row is its shell's name.
        (Some(shell), true) => (Line::new(Style::Muted, shell), None),
        (Some(shell), false) => (
            Line::new(Style::Muted, &format!("{shell} ")).and(Style::Text, safe(&preview)),
            Some(1),
        ),
        (None, true) => (Line::new(Style::Text, name), None),
        (None, false) => (Line::new(Style::Text, &preview), Some(0)),
    };

    match asks.is_empty() {
        true => (said, asked),
        false => (said.and(Style::Muted, safe(&asks)), asked),
    }
}

/// The call in one line, with no width: what it ran, and how it ended.
pub(super) fn statement(called: &Called) -> String {
    let said = asked_line(called).0.text();
    let facts = Facts::of(called).shown();

    match (said.is_empty(), facts.is_empty()) {
        (_, true) => said,
        (true, false) => facts,
        (false, false) => format!("{said} · {facts}"),
    }
}

/// The call in one row, named so a copy of it reads what it shows.
pub(super) fn head(called: &Called, width: usize, next: &mut u32) -> Vec<Line> {
    vec![row(called, width, Some(next))]
}

/// The columns a time always has on a call's right, even when the call was
/// instant and has no time to show: enough for a tenth of a second.
pub(super) const TIME_SLOT: usize = 4;

/// The room the one row leaves the request, its facts standing to the right
/// of it: at most half the row for the facts, and the rest for the request.
fn room(width: usize, fact_width: usize) -> usize {
    if fact_width == 0 || width < 6 {
        return width;
    }

    width.saturating_sub((width / 2).min(fact_width) + 1)
}

/// A call's right-hand facts as two parts: what became of it, and when it was
/// measured, with the time column always there and blank when there was no
/// time to measure.
struct Facts {
    state: String,
    time: Option<String>,
}

impl Facts {
    fn of(called: &Called) -> Self {
        let state = state(called);
        let time = called
            .result
            .as_ref()
            .and_then(|said| said.result.as_ref())
            .and_then(|result| result.elapsed_ms)
            .filter(|ms| *ms >= 100)
            .map(|ms| format::duration(ms, false));

        Self { state, time }
    }

    /// The time column's width: a quarter of a row, four columns at the
    /// least, and wider when the measured time itself needs it.
    fn slot(&self) -> usize {
        self.time
            .as_deref()
            .map_or(TIME_SLOT, |time| columns(time).max(TIME_SLOT))
    }

    /// The columns the right-hand facts reserve, including the separator and
    /// time column when there is a state but no time to show yet.
    fn reserved(&self) -> usize {
        let state = columns(&self.state);
        let slot = self.slot();

        match state {
            0 => slot,
            state => state + 3 + slot,
        }
    }

    /// What the right-hand side visibly says: the state, the time, or both.
    fn shown(&self) -> String {
        let time = self.time.as_deref().map(|time| {
            let slot = self.slot();
            format!("{time:>slot$}")
        });

        match (self.state.is_empty(), time) {
            (true, None) => String::new(),
            (true, Some(time)) => time,
            (false, None) => self.state.clone(),
            (false, Some(time)) => format!("{} · {time}", self.state),
        }
    }
}

/// Clip the call and its recorded facts into a single row, the request in it
/// named when a caller asks for one.
fn row(called: &Called, width: usize, next: Option<&mut u32>) -> Line {
    let (said, asked) = asked_line(called);
    let said = match (next, asked) {
        (Some(next), Some(index)) => format::named_span(said, index, next),
        _ => said,
    };
    let facts = Facts::of(called);
    let reserved = facts.reserved();
    let facts_text = facts.shown();
    let fact_line = Line::new(Style::Muted, &facts_text);
    let fact_width = columns(&facts_text);
    let line = said.clip(room(width, reserved));
    let used = columns(&line.text());

    if fact_width == 0 {
        // The time column stays empty but is still kept clear of the request.
        return line;
    }

    let remaining = width.saturating_sub(used);

    if used == 0 {
        let start = width.saturating_sub(reserved);

        return Line::default()
            .and(Style::Muted, " ".repeat(start))
            .and(Style::Muted, fact_line.text())
            .clip(width);
    }

    if reserved < remaining {
        let start = width.saturating_sub(reserved);
        let before = start.saturating_sub(used);

        return line
            .and(Style::Muted, " ".repeat(before))
            .and(Style::Muted, fact_line.text());
    }

    if remaining >= 2 {
        let fact = fact_line.clip(remaining - 1);

        if !fact.spans.is_empty() {
            return line
                .and(Style::Muted, " ".into())
                .and(Style::Muted, fact.text());
        }
    }

    line
}

/// Whether `called` hands its task to a child session rather than a process.
pub(crate) fn is_agent(called: &Called) -> bool {
    matches!(called.call().tool(true), Ok(Tool::Agent(_)))
}

/// What a call's result says happened, where it is anything but a clean
/// exit; and what the gate said of a call nothing ran.
fn state(called: &Called) -> String {
    // A child is no process: its code says whether it answered at all, and
    // what it did not do is its own text.
    let child = is_agent(called);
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
        (Status::Failed | Status::Limit, _) => result
            .error
            .as_deref()
            .map(collapse_lines)
            .filter(|error| !error.is_empty())
            .unwrap_or_else(|| "failed".into()),
        (Status::Edited, _) => "edited".into(),
    }
}

/// How a call that did not run is said in one word.
fn unrun(reason: Option<Skip>) -> &'static str {
    match reason {
        Some(Skip::ApprovalRequired) => "needs approval",
        Some(Skip::Denied | Skip::Declined) => "denied",
        _ => "not run",
    }
}

/// Whether the head's one row, given `width`, cuts the request short: the row
/// it draws — a named shell's name, and the escaped text it reads — is wider
/// than the room the facts beside it leave. What is asked beside the request
/// is in the same row, and a call that asks for anything carries the request
/// under its head already.
fn clipped(called: &Called, width: usize) -> bool {
    let (said, _) = asked_line(called);

    columns(&said.text()) > room(width, Facts::of(called).reserved())
}

/// What a call holds below its head — why policy asked, the request whole
/// where the head clipped it, then exactly the tool text retained for the
/// model — and whether the request is one of those pieces. Each piece is the
/// log's own text.
fn pieces(called: &Called, width: usize) -> (Vec<String>, bool) {
    let mut pieces = Vec::new();
    let mut asked = false;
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
        Ok(Tool::Agent(args)) => match &args.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                ..
            } => {
                let extra = agent_extra(&args);
                let profile = profile
                    .as_ref()
                    .map_or(String::new(), |p| format!(" ({p})"));

                if prompt.contains('\n') {
                    Some(format!("{name}{profile}{extra}\n{prompt}"))
                } else {
                    Some(format!("{name}{profile}{extra}: {prompt}"))
                }
            }
            _ => {
                let (what, extra) = agent(&args);
                let held = !extra.is_empty() || what.contains('\n') || clipped(called, width);

                held.then(|| what + &extra)
            }
        },
        Ok(tool) => {
            let (what, extra) = request(&tool);
            let arguments =
                matches!(&tool, Tool::Mcp(args) if args.arguments.is_some() || args.from.is_some());
            let held =
                !extra.is_empty() || what.contains('\n') || arguments || clipped(called, width);

            held.then(|| what + &extra)
        }
        Err(_) => {
            let arguments = call.function.arguments.trim();
            (!arguments.is_empty() && arguments != "{}").then(|| arguments.to_owned())
        }
    };
    if let Some(details) = details {
        pieces.push(format!("request · {details}"));
        asked = true;
    }
    if let Some(result) = &called.result {
        if let Some(content) = result
            .content
            .as_deref()
            .map(trimmed_block)
            .filter(|content| !content.is_empty())
        {
            pieces.push(content.to_owned());
        }
        for file in &result.files {
            pieces.push(format!("attached · {}", file.label()));
        }
    }
    (pieces, asked)
}

/// The policy reason, the arguments no tool could read, then exactly the tool
/// text retained for the model, wrapped to a width.
pub(super) fn body(called: &Called, width: usize, next: &mut u32) -> Vec<Line> {
    let (pieces, _) = pieces(called, width);

    pieces
        .into_iter()
        .flat_map(|piece| format::text(&piece, Style::Muted, width, next))
        .collect()
}

/// The same pieces with no width, for a surface that places its own: the row
/// it clips the statement to is the one a page is given.
pub(super) fn detail(called: &Called) -> String {
    let (pieces, _) = pieces(called, STATEMENT_MOST);

    pieces.join("\n")
}

/// Whether the detail carries the request already, because the statement a
/// surface with no width of its own bounds could not hold it.
pub(super) fn carried(called: &Called) -> bool {
    let (_, request) = pieces(called, STATEMENT_MOST);

    request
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
            let asks = mcp_extra(&args);
            let mut head = args.server;

            if let Some(tool) = args.tool {
                head = head + " " + &tool;
            }
            if let Some(from) = args.from {
                head += &format!(" < {from:?}");
            }
            head += &asks;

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
                attach,
            } => {
                let mut head = match profile {
                    Some(profile) => format!("{name} ({profile})"),
                    None => name,
                };

                if let Some(attach) = attach {
                    head += &format!(" < {attach:?}");
                }
                head += &output(args.store.as_deref(), false, None);

                format!("{head}\n{prompt}")
            }
            action @ (AgentAction::Wait { .. }
            | AgentAction::Stop { .. }
            | AgentAction::Status { .. }) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::Call;
    use serde_json::json;

    /// A call the model wrote, under `name`.
    fn call(name: &str, arguments: serde_json::Value) -> Call {
        let mut call = Call::shell("c".into(), arguments.to_string());
        call.function.name = name.into();

        call
    }

    /// What a person reads before allowing a call: everything it would do,
    /// and every argument it carries, including the ones a row only holds
    /// behind it.
    #[test]
    fn the_review_of_a_call_holds_every_argument_it_carries() {
        for (name, arguments, review) in [
            (
                "shell",
                json!({"command": "ls", "read": "in", "store": "out", "timeout": 30}),
                "ls < \"in\" → \"out\" · timeout 30s",
            ),
            (
                "mcp",
                json!({"server": "docs", "tool": "find", "schema": true}),
                "docs find · schema",
            ),
            (
                "mcp",
                json!({"server": "docs", "tool": "find", "arguments": {"q": "x"}}),
                "docs find\n{\n  \"q\": \"x\"\n}",
            ),
            (
                "agent",
                json!({
                    "action": "send",
                    "name": "kid",
                    "profile": "fast",
                    "prompt": "go on\nand on",
                    "attach": "diff",
                }),
                "kid (fast) < \"diff\"\ngo on\nand on",
            ),
        ] {
            assert_eq!(
                review_call(&call(name, arguments.clone())),
                review,
                "{arguments}"
            );
        }
    }
}
