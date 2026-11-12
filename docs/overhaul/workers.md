# K2w: host workers and opt-in headless entry

- Branch: `wt/spine-workers`; rebased onto `wt/overhaul-spine` (`9b2dcc1`).
- Code HEAD: `450bc76`; worktree: `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-runtime`.
- `8bbd9ec`: move request encoding/reconciliation into core/wire and headers into host/inference.
- `23aa5f2`: separate call-argument progress from first output; remove old-path reexports.
- `e9c0969`: provider, shell, policy workers and configured opening records; offline worker tests.
- `1c0f522`: `LH_SPINE=1 lh run`, persistent actor log, final text/exit handling, resume binary test.
- `450bc76`: wire the coordinator's new tool availability flags; refuse changed resume settings.

## Behaviour and evidence
- Request: one credential fetch/exchange, all three wire decoders, live reasoning/text/call start,
  transport/billing/sent evidence, no retries or renewal in workers, cancellation retains shown text.
- Shell: existing executor, timeout, kill, store/load and fsynced artifact before result publication.
- Policy: existing consultation leaf; one terminal input on success, failure, cancel or unwind.
- Host bounds: one request plus one ordered batch effect; overlap returns WorkerLimit before spawn.
- `open::configured`: existing prompt/schema assembly, shell placement, header/settings and machine policy.
- Headless: Actor thread with host clock, subscribe/prompt, Done termination, no approver, same final text.
- JSON prints new durable records plus live facts; no old-log converter or old event schema shim.
- Resume preserves shell/profile/effort; changed frame/profile/name is refused, not silently applied.
- Disk-full interruption: sources checked, rebuilt successfully; one existing target directory only.
- PASS: fmt; workspace/all-targets clippy with `-D warnings`; scaled `mk check` (once, exit 0).
- PASS separately: daemon 21 tests (11 actor + 10 workers), session 65 tests; gate binary 163 tests.
- Worker cases: all wires, delta ordering, abort prefix, 503 evidence/machine tick retry, shell/store/load,
  kill sleeping command, injected-clock timeout, both slot limits, policy ruling, unsupported siblings.
- Binary case: shell turn then independent invocation reopens first turn's complete context.
- Production lines (including comments/blanks): daemon/src 1254 (workers 721, open 59, actor/log/lib 474);
  CLI spine 214; shared core request/stream 347; host inference 50; largest new file 317 (<800).
- Moved functions: engine model body/cache_key/reasoning/backend_host to core/wire/request;
  engine stream decode/show/Timed to core/wire/stream; runtime headers/backend_headers to host/inference.
- Other ownership touched: core wire, engine consumers/tests, host inference/lib, old runtime imports,
  CLI/dependencies/tests. No session machine/fold, view, actor or log edits.

## Deferred and proposed seams
- Machine ToolRequest lacks resolved ordinal/load artifact: shell reads bounded four-record log pages
  (5s/page), no retained session state. Replace with actor-resolved addresses; authored Edit/attachment
  loads and context-sensitive alias resolution remain gaps. Total history scan has no fixed page cap.
- MCP/agent workers return Unsupported pending sibling integration; media/view, renewal and warming are K3.
- Daemon-wide admission budgets, mailbox backpressure, transactional settings changes and retry
  classification/diagnostic policy belong to coordinator/next slices, not these effect-only workers.

# K2r: sessions through the registry
- Branch `wt/spine-registry`, based on spine `5d6fe62`; code HEAD `6c3b3b7`.
- R1 `795c84b`: real `sessions::Host`, watched actor threads, retained/reaped joins;
  saved settings restored, changed frame/settings refused; `Actor::resume` opens each log once.
- R2 `af8ad59`: asynchronous agent send/wait/stop, parent allow-list, limit, shell and dispatch;
  callbacks use executor capture/report/store and sync output before Ran; killed/dropped waits answer once.
- R3 `5c2dc4b`: `LH_SPINE=1 lh run` uses Registry::run and Post::{Create,Mail,Close};
  one LIVE_BUDGET = 32; no direct CLI actor ownership; registry closes before session joins.
- R4 `87d9477`: cold recursive scan, life-0 reports, no links followed, 64 retained diagnostics
  plus a full unreadable count; receiver loss stops scanning. No helper thread is started yet.
- R5 `6c3b3b7`: startup soft descriptor limit raised to hard, capped at 10240 on macOS,
  never lowered; hard limit unchanged. Inherited-descriptor fixture now checks the raised limit.
- PASS: fmt and workspace clippy --all-targets -D warnings (including the final fixture change).
- PASS: daemon 37 tests; session 68; spine binary test; descriptor leaf 2 tests.
- New real-actor evidence: send/wait puts the child's answer in parent context, child's shell is
  inherited, store uses the shell envelope, stopping the parent releases a wait before its child ends,
  and disallowed profiles/unresolved loads are tool errors without launching a child.
- Scan tests cover grandchildren, old-version logs, linked directories/logs/agents, diagnostic cap,
  and disconnected registry. The existing two-invocation binary test still resumes complete context.
- First scaled gate found a stale FD fixture expecting soft limit 64, got 10240; fixed its expectation
  and reran only binary_startup_protects_inherited_descriptors: PASS.
- Final scaled gate: FAILED in unchanged old-spine lh-tui test
  prompts_sent_during_a_turn_join_it_and_a_cancel_returns_the_rest (lib.rs:3215): recovered-prompt
  notice count 0, expected 1, with "the log changed; shown again"; then 8031ms > scaled 8s window.
  Not rerun or modified: this is outside K2r ownership, not a green gate or a dismissed flake.
- Logs: target/k2r-tests.log, target/k2r-check.log, target/k2r-check-final.log.
- Production lines (before cfg(test), including comments/blanks): daemon/src 2917; workers 1007;
  sessions 165; scan 128; CLI spine 199; host descriptors 48. No new production file exceeds 317.
- Foundation edits only: actor.rs adds resume and open delegates; registry.rs exports scan;
  agents.rs unchanged. No session/view edits. Also updated lh/tests/worker.rs for the new FD contract.
## Remaining gaps and proposals
- R6 resolves the former addressed-call gap: shell and agent receive frozen numbers/load files;
  agent sends append loaded text within PROMPT_LIMIT, with no worker log paging.
- Agent waits hold only a registry callback, not an effect-slot thread or an artifact descriptor;
  the short preparation thread performs bounded input loading before handing off its callback.
- R7 resolves the cold-report stream gap: Report::read applies records as they arrive.
  Registry mailbox/wait/held-mail budgets remain open.
- Idle retirement is not a hard limit on busy sessions; descriptor raising is capacity, not admission.
  MCP/media/renewal/warming, transactional settings changes and total history-scan bounds remain deferred.


# K3r: addressed calls, streaming reports and MCP
- R6: Effect::Run and Workers::run carry AddressedCall; batch resolves it from its own fold.
  Deleted worker log paging. Shell/agent load uses only resolved files or readable mounts.
  Same-batch store→agent load and both worker/registry prompt-size refusals are tested offline.
- R7: log::scan shares one bounded line parser with owners/snapshots; Report folds per record.
  Resume uses the same per-record standing semantics. Tests cover torn tails, unknown versions,
  answers preserved across later context edits, visitor failure and oversized lines; registry tests pass.
- R8: MCP uses the ordered effect slot and the existing host pool/catalog/renderers; one Ran,
  strict addressed JSON load, synced capture/store, cancellation, timeout, visibility and refusal texts.
- Offline daemon MCP tests: nine cases including process reuse, catalog failure, crash stderr,
  load/store/truncation, wire overflow, cancellation and timeout/restart; daemon total 52 passed.
- Stderr finding: detached capture could publish failure before draining; log-open/write errors were
  silently discarded. Open before spawn, retain completion, drain after reap within one shared 200ms
  scheduling guard, sync and report capture failures. No claim that every historical empty log was this race.
- Host leaf tests cover failed helper starts, log-open/write failures, rollover, missing/stuck capture;
  initial crate run caught direct Instant reads; replaced with a Clock-backed cleanup guard, failed test passes.
- Session 79 tests and spine binary test pass; fmt and workspace/all-target clippy -D warnings pass.
## R9 proposal only: admission and exact descendant cancellation
- Today forward() acknowledges mailbox delivery, not admission: Effect::Refused reaches views only;
  a later Mark clears busy without proving acceptance, so send claims success and wait says "not started".
- Options: subscribe a private view (no new message type, but view/retirement overhead and fragile event filtering);
  add an admission reply to Mail (direct, but a parallel reply route); or enrich the existing actor Report.
- Recommend a typed, forced per-prompt admission receipt on Report: client/key plus accepted, already-taken,
  or refused(reason); None on ordinary/cold reports. Derive it from existing Refused/taken state after sync.
- Registry holds a bounded pending send callback keyed by child life and dispatch/client/key; answer only on
  its matching receipt, once. Marks still fence mail, never stand for admission; refuse/actor-gone/drop release callbacks.
- Return refusal through existing Ran so the parent's tool result records it; do not append to a child log
  that refused admission or turn a sender error into the child's fault. Test full queue, duplicate, stale life,
  retirement/held mail, callback loss and refusal followed by another send; bound pending receipts before forwarding.
- Second Stop: recommend a typed machine Effect::CancelChildren { interval }, executed by the registry, not
  inferred there from raw Stop mail. First Stop cancels local work; second escalates the same linked work scope.
- Machine cost: an explicit escalation/scope state and effect, plus a guarded interval-cancel input at children;
  compaction/retry/follow-up stages must retain scope while linked work remains, including after local Done.
- Registry cost in either option: bounded parent-interval→child-interval links, recursive traversal/acknowledgments,
  and comparison at child delivery, so replaced intervals, direct/unlinked work and later turns are never targeted.
- Registry-only escalation avoids an Effect variant but duplicates first/second Stop lifecycle and races queued
  stops, local completion and compaction; exactness still requires actor-issued interval tokens and guarded delivery.
- Reuse Dispatch for send correlation, not as a work-interval token: linked intervals can span accepted follow-ups.
  Tests must cover delayed second Stop, replacement/unlink, grandchildren, completed parent and duplicate cancellation.
- No R9 code or format change here. If links must survive restart, design durable scope records and bump VERSION;
  otherwise explicitly bound this to live intervals and report interrupted linkage rather than guessing from paths.
