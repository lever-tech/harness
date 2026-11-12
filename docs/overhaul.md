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
| A1 | todo | `IoError: Too many open files (os error 24)`: find every fd source (session logs, sockets, locks, children, MCP), bound it, test the bound. |
| A2 | todo | `ProviderError` and OpenAI/Anthropic sessions breaking because the harness dropped something it must not drop (reasoning items, signatures, tool pairs, cache anchors). Audit what each wire must round-trip. |
| A3 | todo | Error policy, written down and enforced: which classes retry, which fail fast, none hidden. Every error is visible in the UI and durable in the log for later analysis. |
| A4 | todo | Long-running tasks must not stop silently: survive provider hiccups, restarts, sleep/wake, runtime crash; resume is exact. |
| A5 | todo | Mine the real state dir (`~/.local/state/lh`) for the actual failure population before fixing by guess. Stale `runtime-*.lock` files there are a first lead. |
| A6 | design | Interaction journal: record how the user works with the harness (actions, commands, switches, latencies, errors), non-intrusively and locally, as a gold mine for analysis and automated improvement. |

## B. History, compaction, rewind

| id | status | item |
|----|--------|------|
| B1 | todo | After automatic compaction, earlier messages disappear from history. Nothing may ever disappear: the log is append-only truth, everything stays readable and easy to analyze from source. |
| B2 | todo | Rewind to any point, including before a compaction. |
| B3 | todo | Compaction is collapsible in the history. |
| B4 | research | Compaction itself is unsound (drift, breakage right after it; pi does better on long tasks). Extensive research: how pi, Codex, opencode, Claude Code and others do it; keeping the last N messages verbatim; provider-side/proprietary compaction (Codex via API); what to summarize, when to trigger, how to verify. Then redesign. |
| B5 | todo | Log lines such as `resumed after compaction` are noise. Decide whether operational logs belong in history at all; default: no. |

## C. Status, timers, spinners

| id | status | item |
|----|--------|------|
| C1 | todo | Spinners and time break after an agent's state-machine change. |
| C2 | todo | `≥` (or similar) before the price with no explanation. Either the price is exact, or the uncertainty is expressed in a way that explains itself. |
| C3 | todo | Timers are incoherent: sometimes tool time only, sometimes whole elapsed, resets differ by case, no thinking time when the provider sends no thinking blocks. One time model, defined once. |
| C4 | todo | Show the date-time a turn ended, for retrospective analysis of long sessions. |
| C5 | design | Spinner/status should say what the model is really doing: waiting vs working, requested, generating, thinking, running a tool, retrying, compacting. |
| C6 | todo | Agents show only `working`; they must show the exact phase (same vocabulary as C5). |

## D. History rendering

| id | status | item |
|----|--------|------|
| D1 | todo | Tool list collapses by clicking the branch glyphs on the left. |
| D2 | todo | Tool list: no `$` signs; one blank line between items. |
| D3 | todo | Unfolding at the very bottom keeps the view pinned to the bottom so the opened items are visible at once. |
| D4 | todo | Mouse wheel over the input scrolls the input, not the history. |
| D5 | design | Agents are pinned above the input today. They belong in the history, at its bottom; near the input (border or status bar) show how many agents run. |

## E. Sessions and multitasking

| id | status | item |
|----|--------|------|
| E1 | design | `sessions` menu: noisy, wrong priorities, wrong order (running sub-agents must be on top). Share the tree fold/unfold visuals and logic with the tool list. |
| E2 | design | Menus should take the full screen: one committed action, then gone. |
| E3 | design | Session ids: show 6 characters (git-style short prefix of a longer id) with clean disambiguation on collision. |
| E4 | design | The badge in the input border: current session and its parent, an ellipsis for older ancestors; clicking a parent goes there. |
| E5 | design | Multitasking, as one coherent model: fast switching between the sessions in use; never lost about what happens where; approval requests from unfocused sessions; `done` marks that survive quick cycling; coexistence with tmux; one terminal window. Possible shapes: vertical sidebar, tabs. Aim: no need for conductor.build / herdr.dev. Study Rex and Ghostty for quality. One way to do each thing. |

## F. Commands and keyboard

| id | status | item |
|----|--------|------|
| F1 | design | Everything keyboard-driven; the frequent actions a few keystrokes away (neovim as north star). |
| F2 | todo | Ctrl+P shares the slash menu, so with text in the input no command argument can be typed. Separate the palette from the composer. |
| F3 | todo | Remove perpetual tips (`press enter again to send the queue`). Add an AGENTS.md section forbidding the category: UI that keeps teaching, for a lifetime, what a user learns in the first few uses. |

## G. Clients

| id | status | item |
|----|--------|------|
| G1 | design | Web UI becomes a tier-1 client, coherent with the TUI, at least as capable, still simple. |
| G2 | design | Ship a Tauri shell (desktop and mobile) around the same web client. In scope. |

## H. Code and DX

| id | status | item |
|----|--------|------|
| H1 | todo | Structurally unsound, duplicated and legacy code; rework freely. First leads by size: `serve/src/lib.rs` 8490, `runtime/src/owner.rs` 7282, `front/src/state.rs` 6995, `tui/src/lib.rs` 4295, `tui/src/state.rs` 3670. |
| H2 | todo | Readable code: spacing, no dense one-liners (children tend to write them; review for it). |
| H3 | todo | DX of the project itself: build, gate, test times, docs. |

## Found along the way

| id | status | item |
|----|--------|------|
| X1 | todo | ~20 `runtime-*.lock` files and a socket linger in `~/.local/state/lh`; check lifecycle and cleanup. |
| X2 | todo | `docs/state-machines.md` is a finished plan kept as a doc; decide whether it stays once implemented (`b3bc77c`). |

## Decisions

- D-01 Commits: on `wt/overhaul-AGt0lS` after each coherent slice, never on `main`. The user reviews; one merge when the whole overhaul is accepted.
- D-02 Other worktrees are mostly stale: read-only input at most, never edited.
- D-03 `~/.local/state/lh` is not private: mine it for failures and for improvement opportunities.
- D-04 Live provider runs are allowed for smoke checks. Budget 100 USD (ask before exceeding). Model: GPT-6 Luna only. Ledger below.
- D-05 Keyboard model: explore all options; choose what is objectively best for experts and intuitive for newcomers.
- D-06 Tauri is in scope (G2).
- D-07 Order: evidence and research, then foundations (history, errors, phase and time model), TUI, multitasking, web and Tauri. Rework happens inside each step.

## Live-run ledger

| date | who | purpose | model | cost |
|------|-----|---------|-------|------|

## Agent roster

All `sol-child`. Reports live in `docs/overhaul/<name>.md`.

| name | owns | state |
|------|------|-------|
| evidence | mining `~/.local/state/lh`: failure population, usage, A1 A2 A5 A6 X1 | phase 1 report |
| runtime | core, engine, host, runtime: error policy, fds, wire round-trip, resume (A1-A4) | phase 1 report |
| compaction | history log, compaction, rewind (B1-B5) and the external compaction study | phase 1 report |
| front | front and tui: C, D, E1-E4, F; keymap, tips and notice inventories | phase 1 report |
| web | serve, wasm, web, Tauri (G1 G2) | phase 1 report |
| ux | external product research: multitasking, keyboard models, menus, status, journaling | phase 1 report |
