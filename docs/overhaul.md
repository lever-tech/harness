# Overhaul backlog

Living list for the overhaul. The coordinator owns it: every item keeps its status, new findings are
appended, decisions are recorded with their reason. It must survive compaction, so it is the source
of truth, not the conversation.

- Worktree: `/Users/alex/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`, branch `wt/overhaul-AGt0lS`, base `85c2469`.
- Status: `todo` · `research` · `design` · `doing` · `review` · `done` · `dropped (reason)`.
- North star: do more with less. Function defines shape; no data or feature is sacrificed to
  minimalism, it is integrated cleanly. Power users first (neovim-like), without hurting newcomers.
- Greenfield: no backward compatibility, no converters, no legacy.

## A. Durability and errors

| id | status | item |
|----|--------|------|
| A1 | doing | `IoError: Too many open files (os error 24)`: find every fd source (session logs, sockets, locks, children, MCP), bound it, test the bound. |
| A2 | doing | `ProviderError` and OpenAI/Anthropic sessions breaking because the harness dropped something it must not drop (reasoning items, signatures, tool pairs, cache anchors). Audit what each wire must round-trip. |
| A3 | doing | Error policy, written down and enforced: which classes retry, which fail fast, none hidden. Every error is visible in the UI and durable in the log for later analysis. |
| A4 | doing | Long-running tasks must not stop silently: survive provider hiccups, restarts, sleep/wake, runtime crash; resume is exact. |
| A5 | done | Mine the real state dir (`~/.local/state/lh`) for the actual failure population before fixing by guess. Stale `runtime-*.lock` files there are a first lead. |
| A6 | design | Interaction journal: record how the user works with the harness (actions, commands, switches, latencies, errors), non-intrusively and locally, as a gold mine for analysis and automated improvement. |

## B. History, compaction, rewind

| id | status | item |
|----|--------|------|
| B1 | doing | After automatic compaction, earlier messages disappear from history. Nothing may ever disappear: the log is append-only truth, everything stays readable and easy to analyze from source. |
| B2 | doing | Rewind to any point, including before a compaction. |
| B3 | doing | Compaction is collapsible in the history. |
| B4 | doing | Compaction itself is unsound (drift, breakage right after it; pi does better on long tasks). Extensive research: how pi, Codex, opencode, Claude Code and others do it; keeping the last N messages verbatim; provider-side/proprietary compaction (Codex via API); what to summarize, when to trigger, how to verify. Then redesign. |
| B5 | doing | Log lines such as `resumed after compaction` are noise. Decide whether operational logs belong in history at all; default: no. |

## C. Status, timers, spinners

| id | status | item |
|----|--------|------|
| C1 | doing | Spinners and time break after an agent's state-machine change. |
| C2 | doing | `≥` (or similar) before the price with no explanation. Either the price is exact, or the uncertainty is expressed in a way that explains itself. |
| C3 | doing | Timers are incoherent: sometimes tool time only, sometimes whole elapsed, resets differ by case, no thinking time when the provider sends no thinking blocks. One time model, defined once. |
| C4 | doing | Show the date-time a turn ended, for retrospective analysis of long sessions. |
| C5 | doing | Spinner/status should say what the model is really doing: waiting vs working, requested, generating, thinking, running a tool, retrying, compacting. |
| C6 | doing | Agents show only `working`; they must show the exact phase (same vocabulary as C5). |

## D. History rendering

| id | status | item |
|----|--------|------|
| D1 | doing | Tool list collapses by clicking the branch glyphs on the left. |
| D2 | doing | Tool list: no `$` signs; one blank line between items. |
| D3 | doing | Unfolding at the very bottom keeps the view pinned to the bottom so the opened items are visible at once. |
| D4 | doing | Mouse wheel over the input scrolls the input, not the history. |
| D5 | doing | Agents are pinned above the input today. They belong in the history, at its bottom; near the input (border or status bar) show how many agents run. |

## E. Sessions and multitasking

| id | status | item |
|----|--------|------|
| E1 | doing | `sessions` menu: noisy, wrong priorities, wrong order (running sub-agents must be on top). Share the tree fold/unfold visuals and logic with the tool list. |
| E2 | doing | Menus should take the full screen: one committed action, then gone. |
| E3 | doing | Session ids: show 6 characters (git-style short prefix of a longer id) with clean disambiguation on collision. |
| E4 | doing | The badge in the input border: current session and its parent, an ellipsis for older ancestors; clicking a parent goes there. |
| E5 | design | Multitasking, as one coherent model: fast switching between the sessions in use; never lost about what happens where; approval requests from unfocused sessions; `done` marks that survive quick cycling; coexistence with tmux; one terminal window. Possible shapes: vertical sidebar, tabs. Aim: no need for conductor.build / herdr.dev. Study Rex and Ghostty for quality. One way to do each thing. |

## F. Commands and keyboard

| id | status | item |
|----|--------|------|
| F1 | design | Everything keyboard-driven; the frequent actions a few keystrokes away (neovim as north star). |
| F2 | doing | Ctrl+P opens the command palette independently of the draft. Command arguments are entered in the menu, not the composer. |
| F3 | doing | Remove perpetual tips (`press enter again to send the queue`). Add an AGENTS.md section forbidding the category: UI that keeps teaching, for a lifetime, what a user learns in the first few uses. |

## G. Clients

| id | status | item |
|----|--------|------|
| G1 | doing | Web UI becomes a tier-1 client, coherent with the TUI, at least as capable, still simple. |
| G2 | doing | Ship a Tauri shell (desktop and mobile) around the same web client. In scope. |

## H. Code and DX

| id | status | item |
|----|--------|------|
| H1 | todo | Structurally unsound, duplicated and legacy code; rework freely. First leads by size: `serve/src/lib.rs` 8490, `runtime/src/owner.rs` 7282, `front/src/state.rs` 6995, `tui/src/lib.rs` 4295, `tui/src/state.rs` 3670. |
| H2 | todo | Readable code: spacing, no dense one-liners (children tend to write them; review for it). |
| H3 | todo | DX of the project itself: build, gate, test times, docs. |

## I. The agent's productivity (added by the user, turn 4)

| id | status | item |
|----|--------|------|
| I1 | research | The model-facing surface: tools, result format, limits, error texts, prompts. Find where it loses tokens, round trips, failures; fix by measurement. |
| I2 | research | Code mode and programmatic tool calling versus `store`/`load` programs: what the gap is and the smallest mechanism that closes it. |
| I3 | research | Skills, instructions, MCP: advertisement, loading, context cost. |
| I4 | research | Sub-agents: delegation contract, result formats, fan-out limits, attention. |
| I5 | research | Long-run durability drivers: stall and loop detection, continue-until-done, budgets, unattended approvals. |
| I6 | todo | An evaluation harness: recorded and scripted tasks, offline where possible, small live runs on GPT-6 Luna; defaults come from it (`docs/overhaul/experiments.md`). |
| I7 | todo | Cache economics: breakpoints, warming, what breaks the cache. |

## K. The new spine (added by the user, turn 6; see `docs/overhaul/rewrite.md`)

Worktree `overhaul-spine`, branch `wt/overhaul-spine`, rebased on integration. The old spine stays
the daily driver until cutover (K6).

| id | status | item |
|----|--------|------|
| K0 | done | Evaluation: measurements, diagnosis, options, gate. Verdict: new spine, same leaves, gated by the foundation itself. |
| K1 | done (coordinator) | `lh-session`: records with stable sources, the fold (context, queue, turn, open calls, rewind across edits), the machine (prompt, reply, retry inside an elapsed budget, policy rules and programs, approval, shell batch, stop in every stage, steering queue, recovery of a cut log), status from the ledger. 23 tests, no thread or clock. |
| K2 | doing (coordinator, then runtime) | `lh-daemon`: done by the coordinator: `log` (one writer by lock, torn last line cut, records read by number) and `actor` (mailbox, machine, sync before anything is shown or acted on, subscribers that are dropped when slow, live reply and question handed to a view that joins); 11 tests over a real file. Open: the registry of live sessions (coordinator), workers for request, shell, consult over the host leaves and `lh run` on the new spine (runtime). |
| K3a | doing (compaction) | The other tools in the batch: `mcp` and `agent` checks, rules and records; agent calls as ordinary calls the daemon runs. Machine side only. |
| K3b | done (compaction) | Compaction as a stage of the machine, with the H3 policy unchanged: request purpose, trigger at a step, manual `Compact` addressed to its sender, one deterministic reduction, never a request known not to fit. |
| K3c | todo | Credential renewal, media, warming, send-now, force stop. |
| K4 | doing (coordinator, then web) | Done by the coordinator in `lh-session`: `history` (one tree of turns, work, calls, edits, rewinds with stable ids; a window shows whole turns), `protocol` (`Event`, `Glance` shared with the fold, `Stream`, `Mirror` with paging and resubscription). Open: serialized transports (socket, HTTP) and the client-to-owner messages. |
| K5 | doing (coordinator, then front) | Done by the coordinator: `lh-view::outline`, the one tree widget as a value (plain, leaf, group; folds, cursor and place by key; glyph column folds, the rest of a row is its block; follows the end until the person looks back). Open: the session page over `Mirror`, the menu surface, composer, key model (coordinator lays each), then renderers and widgets (front, web). |
| K6 | todo | Cutover: delete the old spine, port the binary tests that still say something. |

Gate so far (`rewrite.md`): 1. six of ten scenario shapes run in process (prompt, retry, ask and
deny, no approver, cancel mid-stream, queued input); the other four need K3. 2. shown by
`a_stop_ends_the_turn_from_every_stage`. 3. K1 is about 1,700 production lines, largest file 550.
4. shown by `a_log_cut_anywhere_recovers_to_a_context_a_request_can_send`.

## Found along the way

| id | status | item |
|----|--------|------|
| X1 | todo | ~20 `runtime-*.lock` files and a socket linger in `~/.local/state/lh`; check lifecycle and cleanup. |
| X3 | todo | Both spines say log version 20 now (`host::session::VERSION` after S4, `lh_session::record::VERSION`). Different file names keep them apart; bump the new one to 21 at the next spine merge. |
| X4 | todo | One readiness timeout under load in `a_view_seeded_with_a_snapshot_head_draws_what_a_terminal_replay_does` (`runtime/src/transport.rs:235`), seen once in the bench worktree's gate while four builds ran. Old-spine code; not chased. |
| X5 | todo | Suite 1 of the bench found a real failure: after a truncated output, two bare `load` calls showed the same truncation again. Experiment E2 tests the notice wording; consider `load` taking a range or pattern. |
| X2 | todo | `docs/state-machines.md` is a finished plan kept as a doc; decide whether it stays once implemented (`b3bc77c`). |

## Decisions

- D-01 Commits: on `wt/overhaul-AGt0lS` after each coherent slice, never on `main`. The user reviews; one merge when the whole overhaul is accepted.
- D-02 Other worktrees are mostly stale: read-only input at most, never edited.
- D-03 `~/.local/state/lh` is not private: mine it for failures and for improvement opportunities.
- D-04 Live provider runs are allowed for smoke checks. Budget 100 USD (ask before exceeding). Model: GPT-6 Luna only. Ledger below.
- D-05 Keyboard model: explore all options; choose what is objectively best for experts and intuitive for newcomers.
- D-06 Tauri is in scope (G2).
- D-08 The spine is rewritten, the leaves are kept (option C of `rewrite.md`). The foundation is the experiment; its gate can still send the work back to repair in place.
- D-09 Foundations are written by the coordinator: anything that lays a base or starts a piece from scratch. Children extend a pattern that already exists and is tested.
- D-10 The old spine receives no new spine-shaped slices (S7, F3, F4 as specified against `front::state`). Their behaviour is specified in `design.md` and is built once, on the new one. Leaf work and finished slices are merged as before.
- D-07 Order: evidence and research, then foundations (history, errors, phase and time model), TUI, multitasking, web and Tauri. Rework happens inside each step.

## Live-run ledger

| date | who | purpose | model | cost |
|------|-----|---------|-------|------|
| 2026-11-12 | evidence | suite 1 baseline, 14 tasks, 69 attempts (13/14 artifacts correct) | gpt-6-luna | $0.0135 est. |
| 2026-11-12 | evidence | round 1 experiments E1-E4 (cap $10), in progress | gpt-6-luna | open |

## Agent roster

All `sol-child`. Reports live in `docs/overhaul/<name>.md`.

| name | owns | worktree / branch | assignment |
|------|------|-------------------|------------|
| compaction | the session machine: history fold, compaction policy, then `lh-session` stages | `overhaul-history` / `wt/spine-compaction` (from `wt/overhaul-spine`) | H1-H4 merged; K3b, K3b.1 merged into the spine; K3a running |
| runtime | host leaves and the old runtime: diagnostics, wires, retry (A1-A4, C*) | `overhaul-runtime` / `wt/overhaul-runtime` | S1-S4 merged (`602e814`); next: K2 workers on the new spine |
| front | front, tui (C, D, E, F) | `overhaul-front` / `wt/overhaul-front` | F1, F2, F5 done, rebasing for merge; F3/F4 not started (D-10); next: renderers and widgets on `lh-view` |
| web | serve, wasm, web, Tauri (G) | `overhaul-web` / `wt/overhaul-web` | W1-W4 merged (`e9a5020`); next: transports and DOM renderer on the new spine |
| evidence | the bench and its experiments (I) | `overhaul-bench` / `wt/overhaul-bench` | suite 1 baseline done; round 1 (E1-E4) running |
| ux | external research | integration, report only | `agent-research.md` done; idle |

Slice definitions are in each child's conversation and summarized in `docs/overhaul/design.md`; the protocol is `docs/overhaul/protocol.md`. The coordinator merges child branches into `wt/overhaul-AGt0lS`.
## Findings from phase 1 (see the reports for evidence)

| id | status | item |
|----|--------|------|
| X3 | doing (front F1) | Busy child with idle parent: timer and spinner freeze (repaint tied to the parent's clock). |
| X4 | doing (runtime S1) | An unavailable agent is shown as not running. |
| X5 | doing (front F3) | Palette Enter/Tab overwrites or pollutes a non-empty draft. |
| X6 | doing (front F3) | Hit geometry is re-derived from text: wrong badge target with wide characters; selected menu row can be clipped while Enter still picks it. |
| X7 | doing (front F2) | Every tool group header claims to be a finished shell call. |
| X8 | doing (front F3) | Session discovery truncates by mtime before ranking: an old running root can vanish from the menu. |
| X9 | doing (runtime S3) | Responses: terminal output ignored at finalization; late encrypted reasoning can be lost. |
| X10 | doing (runtime S4) | Retry gives up after ~7.5 s or any Retry-After above 8 s: cannot ride out an outage. |
| X11 | doing (runtime S2) | Provider explanations and warnings are ephemeral: 143 `ProviderError` attempts on disk carry no cause. |
| X12 | doing (runtime S6) | Tool artifacts are not synced before the durable result that references them. |
| X13 | doing (runtime S5) | 27 MCP server failures, 23 stderr logs, all empty. |
| X14 | doing (history H3) | Compaction trigger uses the previous response's usage only; a failed compaction continues with an oversized request; `/compact TEXT` appends the focus text to the configured compaction prompt. |
| X15 | todo | All 620 sessions on disk are log versions 9-16 and do not open (version 17, no converters). Greenfield says accept; a read-only viewer for old logs is out of scope unless asked. |
| X16 | todo | Session lookup accepts an exact id or a unique prefix with the same number of `/` parts, not a profile name. |
| X17 | todo | Disk growth: stored outputs and live sidecars have no retention policy or visibility. |
