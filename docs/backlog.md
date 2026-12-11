Open work left by the overhaul, checked against the code at the merge.
Paths are repository-relative; an item "only if" waits for its trigger. An
X-, A- or K-number is the item's name during the overhaul, kept so that
the research files and commit messages can point at it.

## What was open and is now built
- The `--auto` rule: what a layer would ask is allowed, and a deny stands.
  Enforced at `crates/core/src/grant.rs:345`, in every session of the tree
  (`crates/lh/tests/binary/agent/calls.rs`, `.../agent/children.rs`).
- X52 — `scripts/budget` warns above 60 % of the unscaled window.
- X107 — the client over the cap reads the admission reason, not a bare
  close (`crates/daemon/src/socket.rs::refuse`).
- A3's journal half — a protocol fault leaves its line
  (`crates/daemon/src/connection.rs::fault`).
- X118's first half — `lh paths` prints the configuration, state, socket,
  log and login (`crates/lh/src/cli/paths.rs`).
- X127 — `lh warm SESSION` sends the present prefix for a one-token answer,
  and refuses a session at work (`crates/session/src/machine/warm.rs`).
- X125's inherited-policy test — a grandchild's shell satisfies the parent's
  policy, and a sibling's does not (`crates/config/src/tests/closed.rs`).

## What did the owner answer at the merge? [D-63]
- A profile may have no shell: built (`shells: {}`). With no `mcp` and no
  `agents` a request offers no tool; accepted by luna, sol and haiku live.
  Left: such a profile says nothing of its mounts (the first shell's
  description did), though `mcp` and `agent` can still `load` from them.
- A fork does not bear its origin's name: built
  (`crates/daemon/src/registry/fork.rs::unname`).
- `/goal` is not wanted; scripting is. The vision is `research/scripting.md`:
  nothing of it is built beyond what exists.
- An `agent` call that starts its child as a copy of the parent is what he
  meant by cache-aware forking [D-51]: not built. It is a parameter the
  model reads, so word it by a trial (`research/model-facing.md`), and
  measure that the copy's first request hits the parent's cache: under
  another `prompt_cache_key` the same prefix misses.
- The note at a conversation's start: he asked whether offering tools to
  the provider does not already list them. It does, for the tools. The note
  says what no tool's schema holds: what each shell's commands run through,
  which MCP servers are on, which profiles `agent` may start. They were
  moved out of the descriptions because they change within a conversation,
  and a changed description rewrites the cached prefix where a note only
  appends [X124]. Kept unless he says otherwise.

## What comes next, in handover order?
- X84, G1, G2 — Web and app: see `research/remote.md`.
- X118 — Reconnect without freezing
  Move terminal reconnect off the UI thread and return an occurrence.
  `Intent::Connect` in `crates/lh/src/cli/attach.rs` blocks for up to 30 s
  through `--host`; keep the same client identity and resend semantics.
- X118 — Remote recipes
  Document a launcher for a session reached over `--host`. Remote directories
  must exist there; `crates/lh/src/cli/pipe.rs` relays only.
- X121 — Say which wait ends
  Measure wording for agent wait: the first waited-for child becoming idle
  ends it, not all children. Compare `crates/core/src/conversation/messages.rs`
  with `crates/daemon/src/registry/agents.rs`.
- X123, I5 — Long-running shell flows
  Demonstrate goal, stall handling, task budgets and continue-until-done in
  shell flows. The machine's retries and call limits are not task budgets.
  Keep policy outside lh; `crates/session/src/retry.rs` is transient retry.
- X90 — Choose the environment
  Decide with the web client: commands inherit the daemon's environment,
  which depends on its starter; a browser has none to send. See
  `crates/host/src/config.rs`. Keep command `BASH_ENV`/`ENV`; key helpers drop
  them because startup-file output could corrupt the credential.
- X44 — Remove the test adapter
  Rewrite tests to real session IDs and paths, then delete
  `crates/lh/tests/binary/command.rs`: estimated 20 files and 70 tests,
  900–1,200 changed lines. Do not preserve old invocation compatibility.
- H2 — Readability and a guard
  Space logical steps in `crates/yaml` and `crates/front`; consider a
  function-length gate so dense functions do not return. No behavior change.
- X1, X33, X65 — After the merge
  Old sessions (`conversation.jsonl`) stay in `~/.local/state/lh/sessions`:
  nothing reads or converts them, and the daemon skips them. The old lh's
  `runtime-*.lock` files there can go once no old `lh __runtime` runs. A
  config of the old form is refused at the first key it does not know
  (`include is not a key`); naming the old form as such is not built.

## Which remaining changes are hardest to undo?
- K3a — Tool-group wall span
  A group's elapsed span lacks recorded offsets on messages and calls.
  Add those facts before deriving a span; `crates/session/src/record.rs`
  has no such offsets. This is a log-format change, not a rendering guess.
- X113 — Invalid names in a reply
  Within one reply an invalid call can take a stored name while the list
  still shows its old value. Reconcile reservation and listing without
  reviving stale data; follow addresses in `crates/session/src/fold`.
- X125 — Frame size
  A frame of 16 descriptions of 256 KiB can run launchers before failing
  the record-size check. Consider checking the sum first.
- X125 — Slow launchers
  `crates/daemon/src/sessions.rs`: keep launchers print-only; a slow launcher
  stalls registry mail up to `command_timeout_s`. Async opening waits for need.
- A3 — Journal write failure
  A fault now leaves its line, but a failed write of one is deliberately
  silent (`journal.rs`): do not promise universal durability.
- X62 — Deleted state and old owner
  A daemon can outlive deletion of its state directory; a client is not
  told when an older build still serves it. See `crates/daemon/src/socket.rs`
  and `connection.rs`; host path-watch support alone does not wire shutdown.
- X43 — Commands after SIGKILL
  SIGTERM reaps command groups; SIGKILL leaves nobody to do it. If this
  causes real leaks, consider a per-command watcher holding a daemon pipe
  and killing the group at EOF; `crates/host/src/executor.rs`.
- A1 — Admission across roots
  Add one daemon-wide descriptor admission count only after a real failure.
  Raising the soft limit from 256 to 10,240 and retaining 32 idle sessions
  addresses the observed case, not the sum across active roots; see
  `crates/host/src/descriptors.rs`, `crates/daemon/src/registry.rs`.
- A4, X114 — Real sleep and network loss
  Try a lid close during a turn and a changed network on return. Socket
  keepalive is configured at 15 s idle, 5 s interval, 3 misses, but real
  sleep is unverified; `crates/host/src/http`. Awake-time limits pause asleep.
- B4 — Compaction quality
  Validate drift and correctness on long recorded tasks, not only request
  shape. Tail retention and failure handling exist in
  `crates/session/src/machine/compact.rs`; structural tests do not prove quality.
- I1, I6 — Representative evaluations
  Extend recorded/scripted tasks and small live Luna runs to measure tokens,
  round trips and failures before changing defaults. Reuse
  `crates/lh/tests/binary/scenario.rs`; do not call shape checks quality tests.
- H1, H3, H4 — Remaining code and DX audit
  Audit provider JSON in `crates/core/src/usage.rs`, not deleted giant files.
  Measure build/gate time and repair reproduction docs; no speed target is set.
- X28 — Official MCP conformance
  Pin the official 0.2.0-alpha.12 suite and specification, then provide an
  offline Nix derivation and loopback sandbox. Current byte-stream tests in
  `crates/host/src/mcp/tests` are not an official conformance run.
- X58 — New-dialect stdio MCP
  Build support for a stdio server speaking only the 2026-07-28 dialect
  when a real one needs it. Direct remote MCP removes the owner's bridge
  need; the stdio initialization path is `crates/host/src/mcp/stdio.rs`.
- X120 — Cache display gaps
  Fix Claude cold-price estimates over other wires before a write is known
  (`crates/daemon/src/workers/request.rs`).
- X120 — Explain the cold-price choice
  Tell the owner there is no cold-request threshold or approval question.
  The border warns before sending; send, compact and new already provide
  the choices, and unattended runs must not wait for a person.
- X126 — Explain the default rules
  Tell the owner brevity and clarification are now personal rules, not
  defaults; see `crates/config/src/prompts/instructions.md`.
- X32 — Personal tool descriptions
  Before daily use, compare old personal overrides with the rewritten tool
  contracts in `crates/config/src/prompts`; source cannot confirm installation.
- X57 — Explain silent reframing
  Tell the owner reopening takes the current profile and prompt files
  silently and can rewrite the provider cache; `Machine::reframe`.
- X68 — Explain border configuration
  Tell the owner the border is an ordered list, not a format language:
  empty fields need no separator grammar. `crates/front/src/border.rs`.
- X74 — Is the sessions inbox enough?
  Ask after use. Do not add approval from a row: it cannot show the whole
  call, its reason and loads. `crates/view/src/app/sessions.rs` opens it first.
- X60 — Archive conveniences
  Build named archive listing or terminal restore on demand. Deletion is
  `lh delete` and stays filesystem removal; reuse
  `crates/lh/src/cli/sessions.rs`, not a new database.
- X63 — Search while text arrives
  An open search is a snapshot for new lines, and matches are not marked
  on the page. Improve only with a use; `crates/view/src/app/search.rs`.
- X122 — Page and app icon
  Carry the mark into the page and app; the terminal mark is done.
  Coordinate with X84/G1/G2 in `research/remote.md`, not another renderer.
- X124 — Switches during a turn
  MCP/agent switches currently refuse during a turn, as shell changes do.
  Queuing until turn end is not built; retain refusal unless it earns the
  extra pending state (`crates/session/src/machine/settings.rs`).
- X18 — Worktree disk cost
  Choose shared build targets or retire stale worktrees with approval.
  A disk-full incident stops two tasks; removing stale targets frees
  39 GB, with 6–11 GB per target. Keep this separate from session retention.
- X17 — Session disk growth
  Measure aggregate stored-output growth and expose usage before choosing
  retention. The store can be listed, but no aggregate quota/retention
  policy exists; `crates/daemon/src/workers/output.rs` owns output objects.
- X31 — Delivery without queues
  Only if clients fall behind, replace queues with reads by record number
  plus latest status/stream (`crates/daemon/src/socket.rs`).
- X51 — Index config names
  Only if a real file is slow: chain-resolution measurements are 1.09 s
  for 8,192 profiles and 30 ms for 1,024; real files hold tens.
  `crates/config/src/tree.rs` scans maps when resolving names.
- X54 — Cost of retained views
  Measure a day's memory per visited view before bounding it; keep drafts.
  Subscriptions already cap at shown plus 16 recent (`crates/view/src/app`).
- X68 — Configurable glyphs and identity
  Keep glyphs as data and session identity colors for a demonstrated need.
  Explicit role styles already serve both clients; `crates/front/src/theme.rs`.
- X101 — Dotfile symlink targets
  Only if per-file links hurt use, consider an allowed root such as the
  Nix store; preserve `crates/host/src/file.rs::within` confinement otherwise.
- X104 — Registry-side file reads
  If disks stall the registry, move enumeration off `Post::Loadable` and
  `Post::Profiles` in `crates/daemon/src/registry.rs`: 4,096 × 8 KiB per mount.
- X105 — Send nested skill files
  Add manual mention of files below `DIR/SKILL.md` when a use needs it;
  catalog code lives in `crates/host/src/config.rs`.
- X22 — Unexplained cache shortfall
  Historical replay leaves Sol shortfalls and Luna's zero median reuse
  unexplained. An affinity-header association does not establish cause.
- Unnumbered — Observers and session export
  If needed, compare an event-stream service with daemon hooks, not a plugin
  API. `lh show ID` could reuse `crates/view` for plain/Markdown export.
- Unnumbered — Tell a dropped prefix from a changed one
  A miss the records do not explain says `miss`, which covers both a provider
  that let go and a prefix that changed where lh cannot see it
  (`Glance::cache_outcome::Unexplained`). Persisting the prefix the request
  sent — its `Sent.prefix` — would let a later attempt compare it and say
  which.
