# Native web client: implementation plan

Desktop browser and TUI are both primary workspaces. The browser must start,
manage, and finish work without sending the user back to a terminal. The phone
is the same workspace at a narrower width, not a separate client. Tauri comes
after the page has been qualified on a phone; it is not part of this plan.

## Shared contract

- The daemon owns sessions, execution, consent, history, and read state. Use the
  current `Up`/`Down` protocol through `lh serve`. Keep the log format, wire
  version, loopback/private-socket admission, and user-supplied remote carrier.
  Do not add a web session store, public listener, proxy identity, or offline
  mutation queue.
- A small Rust/Wasm adapter reads daemon lines as UTF-8 JSON and emits typed
  render data and outgoing protocol lines. Reuse `lh_session`'s `Mirror`,
  `History`, `roster::list`, `Brief::attention`, and protocol types. Source
  stable transcript IDs and approval details from the shared structured data.
  The `lh-web` crate is a native-testable `rlib` and a Wasm `cdylib`, without
  wasm-bindgen, web-sys, or generated glue. Use the prior memory ABI with
  module-owned buffers: `lh_room(len: u32) -> u32` gives a writable slice,
  then `lh_take(len: u32) -> u32` consumes it and returns the address of a
  four-byte little-endian length followed by UTF-8 JSON. Zero means invalid
  size or malformed input, rejected before applying it. A trap is a client
  failure: disable mutations, show that any pending send may have arrived,
  retain the browser draft while the document survives, and require reload.
  Never replay an unvalidated buffer. Allow one outstanding buffer with an
  exact length and no caller pointer passed back to Rust. Copy the answer
  before the next call. Reacquire the JS memory view after allocation.
  `lh_markdown` uses the same buffer and framing for a separate, bounded
  Markdown projection. It never dispatches to the coordinator. Decode daemon
  lines in Rust. JS uses strings for integer identifiers and never parses
  wire JSON.
- Extract behavior reused by both clients at the narrowest useful boundary:
  prompt receipt/replay, action validation and labels, status/usage formatting,
  the seen dwell timer, and reading/selection of history. Move a function only
  when both callers use it. Keep `App::screen`, terminal keys/rows, column formatting, and composer
  layout off the Wasm call path. Reuse width-free `lh_view::page::blocks`,
  `Lines::source`, and Markdown/role data before the terminal flattens it.
  No JS copy of the session reducer. D-35 applies to shared action meaning,
  not binding terminal key sequences to the browser. Extract the prompt and
  approval helpers for A with both callers covered, then move shared command
  validation per workflow in B/C. Do not rewrite the whole terminal app first.
- The browser owns navigation, native text editing and IME, focus, scroll
  anchors, accessible dialogs, rendering and clipboard. Use HTML/CSS/ES modules
  with no frontend package install or runtime third-party assets. Reuse shared
  Markdown syntax and semantic block data where available; add projection for
  browser structure, not a renderer of terminal escape codes, cells or rows.
- Treat all session data as text or typed nodes built with DOM APIs. Do not
  interpret transcript HTML or commands as markup, navigation or script. Use
  an HTTP(S) scheme allowlist for links, same-origin asset/API requests, no referrer,
  no third-party scripts, and no shell/filesystem capability in the page.

## Product and release gates

On wide screens, keep the attention-ordered session tree next to one selected
conversation. The list is the inbox: approvals, unseen failures, unseen
completions, running, then idle, in the daemon's shared order. Do not add a
second dashboard. On narrow screens, start at the list when the user has not
chosen a session; navigation back returns to the list. Keep the same actions
reachable by touch and keyboard. Arm consent only in the selected conversation,
with the actual call, reason, and loads visible; no approval from a list row.
Arrival of an approval must not answer it or steal the composer's Enter.
Require a fresh action on the approval's control. A gesture or key queued on
an earlier view cannot give consent. Test the send/ask race and a stale
control after a different client has answered. Leave status in status chrome.
Do not persist hints or connection chatter as conversation entries. Keep a draft, selection, and scroll anchor per visited
session within the loaded page. Its open blocks, zoom and reading position
are client-local. Do not persist transcript/draft text in web storage in the
first release; reload/eviction is distinct from backgrounding.
Do not send a draft on IME composition completion or session navigation.

Tier 1 is a release gate, not the label for the first working slice. Use
`crates/view/src/command.rs` and the current TUI workflows as the inventory:

| Milestone | Work visible to the user | Acceptance |
| --- | --- | --- |
| A: vertical slice | Open the list or create a session with a daemon profile and working directory; read/paginate, send and stream, see status, stop, switch, answer an approval. | Automated fake-provider run: create from web, pick up a session created elsewhere, switch target without losing drafts or anchors, reconnect with no duplicate prompt, close the tab without stopping work. Device qualification is separate. |
| B: everyday control | Queue and withdraw, continue, edit draft, recall and attach configured files, open/read/copy tool details, searchable history, folds and the shared zoom levels. | Cover keyboard and touch, safe output/link handling, large history/window bounds, and allow/deny/explain/defer flows. |
| C: parity | Rename/profile/effort, change configured shell launch and grant-held tool switches, rewind, fork, compact, archive/delete, session and history navigation, status/usage and effective browser actions in one discoverable place. | Map each current TUI command to a reachable web workflow or a stated platform equivalent. Native editing/selection/dialogs replace external editor and terminal motions. Destructive actions name the target/consequence. Validate a complete daily-driver loop without TUI. |

An empty directory on creation means the daemon's home. An entered path names
an existing directory on that host. The daemon's launcher environment applies;
there is no browser environment to pass and no filesystem browser in this
plan. Default to normal rule-checked sessions in A; account for any supported
TUI opt-in policy mode explicitly in the parity inventory. Do not advertise an
unimplemented action. Keep daemon archive/restore and delete semantics. In A, add `WEB_PARITY`
to `lh-web` with `(Action, Mapping, Milestone)` entries, one per distinct
value in `lh_view::command::COMMANDS`. Test set equality and reject duplicate
entries. In C, no entry may be `Unimplemented`: each is implemented and linked
to a workflow test, or a documented platform equivalent. Terminal-only motion
and quitting map to native scrolling, focus and tab close. Palette and help
share one effective browser action list. The browser can omit `Up::Did`,
which is not an admission or history acknowledgement.

## Correctness work before exposing the page

1. **Bridge and packaging.** Keep one down stream and serialized up requests.
   Use an unpredictable fresh stream name per attempt and one independent
   daemon client ID per loaded page. Remove a stream entry only if that peer
   still owns it; do not hold the routing map lock while writing. Serialize
   writes per stream and apply a write deadline on each upstream socket.
   Keep failed POSTs indeterminate.
   Bound the relay at the daemon's line limit and cover partial frames and
   keepalive comments. `lh serve` gains the same-origin page in web builds;
   the pipe routes remain routine protocol relays. Serve the root and exact
   static asset allowlist under the admitted prefix. Keep `/{key}` a 404:
   `lh serve` prints the slash-terminated URL and proxy mounts must preserve
   the trailing slash, which makes relative assets and API URLs resolve.
   Use an injected asset table so native unit tests exercise routes, prefix
   confinement, traversal refusal, MIME and CSP without compiling Wasm. Web
   builds fill that table with embedded assets. Keep origin refusal on stream
   routes and the no-store/no-referrer/nosniff headers. Page CSP permits local
   scripts, styles, and fetch plus `wasm-unsafe-eval`; no inline script, frame,
   CORS, third-party assets or service worker. Treat a browser that cannot
   run Wasm under this policy as unsupported; do not enable `unsafe-eval`.
   Build Wasm outside the native cargo invocation, offline and lockfile-pinned.
   Use an explicit native feature and `include_bytes!(env!("LH_WEB_WASM"))`
   for the prebuilt module; no recursive build script, generated files checked
   in, or Wasm linker required for plain native builds/tests. Make the released
   Nix package and an explicit local web build task produce the one self-contained
   binary. Add the crate to the existing Wasm compile fence, and measure the
   release artifact before tuning build profiles. The packaging writer owns
   `Cargo.toml`, `Cargo.lock`, `crates/lh/Cargo.toml`, `Taskfile.lua` and
   `flake.nix`. Update `serve.rs`, CLI registry/help, the binary bridge test,
   and handover, remote, architecture and dependencies notes when the page
   becomes usable. Keep default-plain 404 assertions. Run an explicit web
   smoke command against the packaged binary path (do not rely on the default
   Cargo test executable path), covering asset MIME/CSP/allowlist too.
2. **Session state and projection.** Gate sends on protocol hello, roster/select
   state and subscription head as appropriate. Send `attended: true`, with
   an empty build string, over every new connection. Confirm a prompt from the
   daemon's matching record or refusal, not HTTP 204. Keep its client/key,
   text and loads until resolved; after reconnect and re-subscribe, replay
   only that same keyed prompt. Reconcile against the queued head and paged
   records as well as live records; duplicate admission may be silent. Anchor
   reconciliation at the pre-send head. If bounded reconciliation cannot
   establish the outcome, show an unresolved prompt with its text available
   and do not mint a replacement key or mark it accepted. Stale roster rows
   cannot select a missing session: replace the roster on reconnect (the
   first `Briefs` is the Watch snapshot) and reconcile selected/draft state.
   Match `Refused` by session, client and key. A manual retry of an unresolved
   prompt uses that same key; an explicitly refused prompt returned to the
   draft is editable and a new submission. A reload starts under a new
   identity, replays nothing and reads what actually reached disk. Treat
   interrupted unkeyed changes (create, stop, approval etc.) as uncertain; refresh authoritative state and never
   replay them automatically. In C, `Set`, `Compact`, `Continue`, and `Rewind`
   instead use keyed change receipts; map each from the actual daemon events.
   Correlate page replies by generation/session/tag.
   Invalidate stale controls and clear live previews on loss. Restore the
   prompt or report a refusal without overwriting newer typing. Mark a result
   seen only when the real end is in view in a focused visible page while
   tail-following with no modal or connection loss. Extract a shared 1-second
   timer in `lh-view`, reset on target or eligibility change. Switching
   past it or hiding the tab does not count.
3. **DOM and recovery.** Fetch the SSE stream with a bounded reader, preserving
   comments for the silence watchdog and rejecting malformed/truncated events.
   Cancel stale readers/writes when replacing a connection. Use 15-second
   bridge keepalives and the previously exercised 45-second silence limit;
   re-check connectivity on foreground return. A disconnected/uncertain
   state disables stale actions without taking away reading and editing.
   Measure the cost of four-record reads through the carrier before changing
   pagination or adding server-side state. Measure cold loaded bytes and
   long-history DOM work before adding an optimization.

### Bounds to test in A

These are initial engineering budgets, not measured performance claims.
A cap must have a test at its boundary and one case beyond it.

| Resource | Cap and behavior | Trip test |
| --- | --- | --- |
| Relay and SSE parser | Share the daemon line limit (4 × 16 MiB + 64 KiB); allow fixed SSE framing on top. Close on an oversized/malformed event; keep the partial line across a timeout comment. Existing HTTP POST cap 8 MiB already exceeds worst-case JSON escaping of the core 256 KiB prompt limit. | Exact maximum and one byte too many; comment/hang-up midway through a line; never fold a cut event. |
| Waits and retries | 30 s for an upstream write or a finite browser request; 45 s without bytes (3 × 15 s keepalives). 8 automatic retries in an outage with exponential backoff from 500 ms up to 8 s; then manual retry. Reset only after valid hello and initial state, not on response headers. | Inject a stalled write/stream, then repeated early closes. Handshake and response deadlines use the injected clock. |
| Writes and subscribers | One POST in flight, queue at most 32 lines; one unresolved prompt for the tab. One subscribed conversation in A; leave it when switching or subscribe it afresh on reconnect. Existing bridge peer cap 64 stands. | Overflow gives visible feedback without dropping or sending a draft; switch mid-page and prove stale messages/controls are ignored. |
| History and recovery | Read at most four records per request, one history read in flight; cap an automatic backfill/reconciliation at 32 pages per operation. Hold at most 128 MiB of encoded history or 512 records in the active mirror, whichever comes first. Add a portable `Mirror::trim_before(seq)` that removes a contiguous prefix and rebuilds `History` from its new first record without changing its next record, glance, status or live question. Clamp the expired resume anchor to the new first, and expose partial history. On hitting a cap or trimming, suppress automatic `want(false)` backfill for that window even if it has no complete turn. Never automatically restore a discarded anchor. A allows on-demand earlier pages that fit. In B, use a detached reading mode when earlier pages do not fit: leave the live subscription, replace its window with bounded `Up::Read` results folded by `History::of`, and reuse the structured block projection over `History`. The detached view has no mutation controls. An arrival still reaches the roster; return to live with a new subscription to act. The cap flag is per window and clears on a new head, leaving terminal backfill unchanged. Account for live records as well as pages. | Trim mid-turn and prove no backfill/trim loop; hit page budget and show partial history; reconcile a lost reply near a limit or surface it as unresolved. In B, page beyond that cap and return to a fresh head. |
| Drafts and visited state | Keep at most 16 per-session UI states, using the shared 256 KiB draft byte limit. Evict least recently used state without a draft; if all slots hold drafts, offer to clear one explicitly. Pending text has its own single slot. | Switch through more than 16 sessions with drafts; refusal does not replace newer text. |
| Module and DOM | Bound ABI input by the framed line limit plus up to 64 KiB for adapter metadata, output at 2 MiB per operation (paginate projection before encoding) and conversation rendering at at most 256 simple blocks per window. Render long tool output and page segments on demand; a cut preview does not arm approval. Keep one document update scheduled per animation frame. | Invalid ABI length, too-large projection, long stream/history and oversized call fixture; open the complete call before allowing it. |

## Execution and evidence

- Review the plan against current source before edits. Assign single writers
  per slice; serialize changes to shared behavior and integrate the first
  browser/bridge vertical slice before parallelizing parity work. Keep the
  unrelated compaction change and existing removal intact.
- In A, land or verify bridge/asset tests first, then shared state/projection
  fixtures and parity inventory, then the DOM and transport tests, then the real-artifact smoke.
  B/C depend on that integration; add workflows with tests against the shared
  action contract, not another browser state machine.
- Keep the existing offline fast-gate budgets. Test limits and time-dependent
  behavior with injected time. Use offline Rust tests for Rust semantics,
  dependency-free JS tests with scripted streams for browser glue, and an
  explicitly invoked Chromium harness with a fake provider for end-to-end
  checks. Exercise direct loopback and one carrier that preserves streaming;
  get separate chunks, then force loss during a turn. Cover the loss before
  and after the daemon accepts a prompt, more than one active session, and a
  stale approval answered elsewhere. Check that the daemon continues to run
  without the page. Inspect built asset size and browser errors.
- Manual qualification: actual phone over the user's carrier, with a test
  session and no real provider. Create a session, use the soft keyboard,
  send, background, foreground, verify its reply and open an approval in
  context. Record browser/device/carrier and pass/fail, without logging keyed
  addresses. Chromium emulation is supporting evidence only. A pending
  real-device result blocks qualification, not implementation.

## Implementation status

- The independent reviewer approved the plan after four passes. Milestone A
  is implemented as a native page and a portable coordinator; B and C have
  not shipped. `crates/web/src/parity.rs` checks the action inventory against
  the TUI command table.
- The bundle is built by `mk build-web`; `mk test-web-bridge` checks the
  resulting binary. Plain native builds carry the protocol without serving
  a page or invoking a Wasm linker.
- The [Chromium smoke](../kit/web/smoke.mjs) passed against the packaged page
  with a fake provider: direct create and send, pickup through a loopback
  proxy, reconnect mid-reply without duplicates, tab close during a turn,
  draft and scroll restoration, Stop and tool approval. The browser check
  also covers the draft limits, semantic Markdown and safe links, folded
  tool output, and returning to the latest message. Rust fixtures cover
  replay before acceptance and stale consent.
- The native page now renders assistant Markdown and puts the composer at
  the end of the conversation. Earlier history loads on demand. Full history
  search and the rest of Milestone B remain open, as do the real-phone run
  and Milestone C. No Tauri work has started.
