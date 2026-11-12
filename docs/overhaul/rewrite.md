# A new spine: evaluation and plan

The question (user, turn 6): keep repairing the harness in place, or write it again from what the
overhaul taught us? Evaluated as a serious alternative, with measurements, a design, and a gate
that can still say no.

## What was measured

- Production Rust is about 51k lines against 86k lines of tests. About 25k is the spine (session
  model, engine, runtime, serve, front and tui state); about 26k is leaves (wires, HTTP, executor,
  MCP, auth, config, markdown, grid, terminal).
- `engine::host::Host`, the seam every effect crosses, has 40 methods. `admission::service` is
  re-entered from 9 places because the engine blocks while the world keeps talking.
- `runtime::owner::Session` holds 7 mutexes around a `State` of more than 30 fields; runtime, serve
  and host contain 172 lock, atomic and condvar sites and 51 thread spawns.
- `front::state` is one `impl Core` of 3,800 lines which `View` inherits through `Deref`; serve has
  a second, unrelated `View` with a 240-line `route`.
- A cross-cutting change costs the whole tree: the status slice (S1) touched 42 files in 8 crates,
  the history slices (H1-H4) 49 files in 8 crates.
- Five files exceed 3,500 lines. The maintainers of this code are models; a file that does not fit
  in working memory is edited blind.

## Diagnosis

The leaves are sound: sans-IO decoders, bounded buffers, typed errors, almost no dependencies.
The spine has the wrong shape for what a session is. A session is reactive: input arrives from the
user, the provider, tools, children and timers, in any order. The engine is a blocking call stack,
so everything that is not its current call must be polled for (`Boundary`, `Inbox`, `Signal`,
`Versions`, routes, receipts, fences). Every item of groups A, C and E in the backlog is a symptom:
a phase rebuilt from flags, a retry that cannot be cancelled or outlast 8 s, an approval that only
the focused view can answer, a spinner that freezes when another session owns the clock.

## Options

| | A. repair in place | B. new repository | C. new spine, same leaves |
|---|---|---|---|
| Daily driver during the work | at risk on every slice | untouched | untouched (`main`), cutover once |
| Reuse of proven code | all | none | wires, HTTP, executor, MCP, auth, config, markdown, grid |
| End state | same shape, fewer bugs | clean, years of edge cases relearned | clean spine, edge cases kept where they live |
| Cost of the next cross-cutting feature | 40-file slices | one place | one place |
| Risk | never converges | parity takes too long | parity of the spine only, checked by scenarios |

B throws away what is right. A keeps what is wrong. **C is the proposal.**

## The spine

Four ideas, each removing a family of mechanisms.

1. **The log is the only truth.** Session state is `fold(records)`: context, queue, open calls,
   turn, usage. Live operation and recovery are the same code, because the machine starts from
   the fold in both cases.
2. **A session is a deterministic machine without I/O.** `Machine::handle(input, now) -> effects`.
   Inputs are everything that can happen (a prompt, a stop, an answer, a reply delta, a finished
   call, a tick). Effects are everything it wants (append, request, run, consult). Nothing blocks,
   so nothing is polled: stop, queueing and approval are ordinary inputs in every stage. Status is
   a function of the machine; time is the `now` of each input, so tests need no clock and no
   thread.
3. **One actor per session.** A thread owns the machine and the log writer and drains one mailbox.
   Workers (HTTP stream, process, MCP, policy program) own only their effect and post inputs back.
   No shared state, so no locks: clients, children and parents are mailbox senders.
4. **One protocol, one view model.** A client receives records by sequence number plus live deltas
   and status, and folds them with the same code the owner uses. The view model is a tree of
   nodes rendered to a terminal grid or to the DOM.

```
lh-core, lh-config      leaves: messages, wires, usage, policy, errors          (kept)
lh-session    new       record · fold · machine · status · history · protocol   portable, no I/O
lh-daemon     new       actor · effect runners · log file · registry · transports
lh-view       new       tree · menus · composer · keys → terminal grid | DOM
lh-host, tui, wasm      leaves: http, executor, mcp, auth, terminal, canvas     (kept)
```

Removed at cutover: `engine`, `runtime`, `core::{record,history,projection,event,input,live}`,
`host::session`, most of `serve::lib`, `front::{state,view,machine,router,replay}`, `tui::{lib,state,worker}`.

## Gate

The foundation is the experiment. It passes when all hold; otherwise the overhaul continues in
place and keeps only the ideas.

1. The ten scenarios in `tests/scenarios` run against `lh-session` in process, with no thread,
   sleep or clock, and produce the recorded sequences.
2. Stop, queueing, approval and retry-with-countdown work in every stage by construction, shown
   by table tests over (stage, input).
3. The machine and fold together stay under 4,000 production lines for what `engine` + `runtime`
   do in 8,600, and no file exceeds 800 lines.
4. Recovery of a log cut at any record yields a sendable context and a truthful history.

## Order

| step | what | who |
|------|------|-----|
| K1 | `lh-session`: record, fold, machine (prompt, reply, retry, policy, approval, shell batch, stop, queue), status, scenario tests | coordinator |
| K2 | actor, log file, effect runners over the existing host leaves, `lh run` on the new spine | coordinator lays the actor; children the runners |
| K3 | agents, MCP, compaction (policy from H3/H4), warming, credential renewal, media | children, against K1's pattern |
| K4 | protocol and history projection; transports | coordinator lays the types; children the transports |
| K5 | `lh-view`: tree, menu surface, composer, key model; terminal and DOM renderers | coordinator lays the model; children the widgets |
| K6 | cutover: delete the old spine, port the binary tests that still say something | children |

Work already under way stays useful: wire reconciliation (S3), retry classification (S4),
diagnostics (S2), compaction policy and measurements (H3, H4), browser adapters and the Tauri shell
(W1-W4), the bench (I6) are leaves or black-box and carry over. Slices that only reshape the old
spine (S7, and F3/F4 as specified against `front::state`) are not started; their behaviour is
specified in `design.md` and is built once, on the new view model.
