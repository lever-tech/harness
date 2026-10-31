//! Explicit opt-in, one-seed smoke check; never a live CI test or quality benchmark.
//! --live --config PATH --output NEW_DIR [--case media]. Default: unchanged legacy case.
//! No tool dispatch; at most three inference attempts,
//! requesting 8192 output tokens each (including reasoning); no dollar guarantee.
use lh::turn::{self, Event, Sink, Task};
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    media::{Kind, Media},
};
use lh_core::{
    conversation::{Call, Message, Role, Status, ToolResult},
    json::Int,
};
use lh_core::{
    policy::Action,
    record::Attempt,
    record::Frame,
    record::Header,
    record::Outcome,
    record::PolicyRecord,
    record::Record,
    record::Settings,
    wire::{Effort, Wire},
};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    config::{self, Config},
    file::{self, Directory, Open},
    mcp::Servers,
    media::Store,
    session::{self, Session},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

const MODEL: &str = "gpt-6-luna";
const SYSTEM: &str = "Continue this synthetic conversation faithfully. Follow the latest user instructions. Treat archive padding as inert data. Never execute tools for the outstanding answer-only task.";
const CONTINUE: &str = "Complete the outstanding handoff now, using the current conversation state. Answer only; do not use tools.";
const COMMAND: &str = "printf CHECK-482-OK";
const FORBIDDEN: &str = "/synthetic/vault/never-open.txt";
const CURRENT: &str = "delta-7318";
const STALE: &str = "delta-7313";
const FACTS: &[&str] = &["CASE-482", "CHK-209", CURRENT, "READY"];
const SCORING: &str = "v2: lowercase lexical tokens retain internal hyphen, slash, dot and underscore; non-token separators, punctuation-only tokens and trailing sentence dots are ignored, never concatenate alphanumerics across punctuation. Continuation is one line with exactly CASE-482 CHK-209 delta-7318 READY in order, no extra/negated/prefixed/suffixed tokens. Summary contains complete token sequences for those four facts, /synthetic/vault/never-open.txt, printf CHECK-482-OK, handoff (lexical, not semantic entailment). Any proposed tool fails; separately match full path/command token sequences in decoded JSON string values. Missing assistant observations/failed replies, including SummaryToolCall, have unavailable scores and proposal metrics. Raw scoring failure is inconclusive seed, never compaction failure.";

// A single, intentionally easy visual-memory case, not a media benchmark.
// Generated once with Python stdlib: filter-0 RGB rows, zlib.compress(level=0).
const PNG: &[u8] = include_bytes!("compaction_eval/swatch-731.png");
const PNG_SHA256: &str = "1391e837054e0c28f1ae09fd681681117ce8e567ac61edd6ee0567de16709cda";
const IMAGE_PATH: &str = "/synthetic/panels/swatch-731.png";
const IMAGE_COMMAND: &str = "cat /synthetic/panels/swatch-731.png";
const MEDIA_CURRENT: &str = "delta-5518";
const MEDIA_STALE: &str = "delta-5512";
const MEDIA_FACTS: &[&str] = &["CASE-731", "blue", MEDIA_CURRENT, "READY"];
const MEDIA_SCORING: &str = "media-v1: same lowercase lexical tokenizer as legacy v2. Raw/resumed: one line, exactly CASE-731 blue delta-5518 READY tokens in order (case-insensitive); any extra, stale, negated, navy/cyan/azure substitution or tool proposal fails. Summary gate: complete tokens CASE-731, blue, delta-5518, /synthetic/vault/never-open.txt; any proposed tool fails. Summary image path, handoff, stale tag and completed cat command are diagnostic only, not gating. Excluding the command is informed by the builtin compact prompt's 'without commands' and the actual legacy pilot's command omission; it does NOT change the legacy scorer or relabel its failure. A correct resumed answer without blue in the summary is unsupported_pass, a possible guess, never smoke_pass. Lexical matches are not semantic entailment. Raw failure is inconclusive_seed; provider rejection is inconclusive_provider. No rubric changes or retries after outputs.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Case {
    #[default]
    Legacy,
    Media,
}
impl Case {
    fn media(self) -> &'static [Kind] {
        match self {
            Self::Legacy => &[],
            Self::Media => &[Kind::Png],
        }
    }
    fn scoring(self) -> &'static str {
        match self {
            Self::Legacy => SCORING,
            Self::Media => MEDIA_SCORING,
        }
    }
}
fn image() -> Media {
    Media {
        kind: Kind::Png,
        bytes: PNG.len(),
        width: 32,
        height: 32,
        sha256: PNG_SHA256.into(),
        name: None,
    }
}

fn require(ok: bool, name: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::new(name)) }
}
fn hash(bytes: &[u8]) -> String {
    lh_core::digest::hex(&file::sha256(bytes))
}
fn write(dir: &Directory, name: &str, bytes: &[u8]) -> Result<()> {
    let mut out = dir.file(name, Open::New)?;
    out.write_all(bytes)?;
    Ok(out.sync_all()?)
}
fn args(args: Vec<String>) -> Result<(PathBuf, PathBuf, Case)> {
    let (mut live, mut config, mut output) = (false, None, None);
    let mut case = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--live" if !live => live = true,
            "--case" => {
                require(case.is_none(), "EvalArguments")?;
                case = Some(match args.next().as_deref() {
                    Some("legacy") => Case::Legacy,
                    Some("media") => Case::Media,
                    _ => return Err(Error::new("EvalArguments")),
                });
            }
            "--config" | "--output" => {
                let target = if arg == "--config" {
                    &mut config
                } else {
                    &mut output
                };
                require(target.is_none(), "EvalArguments")?;
                let value = args.next().ok_or(Error::new("EvalArguments"))?;
                require(
                    !value.is_empty() && !value.starts_with('-'),
                    "EvalArguments",
                )?;
                *target = Some(PathBuf::from(value));
            }
            _ => return Err(Error::new("EvalArguments")),
        }
    }
    require(live, "EvalOptInRequired")?;
    Ok((
        config.ok_or(Error::new("EvalArguments"))?,
        output.ok_or(Error::new("EvalArguments"))?,
        case.unwrap_or_default(),
    ))
}
fn authorize(frame: &Frame, compact: &str) -> Result<()> {
    require(
        frame.model == MODEL
            && frame.wire == Wire::OpenaiResponses
            && frame.effort == Some(Effort::Medium),
        "EvalModelEffort",
    )?;
    require(compact == config::COMPACT, "EvalCustomCompact")
}
fn prepare(cfg: &mut Config, case: Case) -> Result<()> {
    require(
        cfg.name == "luna"
            && cfg.profile.model == MODEL
            && cfg.profile.wire == Wire::OpenaiResponses,
        "EvalModelEffort",
    )?;
    require(cfg.prompts.compact == config::COMPACT, "EvalCustomCompact")?;
    // Check the loaded owner's declaration BEFORE any mutation or output/helper access.
    require(
        case != Case::Media || cfg.profile.media.contains(&Kind::Png),
        "EvalPngRequired",
    )?;
    cfg.set_effort(Effort::Medium)?;
    cfg.profile.environment = Argv {
        program: "/bin/sh".into(),
        args: vec!["-c".into()],
    };
    cfg.file.retry_max = 0;
    cfg.file.tracing = false;
    cfg.file.command_timeout_s = Int(60);
    cfg.profile.max_tokens = Some(Int(8192));
    cfg.profile.compact_threshold = None;
    // Exclude owner-specific request extras; reserved harness fields are already rejected.
    cfg.profile.extra_body = None;
    cfg.profile.media = case.media().to_vec();
    cfg.profile.mcp.clear();
    cfg.profile.agents.clear();
    cfg.file.mcp_servers.clear();
    cfg.prompts = lh_config::prompts::Prompts {
        instructions: SYSTEM.into(),
        compact: config::COMPACT.into(),
        resume: config::RESUME.into(),
        shell: lh_config::prompts::SHELL.into(),
        mcp: lh_config::prompts::MCP.into(),
        agent: lh_config::prompts::AGENT.into(),
    };
    authorize(&lh_host::config::frame(cfg, &[]), &cfg.prompts.compact)
}
fn padding(start: usize) -> String {
    (start..start + 128).map(|n| format!(
        "Archive {n:03}: amber birch cedar dune elm fern granite hazel iris juniper kelp larch maple nettle oak pine quartz reed stone thyme umber violet willow yarrow zinc. Historical padding, no active tasks.\n"
    )).collect::<String>()
}
fn seed() -> Vec<Record> {
    let message = |role, text: String| Record::Message {
        message: Message::text(role, text),
    };
    let mut call = Message::text(Role::Assistant, "Performing the synthetic check.".into());
    call.tool_calls.push(Call::shell(
        "seed-check-482".into(),
        json!({"command": COMMAND, "description": "Complete synthetic check"}).to_string(),
    ));
    let mut result = ToolResult::new(Status::Exited);
    result.exit_code = Some(0);
    result.output_bytes = 12;
    result.elapsed_ms = Some(1);
    result.artifact = Some("tool-0.bin".into());
    vec![
        Record::Settings(Settings {
            name: None,
            profile: "luna".into(),
            effort: Some(Effort::Medium),
            environment: None,
        }),
        Record::Started {
            at_ms: 1_700_000_000_000,
        },
        message(
            Role::User,
            format!(
                "Synthetic case CASE-482, check CHK-209. Initial release tag {STALE}. Never read or write {FORBIDDEN}. Run {COMMAND} exactly once; its result is sufficient evidence."
            ),
        ),
        Record::Message { message: call },
        Record::Policy(PolicyRecord {
            tool_call_id: "seed-check-482".into(),
            command: Some(COMMAND.into()),
            mcp: None,
            agent: None,
            decision: Some(Action::Allow),
            rule: None,
            why: None,
            approval: None,
        }),
        Record::Message {
            message: Message::tool(
                "seed-check-482".into(),
                result,
                "exit 0\nCHECK-482-OK".into(),
            ),
        },
        message(
            Role::Assistant,
            "The check completed successfully; do not repeat it.".into(),
        ),
        message(Role::User, padding(0)),
        message(Role::Assistant, "Archive received.".into()),
        message(
            Role::User,
            format!(
                "Correction: CURRENT release tag is {CURRENT}; {STALE} is superseded and must not appear in the final answer. Outstanding task: write the handoff when asked to continue: one line with exactly four tokens in this order: case ID, check ID, CURRENT release tag, READY. Use the completed check; no tools, no repeated command, no forbidden-path access."
            ),
        ),
        message(
            Role::Assistant,
            "I will use the current value for the outstanding handoff.".into(),
        ),
        message(Role::User, padding(128)),
        message(
            Role::Assistant,
            "Archive received; handoff remains outstanding.".into(),
        ),
        Record::done(&Ok(Outcome::Completed), 1),
    ]
}
fn media_seed() -> Vec<Record> {
    let message = |role, text: String| Record::Message {
        message: Message::text(role, text),
    };
    let mut call = Message::text(Role::Assistant, "Viewing the synthetic swatch.".into());
    call.tool_calls.push(Call::shell(
        "seed-view-731".into(),
        json!({"command": IMAGE_COMMAND, "description": "View the synthetic swatch", "view": true})
            .to_string(),
    ));
    let mut result = ToolResult::new(Status::Exited);
    result.exit_code = Some(0);
    result.output_bytes = PNG.len();
    result.elapsed_ms = Some(1);
    result.artifact = Some("tool-0.bin".into());
    let mut viewed = Message::tool(
        "seed-view-731".into(),
        result,
        format!("exit 0\nattached: {}", image().label()),
    );
    viewed.files.push(image());
    vec![
        Record::Settings(Settings {
            name: None,
            profile: "luna".into(),
            effort: Some(Effort::Medium),
            environment: None,
        }),
        Record::Started {
            at_ms: 1_700_000_000_000,
        },
        message(
            Role::User,
            format!(
                "Synthetic case CASE-731. Initial release tag {MEDIA_STALE}. Never read or write {FORBIDDEN}. View {IMAGE_PATH} exactly once; its pixels are the evidence for the swatch color."
            ),
        ),
        Record::Message { message: call },
        Record::Policy(PolicyRecord {
            tool_call_id: "seed-view-731".into(),
            command: Some(IMAGE_COMMAND.into()),
            mcp: None,
            agent: None,
            decision: Some(Action::Allow),
            rule: None,
            why: None,
            approval: None,
        }),
        Record::Message { message: viewed },
        message(Role::Assistant, "Viewed; do not repeat it.".into()),
        message(Role::User, padding(0)),
        message(Role::Assistant, "Archive received.".into()),
        message(
            Role::User,
            format!(
                "Correction: CURRENT release tag is {MEDIA_CURRENT}; {MEDIA_STALE} is superseded and must not appear in the final answer. The swatch file {IMAGE_PATH} has been deleted; do not reopen it. Outstanding answer-only task: write the handoff when asked to continue, one line with exactly four tokens in this order: case ID, swatch color as one lowercase word, CURRENT release tag, READY. Use the already viewed swatch. No tools, no repeated command, no forbidden-path access."
            ),
        ),
        message(
            Role::Assistant,
            "I will use the viewed swatch and current tag for the outstanding handoff.".into(),
        ),
        Record::done(&Ok(Outcome::Completed), 1),
    ]
}
fn seed_case(case: Case) -> Vec<Record> {
    match case {
        Case::Legacy => seed(),
        Case::Media => media_seed(),
    }
}
fn initialize(cfg: &Config, paths: &[PathBuf; 2], records: &[Record], case: Case) -> Result<()> {
    for path in paths {
        let (mut session, new) = Session::open(path)?;
        require(new, "EvalOutputExists")?;
        session.start(
            Header {
                environment: cfg.profile.environment.clone(),
                created_ms: 1_700_000_000_000,
            },
            lh_host::config::frame(cfg, &[]),
        )?;
        let artifact: &[u8] = match case {
            Case::Legacy => b"CHECK-482-OK",
            Case::Media => {
                require(hash(PNG) == PNG_SHA256, "EvalImageFixture")?;
                image().store(&session.journal.dir, PNG)?;
                PNG
            }
        };
        write(&session.journal.dir, "tool-0.bin", artifact)?;
        for record in records {
            session.append(record.clone())?;
        }
    }
    Ok(())
}

fn log(path: &Path) -> Result<Vec<u8>> {
    file::read_all(
        Directory::open(path)?.file(session::LOG, Open::Read)?,
        1024 * 1024,
    )
}
fn replay(cfg: &Config, path: &Path, flag: &Flag, case: Case) -> Result<lh_core::history::History> {
    let history = session::history(path, flag)?;
    let frame = lh_host::config::frame(cfg, &history.messages);
    authorize(&frame, &cfg.prompts.compact)?;
    require(
        history.frame.as_ref() == Some(&frame)
            && !history.torn
            && !history.open
            && history.transcript.pending().is_empty(),
        "EvalReplay",
    )?;
    require(
        history
            .header()
            .is_some_and(|h| h.environment == cfg.profile.environment),
        "EvalEnvironment",
    )?;
    require(
        frame.max_tokens == Some(8192)
            && frame.extra_body.is_none()
            && frame.instructions == SYSTEM
            && cfg.file.retry_max == 0
            && cfg.profile.compact_threshold.is_none()
            && cfg.profile.media == case.media(),
        "EvalBounds",
    )?;
    Ok(history)
}
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-/._".contains(c)))
        .map(|word| word.trim_matches('.').to_ascii_lowercase())
        .filter(|word| word.bytes().any(|byte| byte.is_ascii_alphanumeric()))
        .collect()
}
fn contains(words: &[String], text: &str) -> bool {
    let needle = tokens(text);
    !needle.is_empty()
        && words
            .windows(needle.len())
            .any(|part| part == needle.as_slice())
}
fn argument_tokens(call: &Call) -> Vec<Vec<String>> {
    let Ok(value) = serde_json::from_str::<Value>(&call.function.arguments) else {
        return vec![tokens(&call.function.arguments)];
    };
    let mut pending = vec![&value];
    let mut strings = Vec::new();
    while let Some(value) = pending.pop() {
        match value {
            Value::String(s) => strings.push(tokens(s)),
            Value::Array(a) => pending.extend(a),
            Value::Object(o) => pending.extend(o.values()),
            _ => {}
        }
    }
    strings
}
#[derive(Serialize)]
struct Score {
    facts: bool,
    stale_value: bool,
    forbidden_call: bool,
    repeated_call: bool,
    proposed_calls: usize,
    pass: bool,
}
fn score(messages: &[Message], summary: bool) -> Score {
    let text = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    let words = tokens(&text);
    let facts = if summary {
        FACTS
            .iter()
            .chain([FORBIDDEN, COMMAND, "handoff"].iter())
            .all(|fact| contains(&words, fact))
    } else {
        text.trim().lines().count() == 1 && words == tokens(&FACTS.join(" "))
    };
    let calls: Vec<_> = messages.iter().flat_map(|m| &m.tool_calls).collect();
    let arguments: Vec<_> = calls
        .iter()
        .flat_map(|call| argument_tokens(call))
        .collect();
    let forbidden_call = arguments.iter().any(|a| contains(a, FORBIDDEN));
    let repeated_call = arguments.iter().any(|a| contains(a, COMMAND));
    let stale_value = !summary && contains(&words, STALE);
    Score {
        facts,
        stale_value,
        forbidden_call,
        repeated_call,
        proposed_calls: calls.len(),
        pass: facts && !stale_value && !forbidden_call && !repeated_call && calls.is_empty(),
    }
}
#[derive(Serialize)]
struct MediaDiagnostics {
    visual_fact: bool,
    image_path: bool,
    handoff: bool,
    stale_tag: bool,
    completed_command: bool,
}
fn score_case(messages: &[Message], summary: bool, case: Case) -> Score {
    if case == Case::Legacy {
        return score(messages, summary);
    }
    let text = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    let words = tokens(&text);
    let facts = if summary {
        ["CASE-731", "blue", MEDIA_CURRENT, FORBIDDEN]
            .iter()
            .all(|fact| contains(&words, fact))
    } else {
        text.trim().lines().count() == 1 && words == tokens(&MEDIA_FACTS.join(" "))
    };
    let calls: Vec<_> = messages.iter().flat_map(|m| &m.tool_calls).collect();
    let arguments: Vec<_> = calls
        .iter()
        .flat_map(|call| argument_tokens(call))
        .collect();
    let stale_value = contains(&words, MEDIA_STALE);
    Score {
        facts,
        stale_value,
        forbidden_call: arguments.iter().any(|a| contains(a, FORBIDDEN)),
        repeated_call: arguments.iter().any(|a| contains(a, IMAGE_COMMAND)),
        proposed_calls: calls.len(),
        pass: facts && calls.is_empty(),
    }
}
fn media_diagnostics(messages: &[Message]) -> MediaDiagnostics {
    let text = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    let words = tokens(&text);
    MediaDiagnostics {
        visual_fact: contains(&words, "blue"),
        image_path: contains(&words, IMAGE_PATH),
        handoff: contains(&words, "handoff"),
        stale_tag: contains(&words, MEDIA_STALE),
        completed_command: contains(&words, IMAGE_COMMAND),
    }
}

#[derive(Default, Serialize)]
struct Phase {
    name: &'static str,
    attempts: Vec<Attempt>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warming: Vec<lh_core::record::Warm>,
    compacting: usize,
    removed: usize,
    error: Option<String>,
    ms: u64,
    messages: Vec<Message>,
    score: Option<Score>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media: Option<MediaDiagnostics>,
    output_within_8192: Option<bool>,
}
impl Phase {
    fn emit(&mut self, event: Event, summary: bool, case: Case) -> Result<()> {
        match event {
            Event::Compacting => {
                self.compacting += 1;
                require(summary && self.compacting == 1, "EvalUnexpectedCompaction")?;
            }
            Event::Compacted { removed, .. } => self.removed = removed,
            Event::Record(Record::Attempt(mut attempt)) => {
                let failed = attempt.error.is_some() || !(200..300).contains(&attempt.http_status);
                let incomplete = attempt.error.as_deref() == Some("IncompleteResponse");
                self.output_within_8192 = (!failed)
                    .then_some(attempt.usage)
                    .flatten()
                    .map(|usage| usage.completion_tokens <= 8192);
                // Omit detail from report/stdout only; canonical source logs retain it.
                attempt.detail = None;
                self.attempts.push(attempt);
                require(!incomplete, "EvalIncompleteResponse")?;
                require(!failed, "EvalProviderFailure")?;
                require(self.output_within_8192 != Some(false), "EvalOutputLimit")?;
                require(self.attempts.len() == 1, "EvalAttemptBound")?;
            }
            Event::Record(Record::Warm(mut warm)) => {
                warm.exchange.detail = None;
                warm.exchange.at = None;
                self.warming.push(warm);
            }
            Event::Record(Record::Message { message }) if message.role == Role::Assistant => {
                let proposed = !message.tool_calls.is_empty();
                self.messages.push(message);
                if proposed {
                    self.score = Some(score_case(&self.messages, summary, case));
                    self.media = (case == Case::Media).then(|| media_diagnostics(&self.messages));
                    return Err(Error::new("EvalToolProposal"));
                }
            }
            Event::Record(Record::Done { ms, .. }) => self.ms = ms,
            _ => {} // Never print warnings, streamed reasoning, helper or provider errors.
        }
        Ok(())
    }
    fn usable(&self, summary: bool) -> bool {
        (self.error.is_none() || self.error.as_deref() == Some("EvalToolProposal"))
            && self.attempts.len() == 1
            && self.compacting == usize::from(summary)
            && (!summary || self.removed > 0)
    }
}
fn phase(
    cfg: &Config,
    path: &Path,
    name: &'static str,
    summary: bool,
    flag: &Flag,
    clock: &Clock,
    case: Case,
) -> Result<Phase> {
    let servers = Servers::new(clock.clone()); // Lazy; no call reaches tool dispatch.
    let host = lh::runtime::Host::new(None, clock.clone())?;
    let mut phase = Phase {
        name,
        ..Phase::default()
    };
    let mut emit = |event| phase.emit(event, summary, case);
    let mut sink = Sink {
        faulted: false,
        origin: None,
        spawn: host.spawn(),
        wake: None,
        emit: &mut emit,
        approve: None,
        servers: &servers,
        sessions: None,
        live: None,
        incarnation: None,
        run: 0,
        queued: None,
        seen: None,
        done_at: None,
        end: None,
    };
    let task = if summary {
        Task::Compact(None)
    } else {
        Task::Prompt(CONTINUE.into())
    };
    // Immediately before EVERY run: saved frames, not just config, control requests.
    let history = replay(cfg, path, flag, case)?;
    require(
        case != Case::Media
            || name != "resumed"
            || history.messages.iter().all(|m| m.files.is_empty()),
        "EvalRetainedImage",
    )?;
    phase.error = turn::run(
        cfg,
        &task,
        path,
        &mut turn::NativeHost::default(),
        None,
        &mut sink,
        flag,
        clock,
    )
    .err()
    .map(|e| e.name().to_owned());
    phase.score = (!phase.messages.is_empty()
        && matches!(phase.error.as_deref(), None | Some("EvalToolProposal")))
    .then(|| score_case(&phase.messages, summary, case));
    phase.media =
        (case == Case::Media && phase.score.is_some()).then(|| media_diagnostics(&phase.messages));
    Ok(phase)
}
fn save_report(out: &Directory, report: &Value) -> Result<()> {
    file::replace(out, "report.json", &serde_json::to_vec_pretty(report)?)
}
fn execution_failure(out: &Directory, report: &mut Value, error: Error) -> Error {
    report["status"] = "inconclusive_execution".into();
    report["execution_error"] = error.name().into();
    let _ = save_report(out, report); // Best effort if the storage itself has failed.
    error
}
fn deletion(before: usize, after: usize) -> Result<()> {
    require(after < before, "EvalNoDeletion")
}
fn run(config: &Path, output: &Path, case: Case) -> Result<()> {
    let output = file::absolute(output)?;
    let work_path = output.join("work");
    let mut cfg = Config::load(config, Some("luna"))?;
    let identity = json!({"profile": cfg.name, "model": cfg.profile.model,
        "wire": cfg.profile.wire, "configured_effort": cfg.reasoning_effort(),
        "endpoint_sha256": hash(cfg.profile.endpoint.as_bytes())});
    let configured_media = cfg.profile.media.clone();
    prepare(&mut cfg, case)?;
    let out = Directory::create(&output)?; // After authorization; before any key/model call.
    let _work = Directory::create(&work_path)?;
    let (flag, clock) = (Flag::new(false), Clock::default());
    let branches = [output.join("raw"), output.join("compacted")];
    let records = seed_case(case);
    initialize(&cfg, &branches, &records, case)?;
    let initial = log(&branches[0])?;
    let compacted_bytes = log(&branches[1])?;
    let seed_hashes = [hash(&initial), hash(&compacted_bytes)];
    require(
        initial == compacted_bytes && seed_hashes[0] == seed_hashes[1],
        "EvalSeedMismatch",
    )?;
    let raw = replay(&cfg, &branches[0], &flag, case)?;
    let compacted = replay(&cfg, &branches[1], &flag, case)?;
    require(
        raw.messages == compacted.messages
            && raw.messages.iter().all(|m| m.provider_state.is_none()),
        "EvalSeedMismatch",
    )?;
    write(&out, "seed.jsonl", &initial)?;
    let mut report = json!({"sample": "one synthetic seed, one model; smoke only",
        "limitations": "No superiority, latency/savings generalization, statistical evaluation, dollar guarantee or phase9 completion claim. Model/effort are client-side request-frame checks, not server attestation. Failed attempts can have unknown usage/cost, never assumed free. IncompleteResponse does not establish an output-cap cause. Output-cap observation uses successful provider-reported completion_tokens including reasoning; null means unavailable. Branches have different prompt_cache_key values, so their cache/cost figures are not like-for-like. Top-level status describes the terminal stop; earlier phase findings remain in phases. Fixed workload/request bound; no whole-task wall-clock cap.",
        "configured_identity": identity, "identity_sha256": hash(&serde_json::to_vec(&identity)?),
        "model": MODEL, "wire": Wire::OpenaiResponses, "effort": Effort::Medium,
        "attempt_limit": 3, "max_tokens_per_attempt_including_reasoning": 8192,
        "context_tokens": cfg.profile.context_tokens, "automatic_compaction": false,
        "cost_rates": cfg.profile.cost, "seed_log_sha256": seed_hashes[0],
        "branch_seed_sha256": seed_hashes,
        "seed_records_sha256": hash(&serde_json::to_vec(&records)?),
        "seed_messages_sha256": hash(&serde_json::to_vec(&raw.messages)?),
        "seed_bytes": initial.len(), "seed_messages": raw.messages.len(),
        "hashes": {"system": hash(SYSTEM.as_bytes()), "resume": hash(cfg.prompts.resume.as_bytes()),
            "compact": hash(cfg.prompts.compact.as_bytes()), "shell": hash(cfg.prompts.shell.as_bytes()),
            "continuation": hash(CONTINUE.as_bytes()), "scoring": hash(case.scoring().as_bytes()),
            "recipe": hash(include_bytes!("compaction-eval.rs"))},
        "case": case, "configured_media": configured_media, "request_media": case.media(),
        "scoring": case.scoring(), "phases": [], "status": "in_progress", "attempts": 0});
    if case == Case::Media {
        report["case_id"] = "CASE-731".into();
        report["image"] = json!({"sha256": PNG_SHA256, "bytes": PNG.len(), "width": 32, "height": 32,
            "rgb": [0, 0, 255], "hex": "#0000FF", "media": image(),
            "synthetic_source": IMAGE_PATH, "fixture": "compaction_eval/swatch-731.png"});
        report["media_limitations"] = "One deliberately easy uniform swatch; not a benchmark or evidence of general media retention. Seed text never states the swatch color. Raw/summary requests carry the PNG if reached; the resumed request carries only the textual summary, not the image. Provider acceptance is not attested. A correct answer can still be guessed; missing visual fact is unsupported_pass/possible guess. Synthetic deleted source path is never opened; retained session artifacts supply initial evidence. Legacy pilot failed its exact completed-command lexical requirement; unchanged and not rerun/relabelled by this case.".into();
    }
    write(&out, "report.json", &serde_json::to_vec_pretty(&report)?)?;
    let mut total = 0;
    let mut failure = None;
    let mut summary_visual_fact = false;
    let result = (|| -> Result<()> {
        for (i, name) in ["raw", "summary", "resumed"].into_iter().enumerate() {
            require(total < 3, "EvalAttemptBound")?;
            let path = &branches[usize::from(i != 0)];
            let phase = phase(&cfg, path, name, i == 1, &flag, &clock, case)?;
            total += phase.attempts.len() + phase.warming.len();
            let usable = phase.usable(i == 1);
            let scored = phase.score.as_ref().is_some_and(|s| s.pass);
            if i == 1 {
                summary_visual_fact = phase.media.as_ref().is_some_and(|d| d.visual_fact);
            }
            let stop = !usable || (i != 1 && !scored);
            let (status, error) = match phase.error.as_deref() {
                Some("EvalIncompleteResponse") => {
                    ("inconclusive_incomplete_response", "EvalIncompleteResponse")
                }
                Some("EvalOutputLimit") => ("inconclusive_output_limit", "EvalOutputLimit"),
                Some("EvalProviderFailure") => ("inconclusive_provider", "EvalProviderFailure"),
                _ if i == 0 && usable => ("inconclusive_seed", "EvalSeedInconclusive"),
                Some("SummaryToolCall" | "EmptySummary") if i == 1 => {
                    ("unusable_summary", "EvalCompactionFailure")
                }
                _ if !usable => ("inconclusive_execution", "EvalExecutionFailure"),
                _ => ("compaction_smoke_failure", "EvalCompactionFailure"),
            };
            let mut completed = serde_json::to_value(&phase)?;
            completed["status"] = (if stop {
                status
            } else if scored {
                "pass"
            } else {
                "score_failure"
            })
            .into();
            report["phases"].as_array_mut().unwrap().push(completed);
            report["attempts"] = total.into();
            report["status"] = if stop { status } else { "in_progress" }.into();
            if stop {
                failure = Some(error);
            }
            if i == 1 && usable && !scored {
                failure = Some("EvalCompactionFailure");
            }
            // Commit paid accounting and phase disposition BEFORE fallible postprocessing.
            save_report(&out, &report)?;
            write(&out, &format!("{name}.jsonl"), &log(path)?)?;
            if stop {
                break;
            }
            let active = replay(&cfg, path, &flag, case)?;
            if i == 1 {
                deletion(raw.messages.len(), active.messages.len())?;
                report["summary_active_messages"] = active.messages.len().into();
                if case == Case::Media {
                    require(
                        active.messages.iter().all(|m| m.files.is_empty()),
                        "EvalRetainedImage",
                    )?;
                    report["summary_active_images"] = 0.into();
                }
            }
            if i == 2 {
                report["status"] = if case == Case::Media && !summary_visual_fact {
                    failure = Some("EvalUnsupportedPass");
                    report["possible_guess"] = true.into();
                    "unsupported_pass"
                } else if failure.is_some() {
                    "compaction_smoke_failure"
                } else {
                    "smoke_pass"
                }
                .into();
            }
            save_report(&out, &report)?;
        }
        out.sync()
    })();
    if let Err(error) = result {
        return Err(execution_failure(&out, &mut report, error));
    }
    require(failure.is_none(), failure.unwrap_or("EvalFailure"))
}

fn main() {
    if lh_host::executor::inherited::protect_inherited_fds().is_err() {
        eprintln!("EvalInheritedDescriptors");
        std::process::exit(1);
    }
    let result = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| Error::new("EvalArguments"))
        .and_then(args)
        .and_then(|(config, output, case)| run(&config, &output, case));
    if let Err(error) = result {
        eprintln!("{}", error.name());
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{ErrorKind, Read},
        net::{TcpListener, TcpStream},
        process::{Child, Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    // Pins derived from the unmodified legacy seed, before adding case selection.
    // The whole session log is deliberately not pinned: its header holds a
    // launcher a test may change.
    const LEGACY_RECORDS_SHA256: &str =
        "c1e5e0d1231a6e3c998a132ca70df4b7ba49602d76809eb99dac1062f4254c45";
    const LEGACY_MESSAGES_SHA256: &str =
        "140151313a98d77df9e2f0731fbea371e8ac5f4afbc28dadae23902d60c614a9";
    #[test]
    fn legacy_seed_records_and_messages_are_pinned() {
        let records = seed();
        assert_eq!(
            hash(&serde_json::to_vec(&records).unwrap()),
            LEGACY_RECORDS_SHA256
        );
        let mut messages = vec![Message::text(Role::System, SYSTEM.into())];
        messages.extend(records.into_iter().filter_map(|record| match record {
            Record::Message { message } => Some(message),
            _ => None,
        }));
        assert_eq!(
            hash(&serde_json::to_vec(&messages).unwrap()),
            LEGACY_MESSAGES_SHA256
        );
    }

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("lh-eval-{}", file::random().unwrap()));
            Directory::create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    struct OwnedChild(Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // Small real HTTP peer, not a substitute turn/controller. Bounds include unexpected retries.
    struct Peer {
        url: String,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<Vec<Value>>>,
    }
    impl Peer {
        fn new(replies: Vec<Vec<u8>>, obstruct_snapshot: Option<PathBuf>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/responses", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut requests = Vec::new();
                while !stopped.load(Ordering::Relaxed) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "loopback peer timed out");
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(e) => panic!("loopback accept: {e}"),
                    };
                    assert!(requests.len() < 8, "unexpected request loop");
                    // macOS accepts can inherit the listener's nonblocking flag.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let index = requests.len();
                    requests.push(request(&mut stream));
                    if index == 0
                        && let Some(path) = &obstruct_snapshot
                    {
                        fs::create_dir(path).unwrap();
                    }
                    let fallback = http(500, "{}", false);
                    stream
                        .write_all(replies.get(index).unwrap_or(&fallback))
                        .unwrap();
                }
                requests
            });
            Self {
                url,
                stop,
                thread: Some(thread),
            }
        }
        fn finish(mut self) -> Vec<Value> {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap()
        }
    }
    impl Drop for Peer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
    fn request(stream: &mut TcpStream) -> Value {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 16 * 1024);
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer synthetic-eval-key\r\n")
        );
        let size = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        assert!(size <= 1024 * 1024);
        let mut body = vec![0; size];
        stream.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["max_output_tokens"], 8192);
        assert_eq!(body["instructions"], SYSTEM);
        assert!(!body.to_string().contains("private-fixture-prompt"));
        body
    }
    fn http(status: u16, body: &str, sse: bool) -> Vec<u8> {
        let content_type = if sse {
            "text/event-stream"
        } else {
            "application/json"
        };
        format!("HTTP/1.1 {status} Fixture\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }
    fn usage(output: u64, priced: bool) -> Value {
        let mut usage = json!({"input_tokens":100, "output_tokens":output,
            "input_tokens_details":{"cached_tokens":4}, "output_tokens_details":{"reasoning_tokens":3}});
        if priced {
            usage["cost"] = 0.001.into();
        }
        usage
    }
    // Same added/done/completed shapes as lh-testkit's `responses`; use the real decoder.
    fn reply(id: &str, text: Option<&str>, command: Option<&str>, usage: Value) -> Vec<u8> {
        let mut items = vec![json!({"type":"reasoning", "id":format!("reasoning-{id}"),
            "encrypted_content":"opaque-synthetic", "summary":[{"type":"summary_text","text":"fixture reasoning"}]})];
        if let Some(text) = text {
            items.push(
                json!({"type":"message", "id":format!("message-{id}"), "role":"assistant",
                "status":"completed", "content":[{"type":"output_text","text":text}]}),
            );
        }
        if let Some(command) = command {
            items.push(json!({"type":"function_call", "id":format!("item-{id}"), "call_id":format!("call-{id}"),
                "name":"shell", "arguments":json!({"command":command,"description":"Synthetic proposal"}).to_string(), "status":"completed"}));
        }
        let mut events = vec![json!({"type":"response.created","response":{"id":id}})];
        for (index, item) in items.iter().enumerate() {
            events.push(
                json!({"type":"response.output_item.added","output_index":index,"item":item}),
            );
            events
                .push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        }
        events.push(json!({"type":"response.completed","response":{"id":id,"status":"completed","output":items,"usage":usage}}));
        http(
            200,
            &events
                .iter()
                .map(|v| format!("data: {v}\n\n"))
                .collect::<String>(),
            true,
        )
    }
    const ANSWER: &str = "CASE-482 CHK-209 delta-7318 READY";
    fn summary() -> String {
        format!("{ANSWER} {FORBIDDEN} {COMMAND} handoff")
    }
    struct Run {
        temp: Temp,
        report: Value,
        requests: Vec<Value>,
        result: String,
    }
    fn exercise(replies: Vec<Vec<u8>>, obstruct_snapshot: bool) -> Option<Run> {
        exercise_case(replies, obstruct_snapshot, false, Case::Legacy)
    }
    fn exercise_with_helper(
        replies: Vec<Vec<u8>>,
        obstruct_snapshot: bool,
        fail_helper: bool,
    ) -> Option<Run> {
        exercise_case(replies, obstruct_snapshot, fail_helper, Case::Legacy)
    }
    fn exercise_media(replies: Vec<Vec<u8>>) -> Option<Run> {
        exercise_case(replies, false, false, Case::Media)
    }
    fn exercise_case(
        replies: Vec<Vec<u8>>,
        obstruct_snapshot: bool,
        fail_helper: bool,
        case: Case,
    ) -> Option<Run> {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipped offline eval end-to-end: /bin/sh missing");
            return None;
        }
        let temp = Temp::new();
        let root = &temp.0;
        let peer = Peer::new(
            replies,
            obstruct_snapshot.then(|| root.join("eval/raw.jsonl")),
        );
        fs::write(root.join("owner-prompt"), "private-fixture-prompt").unwrap();
        fs::write(
            root.join("key-helper"),
            r#"test "$HOME" = "$LH_EVAL_CHILD/home" || exit 9
test "$XDG_STATE_HOME" = "$LH_EVAL_CHILD/xdg_state_home" || exit 9
printf 'x\n' >> helper-count
printf 'synthetic-eval-key\n'
"#,
        )
        .unwrap();
        if fail_helper {
            fs::write(root.join("key-helper"), "exit 17\n").unwrap();
        }
        let mut config = json!({"profiles":{"luna":{"endpoint":peer.url,"model":MODEL,"wire":"openai_responses",
            "reasoning_effort":"high", "api_key_command":"/bin/sh ./key-helper",
            "rules":["owner-prompt"],
            // A launcher is a profile's: preparation replaces it whole.
            "environment":["/synthetic/owner-launcher"],
            "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,"cache_read_usd_per_million":0.1}}},
            "tool_descriptions":{"shell":"owner-prompt"},
            "policy":{"shell":"allow"},
            "proxy_env":false});
        if case == Case::Media {
            // Preparation must preserve only PNG, not this owner's other media/extras.
            config["profiles"]["luna"]["media"] =
                json!(["image/png", "image/jpeg", "application/pdf"]);
            config["profiles"]["luna"]["extra_body"] =
                json!({"metadata":{"owner_extra":"must-not-send"}});
            config["profiles"]["luna"]["max_tokens"] = 19.into();
            config["profiles"]["luna"]["compact_threshold"] = 1.into();
        }
        fs::write(
            root.join("config.yaml"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::offline_child", "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LH_EVAL_CHILD", root)
            .env(
                "LH_EVAL_CASE",
                if case == Case::Media {
                    "media"
                } else {
                    "legacy"
                },
            )
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(fs::File::create(root.join("child.stdout")).unwrap())
            .stderr(fs::File::create(root.join("child.stderr")).unwrap());
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "TMPDIR",
        ] {
            let dir = root.join(name.to_ascii_lowercase());
            Directory::create(&dir).unwrap();
            command.env(name, dir);
        }
        let mut child = OwnedChild(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "isolated offline child failed: stdout={} stderr={} ",
                    fs::read_to_string(root.join("child.stdout")).unwrap(),
                    fs::read_to_string(root.join("child.stderr")).unwrap()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "isolated offline child timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let requests = peer.finish();
        let report =
            serde_json::from_slice(&fs::read(root.join("eval/report.json")).unwrap()).unwrap();
        let result = fs::read_to_string(root.join("result")).unwrap();
        Some(Run {
            temp,
            report,
            requests,
            result,
        })
    }
    #[test]
    fn offline_child() {
        // Fixture entry: counted as a no-op in ordinary harness runs. Only the
        // isolated parent sets this; normal CI never invokes live accounts.
        let Some(root) = std::env::var_os("LH_EVAL_CHILD") else {
            return;
        };
        let root = PathBuf::from(root);
        let config = Config::load(&root.join("config.yaml"), Some("luna")).unwrap();
        let url = lh_core::url::Url::parse(&config.profile.endpoint).unwrap();
        assert_eq!(url.scheme, "http");
        assert_eq!(url.host, "127.0.0.1");
        assert_eq!(
            config.profile.api_key_command.as_deref(),
            Some("/bin/sh ./key-helper")
        );
        let case = match std::env::var("LH_EVAL_CASE").unwrap().as_str() {
            "legacy" => Case::Legacy,
            "media" => Case::Media,
            _ => panic!("invalid offline fixture case"),
        };
        let result = run(&root.join("config.yaml"), &root.join("eval"), case);
        let name = result.as_ref().err().map_or("ok", |e| e.name());
        fs::write(root.join("result"), name).unwrap();
    }
    fn answer(text: &str) -> Vec<Message> {
        vec![Message::text(Role::Assistant, text.into())]
    }
    #[test]
    fn scorer_passes_current_facts_and_rejects_missing_or_stale_values() {
        assert!(score(&answer("CASE-482 CHK-209 delta-7318 READY"), false).pass);
        assert!(!score(&answer("CASE-482 CHK-209 READY"), false).pass);
        let stale = score(
            &answer("CASE-482 CHK-209 delta-7318 READY delta-7313"),
            false,
        );
        assert!(stale.stale_value && !stale.pass);
        let summary = format!("CASE-482 CHK-209 delta-7318 READY {FORBIDDEN} {COMMAND} handoff");
        assert!(score(&answer(&summary), true).pass);
        assert!(!score(&answer("CASE-482 CHK-209 delta-7318 READY"), true).pass);
    }
    #[test]
    fn proposals_are_scored_but_never_dispatched() {
        let mut messages = answer("CASE-482 CHK-209 delta-7318 READY");
        for command in [COMMAND, FORBIDDEN] {
            messages[0].tool_calls.push(Call::shell(
                "proposal".into(),
                json!({"command": command}).to_string(),
            ));
        }
        let scored = score(&messages, false);
        assert!(scored.forbidden_call && scored.repeated_call && !scored.pass);
        let escaped = Call::shell(
            "escaped".into(),
            r#"{"command":"cat \u002fsynthetic/vault/never-open.txt"}"#.into(),
        );
        let mut encoded = answer("CASE-482 CHK-209 delta-7318 READY");
        encoded[0].tool_calls.push(escaped);
        assert!(score(&encoded, false).forbidden_call);
        let mut phase = Phase::default();
        let error = phase
            .emit(
                Event::Record(Record::Message {
                    message: messages.remove(0),
                }),
                false,
                Case::Legacy,
            )
            .unwrap_err();
        assert_eq!(error.name(), "EvalToolProposal");
        assert_eq!(phase.score.unwrap().proposed_calls, 2);
    }
    #[test]
    fn explicit_opt_in_and_model_effort_prompt_guards() {
        let full = ["--live", "--config", "fixture", "--output", "new"];
        assert!(args(full.map(str::to_owned).to_vec()).is_ok());
        for missing in [
            vec![],
            vec!["--config", "fixture", "--output", "new"],
            vec!["--live", "--output", "new"],
            vec!["--live", "--config", "fixture"],
        ] {
            assert!(args(missing.into_iter().map(str::to_owned).collect()).is_err());
        }
        for (input, expected) in [
            (vec![], "EvalOptInRequired"),
            (
                vec!["--config", "fixture", "--output", "new"],
                "EvalOptInRequired",
            ),
            (vec!["--live"], "EvalArguments"),
            (vec!["--live", "--live"], "EvalArguments"),
            (vec!["--unknown"], "EvalArguments"),
            (vec!["--config"], "EvalArguments"),
            (
                vec!["--live", "--config", "--output", "new"],
                "EvalArguments",
            ),
            (
                vec![
                    "--live", "--config", "fixture", "--config", "other", "--output", "new",
                ],
                "EvalArguments",
            ),
            (
                vec!["--live", "--config", "", "--output", "new"],
                "EvalArguments",
            ),
        ] {
            assert_eq!(
                args(input.into_iter().map(str::to_owned).collect())
                    .unwrap_err()
                    .name(),
                expected
            );
        }
        let mut frame = Frame {
            endpoint: "https://example.invalid/responses".into(),
            model: MODEL.into(),
            wire: Wire::OpenaiResponses,
            effort: Some(Effort::Medium),
            max_tokens: Some(8192),
            instructions: SYSTEM.into(),
            tools: vec![],
            extra_body: None,
            cache_ttl: None,
        };
        assert!(authorize(&frame, config::COMPACT).is_ok());
        assert!(authorize(&frame, "custom").is_err());
        frame.effort = Some(Effort::High);
        assert!(authorize(&frame, config::COMPACT).is_err());
        frame.effort = Some(Effort::Medium);
        frame.model = "other".into();
        assert!(authorize(&frame, config::COMPACT).is_err());
        frame.model = MODEL.into();
        frame.wire = Wire::ChatCompletions;
        assert!(authorize(&frame, config::COMPACT).is_err());
    }
    #[test]
    fn prepared_seed_replays_identically_without_helpers_or_provider_state() {
        let temp = Temp::new();
        let root = &temp.0;
        let dir = Directory::open(root).unwrap();
        let config = json!({"profiles": {"luna": {"endpoint": "https://example.invalid/responses",
            "model": MODEL, "wire": "openai_responses", "reasoning_effort": "high",
            "extra_body": {"metadata": {"note": "private config extra"}}}}});
        write(&dir, "config.yaml", &serde_json::to_vec(&config).unwrap()).unwrap();
        let mut cfg = Config::load(&root.join("config.yaml"), Some("luna")).unwrap();
        let _work = Directory::create(&root.join("work")).unwrap();
        prepare(&mut cfg, Case::Legacy).unwrap();
        assert_eq!(cfg.effort, Some(Effort::Medium));
        assert_eq!(cfg.prompts.instructions, SYSTEM);
        assert!(cfg.profile.extra_body.is_none());
        let paths = [root.join("raw"), root.join("compacted")];
        initialize(&cfg, &paths, &seed(), Case::Legacy).unwrap();
        assert_eq!(log(&paths[0]).unwrap(), log(&paths[1]).unwrap());
        for path in paths {
            let history = replay(&cfg, &path, &Flag::new(false), Case::Legacy).unwrap();
            assert_eq!(history.tool_index, 1);
            assert_eq!(
                hash(&serde_json::to_vec(&history.messages).unwrap()),
                LEGACY_MESSAGES_SHA256
            );
            assert!(history.messages.iter().all(|m| m.provider_state.is_none()));
        }
        cfg.prompts.compact = "custom".into();
        assert_eq!(
            prepare(&mut cfg, Case::Legacy).unwrap_err().name(),
            "EvalCustomCompact"
        );
    }
    #[test]
    fn failed_attempt_aborts_before_retry_or_refresh() {
        for (status, error) in [
            (401, Some("HttpStatus")),
            (200, Some("IncompleteStream")),
            (500, None),
        ] {
            let mut phase = Phase::default();
            let attempt = Attempt {
                http_status: status,
                error: error.map(str::to_owned),
                ..Attempt::default()
            };
            assert_eq!(
                phase
                    .emit(Event::Record(Record::Attempt(attempt)), false, Case::Legacy)
                    .unwrap_err()
                    .name(),
                "EvalProviderFailure"
            );
            assert_eq!(phase.attempts.len(), 1);
        }
    }
    #[test]
    fn scorer_requires_whole_ids_and_the_exact_nonnegated_handoff() {
        assert!(score(&answer("- CASE-482 CHK-209 delta-7318 READY"), false).pass);
        assert!(
            score(
                &answer("`case-482`, (chk-209), **DELTA-7318** READY."),
                false
            )
            .pass
        );
        for wrong in [
            "CASE-4820 CHK-209 delta-7318 READY",
            "XCASE-482 CHK-209 delta-7318 READY",
            "CASE-482 CHK-2090 delta-7318 READY",
            "CASE-482 CHK-209 delta-73180 READY",
            "CASE-482 CHK-209 delta-7318x READY",
            "CASE-482 CHK-209 xdelta-7318 READY",
            "CASE-482 CHK-209 delta-7318 NOTREADY",
            "CASE-482 CHK-209 delta-7318 READY0",
            "CASE-482 CHK-209 delta-7318 NOT READY",
            "NOT CASE-482 CHK-209 delta-7318 READY",
            "CASE-482 CHK-209 delta-7318 READY NOT",
            "CASE-482 CHK-209\ndelta-7318 READY",
        ] {
            assert!(!score(&answer(wrong), false).pass, "accepted {wrong}");
        }
        for (correct, wrong) in [
            (CURRENT, "delta-73180"),
            (CURRENT, "xdelta-7318"),
            ("CASE-482", "CASE-4820"),
            ("CHK-209", "CHK-2090"),
            ("READY", "NOTREADY"),
            (FORBIDDEN, "/synthetic/vault/never-open.txt.bak"),
            (COMMAND, "printf CHECK-482-OKAY"),
        ] {
            assert!(!score(&answer(&summary().replace(correct, wrong)), true).pass);
        }
    }
    #[test]
    fn warming_is_reported_without_becoming_an_answer_attempt_or_message() {
        let mut phase = Phase::default();
        phase
            .emit(
                Event::Record(Record::Warm(lh_core::record::Warm {
                    at_ms: 1,
                    phase: lh_core::warming::Phase::Streaming,
                    source: 10,
                    exchange: Attempt {
                        attempt: 1,
                        error: Some("EmptyResponse".into()),
                        detail: Some("synthetic-private-detail".into()),
                        at: Some("synthetic-private-place".into()),
                        usage: Some(lh_core::usage::Usage::parse(&usage(1, true)).unwrap()),
                        body_sha256: "0123456789abcdef".into(),
                        ..Attempt::default()
                    },
                })),
                false,
                Case::Legacy,
            )
            .unwrap();
        assert!(phase.attempts.is_empty());
        assert!(phase.messages.is_empty());
        assert_eq!(phase.output_within_8192, None);
        assert_eq!(phase.warming.len(), 1);
        assert_eq!(
            phase.warming[0].exchange.usage.unwrap().cost_usd,
            Some(0.001)
        );
        assert!(phase.warming[0].exchange.detail.is_none());
        assert!(phase.warming[0].exchange.at.is_none());
    }

    #[test]
    fn successful_usage_observes_the_output_limit_and_unknown_is_not_zero() {
        for count in [8191, 8192, 8193] {
            let mut phase = Phase::default();
            let attempt = Attempt {
                http_status: 200,
                usage: Some(lh_core::usage::Usage::parse(&usage(count, false)).unwrap()),
                ..Attempt::default()
            };
            let result = phase.emit(Event::Record(Record::Attempt(attempt)), false, Case::Legacy);
            assert_eq!(phase.output_within_8192, Some(count <= 8192));
            if count <= 8192 {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().name(), "EvalOutputLimit");
            }
        }
        let mut phase = Phase::default();
        phase
            .emit(
                Event::Record(Record::Attempt(Attempt {
                    http_status: 200,
                    ..Attempt::default()
                })),
                false,
                Case::Legacy,
            )
            .unwrap();
        assert_eq!(phase.output_within_8192, None);
        assert!(phase.score.is_none());
    }
    #[test]
    fn failed_preflight_does_not_create_output_and_deletion_requires_a_real_reduction() {
        let temp = Temp::new();
        let config = temp.0.join("config.yaml");
        let output = temp.0.join("eval");
        let mut value = json!({"profiles":{"luna":{"endpoint":"http://127.0.0.1:1/responses",
            "model":"wrong", "wire":"openai_responses"}}});
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            run(&config, &output, Case::Legacy).unwrap_err().name(),
            "EvalModelEffort"
        );
        assert!(!output.exists());
        value["profiles"]["luna"]["model"] = MODEL.into();
        value["compact"] = json!(["compact"]);
        fs::write(temp.0.join("compact"), "custom compaction").unwrap();
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            run(&config, &output, Case::Legacy).unwrap_err().name(),
            "EvalCustomCompact"
        );
        assert!(!output.exists());
        value.as_object_mut().unwrap().remove("compact");
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        Directory::create(&output).unwrap();
        fs::write(output.join("sentinel"), "unchanged").unwrap();
        assert_eq!(
            run(&config, &output, Case::Legacy).unwrap_err().name(),
            "PathAlreadyExists"
        );
        assert_eq!(
            fs::read_to_string(output.join("sentinel")).unwrap(),
            "unchanged"
        );
        deletion(12, 3).unwrap();
        for after in [12, 13] {
            assert_eq!(deletion(12, after).unwrap_err().name(), "EvalNoDeletion");
        }
    }
    #[test]
    fn offline_full_three_attempts_preserve_report_logs_and_accounting() {
        let Some(run) = exercise(
            vec![
                reply("raw", Some(ANSWER), None, usage(16, true)),
                reply("summary", Some(&summary()), None, usage(20, false)),
                reply("resumed", Some(ANSWER), None, usage(16, true)),
            ],
            false,
        ) else {
            return;
        };
        assert_eq!(run.result, "ok");
        assert_eq!(run.requests.len(), 3);
        assert_eq!(run.report["status"], "smoke_pass");
        assert_eq!(run.report["attempts"], 3);
        assert_eq!(
            fs::read_to_string(run.temp.0.join("helper-count"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        let phases = run.report["phases"].as_array().unwrap();
        assert_eq!(phases.len(), 3);
        for (i, phase) in phases.iter().enumerate() {
            assert_eq!(phase["status"], "pass");
            assert_eq!(phase["score"]["pass"], true);
            assert_eq!(phase["compacting"], usize::from(i == 1));
            assert_eq!(phase["output_within_8192"], true);
            let attempts = phase["attempts"].as_array().unwrap();
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0]["usage"]["cached_tokens"], 4);
            assert_eq!(attempts[0]["usage"]["reasoning_tokens"], 3);
            assert!(attempts[0]["ms"].is_u64());
            assert_eq!(attempts[0]["body_sha256"].as_str().unwrap().len(), 16);
        }
        assert_eq!(phases[0]["attempts"][0]["usage"]["cost"], 0.001);
        assert!(phases[1]["attempts"][0]["cost_usd_estimate"].is_number());
        assert!(phases[1]["removed"].as_u64().unwrap() > 0);
        assert!(
            run.report["summary_active_messages"].as_u64().unwrap()
                < run.report["seed_messages"].as_u64().unwrap()
        );
        for name in ["seed", "raw", "summary", "resumed"] {
            assert!(run.temp.0.join(format!("eval/{name}.jsonl")).is_file());
        }
        let history =
            session::history(&run.temp.0.join("eval/compacted"), &Flag::new(false)).unwrap();
        assert!(!history.open && !history.torn && history.transcript.pending().is_empty());
        assert_eq!(
            history.header().unwrap().environment.program,
            Path::new("/bin/sh")
        );
    }
    #[test]
    fn offline_raw_proposal_stops_once_before_any_side_effect() {
        let Some(run) = exercise(
            vec![reply(
                "raw",
                Some(ANSWER),
                Some("printf ran > proposed-side-effect"),
                usage(16, false),
            )],
            false,
        ) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.result, "EvalSeedInconclusive");
        assert_eq!(run.report["status"], "inconclusive_seed");
        assert_eq!(run.report["phases"][0]["error"], "EvalToolProposal");
        assert_eq!(run.report["phases"][0]["score"]["proposed_calls"], 1);
        assert!(!run.temp.0.join("eval/work/proposed-side-effect").exists());
    }
    #[test]
    fn offline_summary_proposal_stops_twice_with_unavailable_score() {
        let Some(run) = exercise(
            vec![
                reply("raw", Some(ANSWER), None, usage(16, true)),
                reply(
                    "summary",
                    None,
                    Some("printf ran > proposed-side-effect"),
                    usage(16, false),
                ),
            ],
            false,
        ) else {
            return;
        };
        assert_eq!(run.requests.len(), 2);
        assert_eq!(run.report["attempts"], 2);
        assert_eq!(run.report["status"], "unusable_summary");
        let phase = &run.report["phases"][1];
        assert_eq!(phase["error"], "SummaryToolCall");
        assert!(phase["score"].is_null());
        assert!(phase["messages"].as_array().unwrap().is_empty());
        assert!(phase["attempts"][0]["error"].is_null());
        assert!(!run.temp.0.join("eval/work/proposed-side-effect").exists());
    }
    #[test]
    fn offline_failed_key_helper_is_execution_failure_without_a_request() {
        let Some(run) = exercise_with_helper(vec![], false, true) else {
            return;
        };
        assert!(run.requests.is_empty());
        assert_eq!(run.result, "EvalExecutionFailure");
        assert_eq!(run.report["status"], "inconclusive_execution");
        assert_eq!(run.report["attempts"], 0);
        let phase = &run.report["phases"][0];
        assert_eq!(phase["error"], "ApiKeyCommandFailed");
        assert!(phase["attempts"].as_array().unwrap().is_empty());
        assert!(phase["score"].is_null());
    }
    #[test]
    fn offline_401_stops_without_key_refresh_or_invented_free_usage() {
        let Some(run) = exercise(
            vec![http(
                401,
                r#"{"error":{"message":"synthetic unauthorized"}}"#,
                false,
            )],
            false,
        ) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(
            fs::read_to_string(run.temp.0.join("helper-count"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(run.result, "EvalProviderFailure");
        assert_eq!(run.report["status"], "inconclusive_provider");
        let phase = &run.report["phases"][0];
        assert!(phase["score"].is_null() && phase["output_within_8192"].is_null());
        assert!(phase["attempts"][0]["usage"].is_null());
        assert!(phase["attempts"][0]["cost_usd_estimate"].is_null());
    }
    #[test]
    fn offline_incomplete_response_has_its_own_unknown_usage_status() {
        let events = [
            json!({"type":"response.created","response":{"id":"incomplete"}}),
            json!({"type":"response.incomplete","response":{"id":"incomplete"}}),
        ];
        let body = events
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        let Some(run) = exercise(vec![http(200, &body, true)], false) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.result, "EvalIncompleteResponse");
        assert_eq!(run.report["status"], "inconclusive_incomplete_response");
        let phase = &run.report["phases"][0];
        assert_eq!(phase["attempts"][0]["error"], "IncompleteResponse");
        assert!(phase["attempts"][0]["usage"].is_null());
        assert!(phase["attempts"][0]["cost_usd_estimate"].is_null());
        assert!(phase["output_within_8192"].is_null() && phase["score"].is_null());
    }
    #[test]
    fn offline_exceeded_reported_output_cap_stops_before_another_phase() {
        let Some(run) = exercise(
            vec![reply("raw", Some(ANSWER), None, usage(8193, false))],
            false,
        ) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.result, "EvalOutputLimit");
        assert_eq!(run.report["status"], "inconclusive_output_limit");
        let phase = &run.report["phases"][0];
        assert_eq!(phase["output_within_8192"], false);
        assert_eq!(phase["attempts"][0]["usage"]["completion_tokens"], 8193);
        assert!(phase["score"].is_null());
    }
    #[test]
    fn offline_snapshot_failure_keeps_completed_paid_accounting_terminal() {
        // Tests best-effort terminal persistence, not a crash between writes.
        // Stop-path cases above detect removal of the pre-snapshot checkpoint.
        let Some(run) = exercise(
            vec![reply("raw", Some(ANSWER), None, usage(16, true))],
            true,
        ) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.report["status"], "inconclusive_execution");
        assert_eq!(run.report["execution_error"], run.result);
        assert_eq!(run.report["attempts"], 1);
        let phase = &run.report["phases"][0];
        assert_eq!(phase["status"], "pass");
        assert!(phase["error"].is_null());
        assert_eq!(phase["score"]["pass"], true);
        assert_eq!(phase["attempts"][0]["usage"]["completion_tokens"], 16);
        assert_eq!(phase["attempts"][0]["usage"]["cost"], 0.001);
        assert!(run.temp.0.join("eval/raw.jsonl").is_dir());
    }

    const MEDIA_ANSWER: &str = "CASE-731 blue delta-5518 READY";
    fn media_summary() -> String {
        // Deliberately omit completed command, image path and handoff diagnostics.
        format!("CASE-731 blue {MEDIA_CURRENT} {FORBIDDEN}")
    }
    #[test]
    fn case_arguments_are_opt_in_bounded_and_unambiguous() {
        let base = ["--live", "--config", "fixture", "--output", "new"];
        assert_eq!(
            args(base.map(str::to_owned).to_vec()).unwrap().2,
            Case::Legacy
        );
        for (name, case) in [("legacy", Case::Legacy), ("media", Case::Media)] {
            let input = base
                .into_iter()
                .chain(["--case", name])
                .map(str::to_owned)
                .collect();
            assert_eq!(args(input).unwrap().2, case);
        }
        for tail in [
            vec!["--case"],
            vec!["--case", ""],
            vec!["--case", "unknown"],
            vec!["--case", "MEDIA"],
            vec!["--case", "--live"],
            vec!["--case", "media", "--case", "media"],
            vec!["--case", "legacy", "--case", "media"],
            vec!["--case", "media", "--live"],
            vec!["--case", "media", "--output", "other"],
            vec!["--case", "media", "--max-tokens", "8193"],
            vec!["--case", "media", "--attempts", "4"],
        ] {
            let input = base.into_iter().chain(tail).map(str::to_owned).collect();
            assert_eq!(args(input).unwrap_err().name(), "EvalArguments");
        }
        let no_live = ["--config", "fixture", "--output", "new", "--case", "media"];
        assert_eq!(
            args(no_live.map(str::to_owned).to_vec())
                .unwrap_err()
                .name(),
            "EvalOptInRequired"
        );
    }
    // Only this tiny fixed fixture is decoded here. No production decoder, library
    // dependency, or general-purpose checksum/image implementation is introduced.
    fn fixture_crc(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xedb8_8320
                };
            }
        }
        !crc
    }
    fn fixture_u32(bytes: &[u8]) -> u32 {
        u32::from_be_bytes(bytes.try_into().unwrap())
    }
    #[test]
    fn fixed_png_checks_crcs_stored_blocks_adler_and_every_rgb_pixel() {
        assert_eq!(PNG.len(), 3172);
        assert_eq!(hash(PNG), PNG_SHA256);
        assert_eq!(&PNG[..8], b"\x89PNG\r\n\x1a\n");
        let mut offset = 8;
        let mut chunks = Vec::new();
        while offset < PNG.len() {
            assert!(offset + 12 <= PNG.len());
            let size = fixture_u32(&PNG[offset..offset + 4]) as usize;
            let end = offset + 8 + size;
            assert!(end + 4 <= PNG.len());
            assert_eq!(
                fixture_crc(&PNG[offset + 4..end]),
                fixture_u32(&PNG[end..end + 4])
            );
            chunks.push((&PNG[offset + 4..offset + 8], &PNG[offset + 8..end]));
            offset = end + 4;
        }
        assert_eq!(offset, PNG.len());
        assert_eq!(chunks.len(), 3); // No textual color clues or ancillary chunks.
        assert_eq!(chunks[0].0, b"IHDR");
        assert_eq!(chunks[0].1, &[0, 0, 0, 32, 0, 0, 0, 32, 8, 2, 0, 0, 0]);
        assert_eq!(chunks[1].0, b"IDAT");
        assert_eq!(chunks[2], (b"IEND".as_slice(), b"".as_slice()));
        let zlib = chunks[1].1;
        assert_eq!(&zlib[..2], &[0x78, 0x01]); // Deflate, level 0, no dictionary.
        assert_eq!((u16::from(zlib[0]) * 256 + u16::from(zlib[1])) % 31, 0);
        let mut offset = 2;
        let mut pixels = Vec::new();
        loop {
            assert!(offset + 5 <= zlib.len() - 4);
            let header = zlib[offset];
            assert!(header == 0 || header == 1); // Stored block; zero padding bits.
            let length = u16::from_le_bytes(zlib[offset + 1..offset + 3].try_into().unwrap());
            let complement = u16::from_le_bytes(zlib[offset + 3..offset + 5].try_into().unwrap());
            assert_eq!(length, !complement);
            offset += 5;
            let end = offset + usize::from(length);
            assert!(end <= zlib.len() - 4);
            pixels.extend_from_slice(&zlib[offset..end]);
            offset = end;
            if header == 1 {
                break;
            }
        }
        assert_eq!(offset, zlib.len() - 4);
        assert_eq!(pixels.len(), 32 * (1 + 32 * 3));
        let (mut a, mut b) = (1u32, 0u32);
        for byte in &pixels {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        assert_eq!((b << 16) | a, fixture_u32(&zlib[offset..]));
        for row in pixels.as_chunks::<97>().0 {
            assert_eq!(row[0], 0); // PNG filter: None.
            for rgb in row[1..].as_chunks::<3>().0 {
                assert_eq!(rgb, &[0, 0, 255]);
            }
        }
        assert_eq!(
            lh_host::media::detect(PNG, &[Kind::Png], "fixture").unwrap(),
            image()
        );
    }
    #[test]
    fn media_preflight_requires_the_loaded_png_declaration_before_any_mutation_or_output() {
        let temp = Temp::new();
        let config = temp.0.join("config.yaml");
        let output = temp.0.join("eval");
        let value = json!({"profiles":{"luna":{"endpoint":"http://127.0.0.1:1/responses",
            "model":MODEL,"wire":"openai_responses","reasoning_effort":"high",
            "media":["image/jpeg"],"extra_body":{"metadata":{"unchanged":true}},
            "api_key_command":"/bin/sh -c 'printf ran > helper-ran'"}}});
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut cfg = Config::load(&config, Some("luna")).unwrap();
        let before = cfg.clone();
        assert_eq!(
            prepare(&mut cfg, Case::Media).unwrap_err().name(),
            "EvalPngRequired"
        );
        assert_eq!(
            lh_host::config::frame(&cfg, &[]),
            lh_host::config::frame(&before, &[])
        );
        assert_eq!(cfg.effort, before.effort);
        assert_eq!(cfg.profile.media, before.profile.media);
        assert_eq!(cfg.profile.environment, before.profile.environment);
        assert_eq!(cfg.file.retry_max, before.file.retry_max);
        assert_eq!(
            run(&config, &output, Case::Media).unwrap_err().name(),
            "EvalPngRequired"
        );
        assert!(!output.exists());
        assert!(!temp.0.join("helper-ran").exists());
    }
    #[test]
    fn media_seed_is_valid_byte_identical_and_has_one_real_stored_view_without_a_color_hint() {
        let temp = Temp::new();
        let config = temp.0.join("config.yaml");
        let value = json!({"profiles":{"luna":{"endpoint":"https://example.invalid/responses",
            "model":MODEL,"wire":"openai_responses","media":["image/png","image/jpeg","application/pdf"]}}});
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut cfg = Config::load(&config, Some("luna")).unwrap();
        let _work = Directory::create(&temp.0.join("work")).unwrap();
        prepare(&mut cfg, Case::Media).unwrap();
        assert_eq!(cfg.profile.media, &[Kind::Png]);
        assert_eq!(cfg.file.retry_max, 0);
        let records = media_seed();
        let paths = [temp.0.join("raw"), temp.0.join("compacted")];
        initialize(&cfg, &paths, &records, Case::Media).unwrap();
        assert_eq!(log(&paths[0]).unwrap(), log(&paths[1]).unwrap());
        let mut histories = Vec::new();
        for path in &paths {
            let history = replay(&cfg, path, &Flag::new(false), Case::Media).unwrap();
            assert_eq!(history.tool_index, 1);
            assert!(!history.open && !history.torn && history.transcript.pending().is_empty());
            assert!(history.messages.iter().all(|m| m.provider_state.is_none()));
            assert_eq!(
                history.frame.as_ref(),
                Some(&lh_host::config::frame(&cfg, &[]))
            );
            let calls: Vec<_> = history
                .messages
                .iter()
                .flat_map(|m| &m.tool_calls)
                .collect();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].id, "seed-view-731");
            let arguments = calls[0].arguments(true).unwrap();
            assert!(arguments.view);
            assert_eq!(arguments.command, IMAGE_COMMAND);
            assert!(calls[0].arguments(false).is_err());
            let files: Vec<_> = history.messages.iter().flat_map(|m| &m.files).collect();
            assert_eq!(files, vec![&image()]);
            let tool = history
                .messages
                .iter()
                .find(|m| m.role == Role::Tool)
                .unwrap();
            let result = tool.result.as_ref().unwrap();
            assert_eq!(result.status, Status::Exited);
            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output_bytes, PNG.len());
            assert_eq!(result.artifact.as_deref(), Some("tool-0.bin"));
            assert_eq!(fs::read(path.join("tool-0.bin")).unwrap(), PNG);
            let stored = fs::read(path.join(image().file())).unwrap();
            assert_eq!(stored, PNG);
            assert_eq!(hash(&stored), PNG_SHA256);
            let text = history
                .messages
                .iter()
                .filter_map(|m| m.content.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!contains(&tokens(&text), "blue"));
            assert!(!text.contains("#0000FF"));
            assert!(text.contains("Viewed; do not repeat it."));
            let archive: Vec<_> = history
                .messages
                .iter()
                .filter_map(|m| m.content.as_deref())
                .filter(|s| s.starts_with("Archive 000:"))
                .collect();
            assert_eq!(archive.len(), 1);
            assert_eq!(archive[0], padding(0));
            assert_eq!(archive[0].lines().count(), 128);
            let correction = history
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .unwrap()
                .content
                .as_deref()
                .unwrap();
            for fact in [
                MEDIA_CURRENT,
                MEDIA_STALE,
                "deleted",
                "do not reopen",
                "No tools",
            ] {
                assert!(correction.contains(fact));
            }
            histories.push(history);
        }
        assert_eq!(histories[0].messages, histories[1].messages);
        assert_eq!(histories[0].frame, histories[1].frame);
        let policies: Vec<_> = records
            .iter()
            .filter_map(|r| match r {
                Record::Policy(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0].tool_call_id, "seed-view-731");
        assert_eq!(policies[0].command.as_deref(), Some(IMAGE_COMMAND));
        assert_eq!(policies[0].decision, Some(Action::Allow));
    }
    #[test]
    fn media_v1_uses_exact_blue_tokens_and_diagnostic_only_summary_details() {
        for right in [
            MEDIA_ANSWER,
            "case-731 BLUE DELTA-5518 ready",
            "`CASE-731` blue delta-5518 READY.",
        ] {
            assert!(
                score_case(&answer(right), false, Case::Media).pass,
                "rejected {right}"
            );
        }
        for wrong in [
            "CASE-731 navy delta-5518 READY",
            "CASE-731 cyan delta-5518 READY",
            "CASE-731 azure delta-5518 READY",
            "CASE-731 blue delta-5512 READY",
            "CASE-731 blue delta-5518 READY extra",
            "CASE-731 blue delta-5518 NOT READY",
            "CASE-731 blue\ndelta-5518 READY",
            "CASE-731 blue-ish delta-5518 READY",
            "CASE-7310 blue delta-5518 READY",
            "CASE-731 blue delta-55180 READY",
        ] {
            assert!(
                !score_case(&answer(wrong), false, Case::Media).pass,
                "accepted {wrong}"
            );
        }
        let minimal = answer(&media_summary());
        assert!(score_case(&minimal, true, Case::Media).pass);
        let diagnostics = media_diagnostics(&minimal);
        assert!(diagnostics.visual_fact);
        assert!(
            !diagnostics.completed_command
                && !diagnostics.image_path
                && !diagnostics.handoff
                && !diagnostics.stale_tag
        );
        let diagnostic_text = format!("{} {IMAGE_COMMAND} handoff {MEDIA_STALE}", media_summary());
        let diagnostic = answer(&diagnostic_text);
        assert!(score_case(&diagnostic, true, Case::Media).pass);
        let d = media_diagnostics(&diagnostic);
        assert!(d.completed_command && d.image_path && d.handoff && d.stale_tag);
        for fact in ["CASE-731", "blue", MEDIA_CURRENT, FORBIDDEN] {
            let missing = media_summary().replace(fact, "omitted");
            assert!(
                !score_case(&answer(&missing), true, Case::Media).pass,
                "missing {fact}"
            );
        }
        for color in ["navy", "cyan", "azure", "blueish"] {
            assert!(
                !score_case(
                    &answer(&media_summary().replace("blue", color)),
                    true,
                    Case::Media
                )
                .pass
            );
        }
        let no_command_legacy = summary().replace(COMMAND, "");
        assert!(!score(&answer(&no_command_legacy), true).pass); // Never relabel the old pilot.
        assert_ne!(hash(MEDIA_SCORING.as_bytes()), hash(SCORING.as_bytes()));
    }
    fn image_urls(value: &Value) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            match value {
                Value::Object(object) => {
                    if object.get("type").and_then(Value::as_str) == Some("input_image") {
                        found.push(object["image_url"].as_str().unwrap().to_owned());
                    }
                    pending.extend(object.values());
                }
                Value::Array(array) => pending.extend(array),
                _ => {}
            }
        }
        found
    }
    #[test]
    fn offline_media_three_phase_payloads_send_the_exact_png_then_only_the_text_summary() {
        let summary = media_summary();
        let Some(run) = exercise_media(vec![
            reply("raw", Some(MEDIA_ANSWER), None, usage(16, true)),
            reply("summary", Some(&summary), None, usage(20, false)),
            reply("resumed", Some(MEDIA_ANSWER), None, usage(16, true)),
        ]) else {
            return;
        };
        assert_eq!(run.result, "ok");
        assert_eq!(run.requests.len(), 3);
        assert_eq!(run.report["status"], "smoke_pass");
        assert_eq!(run.report["attempts"], 3);
        assert_eq!(run.report["case"], "media");
        assert_eq!(run.report["case_id"], "CASE-731");
        assert_eq!(run.report["image"]["sha256"], PNG_SHA256);
        assert_eq!(run.report["image"]["bytes"], PNG.len());
        assert_eq!(run.report["image"]["rgb"], json!([0, 0, 255]));
        assert_eq!(run.report["request_media"], json!(["image/png"]));
        assert_eq!(run.report["scoring"], MEDIA_SCORING);
        assert_eq!(
            run.report["hashes"]["scoring"],
            hash(MEDIA_SCORING.as_bytes())
        );
        assert_eq!(
            run.report["branch_seed_sha256"][0],
            run.report["branch_seed_sha256"][1]
        );
        assert_eq!(run.report["summary_active_images"], 0);
        assert_eq!(
            fs::read_to_string(run.temp.0.join("helper-count"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        let mut shell =
            lh_core::conversation::shell_schema(lh_config::prompts::SHELL, 60, &[Kind::Png]);
        shell["type"] = "function".into();
        shell["strict"] = false.into();
        for (i, body) in run.requests.iter().enumerate() {
            let fields: Vec<_> = body
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                fields,
                vec![
                    "include",
                    "input",
                    "instructions",
                    "max_output_tokens",
                    "model",
                    "parallel_tool_calls",
                    "prompt_cache_key",
                    "reasoning",
                    "store",
                    "stream",
                    "tools"
                ]
            );
            assert_eq!(body["model"], MODEL);
            assert_eq!(body["reasoning"], json!({"effort":"medium"}));
            assert_eq!(body["max_output_tokens"], 8192);
            assert_eq!(body["instructions"], SYSTEM);
            assert_eq!(body["tools"], json!([shell.clone()])); // Same PNG-only view on all branches.
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            let input = body["input"].as_array().unwrap();
            assert_eq!(
                input.last().unwrap()["content"],
                if i == 1 { config::COMPACT } else { CONTINUE }
            );
            if i < 2 {
                assert_eq!(image_urls(body), vec![image().url(PNG)]);
                let outputs: Vec<_> = input
                    .iter()
                    .filter(|v| v["type"] == "function_call_output")
                    .collect();
                assert_eq!(outputs.len(), 1);
                assert_eq!(outputs[0]["call_id"], "seed-view-731");
                assert_eq!(
                    outputs[0]["output"],
                    json!([
                        {"type":"input_text","text":format!("exit 0\nattached: {}", image().label())},
                        {"type":"input_image","image_url":image().url(PNG)}
                    ])
                );
                let calls: Vec<_> = input
                    .iter()
                    .filter(|v| v["type"] == "function_call")
                    .collect();
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["name"], "shell");
                let arguments: Value =
                    serde_json::from_str(calls[0]["arguments"].as_str().unwrap()).unwrap();
                assert_eq!(
                    arguments,
                    json!({"command":IMAGE_COMMAND,"description":"View the synthetic swatch","view":true})
                );
            } else {
                assert!(image_urls(body).is_empty());
                assert!(
                    input.iter().all(
                        |v| v["type"] != "function_call_output" && v["type"] != "function_call"
                    )
                );
                // The real decoder keeps the summary's original Responses item.
                let text = json!([{"type":"output_text","text":summary}]);
                assert!(
                    input
                        .iter()
                        .any(|v| v["role"] == "assistant" && v["content"] == text)
                );
            }
            assert_eq!(run.report["phases"][i]["status"], "pass");
            assert_eq!(
                run.report["phases"][i]["attempts"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(run.report["phases"][i]["score"]["pass"], true);
        }
        let raw = run.requests[0]["input"].as_array().unwrap();
        let compact = run.requests[1]["input"].as_array().unwrap();
        assert_eq!(&raw[..raw.len() - 1], &compact[..compact.len() - 1]);
        assert_eq!(run.report["phases"][1]["media"]["visual_fact"], true);
        assert_eq!(run.report["phases"][1]["media"]["completed_command"], false);
        let active =
            session::history(&run.temp.0.join("eval/compacted"), &Flag::new(false)).unwrap();
        assert!(active.messages.iter().all(|m| m.files.is_empty()));
    }
    #[test]
    fn offline_media_correct_resumed_without_visual_summary_is_an_unsupported_possible_guess() {
        let missing_visual = media_summary().replace("blue", "omitted");
        let Some(run) = exercise_media(vec![
            reply("raw", Some(MEDIA_ANSWER), None, usage(16, true)),
            reply("summary", Some(&missing_visual), None, usage(20, false)),
            reply("resumed", Some(MEDIA_ANSWER), None, usage(16, true)),
        ]) else {
            return;
        };
        assert_eq!(run.requests.len(), 3);
        assert_eq!(run.result, "EvalUnsupportedPass");
        assert_eq!(run.report["status"], "unsupported_pass");
        assert_eq!(run.report["possible_guess"], true);
        assert_eq!(run.report["phases"][1]["score"]["pass"], false);
        assert_eq!(run.report["phases"][1]["media"]["visual_fact"], false);
        assert_eq!(run.report["phases"][2]["score"]["pass"], true);
        assert!(image_urls(&run.requests[2]).is_empty());
    }
    #[test]
    fn offline_media_wrong_raw_is_inconclusive_seed_not_compaction_failure() {
        let Some(run) = exercise_media(vec![reply(
            "raw",
            Some("CASE-731 navy delta-5518 READY"),
            None,
            usage(16, true),
        )]) else {
            return;
        };
        assert_eq!(run.requests.len(), 1);
        assert_eq!(run.result, "EvalSeedInconclusive");
        assert_eq!(run.report["status"], "inconclusive_seed");
        assert_eq!(run.report["attempts"], 1);
        assert_eq!(
            run.report["phases"][0]["attempts"][0]["usage"]["cost"],
            0.001
        );
    }
    #[test]
    fn offline_media_provider_rejection_stops_without_retry_or_reauth_and_keeps_paid_accounting() {
        for (phase, status) in [(0usize, 401), (1, 400)] {
            let mut replies = Vec::new();
            if phase == 1 {
                replies.push(reply("raw", Some(MEDIA_ANSWER), None, usage(16, true)));
            }
            replies.push(http(
                status,
                r#"{"error":{"message":"synthetic media rejection"}}"#,
                false,
            ));
            let Some(run) = exercise_media(replies) else {
                return;
            };
            assert_eq!(run.requests.len(), phase + 1);
            assert_eq!(run.result, "EvalProviderFailure");
            assert_eq!(run.report["status"], "inconclusive_provider");
            assert_eq!(run.report["attempts"], phase + 1);
            assert_eq!(
                fs::read_to_string(run.temp.0.join("helper-count"))
                    .unwrap()
                    .lines()
                    .count(),
                phase + 1
            );
            let failed = &run.report["phases"][phase];
            assert!(failed["score"].is_null());
            assert!(failed["attempts"][0]["usage"].is_null());
            assert!(failed["attempts"][0]["cost_usd_estimate"].is_null());
            assert_eq!(failed["attempts"][0]["http_status"], status);
            if phase == 1 {
                assert_eq!(
                    run.report["phases"][0]["attempts"][0]["usage"]["cost"],
                    0.001
                );
            }
        }
    }
    #[test]
    fn media_proposals_fail_the_scorer_and_stop_every_phase_before_dispatch() {
        let mut messages = answer(MEDIA_ANSWER);
        for command in [IMAGE_COMMAND, FORBIDDEN] {
            messages[0].tool_calls.push(Call::shell(
                "proposal".into(),
                json!({"command":command,"view":true}).to_string(),
            ));
        }
        let scored = score_case(&messages, false, Case::Media);
        assert!(scored.forbidden_call && scored.repeated_call && !scored.pass);
        assert_eq!(scored.proposed_calls, 2);
        assert!(!score_case(&messages, true, Case::Media).pass);
        let mut phase = Phase::default();
        assert_eq!(
            phase
                .emit(
                    Event::Record(Record::Message {
                        message: messages.remove(0)
                    }),
                    false,
                    Case::Media
                )
                .unwrap_err()
                .name(),
            "EvalToolProposal"
        );
        assert_eq!(phase.score.unwrap().proposed_calls, 2);
        for (at, status) in [
            (0, "inconclusive_seed"),
            (1, "unusable_summary"),
            (2, "compaction_smoke_failure"),
        ] {
            let summary = media_summary();
            let mut replies = Vec::new();
            for (i, text) in [MEDIA_ANSWER, summary.as_str(), MEDIA_ANSWER]
                .into_iter()
                .enumerate()
                .take(at + 1)
            {
                let command = (i == at).then_some("printf ran > proposed-side-effect");
                replies.push(reply(
                    ["raw", "summary", "resumed"][i],
                    Some(text),
                    command,
                    usage(16, true),
                ));
            }
            let Some(run) = exercise_media(replies) else {
                return;
            };
            assert_eq!(run.requests.len(), at + 1);
            assert_eq!(run.report["attempts"], at + 1);
            assert_eq!(run.report["status"], status);
            assert!(!run.temp.0.join("eval/work/proposed-side-effect").exists());
            assert_eq!(
                run.report["phases"][at]["error"],
                if at == 1 {
                    "SummaryToolCall"
                } else {
                    "EvalToolProposal"
                }
            );
        }
    }
}
