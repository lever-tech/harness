# External sessions, v0

This is the contract between the harness and a program that drives its
sessions. It is a thin adapter over the existing CLI and daemon behavior. The
daemon wire protocol (`Up`, `Down`, `VERSION`) is private and may change; it
is not the public API.

## Scope

A user-space orchestrator owns teams, org charts, routing, tasks, schedules,
budgets and workflow topology. The harness owns durable sessions, profiles,
grants, workspaces, logs and the model-facing subagent tool (`agent` in the
current CLI). There is no team, roster or workflow configuration here.

Version 0 covers a program driving separate root sessions as workers. It does
not add a task layer, a workflow runtime or durability. Sessions are durable;
the orchestrator's own state is not.

## Model

- **Session.** A session is a conversation and a worker. It has an append-only
  log, a profile, a model, a grant, shells and a queue of prompts. A session
  is not a task; the orchestrator decides what work is assigned to it. A
  root's user-side options can settle its profile, model, name, effort and
  shells; a child keeps the model and effort it was born with.
- **Separate roots.** A new session made by an external run is a root with no
  parent. Roots do not share one tree's `max_running_agents` or grant
  accounting. A caller that needs isolated concurrent writers gives them
  separate session roots and separate starting directories.
- **Children.** The model-facing subagent tool (`agent` today) starts child
  sessions inside its own tree; a child's model and effort are fixed at birth.
  External workers are not attached to an existing tree in v0. Forking copies
  a session and its descendants and shares nothing afterwards.
- **Authority.** An external program runs with the operating system user's
  authority, like any other `lh` client. The daemon socket is admitted by OS
  user; policy rules are not a sandbox. The first contract assumes a
  human-owned orchestrator. An agent-launched program must not use this CLI or
  socket to obtain a more privileged profile; direct delegation from a model
  stays on the grant-checked subagent tool. The CLI cannot distinguish a
  person's script from an agent's shell call, so keep the CLI and socket out
  of agent shell access when profile escalation must be prevented.
- **Durability.** Session logs survive crashes. The script's task mapping,
  loop counters and retry state do not. Crash-safe orchestration belongs in an
  external engine with its own checkpoints or replay.

## Operations

The reference adapter is `examples/orchestration/lever_harness.py`. Each
operation maps to existing `lh` behavior; no daemon messages are sent directly.

| Operation | Existing surface | Contract |
| --- | --- | --- |
| start or send | `lh run --session ID\|new --prompt-file -` | Spawn one owned `lh run` and return a `Run` handle; `Run.wait()` follows its turn. `new` creates an unattended root, starts the session's shells in the requested working directory, and reports the new id. A new session is archived unless `listed` is requested. An existing session is named by an exact id from a previous result; use exact ids because the adapter does not report a resolved prefix back. |
| continue | `lh run --session ID --continue` | Ask the session to go on with a turn that failed, was stopped or was cut by a restart. |
| wait | `Run.wait()` | Block until the owned `lh run` process ends and return one result. There is no separate wait command and no streaming in the adapter. |
| status | `lh sessions --json` | Snapshot one exact id from the list. `SessionStatus` exposes `id`, `name`, `profile`, `model`, `archived`, `attended`, `phase`, `turns`, `ended_outcome`, `ended_error`, `fault` and the `running` property; `raw` carries the decoded Brief and is adapter data, not contract. |
| cancel or stop | signal the owned `lh run` process | `Run.cancel()` sends `SIGINT` and returns; call `wait()` to observe the end. A run cancelled while active withdraws its queued prompt or stops the turn it took, with descendants that turn began, and exits 130; an already finished run is unaffected. It never stops another client's turn. |
| fork | `lh fork [options] ID` | Copy a session and its descendants as an independent root and return the new id. The copy is archived unless `listed` is requested. |
| close | `lh archive ID`, `lh delete ID` | Archiving is the reversible close: put away from the normal working view and marked `archived`, still returned by `lh sessions`, still on disk and able to run. Deleting is final, removes the session and its files, and is refused while anything in it runs; stop first. There is no kill-on-close operation. |
| restore | `lh restore ID` | Bring an archived root back into the list. |
| list | `lh sessions --json` | Return every saved session, including archived ones. A session with no record yet is absent. |

Give a session at most one active `Run` at a time. Do not call `send` or
`continue_turn` for a session while a `Run` on it is still active. A prompt
that arrives during a turn enters the session's queue and may be taken into
that same turn; concurrent `lh run` processes on one session are not given
independent reply correlation and can both report the same final reply.
Parallel work uses separate roots (as `fan_out_join` and `concurrent_workers`
do); sequential work waits between sends (`pipeline`). A single `Harness`
instance can drive different sessions concurrently.

Options that settle a session before its prompt (`profile`, `model`, `name`,
`effort`, `shell`) are user-side choices, not model-facing tools. For a new
session they choose what it is born with. For an existing root `lh run` applies
them before its prompt; if a turn is already running, changes wait until the
session's next step or turn boundary and do not affect a request already in
flight. A child session refuses profile and model changes; a child's model and
effort are fixed at birth. `auto` and `listed` are accepted only for a new
session; `auto` is not a sandbox. `fork` takes the same settlement options for
its copy.

### Prompt transport

The adapter passes the prompt over standard input with `--prompt-file -`, not
in `argv`. This keeps prompt text out of process listings and avoids the
argument-size limit. Option values are passed in `--name=value` form, and the
positional session id of `fork`, `archive`, `delete` and `restore` follows
`--`, so a value that looks like an option is never read as one. The process's
working directory is the new session's starting directory; it does not move an
existing session's shells. For concurrent writers the orchestrator supplies a
separate directory per worker. The adapter makes `state_dir`, `config` and a
`binary` path containing `/` absolute when the `Harness` is constructed, so a
per-call `cwd` cannot redirect them.

## Result

`Run.wait()` returns one `RunResult`:

| Field | Meaning |
| --- | --- |
| `session` | The session id. For an existing session it is the exact string passed; the adapter does not resolve a prefix. For a newly created session it is parsed from the one `session ID` stderr line and removed from the error text. It is `None` only when the process failed before naming a session. |
| `outcome` | `completed`, `approval_required`, `cancelled` or `failed`. |
| `exit_code` | The `lh` process exit status; negative when the process was killed by a signal rather than exiting (for example `-9`). |
| `reply` | The final assistant reply from standard output, with the one newline `lh run` adds removed. Empty when the turn did not produce a reply. |
| `error` | Remaining standard-error text, cleaned of the new-session line, or `None` when empty. |

Outcome mapping:

| Exit code | Outcome | Meaning |
| --- | --- | --- |
| 0 | `completed` | The turn ended and `reply` is its final reply. |
| 1 | `failed` | A failure, including a turn cut by `--timeout`, a provider failure or a lost runtime. `error` says which. |
| 2 | `failed` | Wrong invocation. |
| 4 | `approval_required` | A call in an attended tree waits for a person; an unattended run cannot answer it and leaves. |
| 130 | `cancelled` | Withdrawn, stopped or signalled. |
| other | `failed` | Any other nonzero code, including CLI-level policy or auth codes if emitted. |

The adapter always passes a `--timeout` value chosen by the caller (from 1 to
86400 seconds, one day by default) so the turn and process are bounded. A run
that exits successfully after creating a new session but prints no session id
is an adapter error. The adapter bounds stdout and stderr at
`MAX_OUTPUT_BYTES` (16 MiB each). Exceeding either asks the owned run to cancel,
kills it if it has not left after a grace period, and raises `HarnessError`.
Metadata commands share the same output cap and have their own timeout.

## Status

`status(id)` reads the session list with `lh sessions --json` and returns the
snapshot whose exact id matches, or `None` when no saved session has that id.
Snapshots include archived sessions. `phase` is `None` when no turn is running
at that snapshot, and `running` mirrors that. `ended_outcome` and `ended_error`
describe the last turn's end; `raw` keeps the full decoded Brief. Status is a
point in time, not a wait: a turn may start or end immediately after the read.

## Idempotency and correlation

- Version 0 has no caller-supplied idempotency key across process restarts. A
  single `lh run` process keeps one client identity, so reconnecting and
  resending its own prompt is safe inside that process. Starting a new process
  with the same text is a new prompt and can run twice. An orchestrator avoids
  blind retries and keeps its own task record.
- There is no correlation metadata stored in a session. `name` is a human
  label, not an identity. The caller keeps the mapping from its task to a
  session id.

## Not in v0

- No team, org, roster, workflow or task schema in the harness.
- No built-in scheduler, workflow graph runtime or durable execution engine.
- No streaming in the adapter: `Run.wait()` returns one result. A program that
  wants events as they happen reads `lh run --json`, whose
  [events](run-json.md) are a stable format.
- No standalone wait or stop for a session the program did not start.
- No session-to-session messages between independent roots.
- No ACP editor adapter or A2A task adapter.

Each item waits for a measured consumer. Plain code handles the orchestration
patterns in `examples/orchestration`; crash-safe long-running work belongs in
an external engine.
