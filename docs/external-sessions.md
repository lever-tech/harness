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
  log, a profile, a model fixed at birth, a grant, shells and a queue of
  prompts. A session is not a task; the orchestrator decides what work is
  assigned to it.
- **Separate roots.** A new session made by an external run is a root with no
  parent. Roots do not share one tree's `max_running_agents` or grant
  accounting. A caller that needs isolated concurrent writers gives them
  separate session roots and separate starting directories.
- **Children.** The model-facing subagent tool (`agent` today) starts child
  sessions inside its own tree. External workers are not attached to an
  existing tree in v0. Forking copies a session and its descendants and shares
  nothing afterwards.
- **Authority.** An external program runs with the operating system user's
  authority, like any other `lh` client. The daemon socket is admitted by OS
  user; policy rules are not a sandbox. The first contract assumes a
  human-owned orchestrator. An agent-launched program must not use this CLI or
  socket to obtain a more privileged profile; direct delegation from a model
  stays on the grant-checked subagent tool.
- **Durability.** Session logs survive crashes. The script's task mapping,
  loop counters and retry state do not. Crash-safe orchestration belongs in an
  external engine with its own checkpoints or replay.

## Operations

The reference adapter is `examples/orchestration/lever_harness.py`. Each
operation maps to existing `lh` behavior; no daemon messages are sent directly.

| Operation | Existing surface | Contract |
| --- | --- | --- |
| start or send | `lh run --session ID\|new --prompt-file -` | Spawn one `lh run` and wait for its turn. `new` creates an unattended root, starts the session's shells in the requested working directory, and reports the new id. A new session is archived unless `listed` is requested. An existing session is named by an exact id from a previous result. |
| continue | `lh run --session ID --continue` | Ask the session to go on with a turn that failed, was stopped or was cut by a restart. |
| wait | `Run.wait()` | Block until the owned `lh run` process ends and return one result. There is no separate wait command and no streaming event channel in v0. |
| status | `lh sessions --json` | Snapshot one exact id from the list. The public fields are `id`, `name`, `profile`, `model`, `archived`, `attended`, `phase`, `turns`, `ended.outcome`, `ended.error` and `fault`. Extra fields are adapter data and are not part of the contract. |
| cancel or stop | signal the owned `lh run` process | `Run.cancel()` sends `SIGINT`. The run withdraws its queued prompt or stops the turn it took, with descendants that turn began, and exits 130. It never stops another client's turn. |
| fork | `lh fork [options] ID` | Copy a session and its descendants as an independent root and return the new id. The copy is archived unless `listed` is requested. |
| close | `lh archive ID`, `lh delete ID` | Archiving is the reversible close: out of the list, still on disk and able to run. Deleting is final, removes the session and its files, and is refused while anything in it runs; stop first. There is no kill-on-close operation. |
| restore | `lh restore ID` | Bring an archived root back into the list. |
| list | `lh sessions --json` | Return every saved session, including archived ones. A session with no record yet is absent. |

Options that settle a session before its prompt (`profile`, `model`, `name`,
`effort`, `shell`) are user-side choices. They are not model-facing tools, and
a new session's model and effort stay fixed after birth. `auto` is accepted
only for a new session and is not a sandbox.

### Prompt transport

The adapter passes the prompt over standard input with `--prompt-file -`, not
in `argv`. This keeps prompt text out of process listings and avoids the
argument-size limit. The process's working directory is the new session's
starting directory; for concurrent writers the orchestrator supplies a
separate directory per worker.

## Result

`Run.wait()` returns one `RunResult`:

| Field | Meaning |
| --- | --- |
| `session` | The session id. For an existing session it is the requested id. For a newly created session it is parsed from the one `session ID` stderr line and removed from the error text. It is `None` only when the process failed before naming a session. |
| `outcome` | `completed`, `approval_required`, `cancelled` or `failed`. |
| `exit_code` | The process exit code. |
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
| other | `failed` | Any other nonzero code. |

The adapter always passes a `--timeout` value chosen by the caller (one day by
default) so the turn and process are bounded. A run that exits successfully
after creating a new session but prints no session id is an adapter error.

## Status

`status(id)` reads one line of `lh sessions --json` with the exact id and
returns a snapshot, or `None` when no saved session has that id. `phase` is
`None` when no turn is running at that snapshot. `ended` describes the last
turn's end. Status is a point in time, not a wait: a turn may start or end
immediately after the read.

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
- No public streaming event stream. `lh run --json` currently prints the
  internal `Down` protocol and is not a compatibility promise.
- No standalone wait or stop for a session the program did not start.
- No session-to-session messages between independent roots.
- No ACP editor adapter or A2A task adapter.

Each item waits for a measured consumer. Plain code handles the orchestration
patterns in `examples/orchestration`; crash-safe long-running work belongs in
an external engine.
