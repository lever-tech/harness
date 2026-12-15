# User-space orchestration

A thin Python adapter and the orchestration patterns built on it. The contract
is [docs/external-sessions.md](../../docs/external-sessions.md); this directory
is the reference implementation. It uses only the Python standard library and
drives the existing `lh` command line, not the daemon wire protocol.

## Quick use

```python
from lever_harness import Harness, Outcome

lh = Harness()  # or Harness(state_dir=..., config=...), or Harness(host=...)

run = lh.send(
    None,
    "Draft release notes for the API change",
    cwd="/work/release-notes",
)
result = run.wait()
if result.outcome is Outcome.COMPLETED:
    print(result.session, result.reply)
else:
    print(result.session, result.error)
```

- `session=None` creates a new unattended root session; a session id from a
  previous result continues that session.
- A new session is archived unless `listed=True` is passed, matching `lh run`.
  `Harness.status(session)` still finds archived sessions in the list.
- Prompt text travels on standard input (`--prompt-file -`), never in `argv`.
- Give a session at most one active `Run` at a time. A prompt sent while a turn
  is running joins that session's queue and may be taken into the same turn,
  so wait or cancel before sending again. Parallel work uses fresh sessions;
  `patterns.py` follows this rule.
- `run.cancel()` sends `SIGINT` to the `lh run` process this handle owns; call
  `run.wait()` to observe the end. The run withdraws its queued prompt or stops
  the turn it took and returns `cancelled` with exit code 130.
- `Harness.status(id)` returns one snapshot from `lh sessions --json`, archived
  sessions included. `fork`, `archive`, `delete` and `restore` wrap the
  matching `lh` commands. `continue_turn(id)` wraps `lh run --continue`.
- `cwd` sets a new session's starting directory; it does not move connection
  files or an existing session's shells. `state_dir`, `config` and a `binary`
  path containing `/` are made absolute when `Harness` is constructed.
  `config` and `host` are mutually exclusive. `env`, when given, replaces the
child environment instead of extending it.

The adapter always passes a `--timeout` bound from 1 to 86400 seconds (one day
unless the caller names another whole number). Each output stream is bounded
at 16 MiB.

## Patterns

`patterns.py` keeps coordination in ordinary code. The harness sees only
sessions and prompts; roles, routing and task state stay here.

| Function | Shape | State |
| --- | --- | --- |
| `fan_out_join` | Start one fresh session per prompt, wait for all, return results keyed by name. | All workers start before any wait; a start or wait error cancels and drains the started runs. |
| `concurrent_workers` | Run independent jobs in fresh sessions, at most `concurrency` active at once. | Batches start together; the next batch waits for every run; errors cancel and drain the batch. |
| `pipeline` | Send an initial prompt, then stage functions that turn the last reply into the next prompt. | One session keeps the whole conversation; stages are validated before the first turn. |
| `review_loop` | Author and reviewer sessions alternate until the reviewer begins with the word `APPROVED` or `max_rounds` is reached. | Two sessions, one revision loop. |
| `supervisor` | `team` maps role names to harness profiles; each `Task` names a role and prompt. | Fresh session per attempt; retry only `failed`; whole plan and workspaces validate before any task starts. |

```python
from lever_harness import Harness
from patterns import Task, supervisor

lh = Harness()
team = {"writer": "writer-profile", "reviewer": "reviewer-profile"}
tasks = [
    Task("notes", "writer", "Write the release notes to draft.md"),
    Task("check", "reviewer", "Review draft.md in this workspace and list concrete problems"),
]

outcomes = supervisor(
    lh,
    team,
    tasks,
    attempts=2,
    workspaces={"notes": "/work/release", "check": "/work/release"},
)
```

`team` is just a dictionary and `tasks` is just a list. A larger org chart,
routing table or task board is more Python (or application storage), not new
harness configuration. Each supervisor attempt is a fresh session, so a
reviewer reads the writer's output from the workspace or from text included in
its prompt, not from the writer's conversation. `supervisor` runs tasks in
order, so the shared workspace in the example is safe; concurrent writers each
need their own directory.

## Workspaces for concurrent writers

Pass `cwd` to `Harness.send`; a new session starts its shells in that
directory. `fan_out_join`, `concurrent_workers` and `supervisor` take a
`workspaces` mapping from job or task id to a directory. Unknown workspace
names raise `ValueError`; a name left out uses the caller's current directory,
so supply one for every concurrent writer. Give every concurrent writer its
own directory, checkout or worktree. The harness does not isolate files
between sessions, and shell policy is not a sandbox.

## Durability

Session logs are on disk and survive a crash. A plain script's variables, task
map, retry counter and review loop are in memory and do not. For work that may
outlive the process, keep the tasks and checkpoints in application storage or
an external workflow engine with replay. Retrying a prompt in a new `lh run`
process is a new prompt; there is no cross-process idempotency key in v0.

## Tests

```sh
python3 -B -m unittest discover -s examples/orchestration -p 'test_*.py'
```

The tests use a fake executable and fake client. They contact no provider,
read no wall clock and never sleep. A live probe against the built binary
covered new sessions, follow-up prompts, status, fork, cancellation, continue,
archive, restore and delete while the contract was written.
