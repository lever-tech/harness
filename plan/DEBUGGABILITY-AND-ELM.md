# Debuggability, logging, and Elm architecture

Status: plan / hand-over / preparation. Slice 0 is already implemented in the
working tree (2026-09-29); everything from Slice 1 on is the next session's work.

Read `CONVENTIONS.md` and `PLAN.md` first. The rules that constrain this plan:
small scope, direct code, no speculative framework, no new dependencies without
whole-system justification, tests stay offline, formats may change deliberately.

## 0. Why this plan exists (evidence, not vibes)

A session that used `harness` to implement request retries looked like it cost
~$4 on OpenRouter while the task was expected to cost $0.1–0.2. The
investigation found:

- The harness session (`m5icHz…`) recorded 18 turns, 45 responses, 15 failed
  requests (13 `IncompleteResponse`), 2,231,992 prompt / 41,510 completion
  tokens, and `reported_cost_usd = $0.067706`. Failed streams have no usage
  frame, so their cost is not in that number; a worst-case bound using the
  session's largest context and `max_tokens` is ≈ $0.12. Harness total for the
  session: ≈ $0.07–0.19, i.e. inside the expected range.
- OpenCode sessions on the same machine, same day, same key and model
  (`deepseek-v4.1-flash-inference-net`, variant `max`), token totals × the
  routed provider's published rates (InferenceNet: $0.069/M prompt, $0.02/M
  cache read, $0.45/M output; the harness's per-response `usage.cost` matches
  these rates to the cent) come to ≈ $4.29. OpenCode's own `cost` field showed
  ≈ $0.81 for the same work, a ~5.3× under-report.
- Harness tests never contact providers: every test endpoint is a loopback
  `Peer`, `127.0.0.1:1/9`, or a `.invalid` host; every spawned binary gets a
  temp `HOME`/`XDG_*`; `mk test` is offline and locked. This is correct and
  must stay enforced.

The mechanical lessons:

1. Cost attribution took manual JSONL archaeology because the session log had
   no summary, and failed attempts had no record of how many requests were sent.
2. The retry feature that was being implemented did not retry the failure mode
   that actually occurred (a stream that ends before its terminal event), so
   every failure became a manual "continue" that re-sent the whole context.
3. State and effects are implicit: the TUI keeps state in `interact` locals,
   effects are executed inline, and the backend is straight-line code. There is
   no event trace, no timestamps, no sequence numbers, no replay.

Slice 0 (done now) fixes the direct defects:

- `IncompleteStream` (transient: EOF or `[DONE]` before a terminal event) is
  distinct from `IncompleteResponse` (semantic: unsupported finish reason,
  provider truncation/refusal). Only the former is retryable, and only while no
  content/reasoning has been emitted. Both wires implement the split.
- `harness session inspect DIR` now reports `responses`, `failures`, and a
  `usage` block: `prompt`, `completion`, `cached`, `cache_write`, `complete`,
  `reported_cost_usd` (sum of what the provider reported; lower bound when
  `complete` is false), and `provider_cost_usd` (only when every response
  reported cost). Verified against the real session above.
- README documents retry semantics, the two error names, and the inspection
  summary.

## 1. Goals and non-goals

Goals:

- Every state transition and every effect is observable as a structured event
  with a sequence number, a monotonic timestamp, a source, and correlation IDs.
- Any mechanical or UI bug can be reproduced offline from a session directory
  plus a replay command, or from a scripted message sequence in a test.
- Cost, attempts, retries, durations, and failures are visible per session,
  turn, request, and tool call.
- TUI state is explicit and updated by a pure function; effects are commands.
- Backend turn/request work follows the same model/update/effect discipline.
- The debugging playbook is obvious: one command per class of question.

Non-goals: widget framework, async application runtime, plugin system,
telemetry/remote logging, automatic session repair, format compatibility with
the old prototype, changing behavior while restructuring.

## 2. Current shape (verified by reading the code)

TUI (`src/tui.rs`, ~2k lines):

- State is spread over `interact` locals: `editor`, `worker`, `approval`,
  `picker`, `effort_override`, `status`, `dirty`, `screen`, plus `View`
  (entries, partial, reasoning, usage, scroll, selected).
- Inputs: crossterm events (`Key`, `Mouse`, `Paste`, `Resize`), worker updates
  (`Event(Value)`, `Approval(request, reply)`, `Finished(Result<&str>)`), and a
  33 ms poll timeout.
- Effects are inline: `Worker::start` spawns `app::run`; approval replies are
  `SyncSender<Approval>`; cancellation is an `Arc<Flag>`; rendering writes
  directly to stdout in `draw`.
- `Worker` sends through a `sync_channel(8)` with a 5 ms cancel-aware retry.

Backend:

- `app::run` is straight-line: policy → header → session open/load → append
  user → loop (`Run::progress`) → request → append → batch → execute → append
  → final.
- `inference::perform` owns the retry loop; `http::transfer` owns the
  cancellation/deadline select; `session::append` owns durability.
- `Presentation` is the existing seam: `Text`, `Json`, `Events`.
- `Error` is a `&'static str` name with no cause chain; errors cross the
  process boundary as names only (a good redaction property to keep).
- The session JSONL is the only durable trace: `session`, `message`, `policy`,
  `partial`, `final` records.

Tests: pty-driven TUI tests, loopback peers, temp XDG roots, offline cargo.
There is no clock injection, no event trace, no replay, no fault injection.

## 3. Is the TUI already Elm?

In spirit, yes: `View`+`Editor`+`Picker`+`PendingApproval` ≈ Model; crossterm
events + `Update` ≈ Msg; the `match input` in `interact` ≈ update; `draw` ≈
view. What is missing for strict TEA:

- One `Model` type instead of locals spread through `interact`.
- `update` as a pure function returning commands, never doing I/O or reading
  the clock/terminal.
- `view` as a pure function producing a frame buffer; the runtime owns the
  terminal.
- An effect interpreter as the only place that touches the terminal, threads,
  channels, files, or time.

Verdict: migrate the TUI to strict TEA. It is a refactor of `tui.rs`, not a new
framework: no new dependency, same threading model (UI loop + one turn worker),
same behavior, same tests. For the backend, adopt the sans-IO/state-machine
variant of the same idea: a `TurnState` machine whose `update` returns effect
commands (`HttpRequest`, `Spawn`, `AppendRecord`, `Emit`) that an interpreter
executes. This is the "inspire the methodology for state and backend work" part,
kept to the harness's actual scope.

## 4. Target architecture

### 4.1 TUI core (new `src/tui/core.rs` or `src/ui.rs`)

```rust
struct Model { view: View, editor: Editor, picker: Option<Picker>,
               approval: Option<PendingApproval>, turn: Option<TurnHandle>,
               status: Status, screen: Screen, effort: Option<Effort>,
               dirty: bool, now_ms: u64 }

enum Msg { Key(KeyEvent), Mouse(MouseEvent), Paste(String), Resize(u16,u16),
           Tick(u64), Worker(Update), ApprovalResolved, EffectDone(EffectId, Result<()>) }

enum Cmd { StartTurn { cfg, path, prompt }, StopTurn, ReplyApproval(Approval),
           Quit }

fn update(model: &mut Model, msg: Msg) -> Vec<Cmd>   // pure; no I/O, no clock
fn view(model: &Model, width: usize, height: usize) -> Frame  // pure
```

Rules: `update` never calls `Instant::now`, `terminal::size`, `std::fs`, or
spawns threads; time arrives as `Tick(now_ms)` from the runtime; rendering
happens only when `model.dirty`. `Frame` is a `Vec<u8>` plus cursor and hit
regions, so `view` is testable without a terminal.

### 4.2 Runtime

The runtime owns the terminal, the clock, the worker channels, and the signal
flag. Its loop: drain worker updates → convert to `Msg` → `update` → execute
commands → if dirty, `view` and write the frame. `Worker` stays a thread that
runs the backend turn machine; the runtime talks to it through messages and a
single-use approval reply channel, exactly as today.

### 4.3 Backend turn machine (new `src/turn.rs`)

```rust
enum TurnState { Idle, Loading, Preparing, Requesting { attempt, started_ms },
                 Streaming, Validating, Deciding, AwaitingApproval,
                 Executing, Recording, Closed(Outcome), Failed(Error) }

enum TurnMsg { Loaded(History), Prepared(RequestSpec), RequestStarted(..),
               Delta(Channel, String), RequestEnded(Attempt), Validated(ModelResult),
               PolicyDecided(Decision), ApprovalGiven(Approval), ToolFinished(Result),
               Recorded, StepLimit, Failed(Error) }
```

`update(&mut Turn, TurnMsg) -> Vec<TurnCmd>` where commands are `HttpRequest`,
`Spawn`, `AppendRecord`, `Emit`. Illegal transitions are an internal invariant:
debug builds panic with the state and message; release builds fail the turn
with `InternalState` and log it. Behavior (limits, retries, policy, ordering)
must not change in this refactor; existing integration tests are the proof.

### 4.4 Event log (new `src/event.rs`)

One structured event per line, JSONL, bounded:

```json
{"seq":12,"time_ms":1727612345678,"level":"info","source":"inference",
 "turn":"t1","attempt":2,"event":"request.end","fields":{"status":200,"error_name":null,"duration_ms":812,"retryable":false}}
```

- Sources: `cli`, `config`, `session`, `http`, `inference`, `policy`,
  `executor`, `tui`, `worker`.
- Correlation: `turn` (per user message), `attempt` (per request), `tool` (per
  call). Fields are bounded (≤ 256 B each, ≤ 16 fields) and `&'static str`
  names; never headers, bodies, credentials, or child environments.
- Sinks: a file (`HARNESS_LOG`, default off; `--log-file` maybe), an in-memory
  ring (last 4096 events) for panic dumps, and stderr at `warn+` by default.
  `HARNESS_LOG_LEVEL=trace|debug|info|warn|error`.
- Cost/usage events carry the same numbers as the session records so the two
  can be diffed.
- Do not log per token/delta at info; deltas are `trace` and never written to
  file unless explicitly enabled.

Hand-rolled, no `tracing`: the schema is tiny, the harness already has a
redaction policy, and a subscriber stack is more mechanism than needed. If this
proves wrong, the swap is local to `event.rs`.

### 4.5 Session ledger v2 (attempts and cost)

Additive, version-1 records with `#[serde(default)]` fields so old logs still
inspect and continue:

```json
{"version":1,"type":"attempt","turn":1,"attempt":1,"started_ms":0,"duration_ms":812,
 "http_status":429,"error_name":"HttpStatus","retryable":true,
 "usage":null,"cost_usd":null}
```

- One `attempt` record per request attempt, appended before the terminal
  `message`/`partial` record for that turn. Failed attempts have no provider
  usage; record what is known and `null` for what is not.
- `scan` validates: 0..=8 attempts per turn, sequential numbers, and a final
  `message`/`partial` after them. `History` exposes `requests` (attempts) in
  addition to `responses`/`failures`.
- `harness session inspect` prints the per-turn request ledger (attempt count,
  statuses, known costs) and marks the session cost as a lower bound when any
  attempt lacks usage.
- Optional, only if the user asks: a hard spend guard (`max_cost_usd`,
  `max_requests`) that stops before sending when the recorded provider cost
  crosses the bound. Not part of this migration.

### 4.6 Debugging commands and playbook

| Question | Command |
| --- | --- |
| What did this session spend? | `harness session inspect DIR` → `usage` |
| Why did a turn fail? | event log (`HARNESS_LOG=…`), session `partial` + `attempt` records |
| Why is the UI wrong? | `harness session replay DIR` (offline), pty golden tests |
| Is my setup sane? | `harness doctor` (config, policy, credential store, terminal, log path; no network) |
| Can it happen again? | fault injection `HARNESS_FAULT=stream-drop-after=N` etc., replay tests |

`session replay` re-drives the turn machine from the log and prints the
transition sequence; it never sends requests or executes tools. If the log
format later carries enough UI data, replay can also rebuild frames and diff
them against recorded screen snapshots.

## 5. Slices, in order

Each slice is behavior-preserving unless stated, and must leave `mk check`
green.

- **Slice 0 — direct fixes (done).** Retryable `IncompleteStream`; inspect
  usage/failure summary; docs. Tests: `truncated_streams_without_output_are_retried`,
  `only_transient_faults_repeat`, inspect summary assertions.
- **Slice 1 — event module.** `src/event.rs`, `HARNESS_LOG`/level, ring buffer,
  redaction tests; instrument existing paths only (no control-flow changes).
  Acceptance: a scripted `run` against a loopback peer writes a trace whose
  events cover prepare → request.start → request.end → validate → record;
  credentials/bodies never appear; all tests still pass.
- **Slice 2 — backend turn machine.** Extract `TurnState`/`TurnMsg`/commands
  from `app.rs` + `inference.rs`; keep the retry loop and limits identical.
  Acceptance: existing agent tests unchanged; new transition tests including
  illegal transitions and cancellation; replay of a new session log.
- **Slice 3 — TUI core.** Extract `Model`/`Msg`/`Cmd`/`update`/`view`; runtime
  executes commands. Acceptance: all 15 pty tests unchanged; `update`/`view`
  unit tests with no terminal; no I/O inside the core (enforced by module
  visibility, not lint).
- **Slice 4 — session ledger v2.** `attempt` records, `inspect` ledger, TUI
  cost completeness note. Acceptance: old fixtures still load; new logs round
  trip; cost is never guessed; README updated.
- **Slice 5 — replay, doctor, fault injection.** Acceptance: replay of the
  real `m5icHz…` session (copy it to a fixture) prints a stable transition
  sequence; fault tests cover drop-after-bytes, 429, timeout.
- **Slice 6 — docs and cleanup.** README/CONVENTIONS/PLAN updates; remove any
  transitional shims; close with a diff/ownership review, formatter, clippy,
  full tests, and measured startup/idle memory.

Estimated sizes: Slice 1 ≈ 250 lines; Slice 2 ≈ 300; Slice 3 ≈ 400 (mostly
moving code); Slice 4 ≈ 200; Slice 5 ≈ 250. If a slice grows beyond ~2×, stop
and re-scope.

## 6. Decisions to confirm before Slice 4

1. `attempt` records as additive version-1 fields vs a version bump. The plan
   assumes additive with defaults; a bump is cleaner if the user prefers strict
   rejection of mixed logs.
2. Event file location/rotation (cap by bytes, e.g. 16 MiB, no auto-delete
   unless asked).
3. Whether `session replay` must reproduce frames or only transitions (frames
   require recording UI state or deriving it deterministically; start with
   transitions).
4. Whether to add a spend guard now or after the migration.
5. Whether `harness doctor` may read the credential store (metadata only) or
   must stay out of it.

## 7. Prior art

- The Elm Architecture: Model/View/Update with `Cmd`/`Sub` for effects —
  <https://guide.elm-lang.org/architecture/>.
- Redux (TEA derivative): single store, pure reducers, middleware for effects.
  Borrow the reducer discipline, not the global store.
- sans-IO: protocol state machines over byte buffers, no I/O or async control
  flow inside — <https://sans-io.readthedocs.io/how-to-sans-io.html>.
- Functional core, imperative shell (Bernhardt): the same split this plan
  applies to `update` vs runtime.
- Event sourcing: the append-only session log already has the shape; the plan
  adds the missing transition/attempt records rather than a second store.
- Rust prior art: `tracing` for structured spans (rejected for size here),
  `ratatui`'s immediate-mode rendering (compatible with a pure `view`),
  `sans-io`-style crates for the HTTP/SSE split (already done in
  `chat.rs`/`responses.rs`/`sse.rs`).

## 8. Risks and mitigations

- **Scope creep into a framework.** No new dependency, no generic effect
  system; `Cmd` is a small enum owned by the harness.
- **Behavior drift during refactors.** Existing integration tests are the
  contract; add transition tests before moving code.
- **Format churn.** Additive fields with defaults; never rewrite or repair a
  log; document every new record in README.
- **Log volume/leakage.** Bounded fields and ring; deltas only at `trace`;
  redaction tests with synthetic secrets; never log bodies/headers/env values.
- **Clock injection weakening cancellation tests.** Keep the existing signal
  and flag tests; the runtime passes real time as `Tick`, tests pass scripted
  time.
- **Worker/UI deadlocks.** Keep the single-use approval reply channel and the
  bounded sync channel; the runtime must keep draining while a turn runs.

## 9. First actions next session

1. Read this file, `CONVENTIONS.md`, `PLAN.md`; confirm the open decisions in
   §6 with the user.
2. Implement Slice 1 (`src/event.rs` + instrumentation) and stop for review.
3. Only then start Slice 2. Do not combine slices in one review.