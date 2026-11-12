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
