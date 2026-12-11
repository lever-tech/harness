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
    let max_bytes = spec.max_bytes.0 as usize;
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

    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open + 1..];
        if let Some(close) = rest.find('}') {
            let key = &rest[..close];
            if let Some(val) = lookup(key) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &rest[close + 1..];
        } else {
            out.push('{');
            break;
        }
    }
    out.push_str(rest);
    out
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
    let stdin = match executor::pair() {
        Ok((rx, mut tx)) => {
            if tx.write_all(&payload).is_err() {
                return "[meter failed: stdin]".into();
            }
            drop(tx);
            File::from(OwnedFd::from(rx))
        }
        Err(_) => return "[meter failed: pipe]".into(),
    };

    let mut command = Command::new(&argv.program);
    command
        .args(&argv.args)
        .current_dir(cwd.unwrap_or(Path::new("/")))
        .env_clear()
        .envs(variables.iter().cloned());

    let max_bytes = spec.max_bytes.0 as usize;
    let timeout = Duration::from_secs(u64::from(spec.timeout_s.0));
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
            timeout_s: Int(2),
            max_bytes: Int(512),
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
            timeout_s: Int(2),
            max_bytes: Int(512),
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
}
