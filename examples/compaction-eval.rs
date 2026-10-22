//! Explicit opt-in, one-seed smoke check; never a live CI test or quality benchmark.
//! --live --config PATH --output NEW_DIR. At most three inference attempts,
//! requesting 8192 output tokens each (including reasoning); no dollar guarantee.
use lh::{
    cancel::Flag,
    clock::Clock,
    config::{self, Config},
    conversation::{Call, Message, Role, Status, ToolResult},
    error::{Error, Result},
    executor::Argv,
    file::{self, Directory, Open},
    json::Int,
    mcp::Servers,
    policy::Action,
    session::{self, Attempt, Frame, Header, Outcome, PolicyRecord, Record, Session, Settings},
    turn::{self, Event, Sink, Task},
    wire::{Effort, Wire},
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

fn require(ok: bool, name: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::new(name)) }
}
fn hash(bytes: &[u8]) -> String {
    file::sha256(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn write(dir: &Directory, name: &str, bytes: &[u8]) -> Result<()> {
    let mut out = dir.file(name, Open::New)?;
    out.write_all(bytes)?;
    Ok(out.sync_all()?)
}
fn args(args: Vec<String>) -> Result<(PathBuf, PathBuf)> {
    let (mut live, mut config, mut output) = (false, None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--live" if !live => live = true,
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
fn prepare(cfg: &mut Config, work: &Path) -> Result<()> {
    require(
        cfg.name == "luna"
            && cfg.profile.model == MODEL
            && cfg.profile.wire == Wire::OpenaiResponses,
        "EvalModelEffort",
    )?;
    require(cfg.prompts.compact == config::COMPACT, "EvalCustomCompact")?;
    cfg.set_effort(Effort::Medium)?;
    cfg.cwd = work.to_owned();
    cfg.file.environment = Argv {
        program: "/bin/sh".into(),
        args: vec!["-c".into()],
    };
    cfg.file.retry_max = Int(0);
    cfg.file.tracing = false;
    cfg.file.command_timeout_s = Int(60);
    cfg.file.command_descriptions = true;
    cfg.profile.max_tokens = Some(Int(8192));
    cfg.profile.context_tokens = Some(Int(200_000));
    cfg.profile.compact_threshold = None;
    // Exclude owner-specific request extras; reserved harness fields are already rejected.
    cfg.profile.extra_body = None;
    cfg.profile.media.clear();
    cfg.profile.mcp.clear();
    cfg.profile.agents.clear();
    cfg.file.mcp_servers.clear();
    cfg.prompts = config::Prompts {
        instructions: SYSTEM.into(),
        compact: config::COMPACT.into(),
        resume: config::RESUME.into(),
        shell: config::SHELL.into(),
        mcp: config::MCP.into(),
        agent: config::AGENT.into(),
    };
    authorize(&turn::frame(cfg, &[]), &cfg.prompts.compact)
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
    // Roughly 8k–16k tokens total; no tokenizer/statistical claim. No active facts here.
    let padding = |start| {
        (start..start + 128).map(|n| format!(
        "Archive {n:03}: amber birch cedar dune elm fern granite hazel iris juniper kelp larch maple nettle oak pine quartz reed stone thyme umber violet willow yarrow zinc. Historical padding, no active tasks.\n"
    )).collect::<String>()
    };
    vec![
        Record::Settings(Settings {
            name: None,
            profile: "luna".into(),
            effort: Some(Effort::Medium),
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
fn log(path: &Path) -> Result<Vec<u8>> {
    file::read_all(
        Directory::open(path)?.file("conversation.jsonl", Open::Read)?,
        1024 * 1024,
    )
}
fn replay(cfg: &Config, path: &Path, flag: &Flag) -> Result<session::History> {
    let history = session::history(path, flag)?;
    let frame = turn::frame(cfg, &history.messages);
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
            .is_some_and(|h| h.cwd == cfg.cwd && h.environment == cfg.file.environment),
        "EvalEnvironment",
    )?;
    require(
        frame.max_tokens == Some(8192)
            && frame.extra_body.is_none()
            && frame.instructions == SYSTEM
            && cfg.file.retry_max.0 == 0
            && cfg.profile.compact_threshold.is_none(),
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
#[derive(Default, Serialize)]
struct Phase {
    name: &'static str,
    attempts: Vec<Attempt>,
    compacting: usize,
    removed: usize,
    error: Option<String>,
    ms: u64,
    messages: Vec<Message>,
    score: Option<Score>,
    output_within_8192: Option<bool>,
}
impl Phase {
    fn emit(&mut self, event: Event, summary: bool) -> Result<()> {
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
            Event::Record(Record::Message { message }) if message.role == Role::Assistant => {
                let proposed = !message.tool_calls.is_empty();
                self.messages.push(message);
                if proposed {
                    self.score = Some(score(&self.messages, summary));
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
) -> Result<Phase> {
    let servers = Servers::new(clock.clone()); // Lazy; no call reaches tool dispatch.
    let mut phase = Phase {
        name,
        ..Phase::default()
    };
    let mut emit = |event| phase.emit(event, summary);
    let mut sink = Sink {
        origin: None,
        emit: &mut emit,
        approve: None,
        servers: &servers,
        sessions: None,
        ask: None,
        queued: None,
        seen: None,
    };
    let task = if summary {
        Task::Compact(None)
    } else {
        Task::Prompt(CONTINUE.into())
    };
    // Immediately before EVERY run: saved frames, not just config, control requests.
    replay(cfg, path, flag)?;
    phase.error = turn::run(cfg, &task, path, None, &mut sink, flag, clock)
        .err()
        .map(|e| e.name().to_owned());
    phase.score = (!phase.messages.is_empty()
        && matches!(phase.error.as_deref(), None | Some("EvalToolProposal")))
    .then(|| score(&phase.messages, summary));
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
fn run(config: &Path, output: &Path) -> Result<()> {
    let output = file::absolute(output)?;
    let work_path = output.join("work");
    let mut cfg = Config::load(config, Some("luna"))?;
    let identity = json!({"profile": cfg.name, "model": cfg.profile.model,
        "wire": cfg.profile.wire, "configured_effort": cfg.profile.reasoning_effort,
        "endpoint_sha256": hash(cfg.profile.endpoint.as_bytes())});
    prepare(&mut cfg, &work_path)?;
    let out = Directory::create(&output)?; // After authorization; before any key/model call.
    let _work = Directory::create(&work_path)?;
    let (flag, clock) = (Flag::new(false), Clock::default());
    let branches = [output.join("raw"), output.join("compacted")];
    let records = seed();
    for path in &branches {
        let (mut session, new) = Session::open(path)?;
        require(new, "EvalOutputExists")?;
        session.start(
            Header {
                cwd: cfg.cwd.clone(),
                environment: cfg.file.environment.clone(),
                created_ms: 1_700_000_000_000,
            },
            turn::frame(&cfg, &[]),
        )?;
        write(&session.dir, "tool-0.bin", b"CHECK-482-OK")?;
        for record in &records {
            session.append(record.clone())?;
        }
    }
    let initial = log(&branches[0])?;
    let compacted_bytes = log(&branches[1])?;
    let seed_hashes = [hash(&initial), hash(&compacted_bytes)];
    require(
        initial == compacted_bytes && seed_hashes[0] == seed_hashes[1],
        "EvalSeedMismatch",
    )?;
    let raw = replay(&cfg, &branches[0], &flag)?;
    let compacted = replay(&cfg, &branches[1], &flag)?;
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
        "context_tokens": 200_000, "automatic_compaction": false,
        "cost_rates": cfg.profile.cost, "seed_log_sha256": seed_hashes[0],
        "branch_seed_sha256": seed_hashes,
        "seed_records_sha256": hash(&serde_json::to_vec(&records)?),
        "seed_messages_sha256": hash(&serde_json::to_vec(&raw.messages)?),
        "seed_bytes": initial.len(), "seed_messages": raw.messages.len(),
        "hashes": {"system": hash(SYSTEM.as_bytes()), "resume": hash(cfg.prompts.resume.as_bytes()),
            "compact": hash(cfg.prompts.compact.as_bytes()), "shell": hash(cfg.prompts.shell.as_bytes()),
            "continuation": hash(CONTINUE.as_bytes()), "scoring": hash(SCORING.as_bytes()),
            "recipe": hash(include_bytes!("compaction-eval.rs"))},
        "scoring": SCORING, "phases": [], "status": "in_progress", "attempts": 0});
    write(&out, "report.json", &serde_json::to_vec_pretty(&report)?)?;
    let mut total = 0;
    let mut failure = None;
    let result = (|| -> Result<()> {
        for (i, name) in ["raw", "summary", "resumed"].into_iter().enumerate() {
            require(total < 3, "EvalAttemptBound")?;
            let path = &branches[usize::from(i != 0)];
            let phase = phase(&cfg, path, name, i == 1, &flag, &clock)?;
            total += phase.attempts.len();
            let usable = phase.usable(i == 1);
            let scored = phase.score.as_ref().is_some_and(|s| s.pass);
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
            let active = replay(&cfg, path, &flag)?;
            if i == 1 {
                deletion(raw.messages.len(), active.messages.len())?;
                report["summary_active_messages"] = active.messages.len().into();
            }
            if i == 2 {
                report["status"] = if failure.is_some() {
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
    if lh::executor::protect_inherited_fds().is_err() {
        eprintln!("EvalInheritedDescriptors");
        std::process::exit(1);
    }
    let result = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| Error::new("EvalArguments"))
        .and_then(args)
        .and_then(|(config, output)| run(&config, &output));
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
    // Same added/done/completed shapes as tests/support/mod.rs; use the real decoder.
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
        exercise_with_helper(replies, obstruct_snapshot, false)
    }
    fn exercise_with_helper(
        replies: Vec<Vec<u8>>,
        obstruct_snapshot: bool,
        fail_helper: bool,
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
        let config = json!({"profiles":{"luna":{"endpoint":peer.url,"model":MODEL,"wire":"openai_responses",
            "reasoning_effort":"high", "api_key_command":"/bin/sh ./key-helper",
            "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,"cache_read_usd_per_million":0.1}}},
            "instructions":["owner-prompt"], "tool_descriptions":{"shell":"owner-prompt"},
            "environment":["/synthetic/owner-launcher"], "policy":{"shell":"allow"},
            "proxy_env":false, "idle_timeout_s":2});
        fs::write(
            root.join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::offline_child", "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LH_EVAL_CHILD", root)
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
        let config = Config::load(&root.join("config.json"), Some("luna")).unwrap();
        let url = lh::http::Url::parse(&config.profile.endpoint).unwrap();
        assert_eq!(url.scheme, "http");
        assert_eq!(url.host, "127.0.0.1");
        assert_eq!(
            config.profile.api_key_command.as_deref(),
            Some("/bin/sh ./key-helper")
        );
        let result = run(&root.join("config.json"), &root.join("eval"));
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
        write(&dir, "config.json", &serde_json::to_vec(&config).unwrap()).unwrap();
        let mut cfg = Config::load(&root.join("config.json"), Some("luna")).unwrap();
        let work = Directory::create(&root.join("work")).unwrap();
        prepare(&mut cfg, work.path()).unwrap();
        assert_eq!(cfg.effort, Some(Effort::Medium));
        assert_eq!(cfg.prompts.instructions, SYSTEM);
        assert!(cfg.profile.extra_body.is_none());
        let paths = [root.join("raw"), root.join("compacted")];
        for path in &paths {
            let (mut session, new) = Session::open(path).unwrap();
            assert!(new);
            session
                .start(
                    Header {
                        cwd: cfg.cwd.clone(),
                        environment: cfg.file.environment.clone(),
                        created_ms: 1_700_000_000_000,
                    },
                    turn::frame(&cfg, &[]),
                )
                .unwrap();
            write(&session.dir, "tool-0.bin", b"CHECK-482-OK").unwrap();
            for record in seed() {
                session.append(record).unwrap();
            }
        }
        assert_eq!(log(&paths[0]).unwrap(), log(&paths[1]).unwrap());
        for path in paths {
            let history = replay(&cfg, &path, &Flag::new(false)).unwrap();
            assert_eq!(history.tool_index, 1);
            assert!(history.messages.iter().all(|m| m.provider_state.is_none()));
        }
        cfg.prompts.compact = "custom".into();
        assert_eq!(
            prepare(&mut cfg, work.path()).unwrap_err().name(),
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
                    .emit(Event::Record(Record::Attempt(attempt)), false)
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
    fn successful_usage_observes_the_output_limit_and_unknown_is_not_zero() {
        for count in [8191, 8192, 8193] {
            let mut phase = Phase::default();
            let attempt = Attempt {
                http_status: 200,
                usage: Some(lh::usage::Usage::parse(&usage(count, false)).unwrap()),
                ..Attempt::default()
            };
            let result = phase.emit(Event::Record(Record::Attempt(attempt)), false);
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
            )
            .unwrap();
        assert_eq!(phase.output_within_8192, None);
        assert!(phase.score.is_none());
    }
    #[test]
    fn failed_preflight_does_not_create_output_and_deletion_requires_a_real_reduction() {
        let temp = Temp::new();
        let config = temp.0.join("config.json");
        let output = temp.0.join("eval");
        let mut value = json!({"profiles":{"luna":{"endpoint":"http://127.0.0.1:1/responses",
            "model":"wrong", "wire":"openai_responses"}}});
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(run(&config, &output).unwrap_err().name(), "EvalModelEffort");
        assert!(!output.exists());
        value["profiles"]["luna"]["model"] = MODEL.into();
        value["compact"] = json!(["compact"]);
        fs::write(temp.0.join("compact"), "custom compaction").unwrap();
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            run(&config, &output).unwrap_err().name(),
            "EvalCustomCompact"
        );
        assert!(!output.exists());
        value.as_object_mut().unwrap().remove("compact");
        fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
        Directory::create(&output).unwrap();
        fs::write(output.join("sentinel"), "unchanged").unwrap();
        assert_eq!(
            run(&config, &output).unwrap_err().name(),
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
}
