//! Opt-in per-tool-result status footer (off by default).
//!
//! Renders a configured `template` with harness metrics, runs a configured
//! host `command` with metrics JSON on stdin, or both. Never fails the tool
//! call itself; command errors are reported as a short bounded note.
use super::Settings;
use lh_config::layer::MeterSpec;
use lh_core::{
    conversation::{Message, Status, TEXT_LIMIT},
    text,
};
use lh_host::{
    cancel::Flag,
    executor::{self, Streams},
};
use serde::Serialize;
use std::{fs::File, io::Write, os::fd::OwnedFd, path::Path, process::Command, time::Duration};

/// Session metrics captured by the actor before starting a tool call.
#[derive(Clone, Debug, Default)]
pub struct MeterSnapshot {
    pub session_id: String,
    pub profile: String,
    pub model: String,
    pub turn: u64,
    pub context_tokens: u64,
    pub context_window: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    /// What the session has spent that a provider priced, as a bare number:
    /// a plan has no dollars at all, and nothing priced is no number either.
    pub cost_usd: Option<f64>,
    /// The whole spend in the one form every surface shows, an estimate named
    /// as one, and empty for a plan.
    pub cost: String,
    /// How much of the plan's rate windows is used, as a border says it, and
    /// empty where the provider says nothing or every window has reset.
    pub limits: String,
}

#[derive(Serialize)]
struct MeterData<'a> {
    session_id: &'a str,
    profile: &'a str,
    model: &'a str,
    tool: &'a str,
    turn: u64,
    calls: u64,
    context_tokens: u64,
    context_window: u64,
    context_pct: u64,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    cost_usd: Option<f64>,
    cost: String,
    limits: &'a str,
    elapsed_ms: u64,
    cwd: String,
}

/// Appends the configured meter footer to `message.content`, when enabled.
pub(super) fn append(
    settings: &Settings,
    snapshot: Option<&MeterSnapshot>,
    tool: &str,
    ordinal: usize,
    cwd: Option<&Path>,
    message: &mut Message,
    flag: &Flag,
) {
    let Some(spec) = settings.config.profile.meter.as_ref() else {
        return;
    };
    let elapsed_ms = message
        .result
        .as_ref()
        .and_then(|result| result.elapsed_ms)
        .unwrap_or(0);
    let fallback = MeterSnapshot::default();
    let snap = snapshot.unwrap_or(&fallback);
    let context_pct = if snap.context_window > 0 {
        snap.context_tokens
            .saturating_mul(100)
            .saturating_div(snap.context_window)
            .min(100)
    } else {
        0
    };
    let cwd_text = cwd
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let data = MeterData {
        session_id: &snap.session_id,
        profile: &snap.profile,
        model: &snap.model,
        tool,
        turn: snap.turn,
        calls: (ordinal as u64).saturating_add(1),
        context_tokens: snap.context_tokens,
        context_window: snap.context_window,
        context_pct,
        input_tokens: snap.input_tokens,
        cached_tokens: snap.cached_tokens,
        output_tokens: snap.output_tokens,
        cost_usd: snap.cost_usd,
        cost: snap.cost.clone(),
        limits: &snap.limits,
        elapsed_ms,
        cwd: cwd_text,
    };

    let footer = render(
        spec,
        settings.config.variables.as_slice(),
        &settings.clock,
        &data,
        cwd,
        flag,
    );
    if footer.is_empty() {
        return;
    }

    let content = message.content.get_or_insert_with(String::new);
    let sep = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let room = TEXT_LIMIT.saturating_sub(content.len() + sep.len());
    if room == 0 {
        return;
    }
    let clipped = text::prefix(&footer, room);
    if !clipped.is_empty() {
        content.push_str(sep);
        content.push_str(clipped);
    }
}

fn render(
    spec: &MeterSpec,
    variables: &[(std::ffi::OsString, std::ffi::OsString)],
    clock: &lh_host::clock::Clock,
    data: &MeterData<'_>,
    cwd: Option<&Path>,
    flag: &Flag,
) -> String {
    let max_bytes = spec.max_bytes.get() as usize;
    let mut parts = Vec::new();
    if let Some(template) = &spec.template {
        let rendered = expand_template(template, data);
        let trimmed = rendered.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    if let Some(argv) = &spec.command {
        let out = run_command(argv, spec, variables, clock, data, cwd, flag);
        let trimmed = out.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    let joined = parts.join("\n");
    text::prefix(&joined, max_bytes).to_owned()
}

/// What stands between two things a footer says, where a template writes
/// one: a space, the mark, and a space.
const SEPARATORS: [char; 2] = ['·', '|'];

/// One run of a template: what it wrote, or what a placeholder holds.
enum Piece<'a> {
    Text(String),
    Value(&'a str),
}

/// The template with each placeholder's value in it. Placeholders that are
/// empty and stand together — nothing between them but spaces and marks — are
/// one hole: the run spends one separator, the first to its right or else the
/// last to its left, and a separator inside the run goes with it, so that a
/// footer never reads `ctx 50% · ` for want of a plan. A `·` or a `|` the
/// template wrote without a space either side is its own text, not a
/// separator, and no placeholder spends it. What the template wrote before
/// its first word stands: only the end of a footer is closed.
fn expand_template(template: &str, data: &MeterData<'_>) -> String {
    let turn = data.turn.to_string();
    let calls = data.calls.to_string();
    let context_tokens = data.context_tokens.to_string();
    let context_window = data.context_window.to_string();
    let context_pct = data.context_pct.to_string();
    let input_tokens = data.input_tokens.to_string();
    let cached_tokens = data.cached_tokens.to_string();
    let output_tokens = data.output_tokens.to_string();
    let elapsed_ms = data.elapsed_ms.to_string();
    let cost_usd = data.cost_usd.map(|usd| format!("{usd:.4}"));
    let cost_usd = cost_usd.as_deref().unwrap_or_default();

    let lookup = |key: &str| -> Option<&str> {
        match key {
            "session_id" => Some(data.session_id),
            "profile" => Some(data.profile),
            "model" => Some(data.model),
            "tool" => Some(data.tool),
            "turn" => Some(&turn),
            "calls" => Some(&calls),
            "context_tokens" => Some(&context_tokens),
            "context_window" => Some(&context_window),
            "context_pct" => Some(&context_pct),
            "input_tokens" => Some(&input_tokens),
            "cached_tokens" => Some(&cached_tokens),
            "output_tokens" => Some(&output_tokens),
            // The number a template formats itself, and the money as every
            // surface writes it: a template that writes `${cost_usd}` and the
            // one that writes `{cost}` both read right.
            "cost_usd" => Some(cost_usd),
            "cost" => Some(&data.cost),
            // What a border says of the plan's windows, and nothing at all
            // where there is nothing to say.
            "limits" => Some(data.limits),
            "elapsed_ms" => Some(&elapsed_ms),
            "cwd" => Some(&data.cwd),
            _ => None,
        }
    };

    let mut pieces = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        pieces.push(Piece::Text(rest[..open].to_owned()));
        rest = &rest[open + 1..];
        match rest.find('}') {
            Some(close) => {
                let key = &rest[..close];
                match lookup(key) {
                    Some(value) => pieces.push(Piece::Value(value)),
                    None => pieces.push(Piece::Text(format!("{{{key}}}"))),
                }
                rest = &rest[close + 1..];
            }
            None => {
                pieces.push(Piece::Text("{".to_owned()));
                rest = "";
                break;
            }
        }
    }
    pieces.push(Piece::Text(rest.to_owned()));

    let mut index = 0;
    while index < pieces.len() {
        if !matches!(&pieces[index], Piece::Value(value) if value.is_empty()) {
            index += 1;

            continue;
        }
        let start = index;
        let mut end = index;
        let mut next = index + 1;
        // The run reaches as far as one empty stands from the next with
        // nothing but spaces and marks between them.
        loop {
            let mut far = next;
            while far < pieces.len() && matches!(&pieces[far], Piece::Text(text) if glue(text)) {
                far += 1;
            }
            let joined = far > next
                && far < pieces.len()
                && matches!(&pieces[far], Piece::Value(value) if value.is_empty());
            if !joined {
                break;
            }
            for piece in &mut pieces[next..far] {
                if let Piece::Text(text) = piece {
                    text.clear();
                }
            }
            end = far;
            next = far + 1;
        }
        for piece in &mut pieces[start..=end] {
            *piece = Piece::Text(String::new());
        }
        take_separator(&mut pieces, end, start);
        drop_bare_mark(&mut pieces, end, start);
        index = end + 1;
    }

    let said: String = pieces
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.as_str(),
            Piece::Value(value) => value,
        })
        .collect();

    said.trim_end().to_owned()
}

/// Whether `text` is nothing a footer says: spaces and marks, which is what
/// may stand between two placeholders that are one hole.
fn glue(text: &str) -> bool {
    text.chars()
        .all(|ch| ch.is_whitespace() || SEPARATORS.contains(&ch))
}

/// Takes what stood beside the empty run `start..=end`: the first separator
/// to its right, else the last to its left, and a space where neither side
/// wrote one, so that nothing said leaves no double space behind it.
fn take_separator(pieces: &mut [Piece<'_>], end: usize, start: usize) {
    for piece in &mut pieces[end + 1..] {
        match piece {
            // A thing said: the empty one is beside it, with nothing between.
            Piece::Value(_) => break,
            Piece::Text(text) if text.is_empty() => continue,
            Piece::Text(text) => {
                if !strip_front(text) {
                    break;
                }

                return;
            }
        }
    }
    for piece in pieces[..start].iter_mut().rev() {
        match piece {
            Piece::Value(_) => break,
            Piece::Text(text) if text.is_empty() => continue,
            Piece::Text(text) => {
                if !strip_back(text) {
                    break;
                }

                return;
            }
        }
    }
}

/// Two of the same mark, written without a space either side of a hole, are
/// one mark: a hole between `x·` and `·y` is `x·y` and not `x··y`.
fn drop_bare_mark(pieces: &mut [Piece<'_>], end: usize, start: usize) {
    let Some(Piece::Text(left)) = start.checked_sub(1).and_then(|index| pieces.get(index)) else {
        return;
    };
    let Some(mark) = bare_back(left) else {
        return;
    };
    let Some(Piece::Text(right)) = pieces.get_mut(end + 1) else {
        return;
    };
    if bare_front(right) != Some(mark) {
        return;
    }
    right.remove(0);
}

/// The mark `text` ends with, where no space stands between them.
fn bare_back(text: &str) -> Option<char> {
    let mut chars = text.chars().rev();
    let mark = chars.next().filter(|ch| SEPARATORS.contains(ch))?;

    (!matches!(chars.next(), Some(' '))).then_some(mark)
}

/// The mark `text` begins with, where no space stands between them.
fn bare_front(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let mark = chars.next().filter(|ch| SEPARATORS.contains(ch))?;

    (!matches!(chars.next(), Some(' '))).then_some(mark)
}

/// Whether `text` began with a separator or a space, which it no longer does.
fn strip_front(text: &mut String) -> bool {
    for mark in SEPARATORS {
        let separator = format!(" {mark} ");
        if let Some(rest) = text.strip_prefix(&separator) {
            *text = rest.to_owned();

            return true;
        }
    }
    let rest = text.trim_start_matches(' ');
    if rest.len() == text.len() {
        return false;
    }
    *text = rest.to_owned();

    true
}

/// Whether `text` ended with a separator or a space, which it no longer does.
fn strip_back(text: &mut String) -> bool {
    for mark in SEPARATORS {
        let separator = format!(" {mark} ");
        if let Some(head) = text.strip_suffix(&separator) {
            *text = head.to_owned();

            return true;
        }
    }
    let head = text.trim_end_matches(' ');
    if head.len() == text.len() {
        return false;
    }
    *text = head.to_owned();

    true
}

fn run_command(
    argv: &lh_core::argv::Argv,
    spec: &MeterSpec,
    variables: &[(std::ffi::OsString, std::ffi::OsString)],
    clock: &lh_host::clock::Clock,
    data: &MeterData<'_>,
    cwd: Option<&Path>,
    flag: &Flag,
) -> String {
    let Ok(payload) = serde_json::to_vec(data) else {
        return "[meter failed: encode]".into();
    };
    let stdin = match std::os::unix::net::UnixStream::pair() {
        Ok((rx, mut tx)) => {
            // Nothing reads the pair until the program runs, so the payload
            // goes in whole or the meter fails: a write that waited for room
            // would wait for ever.
            let written = tx
                .set_nonblocking(true)
                .and_then(|()| tx.write_all(&payload));
            if written.is_err() {
                return "[meter failed: stdin]".into();
            }
            drop(tx);
            File::from(OwnedFd::from(rx))
        }
        Err(_) => return "[meter failed: pipe]".into(),
    };

    let mut command = Command::new(argv.program());
    command
        .args(argv.args())
        .current_dir(cwd.unwrap_or(Path::new("/")))
        .env_clear()
        .envs(variables.iter().cloned());

    let max_bytes = spec.max_bytes.get() as usize;
    let timeout = Duration::from_secs(u64::from(spec.timeout_s.get()));
    let mut out = Vec::new();
    match executor::supervise(
        (command, Some(stdin)),
        Streams::Stdout,
        &mut out,
        (max_bytes, max_bytes),
        timeout,
        flag,
        clock,
    ) {
        Ok(run) if run.status == Status::Exited && run.exit.is_some_and(|e| e.success()) => {
            String::from_utf8_lossy(&out).into_owned()
        }
        Ok(run) if run.status == Status::Limit => String::from_utf8_lossy(&out).into_owned(),
        Ok(run) if run.status == Status::Timeout => "[meter timed out]".into(),
        Ok(run) if run.status == Status::Cancelled => String::new(),
        Ok(run) => match run.exit.and_then(|e| e.code()) {
            Some(code) => format!("[meter failed: exit {code}]"),
            None => "[meter failed]".into(),
        },
        Err(_) => "[meter failed]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_config::layer::MeterSpec;
    use lh_core::{argv::Argv, json::Int};

    #[test]
    fn template_expands_known_keys_and_preserves_unknowns() {
        let data = MeterData {
            session_id: "s1",
            profile: "main",
            model: "m1",
            tool: "shell",
            turn: 3,
            calls: 7,
            context_tokens: 5000,
            context_window: 10000,
            context_pct: 50,
            input_tokens: 12000,
            cached_tokens: 8000,
            output_tokens: 1500,
            cost_usd: Some(0.05),
            cost: "$0.05".into(),
            limits: "5h 37% · 7d 12%",
            elapsed_ms: 250,
            cwd: "/tmp".into(),
        };
        let rendered = expand_template(
            "[meter] {tool} #{calls} turn {turn} ctx {context_tokens}/{context_window} ({context_pct}%) {cost} ${cost_usd} [{limits}] {unknown}",
            &data,
        );
        assert_eq!(
            rendered,
            "[meter] shell #7 turn 3 ctx 5000/10000 (50%) $0.05 $0.0500 [5h 37% · 7d 12%] {unknown}"
        );
    }

    /// A footer with nothing said of the plan and a cost of its own, so that
    /// the one placeholder under test is the one that is empty.
    fn said<'a>(limits: &'a str, cost: &'a str) -> MeterData<'a> {
        MeterData {
            session_id: "s1",
            profile: "main",
            model: "m1",
            tool: "shell",
            turn: 3,
            calls: 7,
            context_tokens: 5000,
            context_window: 10000,
            context_pct: 50,
            input_tokens: 12000,
            cached_tokens: 8000,
            output_tokens: 1500,
            cost_usd: Some(0.05),
            cost: cost.into(),
            limits,
            elapsed_ms: 250,
            cwd: "/tmp".into(),
        }
    }

    #[test]
    fn an_empty_placeholder_takes_one_separator_with_it() {
        let rendered = |template: &str, limits: &str, cost: &str| {
            expand_template(template, &said(limits, cost))
        };

        // At the end, in the middle, at the start: one separator goes, the
        // other stays where two things are still said.
        assert_eq!(rendered("ctx 50% · {limits}", "", "$0.05"), "ctx 50%");
        assert_eq!(
            rendered("ctx 50% · {limits} · {cost}", "", "$0.05"),
            "ctx 50% · $0.05"
        );
        assert_eq!(rendered("{limits} · ctx 50%", "", "$0.05"), "ctx 50%");
        assert_eq!(rendered("{cost} · ctx 50%", "5h 37%", ""), "ctx 50%");

        // Two empties in a row leave the one separator between them.
        assert_eq!(rendered("ctx 50% · {limits} · {cost}", "", ""), "ctx 50%");
        assert_eq!(rendered("a · {limits} · {cost} · b", "", ""), "a · b");
        assert_eq!(rendered("a · {limits} {cost} · b", "", ""), "a · b");

        // `|` is a separator as `·` is.
        assert_eq!(rendered("a | {limits} | b", "", "$0.05"), "a | b");

        // A mark the template wrote without spaces either side is its own
        // text, and no placeholder spends it.
        assert_eq!(rendered("a·b {limits}", "", "$0.05"), "a·b");
        assert_eq!(rendered("{limits} a·b", "", "$0.05"), "a·b");
        assert_eq!(rendered("a · b {limits}", "", "$0.05"), "a · b");

        // What is said keeps every separator it was written with.
        assert_eq!(
            rendered("ctx 50% · {limits} · {cost}", "5h 37%", "$0.05"),
            "ctx 50% · 5h 37% · $0.05"
        );
        // A placeholder with no separator beside it closes the space up
        // instead, so a footer is never left saying `ctx 50%  ` or `  ctx`.
        assert_eq!(rendered("ctx 50% {limits}", "", "$0.05"), "ctx 50%");
        assert_eq!(rendered("{limits} ctx 50%", "", "$0.05"), "ctx 50%");
        assert_eq!(rendered("{limits}{cost}", "", ""), "");
    }

    #[test]
    fn placeholders_that_stand_together_are_one_hole() {
        let rendered = |template: &str, limits: &str, cost: &str| {
            expand_template(template, &said(limits, cost))
        };

        // Two empties with nothing between them spend one separator between
        // the things still said, and not one each: both of the marks beside
        // the hole are not the hole's to take.
        assert_eq!(rendered("a · {limits}{cost} · b", "", ""), "a · b");
        assert_eq!(rendered("a | {limits}{cost} | b", "", ""), "a | b");
        assert_eq!(rendered("a · {limits}{cost}", "", ""), "a");
        assert_eq!(rendered("{limits}{cost} · b", "", ""), "b");

        // A mark inside the run goes with it, and the run still spends one.
        assert_eq!(rendered("a · {limits} · {cost} · b", "", ""), "a · b");
        assert_eq!(rendered("a · {limits} {cost} · b", "", ""), "a · b");

        // Two of the same mark, hugging either side of a hole, are one mark:
        // the template's own text, and not two of them where one hole stands.
        assert_eq!(rendered("x·{limits}·{cost}·y", "", ""), "x·y");
        assert_eq!(rendered("a·{limits}·{cost}·y", "", ""), "a·y");
        assert_eq!(
            rendered("x·{limits}·{cost}·y", "5h 37%", "5h 37%"),
            "x·5h 37%·5h 37%·y"
        );
        assert_eq!(rendered("x·{limits}·y", "", "$0.05"), "x·y");
    }

    #[test]
    fn what_the_template_wrote_before_its_first_word_stands() {
        let rendered = |template: &str| expand_template(template, &said("", "$0.05"));

        // Only the end of a footer is closed: the room a template makes for
        // itself at the start is the template's, not a hole's.
        assert_eq!(rendered("  └ {tool}"), "  └ shell");
        assert_eq!(rendered("\t{tool}"), "\tshell");
        assert_eq!(rendered("  {tool}: {limits}"), "  shell:");
    }

    #[test]
    fn command_receives_json_on_stdin_and_failure_never_breaks_tool_result() {
        let clock = lh_host::clock::Clock::default();
        let data = MeterData {
            session_id: "s1",
            profile: "a",
            model: "m",
            tool: "shell",
            turn: 2,
            calls: 4,
            context_tokens: 100,
            context_window: 1000,
            context_pct: 10,
            input_tokens: 200,
            cached_tokens: 50,
            output_tokens: 30,
            cost_usd: Some(0.01),
            limits: "",
            cost: "$0.01".into(),
            elapsed_ms: 12,
            cwd: "/tmp".into(),
        };
        let flag = Flag::new(false);
        // The meter runs its command with the host's variables and no other
        // environment; `read` and `printf` are the shell's own, so the copy
        // this asks for needs no program the test would have to find.
        let copy = "read -r payload; printf %s \"$payload\"";
        let ok_spec = MeterSpec {
            template: Some("[t] {tool}".into()),
            command: Some(
                Argv::try_from(vec!["/bin/sh".into(), "-c".into(), copy.into()]).unwrap(),
            ),
            timeout_s: Int::of::<2>(),
            max_bytes: Int::of::<512>(),
        };
        let rendered = render(&ok_spec, &[], &clock, &data, Some(Path::new("/tmp")), &flag);
        assert!(rendered.starts_with("[t] shell\n{"), "{rendered}");
        assert!(rendered.contains("\"session_id\":\"s1\""), "{rendered}");
        assert!(rendered.contains("\"calls\":4"), "{rendered}");

        let fail_spec = MeterSpec {
            template: None,
            command: Some(
                Argv::try_from(vec!["/bin/sh".into(), "-c".into(), "exit 7".into()]).unwrap(),
            ),
            timeout_s: Int::of::<2>(),
            max_bytes: Int::of::<512>(),
        };
        let failed = render(
            &fail_spec,
            &[],
            &clock,
            &data,
            Some(Path::new("/tmp")),
            &flag,
        );
        assert_eq!(failed, "[meter failed: exit 7]");
    }
    /// A payload a pair cannot hold is a meter that failed, and says so: no
    /// program reads the pair yet, so a write that waited would wait for ever.
    #[test]
    fn a_payload_no_pair_holds_fails_the_meter_and_waits_for_nothing() {
        let clock = lh_host::clock::Clock::default();
        let limits = "x".repeat(4 * 1024 * 1024);
        let data = said(&limits, "$0.01");
        let spec = MeterSpec {
            template: None,
            command: Some(
                Argv::try_from(vec!["/bin/sh".into(), "-c".into(), "cat".into()]).unwrap(),
            ),
            timeout_s: Int::of::<2>(),
            max_bytes: Int::of::<512>(),
        };

        let rendered = render(&spec, &[], &clock, &data, None, &Flag::new(false));

        assert_eq!(rendered, "[meter failed: stdin]");
    }
}
