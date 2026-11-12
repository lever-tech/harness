# Front / TUI overhaul audit

Read-only research in `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`, branch `wt/overhaul-AGt0lS`. Only this report is changed. No builds, tests, commits, or provider calls. Read `AGENTS.md` and skimmed `docs/state-machines.md` before investigating. No `crates/serve` or `web/` audit.

## Evidence and scope

**F** means source-established behavior, not a reproduced user incident. **H** means a hypothesis needing a regression test or observation. **Proposal** means a design recommendation, not existing behavior. Paths and line numbers refer to this checkout. Tables enumerate static actions/text plus parameterized dynamic families: arbitrary provider/runtime error and notice payloads are not a finite string inventory (`crates/core/src/event.rs:34-51`, `crates/front/src/state.rs:3176-3183`). References within a table row support that row; recommendations inherit the cited problem context.

Boundary reads outside front/TUI/WASM were restricted to the protocol, ID generation/lookup, session-choice construction, descendant status adapter, and attempt timing/accounting necessary to explain client behavior. This is not a runtime implementation audit. In particular, the older plan is not evidence of today's defects: incomplete failed-attempt accounting is already implemented in `crates/core/src/wire.rs:2254-2270`, despite the plan describing its earlier absence (`docs/state-machines.md:135-173`).

## A. Architecture map

### Ownership, state, and commands

`front` is the I/O-free portable frontend. Its public modules cover environment/settings, input, line/row semantics, Markdown, prompt editing, choices, grid, replay, router, reducer, state, and document/UI projection; it reexports `View`, `Core`, `Local`, `Msg`, `Cmd`, `Reply`, `Act`, `Doc`, `Ui`, `Packet`, and rendering primitives (`crates/front/src/lib.rs:1-41`). `Env` supplies metadata, window budget, and UI settings, rather than a host path or clock (`crates/front/src/env.rs:1-68`).

The large state file is not just a state-machine enum:

* `Core` owns session presentation: metadata, activity/model phase, turn clock, usage/warming/descendant totals, agents, draft, queue presentation, bounded transcript rows, live parser, call groups/fold mappings, source coordinates, replay/detail bookkeeping, and approvals (`crates/front/src/state.rs:223-371`).
* `Local` owns viewport geometry, wrapping/cache, scroll, selection, picker, confirmation, anchors, and click/keyboard gesture state; `frame` mutates these presentation caches (`crates/front/src/state.rs:4306-4426`, `crates/front/src/state.rs:4477-4556`).
* `View` combines both with explicit time, host capabilities, authority incarnation/run/cursor, presentation receipt, correlated pending effects, recovery/delivery state, document generations, and seed/page/detail replays (`crates/front/src/view.rs:33-121`). `Core::end_turn` and `View::end_turn` are different operations: only the latter also clears `View.busy` (`crates/front/src/state.rs:923-928`, `crates/front/src/view.rs:876-879`).

`machine.rs` reduces host `Msg` into `Cmd`: keyboard/text/paste/pointer events, authority events, settings, resizing/time, explicit semantic actions, asynchronous command results, and readback replies. Commands are submit, cancel, answer, slash command, picker lookup, snippet, pager, readback, scroll/latest, notification, and queue interruption; commands requiring replies carry IDs/authority identity (`crates/front/src/machine.rs:65-239`). `router.rs` is already the shared configurable key router: ordered applicable bindings, second-press guards, presentation-checked approvals, text-edit fallback, command parsing, and picker semantics (`crates/front/src/router.rs:55-146`, `crates/front/src/router.rs:182-391`, `crates/front/src/router.rs:393-485`). Preserve this centralization, rather than introducing a second TUI shortcut system.

### Runtime/client boundary and window

The input boundary is `AuthorityEvent`: UI settings, delivery, snapshot, projection fragments, redacted recorded/live events, settings/meta, approval/resolution, returned input, control/status, notices, transport state, reset, and unknown events. The snapshot carries authority identity, cursor and busy/run, plus an edit-aware `Head`; the head carries authoritative totals, display interval/rank, and `[incarnation, newest Edit end]` revision (`crates/core/src/event.rs:73-119`, `crates/core/src/event.rs:128-246`). It is **not** an immutable chronological chat archive.

Owner `Read`/`Reply` values support fenced source access; fragments are 64 KiB with 16 MiB assembly allowance. `Facts` includes `started_ms`, open/run, usage, child roster and an activity string; `Done` contains invocation duration **and already contains optional wall-clock completion time** (`crates/core/src/projection.rs:35-36`, `crates/core/src/projection.rs:62-102`, `crates/core/src/projection.rs:102-179`, `crates/core/src/projection.rs:311-335`, `crates/core/src/wire.rs:429-439`). Live request phases are requested/generating/dropping/compacting; reasoning payload is redacted while presence/timing remains available (`crates/core/src/live.rs:11-57`, `crates/core/src/event.rs:152-166`).

`Replay` stages a portable `Core` and materializes older/newer/latest/detail/link reads; hosts answer reads, not reimplement transcript folding. Stale replies reseed, with a three-refusal bound (`crates/front/src/replay.rs:1-65`, `crates/front/src/replay.rs:197-304`, `crates/front/src/replay.rs:355-415`). The native default window is 4 MiB, also bounded by row/metadata budgets; giant logical rows are source-addressed fragments, not exceptions to those budgets (`crates/front/src/state.rs:70-79`, `crates/front/src/state.rs:2482-2557`, `crates/front/src/continuation.rs:1-80`). `detached` means the newer edge is missing while live/accounting can continue; paging/latest restores it (`crates/front/src/state.rs:280-286`, `crates/tui/src/lib.rs:500-514`).

### Rendering and the shared surface

Recorded/live messages fold into semantic `Row`s and styled `Line`s. Rows include user/paragraph/headings/lists/quotes/rules/fences/tables/calls/output/notes/queue, origins, links, and fragment parts (`crates/front/src/line.rs:12-235`). `markdown::Blocks` incrementally parses text; reasoning is not rendered as its raw text (`crates/front/src/markdown.rs:38-50`, `crates/front/src/markdown.rs:172-330`, `crates/front/src/state.rs:2962-2974`). `grid::Cache` maps logical rows into wrapped screen rows, projects only the visible interval, and handles structured tables/copy boundaries (`crates/front/src/grid.rs:86-111`, `crates/front/src/grid.rs:214-222`, `crates/front/src/grid.rs:499-566`, `crates/front/src/grid.rs:763-818`).

Native `Core::frame` joins banner, wrapped body, live tail and pinned bottom strip; it updates anchors, sticky user row and click-row mapping. `pinned` lays out approval/confirmation, child agents, latest link, input borders/draft, picker and status (`crates/front/src/state.rs:4045-4221`, `crates/front/src/state.rs:4306-4475`). In parallel, `View::doc` produces incremental semantic rows and `View::state` produces controls/status rather than a terminal screenshot (`crates/front/src/view.rs:479-562`, `crates/front/src/view.rs:565-753`).

**Exactly what both clients can share:** typed `Act` actions and correlated `Msg`/`Cmd`; key/prompt/picker behavior; safe styled text, semantic Markdown rows, folds and source-based replay; authority/presentation guards; `Doc` generations/window/live rows, row links/actions/origins; `Ui` identity/session, elapsed turn, usage/status, prompt revision/conflict, queue count, approval, picker, delivery acknowledgement, send semantics, captured keys, labels and announcements (`crates/front/src/projection.rs:10-43`, `crates/front/src/projection.rs:60-78`, `crates/front/src/projection.rs:190-350`). **Notably the `Ui` schema has no agents roster or structured phase/timing object**, only turn busy/elapsed and status tokens (`crates/front/src/projection.rs:256-260`, `crates/front/src/projection.rs:317-342`).

WASM is an adapter over the same `View`, not another state model: ABI3 owns at most 16 generation-tagged instances, decodes `Msg`, calls `view.step`, and emits bounded serialization continuations of `Packet`. Six exports are version/new/step/dispose/alloc/dealloc (`crates/wasm/src/lib.rs:12-64`, `crates/wasm/src/lib.rs:200-303`). This describes front's contract, not how another agent's web application uses it.

### TUI-only shell

`Ui` owns native config/session/runtime worker/terminal orchestration; `State` wraps portable `View` plus host mount/cwd/home/tmux, host clock, and temporary status expiry (`crates/tui/src/lib.rs:122-183`, `crates/tui/src/state.rs:49-77`). The event loop drains bounded worker messages, handles expiry/resize/settlement, checks ticks and missing-window paging, draws at a physical ~60 Hz ceiling, then batches input and dispatches actions. It explicitly uses separate physical repaint time and injected model/spinner time (`crates/tui/src/lib.rs:478-565`).

`worker.rs` observes the private authority off the UI thread, fences replay/launch epochs, sends batched events, approvals, queue receipts, completion, warming and descendant spending/activity (`crates/tui/src/worker.rs:1-17`, `crates/tui/src/worker.rs:35-85`, `crates/tui/src/worker.rs:884-910`). The UI still consumes a native `Message` protocol and manually mutates portable state, rather than exclusively driving `View::dispatch` (`crates/tui/src/lib.rs:952-1069`).

Native input decodes legacy/kitty keys, bracketed paste and SGR mouse; limits include 1 MiB paste, 64-byte control sequences, 30 ms escape ambiguity and finite read batches (`crates/tui/src/input.rs:1-26`, `crates/tui/src/input.rs:144-160`). Mouse first checks pinned controls, then fence copying, then history row action, otherwise begins selection; wheel is dispatched without regional hit-testing (`crates/tui/src/lib.rs:566-591`, `crates/tui/src/state.rs:471-548`). Terminal owns raw/alternate screen, synchronized paint/diff, presentation receipt, title and lending to editor/pager (`crates/tui/src/terminal.rs:21-74`, `crates/tui/src/terminal.rs:104-120`). `edit.rs` is the native 64 MiB structured conversation editor format/parser, including tool/result/file/reasoning blocks; it is not the ordinary draft editor (`crates/tui/src/edit.rs:1-50`, `crates/tui/src/lib.rs:1793-1805`, `crates/tui/src/lib.rs:1910-2005`).

## B. The nineteen complaints

| # | Established code path / root cause | Shape of a fix; confidence limits |
|---|---|---|
| 1 | **F:** phase is a cross-product of `activity: Option<&str>`, `model_activity`, `since`, `following`, `calls`, `compacting`, approvals and separate `View.busy`. Calls override request phase; approvals suppress the top spinner. New run clears `since`; generic running restarts from observation time, while native seed repairs from wall-clock start (`crates/front/src/state.rs:223-255`, `crates/front/src/state.rs:3585-3625`, `crates/front/src/view.rs:798-804`, `crates/front/src/view.rs:906-915`, `crates/tui/src/state.rs:314-337`). | One typed status/time projection and invariant-preserving transitions. Keep run start independent of render/replay lifetime. **H:** this explains fragility but does not establish which historical state-machine edit caused each incident. Test resets/retries/reconnect/approval/child-only work explicitly. |
| 2 | **F:** `≥ $X` means a known lower bound, not an equality comparison decoration: some spend is unpriced/unmeasured. Cost combines inference, warming and descendants. Failed unmetered attempts now mark totals incomplete (`crates/core/src/usage.rs:343-361`, `crates/core/src/wire.rs:2254-2270`, `crates/front/src/state.rs:3754-3778`). | Keep honest accounting; show a clear explanation/details action, e.g. “at least $X · incomplete pricing,” with reasons and scope. Do not merely delete the symbol and imply an exact bill. |
| 3 | **F bug:** native wheel directly calls `Local.back/forward(3)` before any positional hit-test; portable machine does likewise (`crates/tui/src/state.rs:471-488`, `crates/front/src/machine.rs:774-789`). | Region-aware scroll ownership: prompt under pointer scrolls prompt viewport, menu scrolls menu, body scrolls history; reuse input-up/down semantics (`crates/front/src/router.rs:373-379`). |
| 4 | **F partial feature:** group headers already fold by row click, but expanded branches are decorative; finished artifact rows take precedence and open output. Picker arrows also have no separate branch hit (`crates/front/src/state.rs:2117-2209`, `crates/tui/src/state.rs:455-466`, `crates/front/src/state.rs:4181-4195`). | Explicit branch-gutter toggle hit separate from row-open/activate. Apply to header and branch stems with keyboard equivalent, using one tree interaction model. |
| 5 | **F design:** all completed tools use `$ `, including non-shell tools; unanswered rows do too. All calls use `Spacing::Call`, which deliberately inserts no inter-item blank (`crates/front/src/state.rs:2953-2959`, `crates/front/src/state.rs:3085-3138`, `crates/front/src/state.rs:1833-1854`, `crates/front/src/state.rs:2376-2386`, `crates/front/src/line.rs:43-55`). | Remove shell-prompt decoration from generic tool rows. Tree layout inserts one blank between logical items, not wrapped lines; share spacing with document projection and avoid trailing blanks. |
| 6 | **F opposite policy:** every native fold stores header/key/screen hold; frame computes scroll to preserve the clicked header even when previously at latest. Existing test requires it (`crates/tui/src/state.rs:455-466`, `crates/front/src/state.rs:4371-4393`, `crates/tui/src/state.rs:2253-2275`). | Capture pre-toggle `was_at_latest`; retain latest after detail refill if true, otherwise preserve source/header anchor. Carry that intent through asynchronous replay. |
| 7 | **F design:** busy descendants are a separate pinned strip, max four rows, above input, not history; no running-agent count status token exists (`crates/front/src/state.rs:3994-4032`, `crates/front/src/state.rs:4100-4139`, `crates/front/src/state.rs:3719-3818`). | Put a live agent-tree block at the chronological history tail; show running/approval/unknown counts near draft. Keep roster as authoritative state rather than append duplicated history notices on every poll. |
| 8 | **F upstream information loss:** owner facts infer only agenting/tooling/working from pending calls; spending adapter whitelists those three. Native child row defaults missing activity to working (`crates/runtime/src/owner/read.rs:473-480`, `crates/host/src/session/spending.rs:126-134`, `crates/tui/src/worker.rs:180-189`, `crates/front/src/state.rs:4010-4019`). | Emit typed per-agent live phase and phase start from runtime; preserve it through facts/roster and expose it in shared `Ui`. Renaming the label in TUI cannot recover requested/generating. |
| 9 | **F:** choices include date/profile/bytes, optional ID, running/done/incomplete text plus marker columns. Whole trees rank by any-running then root-unseen; siblings retain inventory order, initially closed except current ancestry. Root candidates are truncated by modification time before ranking (`crates/host/src/view.rs:455-513`, `crates/host/src/session/list.rs:218-235`, `crates/front/src/pick.rs:58-81`, `crates/front/src/pick.rs:261-302`). | Primary session name/short ID + phase, optional timestamp; details on demand. Rank roots and sibling subtrees by attention/live descendants without breaking hierarchy; auto-reveal active paths. Reuse tool tree. Existing code does prioritize running **trees**, not all running subagents as a flat top list. |
| 10 | **F design:** picker lives below draft, gets at most half screen and max eight items; long descriptions are clipped (`crates/front/src/state.rs:4063-4077`, `crates/front/src/pick.rs:11`, `crates/front/src/pick.rs:261-305`). | One full-screen searchable menu surface for sessions/commands/arguments; optional compact completion popover only for in-draft completion. Preserve draft separately. |
| 11 | **F:** generated top-level IDs are already eight lowercase Crockford-base32 symbols / 40 random bits; not UUIDs. Child IDs are hierarchical names. Lookup explicitly has no prefix matching (`crates/host/src/session/id.rs:6-30`, `crates/host/src/session/id.rs:125-145`). | Keep canonical identity, display shortest unique prefix with six-symbol minimum and lengthen on collision; resolver must report ambiguity, never choose by recency. Six generated symbols would be only 30 bits; shortening presentation is not shortening identity. Full inventory below. |
| 12 | **F:** protocol separates request start from first output (text, reasoning **or tool arguments**), but rendered phase is mostly requested/generating/tooling/agenting/working with one turn-age clock; reasoning handler sets `activity=thinking`, which phase renderers do not select (`crates/core/src/event.rs:21-32`, `crates/front/src/state.rs:2962-2973`, `crates/front/src/state.rs:1008-1028`, `crates/front/src/state.rs:3585-3625`). | Explicit queue/preflight/request/first-token wait/thinking/generating/tool/approval/retry/compaction phases. Separate liveness animation from progress evidence; do not call silent provider latency “thinking.” |
| 13 | **F:** compaction is a note plus ordinary assistant summary, not a foldable kind. Resume prompt is another note. Edit-aware head/replay replaces current transcript on edit/resync, so old conversation messages excluded by owner are absent after reload (`crates/front/src/state.rs:2989-3000`, `crates/front/src/state.rs:3188-3209`, `crates/core/src/event.rs:99-118`, `crates/tui/src/lib.rs:952-981`, `crates/tui/src/lib.rs:1413-1460`). | Render a compaction node with collapsed summary. Chronological preservation requires owner-provided historical display/archive references; front cannot recover pre-edit rows by styling. This audit does not determine whether underlying journal bytes were deleted. |
| 14 | **F:** `Prompt::Resume` is deliberately translated to `RESUMING = resumed after the compaction`; retry/edit/reset/reasoning-omission diagnostics also become history notes (`crates/front/src/state.rs:39-42`, `crates/front/src/state.rs:2996-3000`, `crates/front/src/state.rs:2916-2926`, `crates/front/src/view.rs:872-873`). | Hide routine lifecycle diagnostics by default or nest under compaction/turn details. Retain failures, approvals, uncertain execution and recovered-input warnings. |
| 15 | **F:** border shows name **instead of** ID when named; one badge click opens sessions. No breadcrumb or parent-target segments. Hierarchical ID path is already available (`crates/front/src/state.rs:3943-3990`, `crates/front/src/state.rs:3673-3691`, `crates/tui/src/state.rs:506-513`, `crates/host/src/session/id.rs:125-145`). | Current session + direct parent + older-ancestry ellipsis with separately identified hits/actions and keyboard parent action. Add structured ancestry for sessions outside managed root; do not infer all host directories as agent parents. |
| 16 | **F partial feature:** many shortcuts are configurable already, but no transcript focus/cursor/fold bindings; `Bound` covers draft/list/approval/scroll/session-step, not arbitrary history navigation (`crates/core/src/keys.rs:228-251`, `crates/core/src/keys.rs:305-340`, `crates/tui/src/lib.rs:566-591`). | Add explicit input/history/tree/menu focus, tree navigation/fold/open/copy/parent actions, configurable short sequences and discoverable help. One keymap/action schema, optional modal scheme; no second hardcoded “vim” router. |
| 17 | **F:** Ctrl-P in a list moves up; otherwise palette anchors its filter inside the draft. Palette Enter runs selected command with no argument; four special commands replace draft with an argument picker, while Tab splices command at cursor into existing text (`crates/front/src/state.rs:774-831`, `crates/front/src/router.rs:393-450`, `crates/core/src/keys.rs:326-327`). | Separate palette query/argument buffer from draft. Choose command → edit arguments → execute; restore untouched draft on completion/cancel. Argument-picker transitions must not destroy draft. |
| 18 | **F:** queue hint is shown whenever queue nonempty, draft empty, and picker closed; no expertise/seen-count condition. Exact current text is bound key + “interrupts and sends queued,” not the quoted old wording (`crates/front/src/state.rs:3810-3831`). | Expert setting hides teaching, not queue count or actionable state. Distinguish recovery/uncertainty alerts from repeated tutorials; avoid unbounded learning telemetry. |
| 19 | **F:** top clock is observed turn age; tools time since call **announcement**, completed tool uses result duration, fold sums tool durations, thinking needs provider reasoning count and output/answer spans ≥1s, done uses total invocation ms. Start/reset policies differ; Done wall time is discarded by rendering (`crates/front/src/state.rs:1660-1706`, `crates/front/src/state.rs:1833-1843`, `crates/core/src/wire.rs:2243-2250`, `crates/front/src/state.rs:3309-3327`, `crates/front/src/view.rs:906-915`). | One explicit scope per timer; preserve monotonic turn/request/tool starts and wall-clock ended-at separately. Label sum-of-work versus wall elapsed. Already-emitted `Done.at_ms` can support end datetime without provider changes. |

### Session ID generation, display and parsing inventory

This is an inventory of front/TUI/shared-host ID surfaces, not claims about unaudited web/serve presentation. Session IDs, row IDs, run IDs, effect IDs and authority incarnations are distinct (`crates/front/src/projection.rs:10-36`, `crates/front/src/projection.rs:208-212`).

| Surface | Current behavior and evidence |
|---|---|
| Allocation | Eight random bytes, masked to 5 bits each → eight base32 symbols, 40 bits. `fresh` checks existing directories and retries collisions; loop intentionally unbounded (`crates/host/src/session/id.rs:6-15`, `crates/host/src/session.rs:524-537`). |
| Canonical hierarchical ID | Managed child is `root/child/grandchild`, physical path `root/agents/child/agents/grandchild`; outside managed root ID falls back to basename, CLI argument to full path (`crates/host/src/session/id.rs:125-145`, `crates/host/src/session/id.rs:164-185`). |
| Syntax / resolver | At most 128 bytes, slash-separated plain names, no empty/dot/dotdot/backslash/control. Exact components; root also Crockford-folded (case, i/l→1, o→0), child exact case. No prefix matches. Explicit paths and unique exact recorded names supported; incomplete discovery refuses name lookup (`crates/host/src/session/id.rs:17-122`). |
| TUI metadata/banners | Host supplies canonical ID into meta. Big banner shows name and full ID; compact banner also adds ID (`crates/tui/src/lib.rs:393-416`, `crates/front/src/state.rs:4238-4260`, `crates/front/src/state.rs:4287-4303`). |
| Input badge | Name or full ID clipped to available columns; opens session picker, no parsing (`crates/front/src/state.rs:3943-3990`, `crates/tui/src/state.rs:506-509`). |
| Sessions picker | Choice value is full ID; label name/first-prompt/ID; named entries have ID in detail, unnamed prompt-preview entries do not necessarily show it (`crates/host/src/view.rs:465-494`). Selection eventually `/session` resolution (`crates/tui/src/lib.rs:1774-1791`). |
| Agents strip | Child stores full actionable ID, but label uses last path component; clicking opens full ID (`crates/tui/src/worker.rs:180-189`, `crates/front/src/state.rs:4008-4024`, `crates/tui/src/state.rs:510-513`). |
| Slash grammar | `/session [TEXT]` passes full argument, possibly spaces; aliases canonicalize before parsing. No abbreviated-ID layer (`crates/core/src/command.rs:58`, `crates/core/src/command.rs:191-223`, `crates/tui/src/lib.rs:1774-1775`). |
| Resume command / lifecycle notices | Native exit resume command shell-quotes full managed ID or explicit path; new-session and removal notices also use canonical ID (`crates/tui/src/lib.rs:419-429`, `crates/tui/src/lib.rs:1672-1675`, `crates/tui/src/lib.rs:1717-1748`). |
| Notifications / colors | Notification text uses name or full ID; ID is also palette seed, not a visible identifier parser (`crates/front/src/state.rs:3392-3398`, `crates/tui/src/lib.rs:431-432`, `crates/front/src/view.rs:711`). |
| Shared packets / actions | `Ui.session.id` full canonical string; `Act::Session` optional ID; rows use unrelated numeric IDs. Keep shortening as label + canonical target, never truncate action values (`crates/front/src/projection.rs:26-28`, `crates/front/src/projection.rs:60-75`, `crates/front/src/projection.rs:242-254`, `crates/front/src/view.rs:704`). |

**Proposal:** maintain a deterministic abbreviation index over the relevant bounded inventory; six is a minimum display length, not a uniqueness guarantee. Resolve canonical ID first, then a unique abbreviation, then exact recorded name, returning candidate disambiguation on collision. The existing incomplete-name-lookup refusal is a useful precedent (`crates/host/src/session/id.rs:84-121`). For an alphabet of 32, six symbols provide 2^30 possible prefixes; preserve the existing 40-bit canonical identity rather than reducing entropy (`crates/host/src/session/id.rs:6-15`).

## C. Inventories

### C1. Keyboard and pointer actions by context

Defaults are an **ordered applicable-action chain**, not independent unconditional shortcuts. Config can replace/empty chains and request `twice:` actions; second press must follow a no-op within 1000 ms. Approval actions additionally require the exact painted target and no draft/list/confirmation conflict (`crates/core/src/keys.rs:303-345`, `crates/front/src/router.rs:55-105`, `crates/front/src/router.rs:182-239`, `crates/front/src/view.rs:138-174`). Plain prompt editing is fallback; modified Enter adds a newline instead of sending (`crates/front/src/router.rs:105-146`, `crates/front/src/prompt.rs:140-176`).

| Context | Key/action | Behavior / source |
|---|---|---|
| Idle draft / running turn | Enter | Picker pick first; otherwise send draft (queued if running). Empty draft with queued work interrupts and sends queue; empty without queue no-op (`crates/core/src/keys.rs:319`, `crates/front/src/router.rs:314-326`, `crates/front/src/router.rs:452-485`). |
| Draft | Shift-Enter, Alt-Enter, Ctrl-J | Newline, not model send (`crates/core/src/command.rs:35`, `crates/front/src/router.rs:105-146`, `crates/front/src/prompt.rs:144-145`). |
| List / draft | Tab | Fill list choice, else slash/snippet completion; otherwise prompt tab fallback (`crates/core/src/keys.rs:320`, `crates/front/src/router.rs:327-333`, `crates/front/src/prompt.rs:146`). |
| List / running / draft | Esc | Close list; otherwise twice cancel running turn, otherwise twice clear draft. Two separate clearing/cancel gestures rather than an unconditional discard (`crates/core/src/keys.rs:309-312`, `crates/front/src/router.rs:55-105`). |
| List / running / draft / empty idle | Ctrl-C | Close list → cancel turn → clear draft → quit, first applicable (`crates/core/src/keys.rs:313-315`, `crates/front/src/router.rs:292-365`). |
| Empty draft, terminal | Ctrl-D | Quit only when no typed draft; no EOF deletion action (`crates/core/src/keys.rs:317`, `crates/front/src/router.rs:218`, `crates/front/src/router.rs:344-345`). |
| Terminal | Ctrl-G | External edit: whole conversation while idle, draft only while working (`crates/core/src/keys.rs:318`, `crates/tui/src/lib.rs:1793-1805`). |
| List | Up / Down; Ctrl-P / Ctrl-N | Previous/next match, wrap at ends (`crates/core/src/keys.rs:321-327`, `crates/front/src/pick.rs:190-198`). |
| Draft, outside list | Up / Down | Move visual wrapped draft rows, then recall sent prompt history at boundary (`crates/front/src/router.rs:105-146`, `crates/front/src/prompt.rs:167-219`, `crates/front/src/router.rs:1172-1198`). |
| Session tree, unfiltered | Left / Right | Fold/unfold selected node or fold parent; when inapplicable fall through to cursor movement (`crates/core/src/keys.rs:323-325`, `crates/front/src/pick.rs:91-121`, `crates/front/src/router.rs:308-313`). |
| No list | Ctrl-P | Open command palette over draft; empty draft becomes `/` command list (`crates/core/src/keys.rs:326`, `crates/front/src/state.rs:774-792`). |
| Transcript | PgUp / Shift-Up; PgDn / Shift-Down | Back/forward half-page (`crates/core/src/keys.rs:328-331`, `crates/front/src/router.rs:352-361`, `crates/front/src/state.rs:4648-4651`). |
| Transcript | Ctrl-Down | Latest, with owner refill if newer edge detached (`crates/core/src/keys.rs:333`, `crates/front/src/router.rs:362-371`). |
| Draft viewport | Alt-Up / Alt-Down | Scroll hidden draft rows, cursor stays (`crates/core/src/keys.rs:335-336`, `crates/front/src/router.rs:373-379`). |
| Native sessions | Ctrl-Left / Ctrl-Right | Previous/next session among running or unseen-completed, wrap; not general browser back/forward (`crates/core/src/keys.rs:338-339`, `crates/tui/src/lib.rs:1754-1772`, `crates/tui/src/lib.rs:289-302`). |
| Draft | Left / Right | Previous/next UTF-8 character; Alt-Left / Alt-Right previous/next word (`crates/front/src/prompt.rs:156-164`). |
| Draft | Home / End; Ctrl-A / Ctrl-E | Logical line start/end (`crates/front/src/prompt.rs:149-150`, `crates/front/src/prompt.rs:165-166`). |
| Draft | Backspace / Delete | Erase preceding/following character (`crates/front/src/prompt.rs:154-155`). |
| Draft | Ctrl-W / Ctrl-U | Erase preceding word / to line start (`crates/front/src/prompt.rs:147-148`). |
| Draft | Printable text / `/` | Insert characters; leading single-line slash opens filtered command list. Paste bounded/cleaned before insertion (`crates/front/src/prompt.rs:140-153`, `crates/front/src/state.rs:845-863`, `crates/front/src/machine.rs:726-743`). |
| Approval, empty draft/no list | y / n / v | Allow once / deny / pager full call, with presentation guard; keys configurable (`crates/core/src/keys.rs:306-308`, `crates/front/src/state.rs:1069-1087`, `crates/front/src/router.rs:243-274`). |
| Cost confirmation | y; n / Esc / Ctrl-C | Confirm command; dismiss confirmation. Other keys swallowed, do not edit prompt. These keys are fixed, unlike approval keys (`crates/front/src/state.rs:4667-4689`). |
| Any screen region | Wheel up/down | History ±3 rows regardless pointer region, not draft/menu (`crates/tui/src/state.rs:108-111`, `crates/tui/src/state.rs:471-488`, `crates/front/src/machine.rs:774-789`). |
| Latest link | Click | Return to latest; refill if detached (`crates/tui/src/state.rs:502-505`). |
| Input border badge / agent overflow | Click | Session picker (`crates/front/src/state.rs:3673-3691`, `crates/front/src/state.rs:4027-4031`, `crates/tui/src/state.rs:506-509`). |
| Agent strip row | Click | Open child's full session ID (`crates/front/src/state.rs:4023`, `crates/tui/src/state.rs:510-513`). |
| Top rule phase | Click | Cancel if activity exists (`crates/front/src/state.rs:3628-3670`, `crates/tui/src/state.rs:538`). |
| Approval choice / cost confirmation label | Click | Literal allow/deny answer under guard; local confirmation labels use fixed y/n grammar (`crates/front/src/state.rs:193-220`, `crates/tui/src/state.rs:515-532`). |
| Prompt hidden-row count | Click | Cursor to start/end, unlike Alt-Up/Down which only scroll viewport (`crates/tui/src/state.rs:533-537`). |
| Picker item | Click / second same-cell click within 1s | Select / execute. Whole row one hit; branch arrow not independently toggled (`crates/tui/src/state.rs:489-500`, `crates/tui/src/state.rs:539-545`, `crates/front/src/state.rs:4181-4196`). |
| Tool header / artifact row | Click, including wrapped row | Fold/unfold header / show artifact (artifact wins). Branch glyph not separate target (`crates/tui/src/state.rs:455-466`, `crates/front/src/state.rs:2139-2209`, `crates/tui/src/state.rs:1520-1536`). |
| Fence | Click | Native fence-copy path precedes general row action/selection (`crates/tui/src/lib.rs:579-592`, `crates/tui/src/lib.rs:592-655`). |
| Inert text | Press, drag, release | Selection then clipboard copy; click without drag selects nothing (`crates/tui/src/lib.rs:544-550`, `crates/tui/src/lib.rs:585-590`, `crates/front/src/state.rs:4691-4711`, `crates/front/src/state.rs:6538-6551`). |
| Prompt text / status tokens | Click | No general prompt caret positioning or native status-token action; prompt rows/status have no hits (`crates/front/src/state.rs:4172-4174`, `crates/front/src/state.rs:4203-4208`). |
| Unsupported terminal encoding | Other keys / mouse forms | Decoder drops unknown sequences or returns Other; these are not additional app actions (`crates/tui/src/input.rs:1-3`, `crates/front/src/input.rs:1-28`). |

Terminal editor/pager bindings belong to the external program, not this inventory (`crates/tui/src/lib.rs:1865-1872`, `crates/tui/src/lib.rs:2019-2052`).

### C2. Every slash command and arguments

Source grammar is help text itself (`crates/core/src/command.rs:28-67`, `crates/core/src/command.rs:144-165`, `crates/core/src/command.rs:191-223`). **None has a syntactically required argument.** Four commands need an argument to select a specific target, but omission launches a picker. `[TEXT]` is the whole trimmed remainder; `[VALUE]` one word; `[N]` `usize`. Aliases can name existing commands and inherit argument grammar (`crates/core/src/command.rs:74-138`).

| Command | Argument / omission | Client behavior / evidence |
|---|---|---|
| `/new` | Optional TEXT | New session with optional name (`crates/core/src/command.rs:53`, `crates/tui/src/lib.rs:1681-1694`). |
| `/name` | Optional TEXT | Set / clear name (`crates/core/src/command.rs:54`, `crates/tui/src/lib.rs:1224-1239`). |
| `/profile` | Optional TEXT, picker if absent | Switch profile; not offered by PAGE capabilities (`crates/core/src/command.rs:55`, `crates/front/src/router.rs:435-447`, `crates/front/src/router.rs:25-31`). |
| `/effort` | Optional VALUE, picker if absent | Set reasoning effort; native validates against current wire (`crates/core/src/command.rs:56`, `crates/tui/src/lib.rs:1199-1221`). |
| `/shell` | Optional multiline TEXT | Set shell argv one word per line; omitted fills current shell into prompt for editing (`crates/core/src/command.rs:57`, `crates/tui/src/lib.rs:2054-2085`). |
| `/session` | Optional TEXT, picker if absent | Open canonical ID, exact unique recorded name, or explicit path; help also says profile, whereas locator's name fallback checks recorded name (`crates/core/src/command.rs:58`, `crates/host/src/session/id.rs:67-122`, `crates/tui/src/lib.rs:1774-1791`). |
| `/rewind` | Optional N, picker if absent | Drop last N prompts and recover first removed prompt (`crates/core/src/command.rs:59`, `crates/tui/src/lib.rs:1494-1508`, `crates/front/src/router.rs:470-478`). |
| `/archive` | None | Confirm destructive scope; hide session+children, files retained; native-only discovery (`crates/core/src/command.rs:60`, `crates/tui/src/lib.rs:1696-1752`, `crates/front/src/router.rs:25-31`). |
| `/delete` | None | Confirm; remove session+children; native-only discovery (`crates/core/src/command.rs:61`, `crates/tui/src/lib.rs:1696-1752`, `crates/front/src/router.rs:25-31`). |
| `/compact` | Optional TEXT | Summarize without tools; optional replacement compaction prompt (`crates/core/src/command.rs:62`, `crates/tui/src/lib.rs:3495-3512`). |
| `/cache` | None | Shared warming diagnostic: status, requests, input/output, cost (`crates/core/src/command.rs:63`, `crates/front/src/state.rs:51-68`). |
| `/transcript` | None | Pager retained transcript, not guaranteed full pre-compaction history (`crates/core/src/command.rs:64`, `crates/tui/src/lib.rs:1820-1848`). |
| `/help` | None | Effective keys + supported commands, not merely raw default HELP (`crates/core/src/command.rs:65`, `crates/front/src/router.rs:148-150`, `crates/front/src/router.rs:1201-1245`). |
| `/q` | None | Quit, terminal-capability only (`crates/core/src/command.rs:66`, `crates/front/src/router.rs:25-31`). |

### C3. Teaching, tips, labels and hints

Dynamic error explanations are in C4; plain state facts such as profile/cost are in C5. These are all source families identified at the front/native presentation boundary, not a finite enumeration of provider text.

| Text / family | When / origin | Judgment |
|---|---|---|
| Entire keys/commands help, alias descriptions | `/help`; shared effective binding/capability help (`crates/core/src/command.rs:28-67`, `crates/front/src/router.rs:148-150`, `crates/front/src/pick.rs:308-328`) | On demand; keep. |
| `{key} interrupts and sends queued` | Queued count >0, draft empty, no picker; binding-aware (`crates/front/src/state.rs:3820-3831`) | Repetitive expert teaching; opt out, keep queue state. |
| `{key} runs it once`, `declines`, `shows the whole call`; cancellation chain | Approval strip / truncated-call help / rebound key labels (`crates/core/src/keys.rs:228-251`, `crates/front/src/state.rs:968-988`, `crates/front/src/state.rs:1030-1060`, `crates/front/src/state.rs:6971-6993`) | Consent-specific affordance, not noise; must remain accurate. |
| `y goes ahead`; `n or esc keeps things as they are` | Local cost confirmation, fixed keys (`crates/front/src/state.rs:968-978`) | Keep concise; unify schema with approval without weakening guard. |
| `… N more rows · {view-key hint}` | Approval call/details exceeds available room (`crates/front/src/state.rs:1030-1060`) | Necessary disclosure; needs accessible full-screen alternative. |
| `N more approval(s) waiting`; stale/explanation/choice labels | Shared approval packet (`crates/front/src/view.rs:565-641`, `crates/front/src/projection.rs:237-240`) | State and consent, keep. |
| `↓ latest message · {key}` | Scrolled-back strip, Ctrl-Down fallback label (`crates/front/src/state.rs:4035-4042`) | Useful navigation; possible short expert variant. |
| `↑/↓ N more` or `↑/↓ N` | Draft rows outside viewport; click jumps cursor (`crates/front/src/state.rs:161-167`, `crates/front/src/state.rs:3911-3990`) | Useful visibility cue, retain. |
| `N more agents`; picker `matches/total` | Agent overflow / picker count row (`crates/front/src/state.rs:4025-4031`, `crates/front/src/pick.rs:265-305`) | Useful aggregate; don't confuse folded/filter match counts with all running work. |
| `thinking from N replies is no longer sent` | Unsent reasoning count increases live (`crates/front/src/state.rs:2916-2926`) | Debug/request-shape detail, collapse by default. |
| `the conversation holds files: ctrl-g removes them` | Error contains file facts (`crates/front/src/state.rs:3415-3420`) | Important repair guidance, but hardcoded key becomes false under rebinding. |
| `not processed; recovered prompt is in Up history`; `full returned prompts are in Up history` | Input recovery / combined draft too large (`crates/front/src/state.rs:2824-2838`, `crates/front/src/state.rs:2864-2874`) | Keep loss/uncertainty facts; shorten recurring instructions separately. |
| `may have been processed; spend may have occurred; check before resending` | Fenced recovered receipt (`crates/front/src/state.rs:2828-2835`) | Essential uncertainty warning, not tutorial. |
| `stopping · N child/children still running · cancel again to stop them` | Stop leaves descendant work (`crates/front/src/state.rs:2943-2949`) | Important semantics; action-specific text should follow actual binding/action. |
| `another lh process runs this turn; this view cannot stop it` | Followed work cannot be cancelled here (`crates/front/src/state.rs:2936-2941`) | Necessary control limitation. |
| `too many pending commands; wait for completion`; `composed draft retained in Up history; returned text kept`; failed-command uncertainty text | Effect pressure, reconciliation, command failure (`crates/front/src/machine.rs:287-290`, `crates/front/src/machine.rs:336-337`, `crates/front/src/machine.rs:958-981`) | Necessary recovery/backpressure. |
| Native one-shot feedback: `copied`, `nothing to interrupt now`, `still stopping`, `that turn ended before this stop`, `no other session runs or waits: nothing to step to`, `that is the only session that runs or waits`, `that call wrote no output`, `edit discarded` | Copy/interrupt/stop/session navigation/artifact/editor (`crates/tui/src/lib.rs:650`, `crates/tui/src/lib.rs:735`, `crates/tui/src/lib.rs:847-848`, `crates/tui/src/lib.rs:1762-1768`, `crates/tui/src/lib.rs:1856`, `crates/tui/src/lib.rs:1939`) | Feedback not teaching; expose briefly without history noise. |
| `starting runtime…`, `runtime lost · reconnecting`, `runtime reconnected` | Startup/transport (`crates/tui/src/lib.rs:234`, `crates/tui/src/lib.rs:1335`, `crates/tui/src/lib.rs:1361`) | Useful but transient; no progress claim. |
| Shared host labels: `send`, `latest message`, `skip to input`, `copy`, `copied`, `copy failed`, `save`, `conversation`, `message`, `session status`, `choices`, `approval`, `reconnecting…`, `connected`, `turn finished`, `a call waits for your answer`, `the page is unavailable; reopen the private startup link` | Exported label vocabulary (`crates/front/src/projection.rs:273-315`) | Contract only: not claiming each appears in native TUI or audited web UI. |

### C4. History notes/logs and their origin

`note` emits Detail notes, `alert` Warning notes. Ordinary warnings are primarily status text, whereas failure facts/details can become history; these channels are not consistently equivalent (`crates/front/src/state.rs:1815-1830`, `crates/front/src/state.rs:2607-2623`, `crates/front/src/state.rs:3176-3183`, `crates/front/src/view.rs:420-445`). Dynamic payload rows below cover **any** text carried by those APIs.

| Kind / rendered text | Origin / condition | Needed? |
|---|---|---|
| Detail: `compaction: the reply is the summary` | Live Compacting or replay Compact prompt (`crates/front/src/state.rs:39-40`, `crates/front/src/state.rs:2992-2995`, `crates/front/src/state.rs:3188-3193`) | Useful event, poor persistent form; summary fold header instead. |
| Detail: `resumed after the compaction` | Replay Resume prompt (`crates/front/src/state.rs:41-42`, `crates/front/src/state.rs:2996-3000`) | Routine lifecycle noise; hide. |
| Detail: `compacted: N messages removed` | Successful Compacted event (`crates/front/src/state.rs:3194-3203`) | Context change worth retaining inside compaction details. |
| Warning: `compaction failed: {error}`; detail payload | Failed Compacted event (`crates/front/src/state.rs:3204-3208`) | Keep failure and actionable details. |
| Detail: `edited` | Replayed Edit metadata (`crates/front/src/state.rs:3304-3308`) | Usually noise; annotate edit boundary/history details. |
| Detail: `the view was reset` | Explicit authority Reset snapshot (`crates/front/src/view.rs:837-874`) | Transport diagnostic, hide by default. |
| Detail: `dropped: the retry starts over` | Dropped live request output (`crates/front/src/state.rs:3184-3187`) | Consolidate into retry state/attempt details. |
| Detail: `thinking from 1 reply/N replies is no longer sent` | Increased `Attempt.unsent_thinking` (`crates/front/src/state.rs:2916-2926`, `crates/front/src/state.rs:3243-3250`) | Debug detail; not ordinary history. |
| Detail: `another lh process runs this turn; this view cannot stop it` | Cancellation refusal while following (`crates/front/src/state.rs:2936-2941`) | Keep, preferably local transient actionable error. |
| Detail: `stopping · N children still running · cancel again to stop them` | Partial stop (`crates/front/src/state.rs:2943-2949`) | Important state; live status rather than append-only teaching. |
| Detail: `not processed` / `not processed; recovered prompt is in Up history` | Unfenced returned receipt, empty/nonempty body (`crates/front/src/state.rs:2824-2838`) | Keep loss/delivery fact, group batch recovery. |
| Detail: `may have been processed; spend may have occurred; check before resending` | Fenced returned receipt (`crates/front/src/state.rs:2828-2831`) | Essential safety/integrity information. |
| Detail: `the prompt is back`; `returned N queued prompts`; `full returned prompts are in Up history` | Legacy return presentation / overflow (`crates/front/src/state.rs:2842-2875`, `crates/front/src/view.rs:919-927`) | Keep availability/overflow, avoid per-event redundant lines. |
| Turn-end detail: `{duration} · tokens/cache/speeds · cost`, optionally `cancelled`, `failed: {name}`, `approval required` | Done, measured invocation ms; exact token statistics only if complete (`crates/front/src/state.rs:2878-2913`, `crates/front/src/state.rs:3309-3327`) | Keep compact summary; add ended-at, scope labels, details. |
| Detail: `Done.detail`, error's formatted facts | Done or `Core::fail/finished` with facts (`crates/front/src/state.rs:3336-3338`, `crates/front/src/state.rs:2607-2612`, `crates/front/src/state.rs:3400-3414`) | Often essential; nested expandable diagnostic preserves evidence. |
| Detail: `the conversation holds files: ctrl-g removes them` | Finished error has Files fact (`crates/front/src/state.rs:3415-3420`) | Keep repair, use effective action hint. |
| Arbitrary Detail notice / Event::Note.content | Runtime/host live note; sequence-filtered authority Detail notices (`crates/front/src/state.rs:3176`, `crates/front/src/view.rs:420-445`, `crates/front/src/view.rs:785-796`) | Cannot globally classify arbitrary payload: structured notice category/severity needed. |
| Warning versus Detail authority notice | Warning routed as status, detail as note; repeated sequence suppressed except seq=0 (`crates/front/src/view.rs:420-445`, `crates/front/src/view.rs:785-796`) | Preserve warning visibility; channel policy deserves unification. |
| Window boundary: `N earlier records/rows/bytes … outside this view`; `N earlier rows left this view` | Bounded window origin/dropped metadata; banner/doc decoration, not journal note (`crates/front/src/state.rs:2559-2603`, `crates/front/src/view.rs:561`) | Essential distinction between evicted and removed history; simplify wording, retain readback action. |
| Tool “no result: it may have run” | Unanswered calls after turn end, not Note kind (`crates/front/src/state.rs:2953-2959`) | Essential uncertainty; preserve even folded. |
| Tool status/error/denial/file headline and policy why | Tool result metadata, not arbitrary output dump (`crates/front/src/state.rs:3088-3138`) | Keep non-success, files and policy; tool output stays in artifact. |

Native command feedback (`name/profile/effort/shell/rewind/archive/delete/edit/cache` and failures) generally goes to the expiring `said` status, not persistent history; host-neutral `Event::Note` can differ. Do not silently move all native success feedback into chat during consolidation (`crates/core/src/event.rs:47-51`, `crates/tui/src/state.rs:181-220`, `crates/tui/src/lib.rs:1219-1238`, `crates/tui/src/lib.rs:1534-1540`, `crates/tui/src/lib.rs:1990-2001`, `crates/tui/src/lib.rs:2083`).

### C5. Status/phase/spinner and timer inventory

| Label or indicator | Selection / origin / scope |
|---|---|
| `requested` | Requested event only sets model phase if already active and not cancelling/interruption (`crates/front/src/state.rs:3156-3164`). |
| `generating` | First output event changes existing model phase; includes tool argument output (`crates/core/src/event.rs:23-25`, `crates/front/src/state.rs:3165-3169`). |
| `thinking` | Reasoning handler writes internal activity, only before text; top phase/phase_word do not read that value (`crates/front/src/state.rs:2962-2973`, `crates/front/src/state.rs:1008-1028`, `crates/front/src/state.rs:3585-3608`). |
| `tooling` / `agenting` | Any pending call / any agent call, overriding model phase. Agent has priority over other calls (`crates/front/src/state.rs:3589-3602`). |
| `working` | Busy inferred from following/since without observed model phase; child fallback; not evidence of active token production (`crates/front/src/state.rs:1023-1025`, `crates/front/src/state.rs:3599-3601`, `crates/front/src/state.rs:4012-4013`). |
| `compacting` | Flag makes working() return compacting; phase_word prioritizes it, native phase can prioritize calls/model first (`crates/front/src/state.rs:1009-1011`, `crates/front/src/state.rs:1102-1108`, `crates/front/src/state.rs:3585-3603`). |
| `retrying`, `cancelling`, `interrupting` | Internal activity strings used by transitions/guards, not explicit choices in rendered phase selection (`crates/front/src/state.rs:3265-3268`, `crates/front/src/state.rs:3158-3161`, `crates/tui/src/state.rs:2232-2240`, `crates/front/src/state.rs:3585-3603`). |
| Approval `?`, hints, `approval required` | Strip first pending question; spinner suppressed while any ask waits; outcome label after Done (`crates/front/src/state.rs:968-990`, `crates/front/src/state.rs:3620-3625`, `crates/front/src/state.rs:2907`). |
| `unavailable` child | Spending adapter emits unavailable when facts unknown, but native converts unknown busy to false and filters child away (`crates/host/src/session/spending.rs:172-181`, `crates/tui/src/worker.rs:183-188`, `crates/front/src/state.rs:4001`). |
| Top spinner `⢄ ⢂ ⢁ ⡁ ⡈ ⡐ ⡠` | 80ms frame from turn elapsed, absent during approval; static first frame if no elapsed (`crates/front/src/state.rs:128-145`, `crates/front/src/state.rs:3620-3625`). |
| Running tool / agent-call spinner | Per-call elapsed; regular frames except agent calls use `⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧` (`crates/front/src/state.rs:1660-1716`). |
| Child strip spinner | Agent frames indexed by **parent turn elapsed**, not child elapsed; child clock separately uses child start (`crates/front/src/state.rs:4008-4019`). |
| Picker running `⢄`, done `✓`, current `*`, selected `›` | Static markers, current takes precedence over running/done (`crates/front/src/pick.rs:12-17`, `crates/front/src/pick.rs:275-287`). |
| Title `waiting` / `running` / `finished` | Shared View title from approvals/busy/ended. Native Terminal title only program/name, so does not reuse those suffixes (`crates/front/src/view.rs:768-781`, `crates/tui/src/terminal.rs:108-114`). |
| Status `auto`, `HTTP allowed`, `log failed · reopen` | Policy flags / fault; high-priority tokens (`crates/front/src/state.rs:3788-3808`, `crates/core/src/authority.rs:88`). |
| `cache warm scheduled`, `cache warming`; context counts / `unknown ctx`; price | Warming state, last inference usage, merged spend; not request-generation progress (`crates/front/src/state.rs:3734-3786`). |
| Outcome `cancelled`, `failed: …`, `approval required`; shared `turn finished`, transport labels | Done summary and exported accessibility/connection labels (`crates/front/src/state.rs:2904-2913`, `crates/front/src/projection.rs:294-313`). |

| Timer / displayed quantity | Starts / source | Stops, resets, limitations |
|---|---|---|
| Top rule / `Ui.turn.elapsed_ms` | `Core.since` on local/native start or generic View running observation; native replay substitutes `Facts.started_ms` converted to local Moment (`crates/front/src/view.rs:906-915`, `crates/tui/src/state.rs:314-337`, `crates/front/src/view.rs:716-719`) | Core end_turn clears since; adopting changed run/incarnation clears; same-run snapshot preserves it. Top truncates seconds; narrow layout loses phase before clock (`crates/front/src/state.rs:923-928`, `crates/front/src/view.rs:798-819`, `crates/front/src/view.rs:852-866`, `crates/front/src/state.rs:3585-3625`). |
| Done duration | Runtime `Done.ms`, total invocation including preflight (`crates/core/src/wire.rs:429-439`) | Immutable end summary, tenths under minute. Not necessarily equal observed live timer (`crates/front/src/state.rs:2878-2880`). |
| Done ended-at | Optional Unix ms already in redacted Done (`crates/core/src/wire.rs:437-439`) | Dropped by `..` destructuring in front; no visible completion datetime (`crates/front/src/state.rs:3309-3316`). |
| Live tool duration | `Call.since=now` when assistant call announced, not an explicit runtime tool-start (`crates/front/src/state.rs:533-550`, `crates/front/src/state.rs:3040-3083`) | Removed on result; includes waiting behind earlier calls and approval, not just execution (`crates/front/src/state.rs:3071-3083`, `crates/front/src/state.rs:1690-1693`). |
| Completed tool duration | ToolResult.elapsed_ms; displayed ≥100 ms (`crates/front/src/state.rs:3121-3138`) | Fixed per result; can jump from larger live wait timer to smaller execution duration. |
| Fold header tool duration | Sum completed result elapsed + every outstanding call's elapsed (`crates/front/src/state.rs:1833-1843`, `crates/front/src/state.rs:1674-1680`) | Group boundary resets; sum-of-call clocks, **not block wall time**, can double count queue/parallel intervals (`crates/front/src/state.rs:1899-1930`, `crates/front/src/state.rs:2034-2051`). |
| Thought row / group thinking | Completed successful Attempt, positive reasoning count, output/answer first-token difference ≥1000ms (`crates/front/src/state.rs:3251-3263`, `crates/core/src/wire.rs:2243-2250`) | No row for missing reasoning usage/spans, subsecond interval, or failed attempt; separate group sum/count (`crates/front/src/state.rs:1872-1897`, `crates/front/src/state.rs:2096-2104`). |
| Decode speed (`/s`, `~` measured) | Provider speed preferred; otherwise output span, or answer span and output minus reasoning tokens; first token subtracted (`crates/core/src/wire.rs:2224-2241`, `crates/front/src/state.rs:44-49`) | Burst under rate threshold gives no rate; accumulated in usage, reset turn total on Started (`crates/core/src/usage.rs:340-342`, `crates/front/src/state.rs:3237-3242`). |
| Encode speed | Provider timing when supplied; no generic client TTFT-derived encode rate (`crates/core/src/wire.rs:2224-2241`, `crates/front/src/state.rs:2894-2901`) | Fixed attempt data, aggregate turn rate. |
| Child elapsed | `started_ms` → native clock Moment, then now-since (`crates/tui/src/worker.rs:180-189`, `crates/front/src/state.rs:4014-4019`) | Hidden when child not busy; latest child turn start, not agent lifetime. Parent elapsed controls spinner independently. |
| Spinner cadence / redraw | 80ms policy frames; native `tick` uses since; physical draw ceiling ~16.7ms (`crates/front/src/state.rs:134-145`, `crates/tui/src/state.rs:398-410`, `crates/tui/src/lib.rs:81`, `crates/tui/src/lib.rs:478-529`) | Animation dirty detection tied to parent since; child-only repaint issue F1 below. |
| Temporary native command feedback | `said` expiration four seconds from last owned appended text (`crates/tui/src/state.rs:113`, `crates/tui/src/state.rs:181-220`) | Expires only if current suffix still matches; not general status expiry. |
| Second press / double click | 1000ms injected model clock (`crates/front/src/router.rs:54-76`, `crates/tui/src/state.rs:108`, `crates/tui/src/state.rs:489-500`) | No-op/key identity and painted-consent guards for keyboard; same cell for picker click. Not progress timers. |
| Input escape deadline / frame follow / reconnect | 30ms sequence ambiguity; followed-turn polling 250ms; native reconnect uses physical clock (`crates/tui/src/input.rs:15`, `crates/tui/src/lib.rs:79`, `crates/tui/src/lib.rs:1375-1382`) | Host scheduling, not inference/turn duration; keep separate in refactor. |
| Warming timing diagnostics | `cache_diagnostic` passes injected now to warming status, reports cumulative warming requests/usage separately (`crates/front/src/state.rs:51-68`) | No substitution for last inference context/speed. Preserve this existing separation. |

### C6. Menus, pickers, overlays and secondary surfaces

| Surface | Layout / driving / implementation |
|---|---|
| Slash command completion | `Kind::Command`, leading slash, in-draft filter, up/down/enter/tab/esc; below prompt, eight-item cap (`crates/front/src/pick.rs:34-44`, `crates/front/src/state.rs:845-863`, `crates/front/src/state.rs:4063-4077`). |
| Command palette | `Kind::Palette` over nonempty draft, same picker renderer and filter-in-draft; empty draft opens ordinary slash command list (`crates/front/src/state.rs:774-831`, `crates/front/src/router.rs:393-450`). |
| Session picker | `Kind::Argument`, tree based on Choice.depth, fold state local to Pick instance, current ancestry opened, filtering flattens tree (`crates/front/src/pick.rs:58-121`, `crates/front/src/pick.rs:147-177`, `crates/host/src/view.rs:455-513`). |
| Profile / effort / rewind argument picker | Same `Kind::Argument`, host choices; argument text may include spaces; bare commands trigger lookup (`crates/front/src/state.rs:794-804`, `crates/front/src/router.rs:470-478`, `crates/host/src/view.rs:393-452`). |
| Mount/snippet completion | Native host resolves `$` word and lists or expands; portable `Kind::Snippet`; PAGE has snippets=false (`crates/tui/src/state.rs:262-292`, `crates/front/src/router.rs:487-512`, `crates/front/src/router.rs:42-51`). |
| Tool details | Inline history fold with lazy source replay, not modal; native preserves clicked header screen position (`crates/front/src/state.rs:2139-2209`, `crates/front/src/state.rs:2230-2368`, `crates/tui/src/state.rs:455-466`). |
| Runtime approval | Pinned strip above input; first question with queued count/details; clipping reserves hint row and validates actual presentation (`crates/front/src/state.rs:968-1060`, `crates/front/src/state.rs:4045-4221`, `crates/front/src/view.rs:138-174`). |
| Local cost confirmation | Same strip but fixed y/n/Esc; closes picker, distinct command payload and consent semantics (`crates/front/src/state.rs:968-978`, `crates/front/src/state.rs:4661-4689`). |
| Busy child strip / latest link | Not menus: pinned child rows and scroll-return action (`crates/front/src/state.rs:3994-4043`, `crates/front/src/state.rs:4100-4139`). |
| Help / cache / full approval / transcript / artifact | Pager or native text-view path, terminal lent; not a shared full-screen menu. Native transcript pages the owner's current messages one at a time using the inert conversation-editor rendering, including roles/calls/attachments; it is not a screenshot of folded rows (`crates/tui/src/lib.rs:1820-1872`). |
| Conversation editor / draft editor | External program; conversation structured format, draft-only while turn active; edit retry/preview paths native (`crates/tui/src/lib.rs:1793-1805`, `crates/tui/src/lib.rs:1910-2052`, `crates/tui/src/edit.rs:1-50`). |
| Startup view | Temporary native frame with starting-runtime message while background open/validation runs (`crates/tui/src/lib.rs:215-239`). |

### C7. Trees and folds: actual sharing

| Rendering | Data/state, visuals, interactions | Shared with other tree? |
|---|---|---|
| Tool groups | Group/Details + `opened` + row-id folds + source replay; `▸/▾`, `├/└`, grid stem continuation; header toggle, artifact click separate only by row kind (`crates/front/src/state.rs:568-617`, `crates/front/src/state.rs:1931-2114`, `crates/front/src/state.rs:2139-2209`, `crates/front/src/grid.rs:763-816`) | Shared across front consumers, **not** sessions' tree implementation. |
| Sessions | Flat preorder Choice.depth + `Pick.open` BTreeSet + `parent/parents/folding/matches`; `▸/▾` + spaces; left/right folding, whole-row click selects (`crates/front/src/pick.rs:47-177`, `crates/front/src/state.rs:4181-4196`) | Shared picker filtering/rendering with other menus; not tool replay/fold code. |
| Agents | Flat busy-only pinned rows with spinner/name/status; hierarchical IDs reduced to last component for label (`crates/front/src/state.rs:3994-4032`, `crates/tui/src/worker.rs:180-189`) | No folding or tree widget shared with either. |
| Compaction | Ordinary notes + Markdown summary (`crates/front/src/state.rs:2989-3000`, `crates/front/src/state.rs:3194-3209`) | No fold support. |
| Markdown lists / quotes / tables / fences | Semantic rows, nesting/depth, grid layout; no user fold model (`crates/front/src/line.rs:95-132`, `crates/front/src/grid.rs:763-818`) | Share primitive row/layout only; not application trees. |

**Proposal:** one tree interaction/layout layer (stable node key, parent, children/loading, expansion, selection/focus, branch hit, semantic action); adapters supply tool-detail reads, session facts and agent state. Share behavior and glyph/spacing/hit geometry, not ownership of runtime tools or journal data. Lazy source replay and authority controls must remain independent (`crates/front/src/state.rs:2230-2368`, `crates/front/src/view.rs:138-174`).

## D. A coherent timer and phase model

### What the client actually knows today

1. **Durable:** Started has wall-clock start, Attempt has total ms/retry delay/output and answer spans/usage/provider timings, tool results have optional elapsed, and Done has invocation duration and optional completion Unix ms. Front uses only a subset (`crates/core/src/wire.rs:223-246`, `crates/core/src/record.rs:283-307`, `crates/core/src/wire.rs:429-439`, `crates/front/src/state.rs:3121-3138`).
2. **Ephemeral:** requested, first output/generating, reasoning presence, text, compaction/retry/reset events. `Reasoning.elapsed_ms` is received but discarded by `Event::Reasoning { .. } => think()`. There is no general request identity/phase timestamp in the top-level phase messages (`crates/core/src/event.rs:20-56`, `crates/front/src/state.rs:3153-3186`).
3. **Observed rather than authoritative timing:** generic `View::running` starts at the moment the view hears work; native seed explicitly repairs from `started_ms`. Same-run snapshot preserves the existing clock, but different run/incarnation clears it (`crates/front/src/view.rs:798-819`, `crates/front/src/view.rs:852-866`, `crates/front/src/view.rs:906-915`, `crates/tui/src/state.rs:314-337`). Native followed Started also repairs directly from its recorded wall clock (`crates/tui/src/state/transcript.rs:10-17`).
4. **Agent phase is lossy:** facts expose only working/tooling/agenting; descendants are polled boundedly and can be unknown. The native adapter flattens unknown to not-busy, and shared `Ui` has no agent roster (`crates/runtime/src/owner/read.rs:473-480`, `crates/host/src/session/spending.rs:13-26`, `crates/tui/src/worker.rs:183-188`, `crates/front/src/projection.rs:317-342`).
5. **Not equivalent quantities:** turn elapsed, observed call age, actual result execution time, sum-of-call ages, first-reasoning-to-first-answer, and full invocation duration are different. They should not silently replace one another (`crates/front/src/state.rs:1674-1694`, `crates/front/src/state.rs:1833-1843`, `crates/core/src/wire.rs:2243-2250`, `crates/core/src/wire.rs:435-439`).

### Proposed contract — one model, not one misleading clock

Proposal grounded in the mismatches above: retain scope and uncertainty explicitly; frontend formats/animates but never invents phase transitions. Use stable `(authority, session, turn, request-attempt, call)` identities as appropriate, monotonic elapsed anchors within an authority lifetime, and Unix timestamps only for human datetime/history. Do not subtract Unix clocks across hosts as an execution duration; the native adapter's wall-to-Moment repair is a present compatibility point to replace deliberately (`crates/tui/src/state.rs:334-335`, `crates/tui/src/worker.rs:188`).

| Entity | Proposed data / timer | Runtime emission required or already available |
|---|---|---|
| Session/agent | `Idle | Active(turn) | Unavailable(last_known)`; parent identity, display name and last observation revision | Extend current roster/facts, preserve unknown instead of bool collapse (`crates/core/src/projection.rs:62-99`, `crates/tui/src/worker.rs:183-188`). |
| Turn | Immutable start, phase, end result, wall-clock ended-at, elapsed including queue/preflight clearly defined | Started/Done already provide start/end material; include stable run start and current elapsed in snapshots/status. Render `Done.at_ms` already available (`crates/core/src/wire.rs:223-246`, `crates/core/src/wire.rs:429-439`, `crates/core/src/event.rs:82-119`). |
| Request attempt | Queued/preflight/requested/awaiting first output/thinking/generating; request start, first output, first answer, end, retry due, usage completeness | Add attempt identity + explicit phase transitions/time anchors; current Requested/Generating lack these. Preserve existing Attempt spans for final measurements (`crates/core/src/event.rs:21-32`, `crates/core/src/record.rs:283-307`). |
| Tool call | Announced → queued → approval wait → running → done/failed/cancelled/unknown; announced, execution start/end | Need explicit tool execution start/end and queued/approval intervals; current client stamps all announcements locally and later switches to result elapsed (`crates/front/src/state.rs:3040-3083`, `crates/front/src/state.rs:3121-3138`). |
| Agent turn | Same turn/request/tool status as parent; no special vague “working” vocabulary | Facts must retain provider-request phase, not derive only from pending call; use same Status type in roster (`crates/runtime/src/owner/read.rs:473-480`). |
| Compaction | A maintenance operation with its own request attempt and result, linked to interrupted turn and display/history boundary | Need stable operation ID, summary/history references and operation interval; current Compacting/Compacted only carries completion count/failure (`crates/core/src/event.rs:40-46`). |
| Group summary | Wall span first start→last completion, with optional explicitly named “tool work” sum | Need retained group boundaries/tool intervals; no unlabelled sum substituted for elapsed (`crates/front/src/state.rs:1674-1680`, `crates/front/src/state.rs:1833-1843`). |

Proposed phase vocabulary:

| Phase | Meaning / display policy |
|---|---|
| `queued` | Accepted, not executing; show queue age, not token-generation spinner. Grounded in current accepted/pending presentation (`crates/front/src/machine.rs:142-146`, `crates/front/src/state.rs:1719-1731`). |
| `requested` / `waiting_first_output` | Request handed to transport / waiting for first output; preserve exact transport distinction only if runtime knows it (`crates/core/src/event.rs:21-25`). |
| `thinking` | Explicit reasoning evidence only; absence is unknown, not zero thinking (`crates/core/src/event.rs:29-32`, `crates/core/src/wire.rs:2243-2250`). |
| `generating` | Answer/tool-argument production, optionally separate subtype; current first-output signal covers all (`crates/core/src/event.rs:23-25`). |
| `running_tool` / `waiting_approval` | Distinct measured execution versus human wait; current pending-call age combines them (`crates/front/src/state.rs:1660-1706`, `crates/front/src/state.rs:3525-3564`). |
| `retrying` | Explicit attempt failure + retry due; show countdown/delay and next attempt, not “working” (`crates/front/src/state.rs:3265-3268`). |
| `compacting` | Maintenance phase with progress evidence and nested summary; current flag exists (`crates/front/src/state.rs:3188-3209`). |
| `cancelling` / `waiting_children` | Accepted stop versus descendants still running; display control semantics, not completion (`crates/front/src/state.rs:2943-2949`, `crates/front/src/state.rs:3158-3161`). |
| `idle`, `done`, `failed`, `cancelled`, `unavailable` | Terminal result and observation availability are distinct axes; a transport loss does not mean cancelled (`crates/core/src/event.rs:201-238`, `crates/tui/src/worker.rs:1-2`). |

**Frontend proposal:** primary top clock always says turn elapsed; selected phase may additionally show phase age (wait 4s, retry in 2s). Tool row shows executing duration only after a real execution start; queued age labelled separately. At completion show local datetime from ended-at plus total elapsed. Refresh animation from `now`, not parent turn existence; only animate if phase warrants it. Unknown timing renders unknown, not an invented zero. Keep reasoning tokens and “time until answer” separate from claims about provider compute (`crates/front/src/state.rs:4008-4019`, `crates/front/src/state.rs:3585-3625`, `crates/core/src/wire.rs:2243-2250`).

### Compaction observation nuance

The native path is intentionally asymmetric: an Edit observed while **not working** triggers reload, but an Edit of this view's own running turn (compaction) keeps displayed rows. A later seed/reopen/revision change can therefore remove old messages that were initially still visible. This is a stronger explanation of “after automatic compaction” than claiming every live Edit immediately erases native history (`crates/tui/src/lib.rs:931-949`, `crates/tui/src/lib.rs:1413-1460`). A stable chronological-history design needs an explicit protocol distinction between **request context** and **display history**; it cannot be implemented by retaining stale source-fenced rows forever (`crates/core/src/event.rs:99-118`, `crates/front/src/replay.rs:7-9`).

## E. Structural problems ranked by payoff

| Rank | Problem / evidence | Simpler design and expected payoff |
|---|---|---|
| 1 | **Duplicated status interpretation and independent clocks.** `phase_word`, `phase`, `working`, arbitrary activity strings, native drain's repair, descendant facts and separate busy flags all decide parts of “running” (`crates/front/src/state.rs:1008-1028`, `crates/front/src/state.rs:1102-1108`, `crates/front/src/state.rs:3585-3625`, `crates/tui/src/lib.rs:1062-1068`, `crates/runtime/src/owner/read.rs:473-480`). | One typed Status projection with per-scope timing/phase and unknown; all views consume it. Highest leverage for complaints 1, 7, 8, 12, 19 and child-only failures. Preserve current accounting independence. |
| 2 | **Two host event/control paths.** Shared reducer exists, yet TUI handles Message variants and directly edits queues/agents/warming/identity/clock; generic apply has its own authority/status handling (`crates/front/src/machine.rs:286-479`, `crates/front/src/view.rs:255-475`, `crates/tui/src/lib.rs:952-1069`). | Native adapter translates to shared events/effects; leave terminal I/O and editor/session host work outside. Consolidate incrementally with trace-equivalence tests, not an adapter rewrite plus state redesign in one step. |
| 3 | **Two tree implementations and a third flat agent strip.** Tool groups couple source replay to rendering; sessions embed ancestry/folding/filtering inside Pick; agents have no tree (`crates/front/src/state.rs:1931-2209`, `crates/front/src/pick.rs:83-177`, `crates/front/src/state.rs:3994-4032`). | One tree state + layout/hit/focus API with stable node IDs and asynchronous children. Separate tool replay adapter from widget. Solves branch clicks, spacing, keyboard folding, session/agent hierarchy. |
| 4 | **Palette state lives in draft.** Query is prompt substring and argument launch overwrites draft (`crates/front/src/state.rs:774-831`, `crates/front/src/router.rs:393-450`). | One menu surface owns independent query, selection and argument editor; draft immutable while open. Reuse command schema/choices, no extra prompt emulation. |
| 5 | **Command grammar is prose; knowledge also lives in routing/host capabilities.** HELP drives usages/entries/parse; four argument-picker commands named in two paths; profile/archive/delete exclusions based on capability struct equality (`crates/core/src/command.rs:28-67`, `crates/core/src/command.rs:144-165`, `crates/front/src/router.rs:25-31`, `crates/front/src/router.rs:435-447`, `crates/front/src/router.rs:470-478`). | Typed command table: name/aliases, argument kind, omission behavior, capabilities, effect, risk/confirmation, description. Derive help/discovery/parser; keep one keymap table rather than replacing existing configurable bindings. |
| 6 | **State/render/replay are deeply interleaved.** `state.rs` contains folding, Markdown stream lifecycle, bounded memory, queue recovery, status/approval/menu layout, banners/frame, and tests; mutable presentation caches in frame can change interaction geometry (`crates/front/src/state.rs:1112-1658`, `crates/front/src/state.rs:1931-2368`, `crates/front/src/state.rs:2628-2798`, `crates/front/src/state.rs:4045-4728`). | Split by stable responsibility: transcript projection/window+replay; prompt/queue; menu/tree; status; layout/presentation. Do not split mechanically into files while retaining one huge public mutable bag. Small typed owners and derived views remove inconsistent combinations. |
| 7 | **Geometry recomputed from text rather than emitted by layout.** Badge hit scans rule chars; native mouse calls pinned again; tools use row-id map and pick uses separate at() calculation (`crates/front/src/state.rs:3673-3691`, `crates/tui/src/state.rs:468-469`, `crates/front/src/pick.rs:211-219`, `crates/front/src/state.rs:4181-4196`). | Render one immutable presentation with exact cell/region hits, semantic tree targets and authority paint receipt. Pointer routes against last painted presentation, not newly recomputed state. Preserve approval guards. |
| 8 | **History conflates conversation, diagnostics and current context.** Notes include reset/retry/resume/edits; owner display is edit-aware; native own-compaction path retains rows until reload (`crates/front/src/state.rs:2989-3000`, `crates/front/src/view.rs:872-873`, `crates/tui/src/lib.rs:931-949`). | Typed history nodes with collapsible maintenance/recovery/diagnostic children, separate chronological display API from model context. Let warnings remain actionable; routine debug events off by default. |
| 9 | **Public state bags allow bypassing transitions.** Direct assignments to agents/children/warming/log_failed and emergency activity/since repair; Core/View end_turn distinction easy to misuse (`crates/tui/src/lib.rs:1027-1068`, `crates/front/src/state.rs:923-928`, `crates/front/src/view.rs:876-879`). | Make invariants private within owning types; shared reducer is normal mutation entry. Derive cached presentation rather than storing redundant semantic booleans wherever possible. |
| 10 | **Legacy/dead-code risk, not proven dead product paths.** `:compact` / `:` docs remain despite slash grammar; tool-kind fallback treats unknown tool as shell, and aggregate headers always Shell/Done (`crates/tui/src/state.rs:1`, `crates/front/src/state.rs:2991`, `crates/front/src/line.rs:73-80`, `crates/front/src/state.rs:599-608`). | Remove stale comments; add explicit UnknownTool/Group semantics if needed. Do not delete callable replay/host paths simply because similar portable paths exist: no dead-code proof was established in this read-only pass. |

### File size: avoid a misleading “6995 lines of production” claim

`state.rs` is 6995 lines, but a large section is tests starting around line 4730. Similarly `tui/state.rs` has production primarily before its test helpers around line 570; `tui/lib.rs` has substantial tests after ~2110. The problem is production **responsibility coupling**, not counting tests as product complexity (`crates/front/src/state.rs:4733`, `crates/tui/src/state.rs:577`, `crates/tui/src/lib.rs:2112`). `machine.rs` and `router.rs` already offer useful reducer/action seams; preserve and complete them rather than start from an empty UI framework (`crates/front/src/machine.rs:65-239`, `crates/front/src/router.rs:55-146`).

### Tests: what exists and what to add

| Existing evidence read | Intended behavior / limitation |
|---|---|
| Portable detail replay and source/budget tests | Fake-owner literal rows; fragmented reads; import/rebase/eviction; preserve ownership/bounds during tree work (`crates/front/src/detail_tests.rs:1-60`, `crates/front/src/state.rs:5195-5220`, `crates/front/src/state.rs:6200-6338`). |
| Native folded-block test + PTY smoke | Existing test explicitly wants header to stay where clicked; PTY also asserts `$` tool prefix. Both must change intentionally for complaints 5/6 (`crates/tui/src/state.rs:2253-2275`, `crates/lh/tests/binary/tui.rs:1232-1257`). |
| Request phase/reset tests | Requested→generating, tool-only generation, cancellation/reset stops phase; useful but not a unified timer model (`crates/tui/src/state.rs:2165-2250`). |
| PTY spinner repaint performance | Held local fake provider + injected clock, ≤3 cell-writing rows per tick. Preserve narrow repaint performance with new widget (`crates/lh/tests/binary/tui.rs:1775-1808`). |
| Independent output observer | Literal synchronized-output bytes and bounded capture; do not weaken to assert only internal state (`crates/front/src/observer_tests.rs:1-62`). |
| Offline scenarios | Retry→success, child spawn+wait, cancellation specify requests/records/results, not pointer regions/menu UX (`tests/scenarios/retry-then-success.json:1`, `tests/scenarios/child-spawn-and-wait.json:1`, `tests/scenarios/cancel-mid-stream.json:1`). |

**Proposed targeted regressions (not run):** (1) multiline draft wheel under prompt/menu/body; (2) expand at latest versus scrolled header, including async refill; (3) branch-gutter click versus artifact activation; (4) parent idle with busy/unknown child; (5) nested same-leaf-name agents; (6) palette arguments with draft/cursor/suffix untouched; (7) wide/combining/`─` session badge hit geometry; (8) short-screen picker retains selected row and click index; (9) per-phase timers through replay/reconnect/approval/retry/compaction and no-reasoning provider; (10) ended-at UTC/local formatting from supplied times; (11) six-prefix collision/ambiguous lookup; (12) compaction chronology stable across own/live/other-view/reopen. These directly cover branches implicated above, rather than blanket full-suite reassurance (`crates/tui/src/state.rs:471-548`, `crates/front/src/state.rs:4371-4393`, `crates/front/src/router.rs:393-450`, `crates/tui/src/lib.rs:931-949`).

## F. Additional findings, ranked

Source-established findings are separate from hypotheses below. No runtime reproduction or Rust build was performed.

| Rank / severity | Finding and concrete code path | Proposed correction / narrow test |
|---|---|---|
| F1 — high, liveness | **F:** busy child can have frozen timer/spinner after parent idle. `sleep()` wakes every SPIN for busy agents, but dirty tick is `State::tick()` which returns None without parent since. Child spinner also uses parent elapsed or zero. Unchanged spending snapshots do not dirty the UI (`crates/tui/src/lib.rs:497-499`, `crates/tui/src/lib.rs:1375-1382`, `crates/tui/src/state.rs:408-410`, `crates/front/src/state.rs:4008-4019`, `crates/tui/src/lib.rs:1027-1034`). | Animation scheduler derives dirty deadlines from all visible live nodes, indexed by now/child elapsed. Test idle parent + stable busy child, advance test clock, no external events. This is a specific fresh manifestation of complaint 1 beyond observed request-state transitions. |
| F2 — high, visibility | **F:** unknown descendant becomes invisible/not-running. Spending preserves `busy: Option<bool>` and unavailable label, but `agent_row` changes it to bool with `== Some(true)`, then renderer filters false (`crates/host/src/session/spending.rs:19-25`, `crates/host/src/session/spending.rs:172-181`, `crates/tui/src/worker.rs:183-188`, `crates/front/src/state.rs:4001`). | Preserve KnownIdle/Active/Unavailable; show stale/unknown roster state and incomplete count. Test facts read failure after known running child, don't pretend it stopped. |
| F3 — high, draft integrity | **F:** palette Enter on profile/effort/session/rewind replaces a nonempty draft with `/command `; palette Tab inserts `/command` at cursor into existing draft instead of a standalone command surface (`crates/front/src/state.rs:780-792`, `crates/front/src/router.rs:407-447`). | Independent menu buffer and saved draft/cursor, explicit argument-entry stage. Literal test draft `left|right`, run each argument-taking command then cancel: original must remain unchanged. This is more than inability to type arguments. |
| F4 — medium, geometry | **F:** badge hit uses char indices, but render positions use terminal column widths. Wide characters/combining marks produce wrong target span; literal `─` inside a session name also terminates backward scan early (`crates/front/src/state.rs:3673-3691`, `crates/front/src/state.rs:3943-3952`). | Layout emits exact badge span; no reverse parsing. Test `界`, combining-accent name, and name containing rule glyph at real screen columns. |
| F5 — medium, semantic contract | **F:** every tool-group header is classified `Call { tool: Shell, status: Done }` unless attention, including a live group of MCP/agent calls. `DocRow` faithfully exports that misleading kind (`crates/front/src/state.rs:599-608`, `crates/front/src/state.rs:1683`, `crates/front/src/projection.rs:168-177`). | Explicit Group node with aggregate running/attention and child tool types; do not overload a completed shell row. Test projected live agent-only and mixed headers, not only text. |
| F6 — medium, selection visibility | **F:** short-screen overflow removes picker rows from the end while keeping original selection/window mapping; selected row is generally at bottom of window, so it can be trimmed while Enter still chooses it (`crates/front/src/pick.rs:263-267`, `crates/front/src/pick.rs:275-276`, `crates/front/src/state.rs:4081-4088`). | Compute final picker height first, then ask Pick for a window that includes selection, use same geometry for hits. Test constrained height, selection beyond first, approval + multiline draft. |
| F7 — medium, identity UX | **F:** native agent label is only final path segment, so `root/a/review` and `root/b/review` look identical; roster sorting likewise compares leaf name after busy (`crates/tui/src/worker.rs:181-185`, `crates/tui/src/worker.rs:899`, `crates/front/src/state.rs:4010-4013`). | Render tree ancestry or shortest unique relative labels while preserving canonical targets. Test duplicate leaf names in separate subtrees. |
| F8 — medium, discovery | **F:** session candidate roots are modification-time truncated before active-tree ranking; sufficiently old still-running root can be omitted altogether. Limits are not surfaced by sessions choice-building (`crates/host/src/session/list.rs:218-235`, `crates/host/src/view.rs:455-499`). | Reserve active/attention roots in bounded discovery and expose “more/incomplete” with paging/search; do not silently imply inventory completeness. Test >64 roots with older active parent. Boundary concern, not a serve/web audit. |
| F9 — medium, ineffective repair hint | **F:** file recovery always teaches `ctrl-g`, although editor binding is configurable and PAGE has editor=false (`crates/front/src/state.rs:3415-3420`, `crates/core/src/keys.rs:318`, `crates/front/src/router.rs:42-51`). | Effective-action hint plus host-capability-specific alternative. Test rebound/unbound EditorOpen and PAGE file failure. |
| F10 — medium, missing billing disclosure | **F:** cost() returns None when no component was priced, even if unpriced=true. Status explicitly considers unpriced but extends with None, so all-unknown spend can show no cost at all (`crates/core/src/usage.rs:353-361`, `crates/front/src/state.rs:3754-3778`). | Render “cost unknown” if pricing requested and spend unmeasured; reserve blank for disabled/not-applicable/no exchange. Test unpriced-only and mixed lower bound, keep economic accuracy. |
| F11 — low/medium, command documentation | **F:** `/session` help promises ID/name/profile, but resolver fallback compares recorded name, not profile; no profile fallback is present in TUI resume path (`crates/core/src/command.rs:58`, `crates/host/src/session/id.rs:90-105`, `crates/tui/src/lib.rs:1774-1791`). | Remove claim or define explicit unique-profile selection/ambiguity policy. Test named profile shared across sessions if behavior is added. |
| F12 — low, state visibility | **F:** current session's `*` suppresses running/done picker glyph; running text still exists in detail, which can clip away (`crates/front/src/pick.rs:281-302`, `crates/host/src/view.rs:478-482`). | Independent current/phase indicators with priority-aware layout, avoid duplicate full-word+glyph noise. Test narrow current-running choice. |
| F13 — low/medium, structured phase inconsistency | **F:** phase_word prioritizes compacting, while phase prioritizes outstanding calls/model then working; reasoning/retrying/cancelling strings aren't selected by either general renderer. These functions can disagree for representable states (`crates/front/src/state.rs:1008-1028`, `crates/front/src/state.rs:3585-3608`, `crates/front/src/state.rs:3265-3268`). | One derived typed status, invariant tests for every valid state; avoid merely harmonizing string precedence while contradictory states remain mutable. Reachability of each compacting-plus-call combination needs targeted test. |

### Hypotheses / risks needing verification, not established exploitability or reproduced bugs

| Priority | Hypothesis and evidence | How to settle |
|---|---|---|
| H1 | **H:** ordinary history/picker clicks can act on recomputed controls rather than last visible frame during worker updates/resize; mouse calls `pinned()` again and row IDs come from Local, while approval alone has explicit painted-target guard (`crates/tui/src/state.rs:468-469`, `crates/tui/src/lib.rs:566-591`, `crates/front/src/view.rs:138-174`). | Trace last paint + pending update + click before next paint; assert non-consent actions target displayed item. Do not claim approval bypass: explicit consent fencing exists. |
| H2 | **H:** same-cell double click can activate a different picker item after list/filter/layout replacement because click memory is cell/time, not picker revision/item identity (`crates/tui/src/state.rs:489-500`, `crates/tui/src/state.rs:539-545`). | Replace picker between clicks under test clock; verify reset/selection semantics. Bind gesture to picker revision + stable choice. |
| H3 | **H:** late Text/Compacted can restore Core.activity after Done if they reach Core directly; Requested/Generating have stronger guards than Text. Native cursor/epoch fences may prevent production ordering (`crates/front/src/state.rs:3156-3174`, `crates/front/src/state.rs:3194-3198`, `crates/tui/src/worker.rs:35-59`, `crates/tui/src/lib.rs:894-910`). | Test complete authority/native trace ordering with old run live batches. Keep run identity at phase event boundary; no claim that stale provider text is presently accepted across authority fences. |
| H4 | **H:** repeated truncation/replay of a group with many calls may overstate “elapsed” even more severely than normal parallel sum; current known metric already sums call ages, and calls are announced together (`crates/front/src/state.rs:1674-1680`, `crates/front/src/state.rs:3040-3083`). | Literal deterministic two-call serialized trace with approval and result elapsed, compare displayed group sum against documented metric. Do not infer provider compute from UI clock. |

## Scope gaps and handoff

* No code was fixed, no tests run, and no live incidents reproduced; F denotes a source-backed path, not an observed frequency. Proposed regression list above is the next implementation entry point.
* No audit of `crates/serve` or `web/`; WASM/front schema exposure is documented, not actual web component behavior (`crates/front/src/projection.rs:317-350`, `crates/wasm/src/lib.rs:21-64`).
* Need runtime-owner agreement on status/time events, descendant unknown state, and chronological pre-compaction display access. Front cannot reconstruct absent pre-edit messages or discarded request phases (`crates/core/src/event.rs:99-118`, `crates/runtime/src/owner/read.rs:473-480`).
* No proven dead subsystem or Rust memory-unsafety defect identified. “Unsound” findings here concern inconsistent semantics, hidden/unknown work, draft ownership and action geometry, not an assertion of unsafe Rust exploitation.
* Recommended implementation order: independent menu/draft → region/presentation hit geometry → reusable tree → typed runtime status/timing → history/context separation. Preserve bounded source replay, offline test clock discipline, current approval presentation guards and narrow repaint performance (`crates/front/src/replay.rs:1-65`, `crates/front/src/view.rs:138-174`, `crates/lh/tests/binary/tui.rs:1775-1808`).

## New-spine V1 / V2 handoff

- Branch `wt/spine-view`, rebased on `wt/overhaul-spine` at `9b2dcc1` (includes `7edadab`).
- V1: indexed, borrowed `page::lines::Lines` implements `outline::Content<Key>`.
- V2: `paint::paint` adds gutters and cursor style to `Outline::screen()`, padding to height.
- Only front leaves are used: `line`, `markdown`, `width`; no old front state or replay.
- Verification: fmt check, lh-view all-target clippy with `-D warnings`, all 36 lh-view tests,
  and the lh-view wasm32-unknown-unknown check passed offline. No full gate.
- Disk recovery: status/diff, complete file endings and successful compilation showed no truncation.
- No additional target directory was created; the existing target directory was reused.
- Decisions: cursor text uses `Style::Badge`; gutters stay Secondary; padding is below content.
- Narrow call heads wrap overwide state facts below the clipped command, preserving uncertainty.
- Markdown uses the leaf parser; tables show cell text separated by rails, without importing grid.
- Protected files: only `pub mod lines;` was added to page.rs; the other three were untouched.
- Rebase auto-merged lib.rs; Cargo.toml needed semantic deduplication of the lh-core dependency.

### Deferred data and owner changes

- Mixed pricing lacks `UsageTotal.unpriced_tokens`: it cannot show `$1.23 + 45k tok` truthfully.
  Current fallback is the known dollar subtotal plus `unpriced tokens`, never `≥` or a made-up count.
  Add `UsageTotal.unmetered` too: the current unpriced flag conflates missing prices and missing usage.
- history.rs: add a recorded/derived `Kind::Failure.retried` flag (or equivalent wrapper field).
  Successful attempts with no visible reply are absent from the tree. Current labels use only proof
  from later visible work/replies, so such invisible retries cannot be labelled exactly.
- history.rs: a work group's wall span is absent; add `Kind::Work.wall_ms: Option<u64>` supplied
  by the owner. Do not sum execution times or derive a client clock as a substitute.
- page.rs: invalidate failure lines when retried changes, and call lines when policy content changes
  from ask to allow/deny, not just when the decision Option becomes present.
- outline.rs: consider `Outline::invalidate_lines()` preserving folds/cursor/scroll, for local UTC
  offset changes; current line-cache stamps carry only the owner's changes and content width.
- protocol.rs: no change required for these slices; the retry proof belongs in history.
- Speeds and live status animation were not part of V1/V2; no runtime phase/time was invented.

## V3 decisions and gaps

- Live phase/consent/fault lines use a separate, uncollapsed status surface, not new history
  keys: page.rs is limited to the requested policy-stamp fix, and §7 excludes lifecycle chatter.
- `lines::live::Live::new(mirror, at_ms)` captures the client's monotonic observation time;
  later `now_ms` is from the same time domain. Status has no monotonic timestamp of its own.
  Never derive a client delta from `turn_started_unix_ms`, which is a different clock domain.
- Existing Thinking/Saying/Queued content stays sourced from stream/glance; completed Footer
  keeps its compact local-time header and adds the full local end datetime in its folded detail.
- The status surface must be mounted separately from the scrollable outline by future clients;
  this crate has no terminal/DOM compositor or fixed input/status allocation yet.
- Current history/pricing fallbacks stay unchanged while another child adds their missing fields.
- A question received without `Status.call` can only show its opaque `Question.call` id and
  reason; the protocol has no human-readable question label of its own. No label is invented.
- V3b stamps hash rendered policy decision, approval and reason plus result presence; group
  revisions hash child stamps instead of summing arbitrary u64 hashes (which could overflow).
- `Outline::invalidate_lines()` drops only content caches. Call `lay` afterwards; existing rows,
  folds, cursor and scroll remain intact until refreshed. A timezone regression covers this use.
- V3c `paint::Frame` caches painted history and owns the observed live snapshot. `tick(now_ms)`
  updates only the separate status surface. Owner facts, width or layout changes build a new Frame;
  a timer tick never constructs Lines, walks the history index, calls Content, or repaints history.
- The repaint regression counts real Lines header/body calls, checks history allocation identity,
  and preserves the outline cursor/scroll; another test keeps faults/consent with zero history height.
- V3 final checks: fmt check, lh-view all-target clippy `-D warnings`, all 47 lh-view tests,
  and the wasm32-unknown-unknown check passed. No full gate or extra target directories.
- Production source: 2,045 lines total (183 net added); largest file is outline.rs at 546 lines.
  New live/calendar modules are 89/30 lines; paint.rs including the cached Frame is 82 lines.

## V4 composer port inventory and decisions

- `tui/src/edit.rs` is the external-$EDITOR conversation block format/parser: authored messages,
  tool/result ids, attachment references, preserved provider reasoning, validation and roundtrip tests.
  It is not the inline prompt editor. None of its conversation editing or host attachment work is ported.
- `front/src/input.rs` holds key/paste/mouse event values. Composer uses the same core Key/Code as
  the new keymap; decoding, paste framing, mouse input and host events remain outside this value.
- `front/src/prompt.rs` holds the bounded buffer, caret, logical-line and whitespace-word editing,
  sent recall/draft, recovery receipts and replay learning. Ported its line/word conventions, recall
  semantics, adjacent deduplication and one-MiB history bound, plus its editing/recall/limit/model tests.
  Not ported: recovery receipts, staged replay learning, external-editor handoff or manual prompt scrolling.
- Wrapped visual motion ports the old line leaf's word preflight and source caret seams, using the
  existing width::clusters policy. Undo/redo, coalesced typing, directional kill/yank and sticky visual
  columns are requested additions: the old Prompt has no undo or yank implementation to reuse.
- Each prompt is limited to PROMPT_LIMIT. set/paste return Refused::PromptLimit atomically; key returns
  handled/not-handled, with refusal() exposing a refused insertion. No over-limit recalled-buffer exception.
- Recall and combined undo/redo are each capped at 128 entries and one MiB. New typing after undo
  drops redo; any non-typing edit/motion separates typing runs, without time windows or a clock.
- Per the paste contract, LF stays and other control characters (including Tab and CR) are dropped.
  This differs from old clean(), which kept tabs and converted lone CR to LF; a missed Tab key still edits.
- Vertical motion uses the last lay width; before the first lay it uses explicit lines only. Home/End
  retain logical-line meaning. A zero-sized viewport has no drawable cursor; exact-width end carets get
  a following empty row. A cluster too wide for a one-cell viewport paints as one replacement glyph,
  never changing or splitting the source. Controls/bidi in restored text are escaped for painting.
- Segmentation reuses the existing pinned terminal display-cluster policy, not a new full UAX #29
  implementation. Full Unicode segmentation beyond that policy remains a leaf-level gap.
- V4b lives in the new `composer_paint` module because existing paint.rs is outside this slice's
  new-files-only boundary. It paints one border plus the requested prompt rows, translating the caret
  by exactly one row. Caller spans keep their styles; the right badge has priority, then left ellipsis,
  and finally right clipping when even the right badge cannot fit. No prompt marker or teaching text.
- Adapters still own keymap dispatch, bracketed-paste decoding and assembling this composer frame with
  the history/status surfaces. This slice adds no I/O, input routing replacement or existing-file wiring.
- V4 final checks: fmt check, lh-view all-target clippy `-D warnings`, all 70 lh-view tests,
  and wasm32-unknown-unknown passed offline. No extra target directory or full gate.
- Production: 745 lines in the new composer/paint files, plus two module declarations; lh-view
  totals 2,792 production lines. New files max out at composer.rs (382); existing outline.rs is 546.
