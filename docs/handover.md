# Handover (2026-11-14)

The rewrite of `lh` is on `main`. This file is for whoever goes on with it,
person or agent. Read it, then `decisions.md` (the owner's words), then
`backlog.md` (what is open, in order).

## Where everything is

| What | Where |
|---|---|
| The manual for a user | `lh --man`, `lh config help`; in the code `crates/config/src/manual.rs`, `schema.rs`, `config.md` |
| The repository's rules | `AGENTS.md` |
| The call and value contract | `docs/contract.md` |
| The owner's words by topic, and standing decisions | `docs/decisions.md` |
| What is open, in the order to do it | `docs/backlog.md` |
| Findings, reasons and what was rejected, a file an area | `docs/research/` |
| Scripts: fake provider, terminal screenshots, model trials, cache probe | `docs/kit/` (they name `/tmp` paths of the overhaul: adjust) |

The raw reports and the item-by-item history these files were made from
were deleted at the owner's word once distilled: what is here is the record.

`docs/research/`: `architecture` (why the concepts are these), `prior-art`
(what other systems teach), `config`, `dependencies` (what is bought and
what is own code), `context` (compaction, stored outputs), `runtime`
(durability, the daemon, caches, platform traps), `terminal`, `remote`
(`lh serve`, the page, the app: the plan), `usage` (what the owner's real
sessions show), `model-facing` (every trial behind a text a model reads,
and how to run one), `lessons` (what the code does not say), `scripting`
(the interface a script should have: a vision).

## The owner, in short

His words are in `decisions.md`; these are the patterns that matter.

- North star: **do more with less**. A minimal set of generic concepts,
  UNIX and Plan 9 in spirit, power users first without hurting newcomers.
- He **rejects**: heuristics, inheritance between sessions, short forms for
  what is typed once, a harness concept where a user-space convention will
  do, owning parsers of messy standards, hidden state, configuration written
  by the tool, anything to install separately, heavy runtimes (JS, tokio),
  many packages, opinionated default prompts.
- He decides goal, principles and bets; the agent decides the rest and
  writes the reason down. Ask only when something big blocks, in batches.
- He tests the product by hand and reads commits, not code reviews. Commit
  messages are one long sentence saying what is now true.
- Agents that are given code to write produce dense, unspaced code: he
  asked that the lead writes the code and uses helpers for read-only
  audits, live provider runs and distilling. Tell a helper up front that
  live runs are authorized and where its scratch directory is, and give it
  a task that cannot be answered without the behaviour under test. A helper
  continued from a long earlier conversation costs far more than a new one.

## How to work in the code

- Gate (only when a slice is believed done; judge by the exit status):
  `nix develop -c mk check > gate.log 2>&1; echo "exit $?"`, then
  `grep -a -E 'FAILED|^test result: F|^error' gate.log`. Run
  `nix develop -c cargo fmt --all` and
  `nix develop -c cargo clippy --offline --locked --workspace --all-targets -- -D warnings`
  first. The gate stops at its first failing step; each step has a time
  budget a loaded machine can miss. `panicked` lines of passing tests are
  expected. `nix flake check` is the same in the sandbox.
- A client of `lh run` reattaches after its connection to the owner drops,
  instead of failing where it stood.
- One test: `nix develop -c cargo test --offline --locked -p CRATE --test NAME -- FILTER`.
- The version a build carries is the source it came from:
  `crates/host/build.rs` stamps `v0.1.0` at the tag and
  `v<tag or 0.0.0>+<commits past it>.<short sha>` otherwise, `.dirty` over
  uncommitted changes; `lh --version` adds the commit's date and the banner
  keeps the short form. Nix passes `LH_GIT_DESCRIBE`/`LH_GIT_REV`/
  `LH_GIT_DATE`/`LH_GIT_DIRTY` in place of the `.git` it strips, and sees no
  tags: a clean tree builds as `v<Cargo version>+<revCount>.<shortRev>`, a
  dirty one has no count to give. The exact `v0.1.0` comes from a `cargo build`
  at the tag, or from `LH_RELEASE=1` where the Cargo version is the release's.
- A killed run leaves processes: `pkill -9 -f 'target/debug'` in the
  worktree's terms, and remove `/private/tmp/lh-t-*`. Find processes with
  `ps -axo pid,command | awk`, never `pgrep -f`.
- Edit by exact-match replace with a count check (`docs/kit/ed.py`:
  `rep(path, [(old, new[, n])])`). `sed -i ''` fails here (GNU sed).
  `git grep` options go before the pattern, `\b` does not work (use `-w`),
  and a path is `crates`, not `'crates/*/src'`.
- Style: a blank line between steps, small named functions, files under 800
  lines, comments that say why in plain words (read a few files first and
  match them), crates deny `unreachable_pub`.
- A change of the log's format bumps `session::record::VERSION` (now 32); of
  the protocol, `protocol::VERSION` (now 35: a draft set written from a
  revision, the draft changed, the draft a save was not written from, a
  recall that says what nobody sent, the runtime's subscription limits, and
  a glance's reading of what the last measured request found of the provider
  cache), and new pinned messages go at the END
  of `downs`/`ups` in `crates/session/tests/integration/protocol.rs`.
- A page keeps no draft of a session: the owner holds one per session, beside
  its log, and a save is written from the revision it was written from — the
  owner answers a save from another draft with the draft it holds, and the
  client joins the two rather than replace one. The only draft in storage is
  the one with no session yet, under `lh.new-draft.v1:<path>`; it was
  `lh.drafts.v1`, which held every session's. A prompt a rewind gives back
  fills an empty draft only and is in recall otherwise (recall reads the
  journal every sent prompt is written to); text that was never sent, withdrawn
  or refused, follows what is written below a blank line.
- A text a model reads changes only after a measured trial on real models:
  `research/model-facing.md`. Such texts are pinned in
  `crates/core/src/conversation/tests_0.rs`, `crates/lh/tests/binary/agent.rs`
  and `agent/wires.rs`.
- Seeing the terminal: `docs/kit/shot/run.sh` drives the debug binary in a
  pty against a fake provider and renders PNGs through headless Chrome.

## What `lh stats` writes

- `lh stats` reads the session logs under the state directory and answers in three forms: the
  text page (wrapped to the terminal's width, or 80 columns in a pipe), `--json` (the whole
  `StatsReport`), and `--jsonl` (one line an attempt, as it is read).
- A price is in one of four classes and never in two: `reported` (the provider gave a non-zero
  price), `included` (the provider gave an exact zero), `estimated` (nobody priced it and local
  rates did), `unknown` (nobody did, and no rate could). The money is written in its classes,
  `$X · est. $Y · N unknown`: an estimate is never added to a reported figure, and no total is
  ever a bound, so `≥` is gone from every surface.
- A provider or a model may say `billing: metered | plan` (`config.md`, rule 13). A plan is not
  billed per token: its rows show `plan` where the money would be, it is left out of every
  dollar total and every saving, and the summary says what it spent in tokens. `lh stats` reads
  billing from the current file, a model by the endpoint it was served at and its id, so one id
  served by two endpoints bills as each says; a model written in place in a profile counts as
  the daemon counts it. An endpoint the file no longer names is read as metered and counted
  apart, and the report says how many attempts that was.
- A cache saving is booked in the class of the attempt it was made on: what a provider priced is
  `~$X saved`, and what only a local rate priced is `est. ~$Y saved`, never added to it.
- Known residual: the daemon reads a session's billing once, when the session opens, so a
  session that is plan and becomes metered (or the reverse) mid-log has the rest of its attempts
  counted under the billing it opened with. `lh stats` reads the file as it is now and has no
  such hold. Closing it means carrying the billing in the record, which is a `VERSION` change.
- `--jsonl` renamed a field, and changed what one holds: `priced: bool` is now `price` with one
  of `"reported" | "included" | "estimated" | "unknown"`, and `wire` is the wire's own name
  (`"chat_completions"`, `"openai_responses"`, `"anthropic_messages"`,
  `"gemini_interactions"`), not its label. A row also carries `request` (the request group a
  retry shares with the attempt that began it) and `billing` (`"metered" | "plan"`, absent when
  the configuration does not name the endpoint).
- The report renamed fields too: `sessions_scanned` is `logs_scanned` and a bucket's `sessions`
  is `logs`; `priced`/`estimated`/`unpriced` are the four class counts plus `plan_attempts`,
  `plan_tokens` and `unmapped`; and the money is `cost` (exact, absent where nothing was priced)
  beside `estimated_cost`, never folded into it.
- The daemon reads the same classes for a live session: a plan's border shows no dollar at all,
  and the meter has two placeholders — `{cost}` is the money as every surface writes it, an
  estimate named as one and empty on a plan, and `{cost_usd}` is the exact spend as a bare
  number with four decimals, empty where nothing was priced, so `${cost_usd}` prints one `$`.

## The state at the merge

- Done: the terminal daily driver (one daemon that owns the sessions, every
  way in a client of it; configuration by include; named shells, or none;
  MCP local and remote in own code; agents as sessions beneath a session;
  compaction with stored outputs; fork; delete; `--host` and `lh pipe`), and the
  foundation of the web client (`lh serve` and the page).
- Never tested: the page on a real device or through any tunnel; a lid
  close during a turn; official MCP conformance.
- The native page has a first working slice: create and switch sessions,
  read and send, stop and answer approvals. `mk build-web` bundles it into
  `lh serve` without restoring the grid. Parity and real-phone qualification
  are open. See `research/web-client-plan.md` for the acceptance checks and
  `research/remote.md` for the earlier Tauri prototype.
- Sessions of the lh before the rewrite stay in `~/.local/state/lh`;
  nothing reads them. Its configuration format is not read either.
- Provider spend of the overhaul: about $250 of a $100 budget the owner
  said "can be spent more if needed": ask before a costly live run.

## Subscription usage on the border (branch `wt/usage-*`)

A plan's rate windows are shown where the session border already says what it
spent: `5h 37% · 7d 12%`, after every count the border says of the session
(`─ root · $1.50 · 124k/1M · 5h 37% · 7d 12% ─── claude · max ─`), and in the
web page's toolbar after its counts. The reading is the first thing the border
gives up: at forty-eight to sixty columns the row with a reading is the row
without one, pinned at four widths. A window at four fifths is said in `ask`,
at nineteen twentieths in `fault`; below that in `muted`.

- The mechanism is declared, never inferred: `limits` under a provider, with
  `headers` (label, `used` header, `scale: percent|fraction`, optional
  `reset: {header, form: epoch|rfc3339|seconds_after}`) and/or a `command`
  printing `{"windows": [{"label", "used", "reset_ms"}]}` on stdout, bounded
  by `timeout_s` (5), `max_bytes` (16384) and `interval_s` (60, refused
  below `timeout_s` so two runs cannot overlap). Nothing in
  lh names a provider's headers: the manual's examples are a file a person
  copies, not a table lh carries.
- Parsing is `lh_core::limits` (pure, no I/O): `Spec::read` asks a header
  getter for the declared names only, so nothing else of a response is
  looked at; `decode` is the command's JSON. Expiry, the line's words and the
  voice live there too, so the two borders and the meter cannot disagree.
- Capture: `workers/request.rs` reads the declared headers off the response
  head and mails `Mail::Limits { endpoint, reading }` to the session actor,
  which keeps the latest reading for the provider the frame names and drops
  it the moment the session runs elsewhere. The reading rides the protocol's
  `Runtime` (the `VERSION` 34 bump; the record format is unchanged) and
  reaches both clients without a record and without a file.
- A window that names no reset stands an hour from the reading that said it
  (`lh_core::limits::AGE_MS`), and the actor keeps the frame due at that
  instant only while such a window stands; an unchanged reading publishes
  nothing.
- The command is `workers/limits.rs`: a thread of its own per interval, so no
  turn waits for it; `Runs` marks the run as it begins. Its stderr is
  captured, bounded (4 KiB), and goes nowhere yet: there is no daemon
  diagnostic channel, and `lh config check` runs no command by rule 12 of
  `docs/config.md`.
- Nothing is shown where nothing is known, and the tests pin it: the
  terminal's border with no reading is byte-identical to what it was (five
  widths in `crates/view/tests/integration/app/border.rs`), and the web's
  state carries no `limits` key and the same `meta` line
  (`crates/web/src/tests.rs`). A page with nothing arriving still drops a
  spent window and turns a countdown that ran out: `State.due` carries the
  earlier of the next reset and the cache part's own turn, on the page's own
  clock, and `web.mjs` looks again there, in six-hour bounds.
- Header names, checked offline and no further: the Codex client's strings
  (`codex-0.163.0`, `codex-0.172.0`) hold `-primary-used-percent`,
  `-secondary-used-percent`, `-primary-window-minutes`,
  `-secondary-window-minutes`, `-primary-reset-at`, `-secondary-reset-at`,
  and the `x-codex-` prefix it builds them with; the unit (`percent`) and the
  reset's form (`epoch`) are unverified against a live response. Claude's
  `anthropic-ratelimit-unified-*` is documented as unverified. OpenCode Go
  has no per-request data: only `command` can serve it.
- A profile's `meter` template has `{limits}`: the same words the borders
  say, or empty (`crates/daemon/src/workers/meter.rs`), and the JSON its
  `command` reads on stdin carries them too. An empty placeholder takes one
  ` · ` or ` | ` beside it with it, so `ctx 50% · {limits}` never ends in a
  separator; placeholders that stand together are one hole and spend one
  separator between them, not one each; two of the same mark hugging a hole
  are one; and what a template wrote before its first word stands. This is a deliberate change to the meter: an empty
  `{cost}` or `{cost_usd}` — a plan has no dollars, and a meter that runs
  before a response is priced — now spends a separator of its own too, where
  before it left `ctx 50% · ` behind. The manual's `meter` line lists the
  placeholders and the rule.
- Not done, on purpose: a reading is not kept across a restart of the daemon.
  A session says its plan again from its first request, and a reading that
  outlived its provider is worse than none.
