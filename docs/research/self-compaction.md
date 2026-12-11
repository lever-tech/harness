# Agent-Controlled Self-Compaction

This note captures the motivation, external research, codebase invariants,
design options, prototype findings, and open questions for opt-in
model-controlled context compaction in `lh`.

## Vision & Motivation

Threshold-driven auto-compaction fires at an arbitrary token watermark—often
mid-debugging or long after a completed subtask's files and tool logs have been
re-sent across dozens of cached turns. The model is the only party that knows
when a milestone just closed and which earlier context is no longer active
working memory.

The goal is an **opt-in, low-ceremony mechanism** that lets frontier models
compact their own working context at natural task boundaries while keeping:

- **Append-only durability:** `log.jsonl` (`/log`) and stored objects (`/`)
  remain immutable evidence; compaction edits only the active projection via
  `Record::Edit(EditKind::Compaction)`.
- **Minimal LLM mental load:** As little as possible to explain, zero magic
  rules to memorize, zero overhead when disabled (`self_compact: false` default).
- **Host-owned invariants:** Permissions, sandboxing, transcript validity,
  role ordering, and prompt-cache discipline stay enforced by `lh`, not trusted
  to the model.
- **Measured before default:** Per `docs/research/context.md`, any change to
  defaults requires measured long-horizon gains with real prompt-cache
  accounting.

## Inspiration & Empirical Findings

### 1. Freehand (`arXiv:2612.02442v1`, Dec 2026)

*Freehand: The Bitter Lesson Comes to Agent Harnesses* (Microsoft Research)
tests a minimal harness built on one rule: **a self-timed shell, editable
memory as a file, and a per-turn resource meter** (~200-word descriptive prompt,
no workflow rules or specialized tool suites).

- **Headline result:** Across 5 domains and 3 frontier model families (11
  settings), Freehand beats first-party harnesses (Codex, Claude Code, Gemini
  CLI) by **+5.1 points** on average at **49% lower cost** and runs **17–62%
  faster** in lockstep reruns. On lower-tier models from the same families, the
  advantage reverses ("crutch to cage").
- **Crucial ablation detail:** The accuracy win came from removing prescriptive
  prompts, fixed timeouts, and specialized tool bloat—*not* from arbitrary
  `transcript.json` editing, which showed ~0 pp accuracy gain and modest cost
  savings over 90% auto-compaction.
- **Already shipped in `lh` (`7bed9f9c`):** Read-only `/log` exposure,
  configurable shell timeouts (up to 1 day), and an opt-in per-turn `meter`
  footer. Mutable transcript editing was intentionally deferred.

### 2. CTXAgent (`arXiv:2610.34425v1`, Oct 2026)

*CTXAgent: Self-Controlled Context Management of LLM Agents* evaluates 7
frontier models behind one accounting proxy (with prompt-cache pricing) across
35–212 turn mixed-task sessions with planted facts and standing instructions.

- **Coarse milestone compaction wins on frontier models:** With Claude Opus 5.5,
  model-decided compaction matched Claude Code on task success at **34% lower
  cost** than a 200k-window config and **49% lower** than default, without
  tuning a fixed window threshold.
- **Micro-curation and over-compaction backfire:** Frequent compaction
  invalidates prompt caches and can *increase* total cost; weaker or verbose
  models also wrote bloated summaries or dropped standing constraints.
- **Implication for `lh`:** Self-compaction must be **opt-in per profile**,
  oriented around coarse milestone checkpoints rather than turn-by-turn
  transcript surgery, and guarded against non-shrinking summaries.

### 3. CompAct-Bench (`arXiv:2611.25673v1`, Nov 2026)

*CompAct-Bench: A Benchmark for Working-Context Compaction in Long-Horizon
Agent Tasks* shows post-compaction failures stem primarily from **state
distortion** (conflating verified facts with unverified assumptions) and
**loss of standing constraints / unresolved issues**, rather than compression
ratio alone.

- **Prompt takeaway (applies to harness auto-compaction too):**
  1. `CHECKPOINT` framing (`crates/core/src/compaction.rs`) still says
     `` `load` of `/` `` (old parameter name) and omits `/log`; updating it to
     mention `read` of `/` and `/log` improves recovery of prior evidence.
  2. Compaction `INSTRUCTION` (`crates/session/src/machine/compact.rs`) should
     explicitly preserve standing user constraints/corrections and distinguish
     verified facts from unresolved issues.

## Relevant `lh` Architecture & Invariants

Any self-compaction design must respect these existing invariants (as of
`a32e165c`):

1. **No mid-batch edits (`crates/session/src/fold.rs`):** `State::edit`
   requires `self.transcript.pending().is_empty()`. A compaction triggered
   during a tool call batch cannot commit immediately; it must be validated,
   staged on `Calls`, and committed at `Calls::end()` once every call in the
   reply has its result.
2. **Pure vs. mixed batches:**
   - A **pure compact-only reply** should be elided from active context so the
     checkpoint isn't duplicated next to the assistant call that wrote it.
   - A **mixed reply** (compaction + sibling tool calls) must preserve the
     assistant reply and its tool results after the checkpoint and retained
     user message(s).
3. **Provider role validity:**
   - Commit `a32e165c` updated `crates/wire/src/anthropic.rs` to encode
     `Prompt::Checkpoint` as a `user` message (resolving Anthropic's leading
     `user`-role requirement).
   - Keeping the latest real `Role::User` message (and any `Prompt::Note`
     generated by `State::note_in`) remains essential so user intent survives
     and non-Anthropic wires stay valid.
4. **Precedence with interrupts & manual compaction:**
   - `Interrupt::Stop` or `reply.halt.is_some()` discards any staged
     self-compaction.
   - A user-triggered `pending_compact` takes precedence over a staged
     self-compaction.
   - `Interrupt::Steer` commits a valid staged self-compaction before
     delivering the queued steer message.
5. **Crate separation:** `lh-session` is pure and I/O-free; `lh-daemon` owns
   `objects/`, subprocesses, and `meter`.
6. **Profile generality:** Profiles in `lh` may have **zero shells**
   (MCP/agent-only), **multiple shells**, or `InputMode::Stdin` shells (e.g.
   Python, where `read` + `command` cannot be combined).

## Design Options Compared

### Option A — Virtual `store: "/compact"` on `shell`

Reuse `shell`'s `store` parameter with a magic target `"/compact"`; stdout of
an exit-0 non-partial shell call becomes the checkpoint summary.

- **Pros:** Zero new tools in the schema; reuses `store` and `read` (even
  `shell(read: "draft", store: "/compact")` works).
- **Cons (significant LLM-ergonomics & plumbing cost):**
  - **Double-encoding / shell-quoting tax:** The model must embed a markdown
    checkpoint inside JSON inside `cat <<'EOF'\n...\nEOF`. Unquoted heredocs
    expand `$var`/backticks; stray `EOF` lines or non-POSIX shells (`python`
    stdin) break it.
  - **Broken mental model on `store`:** Everywhere else (`shell`, `mcp`,
    `agent`), `store` means "save output under a name for `read`." `"/compact"`
    is a write-only exception that only exists on `shell` and is not readable
    via `read: "/compact"`.
  - **Subprocess + approval + UI noise:** Spawning `/bin/sh` just to print a
    string hits shell approval/policy rules and displays the entire
    `cat <<'EOF'...` block to the user as a shell command.
  - **Profile gaps:** Duplicates schema hints across multiple shells and
    silently does nothing on shell-less profiles.
  - **Extra daemon plumbing:** Requires `Input::Ran.compact`, `read_compact()`
    in `daemon/workers/shell.rs`, exit-code/partial/stderr checks, and
    `Call::store()` special-casing.

### Option B — Freehand-style `read` + `store: "/context"`

Expose active context as a serialized transcript the model edits and writes
back.

- **Why rejected:** High invariant surface (tool-call/result ID pairing,
  provider reasoning/thought state, role alternation, attachments, dropped
  user instructions) for **zero proven accuracy gain** over coarse milestone
  compaction, plus incompatible with `InputMode::Stdin` shells where `read` +
  `command` cannot be combined.

### Option C — Opt-in dedicated `compact` tool (Recommended to explore next)

Offer a single 1-field tool **only when `compaction.self_compact: true`**:

```json
{
  "name": "compact",
  "description": "Replace older context with a concise checkpoint summary at a milestone. Earlier outputs stay in `/` and `/log`.",
  "parameters": {
    "type": "object",
    "properties": {
      "summary": { "type": "string", "description": "Concise checkpoint preserving goal, constraints, decisions, verified facts, and open work." }
    },
    "required": ["summary"],
    "additionalProperties": false
  }
}
```

- **Pros:**
  - **Lowest LLM mental load:** One obvious verb, one plain string, ~25 tokens
    of schema, zero bytes when `self_compact: false`.
  - **Zero quoting/escaping failure modes:** Direct JSON string—no heredocs,
    no `$var` expansion, no shell syntax.
  - **Zero daemon/subprocess plumbing:** Executed purely inside `lh-session`
    (no `Input::Ran.compact`, no `objects/` readback, no shell approval false
    positives, clean UI rendering as a compaction event).
  - **Works on every profile:** POSIX shells, Python/stdin shells, multi-shell
    profiles, and shell-less (MCP/agent-only) profiles alike.
  - **Fewer states & failure modes:** No exit codes, stderr, partial outputs,
    `store` name collisions, or `"stored as /compact"` contradictions.
- **Trade-off:** Adds one tool name (`compact`) when opted in, and requires
  wiring `Tool::Compact` through `lh-core` / `lh-session` / `lh-view`.

| Dimension | Option A (`store: "/compact"`) | Option B (`"/context"`) | Option C (`compact({ summary })`) |
|---|---|---|---|
| LLM mental load | Medium (magic `store` exception + heredoc quoting) | High (transcript schema & invariants) | **Low** (1 verb, 1 string) |
| Schema cost when off | 0 | 0 | **0** |
| Subprocess / approval noise | Yes (spawns shell, shown as command) | Yes | **No** (in-machine) |
| Non-POSIX / shell-less profiles | Broken / no-op | Broken / no-op | **Works everywhere** |
| Code complexity | Medium (core + config + session + daemon/shell) | High (serializer + validator + repair) | **Low** (core + config + session) |

## Prototype Findings (Plan A `store: "/compact"`)

An initial end-to-end prototype of Option A was built against `7bed9f9c`
(preserved locally in git stash `wip: self-compact plan A (store /compact)` for
reference, not merged to `main`). It verified that the `lh-session` batch-end
commit mechanics work cleanly, and post-implementation review surfaced 6 real
issues to avoid in the final design:

1. **Misleading tool output:** `shell.rs` passed `call.store` to
   `output::report`, emitting `stored as "/compact": N bytes, M lines`—implying
   `"/compact"` could be passed to `read`.
2. **Mixed-batch token-floor bug:** `prepare()` subtracted only
   `context[reply_start].tokens` instead of `context[reply_start..]` (omitting
   earlier sibling tool outputs in the same reply) and disagreed with
   `validate_self_compact`'s `prior_tokens`.
3. **Duplicate prior computation + silent error swallow:** `commit_self_compact`
   re-ran `self_compact_prior()` (cloning prior messages and running
   `Policy::kept` twice) with an unreachable `else { return Ok(()); }`. Staging
   `{ summary, prior_kept }` once in validation eliminates both.
4. **Blind rejection trap (`self_compact_min_tokens`):** With `meter` off by
   default, the model cannot see its token count, spends output tokens writing
   a summary, and gets rejected with an internal config key name
   (`self_compact_min_tokens`).
5. **Silent drop on `TEXT_LIMIT`:** Appending `[compaction not applied: ...]`
   quietly dropped the note if tool output was already near `TEXT_LIMIT`.
6. **Multi-shell / zero-shell profiles:** Schema text duplicated per shell and
   did nothing when `shells` was empty.

## Recommended Direction & Open Questions

**Recommended next step:** Implement **Option C (`compact({ summary })`)** as
an opt-in `compaction.self_compact` feature, alongside the standalone prompt
improvements (`CHECKPOINT` referencing `read` of `/` and `/log`, and tighter
compaction `INSTRUCTION`).

Open questions to settle before coding:

1. **Tool vs. `store`:** Confirm Option C (`compact({ summary })`) over a
   polished Option A (`store: "/compact"`).
2. **Minimum token floor:** Drop `self_compact_min_tokens` (relying on strict
   net-shrink `proposed_tokens < prior_tokens` + `SELF_COMPACT_LIMIT = 16 KiB`),
   or keep an optional floor defaulting to `0` so explicit user requests
   ("compact now") always work and models aren't blindsided when `meter` is off?
3. **Optional `summary` parameter:** Should `compact` require `summary` (one
   obvious path, zero extra LLM turn) or allow `compact({})` to trigger
   harness-side summarization on demand?
4. **Retention semantics:** Keep the latest `Role::User` message +
   `keep_user_tokens` + `Prompt::Note` (matching `Policy::kept` with
   `tail_tokens: 0`), elide pure compact-only batches, and preserve sibling
   calls in mixed batches.
5. **Evaluation:** Before considering enabling `self_compact` by default on any
   profile, run matched multi-task sessions (with prompt-cache cost accounting)
   comparing threshold auto-compaction vs. `self_compact: true` (with and
   without `meter`).
