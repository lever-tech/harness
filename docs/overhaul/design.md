# Overhaul design

The coordinator's decisions. Children implement against this file; where it is silent they propose,
where it speaks they follow or object with evidence. Research behind it: the sibling reports.

## 0. Rules of the overhaul

- Do more with less: one mechanism per job. Before adding a type, a record, a surface or a setting,
  show that an existing one cannot carry it. Deleting beats adding.
- Truth is recorded once and derived everywhere else. A client never invents a phase, a time or a
  history the runtime did not give it.
- Nothing is hidden and nothing is noise: every error is visible and durable; every line on screen
  earns its place on the user's thousandth day.
- Greenfield: no converters, no compatibility shims, no legacy names. A log format change bumps
  `session::VERSION`.
- Code reads top to bottom. Blank lines separate logical steps; a chain or expression that does
  several things spans several lines; names over comments; no dense one-liners. Tests are offline
  and deterministic (AGENTS.md).

## 1. History: one log, two projections

Today compaction, rewind and manual edit are all `Record::Edit`, and an Edit replaces the display
and the addressable history. That one defect produces B1 (history vanishes) and B2 (no rewind past a
compaction). Keep the single mechanism, remove the defect.

1. **The log is the history.** The human projection is the chronological fold of every record. No
   record ever removes a row from it. Paging, search, copy and export reach everything.
2. **The model context is a second projection**, changed only by context records. A context record
   is a node in the history (foldable, see §3), never a deletion:
   - `Edit` keeps its job (a new context from kept and authored messages) but `Keep` addresses any
     record by its stable source address, not an index into the active context, and it carries its
     kind: `Compaction`, `Manual`.
   - `Rewind { to }` restores the context as it was at source `to`: `context(now) = context(to)`,
     computed by the fold. No summary is reversed, no effect is replayed. The abandoned span stays
     in the history under the rewind node, collapsed.
3. **Rewind points** are every user prompt and every assistant message boundary where the context
   is sendable. A point inside a tool batch snaps to the start of that batch. Rewind works across
   any number of compactions because it restores a past context, not a prefix of raw messages.
4. **Compaction** writes one Edit of kind `Compaction`:
   `system · checkpoint(summary) · verbatim tail`.
   - The tail is a token budget of whole atoms (a call with its results, reasoning with its
     message), cut at a turn boundary when one is in range, never at a tool result. Starting
     policy: 20k tokens. The latest user request is always in it.
   - The checkpoint holds the summary only. The compaction instruction is not kept as a fake user
     message, and no `resume` user message is manufactured: continuation intent is part of the
     checkpoint framing, invisible in history.
   - The policy is one value (`tail_tokens`, `keep_user_tokens`, `mask_outputs`, `summary_model`)
     so variants are cheap to evaluate. Defaults are set by measurement (§8), not by taste.
   - Variants to implement behind the policy and evaluate: (a) keep every typed user message
     verbatim within a budget, since user text is the authority and is tiny next to tool output;
     (b) mask old tool outputs to their `load` handle before or instead of summarizing, which lh's
     stored outputs make nearly free.
5. **Trigger** uses the provider's usage for the current projection plus a local estimate of what
   was added since. Checked before a request, after a batch, before admitting a large input.
6. **Failure never continues blind.** An invalid summary (empty, tool call, truncated) or a failed
   request leaves the old context. If the old context is known not to fit, the turn pauses with an
   actionable error; it does not send an oversized request. A summary input that overflows gets one
   deterministic reduction (mask outputs, then oldest atoms), then pauses.
7. **UI.** One node: `compacted · 247k → 31k`, collapsed, holding the summary and the numbers.
   `compacting` is a phase (§2), not a history line. No `resumed`, `edited`, `N removed` lines.
8. `/compact TEXT` adds focus to the base prompt; it does not replace it.
9. Provider-side compaction (Responses compact, Anthropic) is a later experiment behind the same
   Edit: the log stays the truth and stays readable.

## 2. Status: one phase, one time ledger

Today phase is a cross product of flags in three crates and five clocks. Replace with one value the
owner produces and every client renders, identical for the session and for each agent.

```
Status { run, phase, phase_elapsed_ms, turn_started_unix_ms, turn_elapsed_ms,
         attempt, retry: Option<{ in_ms, attempt, of }>, call: Option<label> }
Phase  = Queued | Requested | Thinking | Generating | Tool | Agents | Approval
       | Retrying | Compacting | Stopping
```

- `Requested`: the request is sent and nothing has come back. This is the waiting state, and its
  time is real even when a provider sends no thinking blocks.
- `Thinking`: reasoning is arriving. `Generating`: answer text or tool arguments are arriving.
- `Tool`: at least one non-agent call runs. `Agents`: only agent calls are outstanding.
- `Approval` outranks `Tool`, which outranks the model phases.
- Terminal states are the turn's outcome, not phases: done, failed, cancelled.

**Ledger.** The owner attributes every millisecond of a turn to exactly one phase and accumulates
at transitions. `Done` records it durably with the wall-clock end:
`{ total_ms, ended_unix_ms, by_phase }`. Sum of buckets = total, by construction. Clients show
elapsed from the snapshot plus their own monotonic delta; they never rebuild a clock from events.

**Display.** Live: spinner + phase word + phase age when informative (`requested 8s`,
`retrying in 12s (3/8)`, `tool 1m02s`), turn elapsed on the rule. The spinner animates only in
phases where the machine works; `Approval` and `Queued` are still. Finished turn: one foldable
footer `2m 10s · 14:32 · $0.12`; unfolded it shows the ledger, tokens, cache and speeds. A tool
row shows its execution time only; a group shows wall span.

## 3. One tree

Tool groups, sessions, agents, context nodes (compaction, rewind), turn footers and diagnostics are
the same thing: a node with a header, children that may load lazily, and a fold state. One widget
in `front` owns glyphs, spacing, hit regions, keyboard and mouse behaviour:

- Glyph column `▸ ▾ ├ └ │` is a click target on every row of a node: it toggles that node.
  The rest of a row activates the row (open output, open session).
- One blank line between sibling items; none inside an item. No `$` or other prompt decoration.
- Toggling while following the latest edge keeps following it, so opened content is visible.
  Otherwise the header stays where it was.
- Stable node ids; fold state survives replay and paging.

Agents are a live node at the tail of the history, not a pinned strip. The input border carries the
count (`3 agents`), which opens the sessions tree.

## 4. One menu surface

Menus are full-screen: one committed action, then gone. One surface serves the command palette,
sessions, profiles, effort, rewind points, help.

- It owns its query, selection and argument line. The draft and its cursor are never touched.
- `Ctrl+P`, and `/` on an empty draft, open the palette. Choosing a command that takes an argument
  moves to its argument stage in the same surface (free text, or a list when enumerable).
- Commands come from one typed table: name, argument kind, capability, confirmation, description.
  Help, palette, parser and key hints derive from it.
- Sessions is the tree of §3. Order: needs approval, running, finished unseen, then recent;
  children under their parents, active paths open. A row is `state · name · phase age · id`.
  Everything else is in the node's details.

## 5. Identity

Canonical session ids stay 8 base32 symbols (40 bits). Shown as the shortest unique prefix, at
least 6. Any unique prefix resolves; an ambiguous one opens the sessions menu filtered to the
matches. The input badge is a breadcrumb `… › parent › current`; a click on an ancestor opens it.

## 6. Errors

- Classified at origin: transient (network, stream cut, 408/425/429/5xx, overload) or permanent
  (other 4xx, auth, invariant, corrupt log, policy).
- Transient: retry with exponential backoff and jitter inside an elapsed budget long enough to ride
  out a provider outage of minutes; honour `Retry-After` inside it. The wait is the `Retrying`
  phase with a countdown, cancellable at once.
- Permanent: fail fast, once, with the provider's own explanation.
- Every failure writes one bounded, credential-free diagnostic record and is shown. Nothing is
  only logged, nothing is only flashed. A failure that cannot be written is itself reported.
- Resource limits are daemon-wide budgets, refused before the open, never discovered by EMFILE.

## 7. What belongs in history

History holds what was said and done: prompts, replies, calls, results, context nodes, turn
footers, failures, uncertainty (`may have run`, `not processed`). It does not hold lifecycle chatter
(`resumed`, `edited`, `view was reset`, `retry starts over`) nor teaching. Transient feedback goes
to the status line and expires. Diagnostics are details of the node they concern.

Cost is exact for what has a price. Usage without a price is shown as what it is, tokens:
`$1.23 + 45k tok`. No `≥`.

## 8. Measure, then set defaults

Anything tunable that affects the agent's work (compaction policy, prompts, tool descriptions,
output limits) gets its default from an experiment on recorded or scripted tasks, with the result
kept in `docs/overhaul/experiments.md`. Live runs: GPT-6 Luna only, within the ledger in
`docs/overhaul.md`.

## Pending designs

Keyboard model · multitasking and attention · web semantic model and Tauri · interaction journal ·
the model-facing surface (tools, skills, MCP, prompts). Each lands here before it is built.
