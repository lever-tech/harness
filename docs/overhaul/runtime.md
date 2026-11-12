# Runtime audit — robustness before more machinery

## Scope and verdict

Read-only inspection of core/engine/host/runtime/config/lh. Only this report is written; no builds, tests, live provider requests, or commits. **F** = source fact; **H** = hypothesis with confidence; **P** = proposed policy/design. References are checkout-relative unless prefixed `~/.cache/harness-refs/`. Deep compaction/history/rewind semantics and UI consumers are intentionally delegated. The rules require offline tests, bounded buffers/requests/retries/waits, and one innermost-locked session writer (`AGENTS.md:3–9`). The state-machine plan is treated as implemented, not as a list of still-open bugs (`docs/state-machines.md:20–33`, `crates/engine/src/model.rs:208–215`, `crates/host/src/session/journal.rs:139–145`).

**F:** substantial safeguards already exist: sole resident writer, bounded queues, durable admission fences, bounded connect helpers, conservative tool recovery, process-group supervision (`crates/runtime/src/owner/resident.rs:95–123`, `crates/runtime/src/execution/effects.rs:27–29`, `crates/host/src/session.rs:244–258`, `crates/host/src/http/stream.rs:26–49`, `crates/engine/src/children.rs:193–238`, `crates/host/src/executor.rs:787–840`). **H, high:** closing the gaps below has more payoff than replacing those mechanisms wholesale.

1. **F:** provider explanations and operational warnings are deliberately ephemeral; durable attempts often contain only HttpStatus/ProviderError (`crates/engine/src/stream.rs:126–157`, `crates/runtime/src/owner.rs:439–441`). This conflicts with visible **and** durable errors.
2. **F:** Responses finalization uses completed slots, not terminal response output (`crates/core/src/wire/responses.rs:224–244`). **H, medium-high:** late encrypted reasoning can be lost and break continuation. Pi explicitly patches this Azure behavior (`~/.cache/harness-refs/pi/packages/ai/src/api/openai-responses-shared.ts:606–622`). Not proof of the author's incident.
3. **F:** FD limits are local, not a daemon-wide resource budget: 64 connections with tracking clones, 32 resident owners, four pooled sockets per HTTP client, retained MCP servers, and macOS ancestor file watches (`crates/runtime/src/transport.rs:35–37`, `:98–100`, `crates/runtime/src/registry.rs:31`, `crates/host/src/http.rs:31`, `crates/host/src/mcp.rs:209–229`, `crates/host/src/socket/watch.rs:75–130`). **H, high:** aggregate legitimate retention is a stronger initial EMFILE suspect than a proven per-turn leak.
4. **F:** default recovery is four retries, with 0.5/1/2/4-second backoff; Retry-After above eight seconds ends the call immediately (`crates/config/src/settings.rs:38`, `crates/engine/src/model.rs:137–148`, `:438–440`). **H, high:** this cannot reliably ride out a minutes-long outage.
5. **F:** owner state still has mutually dependent fields and duplicated resets; the earlier plan explicitly deferred this (`crates/runtime/src/owner.rs:413–461`, `:1144–1170`, `:1210–1303`, `docs/state-machines.md:469–478`).

6. **F:** ordinary shell/MCP/agent artifacts are written without an artifact fsync barrier before durable result/Done; media uses synced atomic replacement instead. **H, high:** machine/power failure can leave durable result metadata referring to missing/short output, unlike ordinary process-only restart (`crates/runtime/src/execution/tools.rs:379–394`, `:354–365`, `crates/runtime/src/execution/agents.rs:318–345`, `crates/host/src/executor.rs:253–264`, `crates/host/src/media.rs:15–17`, `crates/host/src/file.rs:79–88`).

## 1. Architecture map

| Lifetime / boundary | Ownership and resource contract |
|---|---|
| Client / CLI process | Startup protects inherited descriptors. Clients hold commands and optional watch connections; scripted callers can watch serially on one socket. Detached runtime child is reaped by a helper, not a service supervisor (`crates/lh/src/main.rs:6–12`, `crates/host/src/client.rs:201–216`, `:856–886`, `:1816–1840`). |
| Runtime daemon | Same executable, hidden `__runtime --root`, own POSIX session, stdin/out/err null. First six executable-digest bytes name `runtime-TAG.sock`, `.lock`, `.panic`. Different builds coexist in the state root (normally `~/.local/state/lh`, `crates/host/src/config.rs:292–305`); this is not a universal singleton (`crates/host/src/client.rs:1435–1455`, `:1799–1831`). |
| Authority | PrivateSocket owns directory+lock+listener, checks identity and removes only its own socket. Path watcher detects replacement. Registry incarnation identifies this daemon; caps are 32 sessions and 64 transport connections (`crates/host/src/socket.rs:34–120`, `crates/runtime/src/transport.rs:269–295`, `crates/runtime/src/registry.rs:139–146`, `:185–188`). |
| Daemon lifetime | Active work outlives client disconnect. Last idle connection permits exit after 250ms; startup discovery interval is three seconds. Signal shutdown interrupts owners, cleans off authority thread, then after five seconds exits the real process without claiming completion (`crates/runtime/src/transport.rs:38–42`, `:347–404`, `crates/host/src/client.rs:95`). |
| Session owner / resident | Registry holds Arc<Session>; owner holds machine/state, mailbox, warming lane, live replay and read cache. Long-lived resident thread owns NativeHost: sole History, Journal, Engine and HTTP Connection. Mailbox capacity 64; transport threads never borrow writer (`crates/runtime/src/owner.rs:206–240`, `crates/runtime/src/owner/resident.rs:95–123`, `crates/runtime/src/execution/host.rs:69–88`). |
| Journal / session files | Directory FD + conversation.jsonl FD/lock per loaded resident. Validate→write→required sync→commit/apply History. Native release retains lock unless faulted; retirement closes. Torn suffix copied to damaged-N.jsonl before repair (`crates/host/src/session.rs:43–46`, `:239–265`, `crates/runtime/src/execution/host.rs:109–130`, `crates/host/src/session/journal.rs:293–314`, `crates/host/src/session.rs:779–797`). |
| Effects / shell / agents / MCP | Scoped effect worker handles blocking native work through bounded raw queue. Shells are OS process groups. Agent children are session owners with separate logs/parent links, not necessarily new OS processes. MCP stdio children cached by server name have detached reader/writer/stderr helpers. Reaper retires old sets (`crates/runtime/src/execution/effects.rs:182–207`, `crates/host/src/executor.rs:151–195`, `crates/runtime/src/registry.rs:415–452`, `crates/host/src/mcp.rs:294–350`, `crates/runtime/src/reaper.rs:64–76`). |

**One turn:** client identity → bounded admission route → Accepted fence → Started fence → user message → sendable transcript/wire request → HTTP effect worker head/bytes → resident decoder live deltas + durable Attempt → assistant message → decide approval/tool program before ordered execution → artifact + tool result → next request or Done sync → owner status/completion → client exact projection/log plus ephemeral live lines. Slow view writes are outside engine callbacks (`crates/runtime/src/owner.rs:337–384`, `crates/runtime/src/execution/model.rs:75–103`, `crates/engine/src/serve.rs:27–83`, `crates/engine/src/model.rs:319–350`, `crates/runtime/src/execution/effects.rs:263–308`, `crates/engine/src/serve.rs:193–211`, `crates/engine/src/tools.rs:104–125`, `crates/runtime/src/transport.rs:1–3`).

## 2. Error taxonomy and policy

### 2.1 Types and complete variant lists

**F:** there is no closed universal error enum. Error is a static string name, creation location and up to 16 typed facts; equality compares names alone. Most names are scattered literals, only selected comparison names have constants (`crates/core/src/error.rs:23–61`, `:88–94`, `:211–234`, `:435–441`). Appendix A inventories literal constructors and dynamic construction sites, not a fictional exhaustive enum.

| Type / variants | Producers and handling |
|---|---|
| Error / Result<T> | Common across all six crates. I/O maps NotFound→FileNotFound, AlreadyExists→PathAlreadyExists, PermissionDenied→AccessDenied, BrokenPipe→BrokenPipe, TimedOut→Timeout, else IoError; errno retained. JSON keeps position but not parser message. Wire serialization excludes Files and original location (`crates/core/src/error.rs:61`, `:342–393`, `:455–495`). |
| Fact: Path, Field, Line, Quote, Reason, Os, Status, Detail, Files | Context, not separate failure classes. Record Failure flattens bounded detail; Files is local diagnostic only (`crates/core/src/error.rs:34–59`, `crates/core/src/record.rs:373–405`, `crates/runtime/src/lib.rs:132–150`). |
| Class: Invalid, Invocation, Unauthorized, Forbidden, NotFound, MethodNotAllowed, Conflict, TooLarge, Unavailable, Cancelled, Uncertain, Failed | HTTP/exit mapping, not recovery policy. Most names default to Failed; RuntimeAmbiguous/Disconnected/Protocol are Uncertain (`crates/core/src/error.rs:240–333`). |
| MCP Failure: Timeout, Cancelled, Oversized(Vec<u8>), Failed(String) | Startup/JSON-RPC/protocol/transport. Timeout stops server; cancellation normally notifies but retains server; dead server can restart next use, uncertain tools/call not replayed. Adapter creates saved output + ToolResult (`crates/host/src/mcp.rs:115–123`, `:209–229`, `:520–543`, `crates/runtime/src/execution/tools.rs:329–361`). |
| Tool Status: Exited, Signaled, Timeout, Cancelled, Limit, Failed, Interrupted, Skipped, Edited. Skip: Denied, Declined, ApprovalRequired, NotRun, Invalid | Durable alongside result text. Timeout/ordinary failure go to model. Only Cancelled/CaptureFailed/CleanupFailed stop batch. Other named causes SpawnFailed/ServerFailed (`crates/core/src/conversation.rs:563–595`, `:650–658`). |
| Outcome: Completed, ApprovalRequired | Not failure enum; failed/cancelled turn uses Done.error (`crates/core/src/record.rs:49–52`, `:122–141`). |
| Renewal: Renewed, Same | One refresh retry; repeated rejected key fails fast (`crates/engine/src/host.rs:46–51`, `crates/engine/src/model.rs:270–285`). |
| Projection Answer: Done, Stale, Fatal | Stale reads reseed; not permission to replay mutations (`crates/core/src/projection.rs:337–378`, `crates/host/src/client.rs:353–361`, `:672–683`). |
| String / &'static str failures | Tool validation, media parsing, MCP descriptions and configuration reasons also use these; rendered into ToolResult or Error facts (`crates/host/src/media.rs:22`, `:77`, `crates/engine/src/tools.rs:70–90`, `crates/host/src/mcp.rs:783–797`). |

**Retry policy today (F):** retry_max+1 attempts plus one 401 renewal if api_key_command exists. Default retry_max=4; backoff 500ms doubling to 8s, no jitter; max(backoff, Retry-After), but wait>8s suppresses retry. Retryable: LookupFailed, ConnectFailed, TransportFailed, RequestTimeout, IncompleteStream, EmptyResponse, ProviderError, InvalidToolCall, DuplicateToolCall, ToolLimit. HttpStatus only 408/425/429/5xx. Malformed data/auth/semantic cap/filter/refusal final. Attempt append precedes retry; append/report failure can preempt original error (`crates/engine/src/model.rs:80–82`, `:133–180`, `:216–237`, `:395–417`, `crates/config/src/settings.rs:38`). retry_max is u32 without a small validated operational bound (`crates/config/src/settings.rs:100`); **H, high:** enormous configured counts, including attempt counter increment limits, need rejection (`crates/engine/src/model.rs:234–237`).

**Surfaces/persistence today (F):** engine failures normally become Attempt/Done plus owner status/diagnostic. Preflight, transport, settings, warming and CLI errors don't all pass that path. Done append is reduced to recorded=false; native fault code separately marks log_failed and warns. Provider explanation is Warning rather than durable Error.detail. Daemon stderr is null (`crates/engine/src/model.rs:159–180`, `crates/engine/src/serve.rs:58–74`, `crates/runtime/src/execution/model.rs:226–235`, `crates/runtime/src/execution.rs:628–638`, `crates/runtime/src/owner.rs:1232–1250`, `crates/engine/src/stream.rs:126–157`, `crates/host/src/client.rs:1823–1825`).

### 2.2 Failure-hiding sites

Paths abbreviated inside this table are beneath `crates/`. Appendix B includes the literal sweep, including benign defaults/formatting, to make exclusions reviewable.

| Sites | Failure hidden / current fallback |
|---|---|
| engine/src/serve.rs:65–66 | Done append error becomes recorded=false; original result survives. Attached native fault warning usually helps, but specific persistence error isn't durably recorded. |
| engine/src/stream.rs:171; host/src/warm.rs:127 | Usage parse error becomes absent usage. Some accounting faults already fail decoder; not every .ok() here is a lost user error. |
| engine/src/children.rs:364–369 | Noncancel child-cleanup wait failures still dropped; P4 intentionally fixed only cancellation (`docs/state-machines.md:287–297`). |
| runtime/src/owner.rs:997–1002 | Unreadable journal in recovery returns Ok, relying on a run to surface error. Read-only recovery can lose explanation. |
| runtime/src/owner/settings.rs:143–151; owner/resident.rs:183–197 | Failed settings revision cleared, warned only; maintain ignores returned error, service redispatch ignored. |
| runtime/src/owner.rs:756, :794–800, :1328–1330 | Best-effort warning/record publication and next-run allocation explanation. Records survive publication failure if append succeeded. |
| runtime/src/execution.rs:209–215, :625–637; execution/model.rs:235, :408 | End/fault/credential report results ignored. Needed for cleanup but requires independent durable diagnostics. |
| runtime/src/transport.rs:324–344 | Accept errors mostly unreported, resource errno backed off; clone failure closes peer; spawn/handler error ignored. Permanent accept errors have no error surface/delay. |
| host/src/client.rs:1834–1838; runtime/src/lib.rs:291 | Child wait failure doesn't set exited; panic sidecar write ignored, prior hook has null daemon stderr. |
| host/src/mcp.rs:344, :612, :631, :755–768, :922–945 | Log open/seek/read/truncate/write, notification queue, child probe/kill/wait errors. logged reflects requested logging, so failure may point at nonexistent log (`host/src/mcp.rs:330–344`, :669–677). |
| host/src/http/stream.rs:373–393 | DNS reason erased to LookupFailed; every per-address connect failure discarded then ConnectFailed. Resource exhaustion can masquerade as transient network failure and retry without errno. |
| host/src/executor.rs:824, :837–868 | Cleanup kill/wait and optional exit-notifier setup. Main wait propagates; optional notifier silently polls instead, hiding EMFILE. |
| host/src/session/journal.rs:307, :314; host/src/file.rs:88, :392; host/src/config.rs:373–389 | Best-effort rollback/truncate/temp cleanup/unlock/stamp. Primary error preserved; secondary cleanup damage can be lost. |
| host/src/session.rs:741–749; session/id.rs:46–47; session/list.rs:75–89, :123–148; session/spending.rs:113, :223–245; session/listing.rs:227, :299, :456–465 | Enumeration/children/marker/parse/read failures become absence/partial summaries. Some listing paths expose uncertainty, children() doesn't. EMFILE must not look like no children. |
| runtime/src/execution/tools.rs:271; execution/agents.rs:475–479; host/src/view.rs:373; auth/chatgpt.rs:73–74 | Failed MCP precheck allows real call, child fallback, optional config/JWT header. Distinct fallback policies, not all defects; attach suppressed cause to subsequent error where useful. |
| runtime/src/warming.rs:189, :288; runtime/src/reaper.rs:124; runtime/src/lib.rs:192 | Worker spawn/join failures unavailable/general warning or ignored; panic cause not guaranteed durable. |
| runtime/src/owner/read.rs:20; owner/work.rs:171; owner/resident reply try_send; effects raw.push | Disconnected requester / abandoned queue deliberately discards response. Correct only because transaction/evidence survives independently; never undo committed work on disconnect (`runtime/src/execution/effects.rs:49–63`, :134–138). |

**Coverage limitation:** indirect erasure via is_ok_and/is_err/flatten/raw libc/bool callbacks needs manual classification; this is not a compiler-level proof of every ignored Result. Appendix B preserves candidates; important nonliteral cases above include logs-only errors. In-memory write! formatting, parsing optional metadata, and lost reply receivers are not automatically real hidden failures (`crates/core/src/error.rs:126–147`, `crates/host/src/session/list.rs:130–134`, `crates/runtime/src/owner/read.rs:20`).

### 2.3 Written policy (P)

* **Classify at origin:** stable code + recovery class + bounded sanitized context + source/turn/tool/request identity and causality. Reuse Error facts/record Failure; string names are not recovery API (`crates/core/src/error.rs:23–59`, `crates/core/src/record.rs:373–405`).
* **Retry transient failures** with elapsed-time AND attempt bounds: DNS/connect/reset/timeouts, stream cut, 408/425/429/5xx, explicit overload. Honor Retry-After within outage budget, bounded jitter, durable visible RetryScheduled before wait, immediate cancellation. Current 8-second cutoff and generic ProviderError classification are gaps (`crates/engine/src/model.rs:137–148`, :395–417).
* **Fail fast:** our bad 4xx request/schema, invariants, corrupt interior log, auth (one safe refresh exception), disk write/sync. Preserve original and cleanup causes; require explicit repair/re-auth rather than replay effects (`crates/host/src/session/journal.rs:280–288`, `crates/host/src/auth/chatgpt.rs:1–2`).
* **Uncertain effects:** terminal “may have acted”, never auto-retry a tool/mutation because reply vanished. Reconcile evidence only. Existing child recovery and MCP call policy already do this (`crates/engine/src/children.rs:193–238`, `crates/host/src/mcp.rs:209–213`).
* **Every operational error visible AND durable:** session Diagnostic record, startup/daemon bounded root sink, attachable diagnostic reference. Broken session disk cannot promise persistence there: explicit durability-unavailable + separate emergency sink where possible, then fail rather than claim success. Redact explanations rather than omit storage. Requires format VERSION bump, no converters (`crates/runtime/src/owner.rs:439–441`, `AGENTS.md:6`, `crates/host/src/session.rs:45`).
* **Expected absence != failed lookup:** absent optional marker, vanished receiver, abandoned queue may be ignored with reason; EMFILE/permission/corruption may not become None (`crates/host/src/file.rs:144–151`, `crates/host/src/session.rs:741–749`).

## 3. File descriptors and EMFILE

### Resource census (leaf open sites also in Appendix C)

Portable crates have no I/O by design; descriptor ownership lives in host/runtime/lh (`AGENTS.md:9`).

| Resource | Lifetime / bound / accumulation |
|---|---|
| File/Directory/Store | Directory owns File; openat→File RAII. Store holds directory+lock during operation. replace uses temp then remove/sync. Directory entries are names, not retained file handles (`crates/host/src/file.rs:31–69`, :79–88, :180–192, :230–284, :331–363). |
| Session log/artifacts/media | Journal directory+log retained across turns. Tool artifacts scoped per execution; load Arc<File> cloned for stdin. Media opened per request; torn backup adds copy FD. Total session/artifact disk footprint not capped by record bound (`crates/runtime/src/execution/host.rs:109–130`, `crates/runtime/src/execution/tools.rs:52`, :286, :381, `crates/runtime/src/execution/agents.rs:318`, `crates/runtime/src/execution/model.rs:550`, `crates/host/src/session.rs:779–797`, `crates/host/src/session/journal.rs:231–234`). |
| Log readers/listing/markers | Scoped follow/list/read_at/read_dir and marker write; transient concurrent with resident writer. Optional APIs hide some EMFILE failures (`crates/host/src/session/follow.rs:64–65`, `crates/host/src/session/list.rs:123–148`, `crates/host/src/session/listing.rs:374`, `crates/host/src/session/id.rs:46`). |
| Authority sockets | Listener+lock+directory+Watch, ≤64 accepted sockets plus ≤64 tracking clones for shutdown. Drop removes clone. Build-specific daemons multiply baselines; EMFILE itself is per process (`crates/host/src/socket.rs:49–100`, `crates/runtime/src/transport.rs:98–109`, :125–148, `crates/host/src/client.rs:1443–1455`). |
| Client sockets | Commands+lazy watch+hangup clone; watcher() can create more lazy watches. Failed watch drops before reconnect. Scripts can use one connection (`crates/host/src/client.rs:201–216`, :810–849, :856–907, :1661–1797). |
| Wake/cancel pipes | Wake=two owned pipe FDs; nonblocking/CLOEXEC. Flag allocates lazily on wake_fd. Registry/session/wait/effect cancellation lifetimes. Concurrent OnceLock initialization losers drop unused Wake (`crates/host/src/clock.rs:235–261`, `crates/host/src/cancel.rs:75–93`, `crates/runtime/src/execution/child_wait.rs:26–32`). |
| macOS path watch | kqueue + file for each existing non-socket name/ancestor until Watch drop; dedup within one Watch, no global ancestor budget. Child WaitSet watches names+ancestors (`crates/host/src/socket/watch.rs:49–130`, :439–453, `crates/runtime/src/execution/child_wait.rs:43–52`). |
| Foreign lock watch | macOS log FD+kqueue per foreign log. Linux coalesced kernel waiter may outlive caller but cap=32; owns file+socket pair until unlock. Not an unbounded Linux waiter leak (`crates/host/src/socket/watch.rs:297–403`). |
| HTTP/TLS | One active socket/exchange, TLS same socket; pool≤4 per Client, only clean bodies returned. ≤16 global lookup/connect helpers may outlive cancellation; lookup cannot be cancelled. Reconnect doesn't append to unbounded pool (`crates/host/src/http.rs:31–45`, :151–169, :381–395, `crates/host/src/http/stream.rs:26–49`, :169–211). |
| Shell/key/policy processes | Process group, output socket pair (two for split), stdin clone or null, optional exit notifier pair+thread. Bounded drain/kill/reap. No PTY allocated in this executor. Escaped process may retain output past bounded drain (`crates/host/src/executor.rs:151–195`, :712–731, :787–868, `crates/host/src/auth.rs:78–95`, `crates/host/src/policy.rs:51–74`). |
| MCP stdio | Per server stdin/stdout/stderr pipes+log FD, detached helpers. Retained by name; insertion has no live-server cap. Restart removes and kills/reaps leader, helpers have no join barrier. Transport here is stdio, not remote HTTP MCP (`crates/host/src/mcp.rs:125–130`, :214–229, :294–350, :385–400, :739–775). |
| Retired sets/warming | Reaper caps 32 outstanding sets, not total servers/helper FDs. One job/lane warming shares Client, potentially adds active HTTP socket; old and replacement sets coexist until cleanup (`crates/runtime/src/reaper.rs:16`, :64–76, `crates/runtime/src/warming.rs:159–190`). |
| Startup/stdout/auth | Executable hash File transient, daemon null stdio, stdout wrapper duplicates FD, credential Store lock+files. Inherited protection marks CLOEXEC, does not close parent's inherited descriptors (`crates/host/src/client.rs:1435`, :1816–1831, `crates/host/src/output.rs:17–24`, `crates/host/src/auth/chatgpt.rs:80–96`, `crates/host/src/executor/inherited.rs:6–20`). |

### Ranked suspects (hypotheses, not incident attribution)

1. **Aggregate retention vs macOS soft FD limit — high mechanism confidence, unmeasured incidence.** 64 connections with clones =128 FDs; 32 resident journal/directory pairs add 64: 192 before wake pipes/watch/MCP. Thirty-two distinct Clients could additionally park 128 sockets. Illustrative allowed capacities, not claim all maxima coincide (`crates/runtime/src/transport.rs:35`, :98–100, `crates/runtime/src/registry.rs:31`, `crates/runtime/src/execution/host.rs:69–88`, `crates/host/src/http.rs:31`). Measure soft RLIMIT_NOFILE + category high-water at failure.
2. **Escaped MCP descendants retain helper pipes across restart — medium.** Original group+leader cleanup cannot stop escaped descendants holding stdout/stderr; detached read/keep helpers can retain pipe/log FDs. Repeated replacements could accumulate helpers despite retired-set bound. Needs offline escaped-descendant fixture; not proven leak (`crates/host/src/mcp.rs:385–400`, :739–775, :800–806, :922–945; contrast bounded shell drain `crates/host/src/executor.rs:712–731`).
3. **Many started MCP servers × owners + retired generations — high retention confidence, medium incidence.** Map inserts without live-server check; reaper counts sets (`crates/host/src/mcp.rs:214–229`, `crates/runtime/src/reaper.rs:64–76`).
4. **macOS child/ancestor watch amplification — high scaling confidence.** Overlapping paths retained separately by independent waits; foreign lock adds two FDs/log (`crates/host/src/socket/watch.rs:75–130`, :331–349, `crates/runtime/src/execution/child_wait.rs:43–91`).
5. **Inherited startup descriptors — medium contributor, not a new per-turn leak.** Protection keeps inherited table in current process, protects across exec (`crates/host/src/executor/inherited.rs:6–20`, `crates/lh/src/main.rs:6–10`).

**Bounds audit (F):** explicit lack of session byte/count/completion reserve; request cap 512MiB and stream cap 256MiB; retry count u32; ordinary foreground HTTP deadline None; trusted kernel waits can outlive cancellation. These need explicit tested product limits, not indiscriminate small caps (`AGENTS.md:5`, `crates/host/src/session/journal.rs:231–234`, `crates/core/src/wire.rs:35`, `crates/engine/src/stream.rs:18`, `crates/config/src/settings.rs:100`, `crates/runtime/src/execution/effects.rs:263–270`, `crates/host/src/http.rs:56–58`, `crates/host/src/mcp.rs:768`). **P:** reserve aggregate resource budget before opening, emergency reporting headroom, instrument owned live resources. Raising ulimit alone is not a leak fix.

### Session file lifecycle details

* **F:** new/empty session creation fences both directory and parent before initialization/admission; an existing directory without log is refused as existing, not silently replaced. Session initialization/header is bounded, versioned, and uses same locked writer (`crates/host/src/session.rs:72–117`, :204–225).
* **F:** writer checks held inode/path/stamp; after fault it reopens and validates. Read-only follow reads whole lines only through owner-applied end with 256-record/2MiB allowance, distinct from physical EOF (`crates/host/src/session/journal.rs:147–181`, `crates/host/src/session.rs:190–202`, `crates/host/src/session/follow.rs:1–16`).
* **F:** “remove” writes synced .removed marker and recursively marks recognized children, retaining all files. Delete requires under-root identity, writes marker, recursively unlinks without following symlinks, removes directory then syncs parent (`crates/host/src/session.rs:540–604`). Child recognition errors are discarded through is_ok; children enumeration may hide IO failures (`crates/host/src/session.rs:551–555`, :741–749).
* **H, high:** delete's comment “failure leaves session marked” is not guaranteed: remove_tree enumerates every name, including .removed, without reserving marker until last. A later removal error can leave a partial unmarked directory. Test deterministic entry ordering plus injected unlink error; preserve marker until all other removals complete (`crates/host/src/session.rs:558–595`). Recursion also retains one Directory FD per depth without explicit depth cap; include low-RLIMIT/deep-tree deletion in resource tests, do not mistake this for normal per-turn retention (`crates/host/src/session.rs:582–595`).
* **F:** settings/config and credential/media replacement have explicit synced temp→rename→directory fences; plain create_file does not promise durability. Tool artifact captures lack matching fsync ordering before log reference, as discussed in S5 (`crates/host/src/file.rs:79–88`, :100–110, `crates/host/src/config.rs:345–397`, `crates/host/src/media.rs:15–17`, `crates/host/src/auth/chatgpt.rs:91–96`, `crates/runtime/src/execution/tools.rs:379–394`).

## 4. Provider round-trip integrity

Requirements here are implementation/reference-derived, **not normative provider-spec certification**. Exactly three wires exist (`crates/core/src/wire.rs:39–53`).

| Wire | Round-trip contract / current behavior |
|---|---|
| Anthropic Messages | Signed thinking text+signature, redacted data, tool_use/result IDs and ordering. No blank text; retries cannot end with assistant prefill. lh normalizes start blocks, appends signature deltas, replays eligible thinking, strips changed-prefix thinking with unsent count, merges adjacent roles, hashes incompatible IDs (and lh_-prefixed IDs) consistently. Cache markers separate from signed payload (`crates/core/src/wire/anthropic.rs:195–255`, :300–338, :410–463, :483–543, `crates/engine/src/model.rs:287–300`). |
| Chat Completions / gateways | Tool call IDs/name/args paired in order; reasoning text or reasoning_details/signatures/encrypted kinds where supported. lh merges detail fragments by type/index, sends details only after matching prefix, otherwise textual reasoning fallback; moves tool files to user message after tool batch. Only exact HTTPS opencode.ai gets reasoning_content, required even empty there (`crates/core/src/wire/chat.rs:235–268`, :426–469, `crates/engine/src/model.rs:367–385`). |
| Responses / ChatGPT | Ordered output IDs, reasoning encrypted_content/summary, function_call item ID and call_id, paired outputs, message phase when supplied. lh requests encrypted_content/store:false and clones whole item.done Value, preserving phase/unknown fields within supported item types; replays complete output Values. Only message/function_call/reasoning supported. Terminal response output not reconciled (`crates/core/src/wire/responses.rs:192–204`, :224–292, :353–397; phase/item pairing comparison `~/.cache/harness-refs/pi/packages/ai/src/api/openai-responses-shared.ts:55–78`, :359–373). |

### Transformation boundary inventory

| Boundary | Filter/drop/rewrite/reorder; rejection risk |
|---|---|
| Model/wire/endpoint switch | Copy clears provider_state when seal ineligible. Predicate: endpoint+wire exact, Chat/Responses model equal; Anthropic model may differ. Comment says Claude same model but implementation does opposite—real documentation drift, not proof predicate wrong (`crates/core/src/wire.rs:657–687`, :725–742). **H, medium:** switching tool-active conversation into thinking-required model can preserve pairing yet lack required reasoning. Need concrete fixture. |
| Prefix changes: tools/instructions/earlier messages/media projection | Anthropic thinking / Chat details filtered on prefix mismatch; Responses has no prefix gate. Empty omitted projection doesn't extend prefix; cache markers excluded. Count unsent_thinking persisted (`crates/core/src/wire.rs:581–600`, :691–710, `crates/core/src/wire/anthropic.rs:410–411`, :483–520, `crates/core/src/wire/chat.rs:426–444`, `crates/core/src/record.rs:307–310`). **H, medium:** missing required thinking in latest tool segment is model-specific risk; dropping signatures universally is not a safe repair policy. |
| Edit | Chat clears seal; Responses retains only reasoning items; Anthropic retains leading thinking. Reconstructed Responses text lacks original message ID/phase. Runtime now prevents sendable→unsendable edits; damaged histories permit repair. Do not report fixed P1 as open (`crates/core/src/wire.rs:59–87`, `crates/runtime/src/owner/resident.rs:291–330`, `docs/state-machines.md:64–110`). **H, medium:** phase-sensitive model behavior/rejection after reconstruction needs fixture. |
| Abort / stream cut / retry | Partial tool calls never kept or run. Chat keeps text+reasoning as plain assistant, Responses text only, Anthropic retry discards text but cancel keeps for next user prompt. No final-failure/cancel rebuild absent another attempt (`crates/engine/src/model.rs:194–224`, :287–312). **H, medium-high:** partial Responses plain assistant continuation without opaque reasoning/phase is not a universally proven legal continuation. |
| Argument repair | Invalid JSON/nonobject/oversize args become {}, with diagnostic; Responses stored function_call arguments also rewritten. Intentional non-verbatim executable-data repair, not opaque signed-state truncation (`crates/core/src/conversation.rs:445–463`, `crates/core/src/wire/responses.rs:253–278`). |
| IDs / pairing | sendable rejects orphan/trailing/misordered results before HTTP; duplicate ID reply rejected/retried; Anthropic IDs mapped, results consistently; tool file user message only after result batch (`crates/engine/src/model.rs:119–123`, :326–335, `crates/core/src/conversation.rs:833–955`, `crates/core/src/wire/anthropic.rs:499–543`, `crates/core/src/wire/chat.rs:455–469`). |
| Cache / extra_body | Anthropic markers and Responses prompt_cache_key added; extra_body merged last but config reserves harness fields. Body hash != signed prefix hash (`crates/core/src/wire/anthropic.rs:459–470`, `crates/core/src/wire.rs:695–699`, `crates/engine/src/model.rs:345–349`, `crates/config/src/settings.rs:471`). |
| Rewind / compaction | Active prefix changes influence seal eligibility; detailed semantics delegated. Next request + interrupted-tool evidence repair are this audit's concern (`docs/state-machines.md:100–107`, `crates/core/src/wire/anthropic.rs:483–520`, `crates/engine/src/children.rs:196–238`). |
| Sub-agent response | Separate child provider context/log; parent gets tool artifact/result, not child encrypted reasoning. Appropriate isolation; recovery evidence never dispatches (`crates/runtime/src/execution/agents.rs:318–335`, `crates/engine/src/children.rs:193–238`). |
| Client redaction | provider_state/reasoning payload excluded client-side, not owner/log. Never rebuild request from redacted UI projection (`crates/core/src/wire.rs:201–203`, `crates/core/src/event.rs:169–176`, `crates/runtime/src/execution/host.rs:69–88`). |
| Size bounds / unknown items | Replay≤2MiB/64 items; data exceeding limits fails instead of silently retaining partial seal. Unsupported Responses item types rejected; this is intentional support limit, not unnoticed data drop (`crates/core/src/wire.rs:514–540`, `crates/core/src/wire/responses.rs:192–204`, :287–292). |

### Compatibility targets to prove, not assert as observed incidents

* **Terminal encrypted reasoning — H medium-high:** terminal output ignored, Pi patches late encrypted_content. Test item.done without encrypted_content then terminal response containing it; assert next tool continuation exact opaque replay; include terminal-only output (`crates/core/src/wire/responses.rs:224–244`, `~/.cache/harness-refs/pi/packages/ai/src/api/openai-responses-shared.ts:606–622`).
* **Phase after partial/cancel/edit — H medium:** completed items preserve phase, reconstruction doesn't; don't claim phase always required or always dropped (`crates/core/src/wire/responses.rs:360–374`, `crates/engine/src/model.rs:287–312`, `~/.cache/harness-refs/pi/packages/ai/src/api/openai-responses-shared.ts:55–78`).
* **Anthropic start signature — F conditional loss, H medium provider relevance:** start creates signature="" and copies thinking only; initial nonempty signature lost unless later delta supplies it. Need actual legal endpoint/proxy fixture (`crates/core/src/wire/anthropic.rs:201–225`).
* **Chat capabilities via custom URL — H medium-high:** reasoning_content-required backend behind custom origin doesn't receive special field. Prefer explicit capability, not another hostname chain (`crates/engine/src/model.rs:367–385`).

**Gap:** no captured rejected request from author's incidents; no proof all legal model switches/aborts fail. These are precise source-derived compatibility hypotheses with offline fixture targets.

## 5. Durability of long runs

| Disruption | Behavior and exactness |
|---|---|
| Runtime crash / SIGKILL | Accepted/Started/Done fenced; other records Sync::Later until fence. Live output, decoding, affinity and warnings not checkpointed. Resume repairs pending tools as Interrupted/evidence, never blindly runs again. Evidence restart, **not exact execution resume** (`crates/host/src/session.rs:244–258`, `crates/engine/src/lib.rs:66–72`, `crates/core/src/event.rs:13–15`, `crates/engine/src/children.rs:193–238`). |
| Client disconnect | Detach+nudge, not cancel; busy work keeps daemon. Recover durable state plus bounded latest live replay; explanations can vanish (`crates/runtime/src/transport.rs:116–123`, :379–393, `crates/runtime/src/owner.rs:439–441`, `crates/runtime/src/live.rs:1–8`). |
| Sleep/wake | No explicit suspend transition identified; HTTP deadlines/cancel/pool probe drive behavior. Probe cannot prevent subsequent close race. **H medium:** wake yields timeout/retry exhaustion, not automatic long outage recovery. Platform monotonic/suspend test needed (`crates/host/src/http.rs:151–161`, `crates/host/src/http/stream.rs:52–78`, :130–138, `crates/engine/src/model.rs:137–148`). |
| Network loss mid-stream | Attempt recorded, partial policy above, no tool execution without complete validated reply. Done on final error if writer healthy. Retry not exact byte continuation; text may duplicate (`crates/engine/src/stream.rs:22–58`, `crates/engine/src/model.rs:194–224`, `crates/engine/src/serve.rs:193–211`). |
| Minutes provider outage | Usually default five attempts, immediate exit for Retry-After>8s. No durable suspended/retry-later state. Attempts also incur network idle timeout, so total elapsed not simply 7.5 seconds (`crates/config/src/settings.rs:38–41`, `crates/engine/src/model.rs:137–148`, `crates/runtime/src/execution/effects.rs:263–270`). |
| Never-returning tool | Shell/MCP timeout+cancel; group/leader kill and bounded shell drain. MCP cancel sends notification but effect may still run. Kernel waits not forcibly cancellable. Daemon shutdown _exit bounded; in-process Host drop may block cleanup (`crates/host/src/executor.rs:696–731`, :787–840, `crates/host/src/mcp.rs:520–543`, :739–768, `crates/runtime/src/transport.rs:363–377`, `crates/runtime/src/lib.rs:185–195`). |
| Child death/panic | Owner publishes linked failure; durable exact dispatch identity reconciles evidence. Effect panic maps RuntimeEffectFailed; engine unwind handled by worker. Noncancel cleanup-wait failures still dropped (`crates/runtime/src/owner.rs:1186–1204`, :1222–1230, `crates/runtime/src/execution/effects.rs:198–203`, `crates/engine/src/children.rs:193–238`, :364–369). |
| Disk full / EIO / EMFILE logging | Journal poisoned, refuses until reopen; rollback best effort. log_failed warning separate from turn result; no completion reserve or alternate durable error sink (`crates/host/src/session/journal.rs:231–234`, :280–288, :298–314, `crates/runtime/src/execution.rs:628–638`, `crates/engine/src/serve.rs:65–74`). |
| Machine/power loss of artifacts | Tool output capture writes File but no sync before returning tool result. Journal Done sync does not sync another file. Media path does synced replace+directory sync. **H high:** output durability weaker than durable result reference; add explicit artifact fence before result publication, with policy for partial interrupted output (`crates/host/src/executor.rs:253–264`, `:735–744`, `crates/runtime/src/execution/tools.rs:379–394`, `:354–365`, `crates/runtime/src/execution/agents.rs:318–345`, `crates/host/src/media.rs:15–17`, `crates/host/src/file.rs:79–88`). |
| Corrupt / torn log | Interior invalid record fails replay; torn last line saved durably before next write. VERSION=17, no converters. Not arbitrary corrupt-history truncation (`crates/host/src/session.rs:45`, :391–487, :779–797, `crates/host/src/session/journal.rs:293–304`). |

**Stop without lasting explanation:** ephemeral warnings lost detach/reset/restart, daemon accept/spawn failures close peer, failed settings revision cleared with warning, Done append failed but original result survives, unreadable recovery Ok, noncancel cleanup-wait error discarded. These are not proof UI never displayed an error; actual consumer rendering is out of scope (`crates/runtime/src/owner.rs:439–441`, `crates/runtime/src/transport.rs:324–344`, `crates/runtime/src/owner/settings.rs:143–151`, `crates/engine/src/serve.rs:65–74`, `crates/runtime/src/owner.rs:997–1002`, `crates/engine/src/children.rs:364–369`).

## 6. Machines and phase/timing contract after b3bc77c

| Machine | Representation and remaining loose state |
|---|---|
| Session/log | History open/started/ended + transcript/input ledger; Journal locked/failed/torn/bytes/durable/applied. Held-lock guard now enforced; ownership metadata avoids second fold (`crates/core/src/history.rs:29–113`, `crates/host/src/session/journal.rs:67–90`, :139–145, `crates/runtime/src/execution/host.rs:47–66`). |
| Owner/resident | Optional resident+Operation mailbox; State busy/finishing/send_now/restarted/launch/inserting/handle/link/shutting_down/log_failed; Machine cfg/servers/variables/pending/revision/pin. Invalid combinations representable (`crates/runtime/src/owner/resident.rs:18–63`, `crates/runtime/src/owner.rs:242–252`, :413–461). |
| Agent | ChildProgress interval/stopping/result/admitted/delivered + Pin/Link. Correctness depends on methods/tokens, not phase variants (`crates/runtime/src/owner.rs:253–277`, `crates/runtime/src/registry.rs:33–42`). |
| Turn | Run inputs/affinity/request_failed/compaction_failed/stopped; call-local attempt/retries/renewed. Boundary pumps controls/admissions; no typed foreground phase (`crates/engine/src/lib.rs:64–100`, `crates/engine/src/model.rs:92–96`). |
| Decoders | Flags/slots/open/status, strict protocol ordering checks. Earlier plan explicitly deferred rewrite absent failing stream (`crates/core/src/wire/anthropic.rs:21–40`, `crates/core/src/wire/responses.rs:14–46`, `docs/state-machines.md:500–502`). |
| Warming | Policy Activity plus active/paused/real_busy/finishing/running; native job lifecycle separate. P7 settles writer handoff; do not re-report its old bug (`crates/engine/src/warming.rs:141–165`, `docs/state-machines.md:389–456`). |
| MCP/auth | MCP Running/Broken/Exited carries child in phase; auth Ready/Refreshing durable marker intentionally treats ambiguous refresh as login-required (`crates/host/src/mcp.rs:251–266`, `crates/host/src/auth/chatgpt.rs:39–42`, :1–2). |

### Exact phase and timing facts: known vs emitted

| Fact | Current production/emission |
|---|---|
| Requested/generating | Requested before attempt; Generating on first text/reasoning/tool-argument output. Live phase carries no start timestamp (`crates/engine/src/model.rs:98–100`, `crates/engine/src/stream.rs:112–121`, `crates/core/src/live.rs:10–20`, :40–44). |
| Thinking/text | Distinct deltas; reasoning elapsed_ms since attempt. Client payload redacted, presence survives. Event text has no elapsed_ms; no Thinking phase/interval (`crates/core/src/event.rs:23–35`, :169–176, `crates/core/src/live.rs:45–52`). |
| Retrying | Attempt number/status/error/ms/retry_ms durable; engine knows until Moment and renewal-vs-backoff. No live RetryScheduled/deadline schema (`crates/core/src/record.rs:283–309`, `crates/engine/src/model.rs:144–148`, :224–237). |
| Tool running | Pending transcript call+policy; final ToolResult elapsed_ms/status/output/artifact. Facts.current ≤200-char call. Activity agenting/tooling/working inferred from pending call, not actual execution/wait (`crates/runtime/src/owner/read.rs:473–484`, :603–624, `crates/core/src/conversation.rs:598–621`). |
| Waiting approval | Owner holds run/id/call/why/reply/budget, emits Approval/Resolved identity. No question start-time/duration (`crates/runtime/src/owner.rs:400–405`, `crates/core/src/event.rs:185–206`). |
| Waiting child | Boundary/WaitSet know subscriptions and optional until; warming pause tracks child wait. No explicit foreground child-wait phase/timer (`crates/runtime/src/execution/model.rs:109–138`, :211–213, `crates/core/src/live.rs:10–20`). |
| Compacting | Compacting/Compacted with removed/failure, no shared phase interval clock (`crates/core/src/event.rs:42–52`, `crates/core/src/live.rs:57–65`). |
| Turn/session times | Started.at_ms wall time; Done.ms invocation incl preflight; optional Done.at_ms tracing. Facts.started_ms/open/ended/turns/completed. Attempt.ms/output_ms/answer_ms, usage/provider Speed. Tool elapsed_ms. Several origins/domains, not coherent timer ledger (`crates/core/src/record.rs:93–95`, :122–135, :283–309, `crates/core/src/projection.rs:62–91`, `crates/runtime/src/owner/read.rs:448–484`). |
| Owner/warming/transport | Status run/busy/failure/log_failed/queue/warnings/warming; approvals separate. Transport connected/retry_ms/refused is connection state, not provider retry. Four live phases: Requested/Generating/Dropping/Compacting (`crates/core/src/event.rs:215–263`, `crates/core/src/live.rs:10–20`). |

**P:** one owner-produced foreground `{run, agent, phase, since, elapsed_ms, operation, attempt, retry_due?}` plus orthogonal warming/connectivity. Thinking/text are observed output modes, not hidden cognition claims. Approval and child wait distinct. Accumulate duration at transitions once; timestamped snapshots, not UI-local reconstructed clocks. Keep billing data, don't introduce competing authority (`crates/runtime/src/owner/read.rs:448–484`, `crates/core/src/record.rs:283–309`).

## 7. Structural problems ranked by payoff

| Rank | Evidence / problem | Simpler design (P) |
|---|---|---|
| 1 | Owner phase bag and cross-lock choreography, duplicated foreign/normal resets (`crates/runtime/src/owner.rs:413–461`, :1144–1170, :1210–1303). | Resident-owned OwnerPhase Idle/Running(RunState)/Finishing/Faulted/Stopping; pure transition outputs. Separate durable ledger from transient routes. Inventory all field reads before edit. |
| 2 | Parallel Error facts, record Failure, authority Failure, memory warnings, panic file, tool text (`crates/core/src/error.rs:23–59`, `crates/core/src/record.rs:373–405`, `crates/runtime/src/owner.rs:439–446`, `crates/runtime/src/lib.rs:280–310`). | One bounded redacted diagnostic envelope, append+publish path, emergency sink. Delete competing formatting/status mirrors after consumer proof. |
| 3 | Partial reply transcript decisions tangled with retries; eligibility comment contradicts model predicate (`crates/engine/src/model.rs:119–237`, `crates/core/src/wire.rs:725–742`). | Wire disposition Completed/RetryDiscard/InterruptedDisplayOnly; display fragments distinct from sendable transcript. Reconcile terminal items once, capabilities as data. |
| 4 | Local-only resource caps; MCP helper ownership outside server lifecycle (`crates/runtime/src/transport.rs:35`, `crates/runtime/src/registry.rs:31`, `crates/host/src/mcp.rs:385–400`). | Shared budget reservations, teardown guard owns helper cancellation/completion. Reuse RAII; remove resource-failure-as-absence. |
| 5 | Files mostly inline tests: owner tests start 2237/7282 lines; session 800/2928; transport 751/2182; client 1953/2200 (`crates/runtime/src/owner.rs:2237`, `crates/host/src/session.rs:800`, `crates/runtime/src/transport.rs:751`, `crates/host/src/client.rs:1953`). | Contract-focused scenario/fault modules, not file-size cosmetic split. Owner ~2.2k production spans admission/recovery/publication; client ~1.95k spans discovery/uploads/projection/watch: separate protocol, assembler, discovery, not another public client wrapper. |
| 6 | Repeated validate/write/apply/publish/release/fault across run/idle/settings/warming/edit (`crates/host/src/session.rs:239–265`, `crates/runtime/src/execution.rs:597–637`, `crates/runtime/src/owner/settings.rs:112–132`, `crates/runtime/src/owner/resident.rs:291–330`). | Common transaction outcome applied_end/durable_end/diagnostics; publish after fence; journal remains fold-free, lock innermost. Delete duplicate fault-report paths. |
| 7 | Wire protocols genuinely differ, but shared framing/replay utilities exist (`crates/core/src/wire.rs:514–600`, `crates/core/src/wire/responses.rs:224–244`, `crates/core/src/wire/anthropic.rs:170–194`). | Reuse bounded helpers where contract matches; explicit terminal validation stays wire-specific. Avoid generic provider mega-trait. |
| 8 | Concurrency tests strong but grow bespoke phase manipulation/fault knobs (`crates/runtime/src/owner.rs:226–239`, :2435–2448, `crates/host/src/session/journal.rs:267–278`). | Pure transition enumeration + deterministic barriers; resource trend tests and provider golden fixtures, not more sleeps. |

**Dead/legacy code:** no proven dead production subsystem identified. Don't delete a single-caller API just for appearance. session::edit is described as test-only in implemented plan, synthetic hosts intentional evaluation/test infrastructure. Narrow production surface after call-site proof; don't add converters/backcompat (`docs/state-machines.md:100–107`, `crates/host/src/session.rs:763–777`, `crates/engine/src/synthetic.rs:1–8`, `AGENTS.md:6`).

**Reference comparison:** Pi preserves phase signatures and patches late encrypted reasoning; lh already retains complete item Values, so needs terminal reconciliation, not Pi's whole abstraction (`~/.cache/harness-refs/pi/packages/ai/src/api/openai-responses-shared.ts:55–78`, :606–622, `crates/core/src/wire/responses.rs:192–204`). Codex documents transport retry/fallback budget tradeoff; lh should keep simpler HTTP-only transport but explicitly own outage budget (`~/.cache/harness-refs/codex/codex-rs/core/src/client.rs:23–26`, :2656, `crates/engine/src/model.rs:137–148`). Opencode/deepseek were not independently surveyed deeply; no comparative conclusions about them.

## 8. Ranked fix list

Sizes S=localized, M=multiple modules, L=state/format redesign; risk behavioral. All tests offline, injected clock/barriers, bound checks (`AGENTS.md:3–5`).

| ID | Problem → change | Size / risk | Proof test |
|---|---|---|---|
| R01 | Ephemeral errors → durable redacted diagnostics + common append/publish + emergency sink (`crates/runtime/src/owner.rs:439–441`, `crates/runtime/src/execution.rs:628–638`). | M / medium; VERSION bump | Provider 400 explanation/settings error/Done fsync EIO: visible now and after restart, or explicit emergency-sink/durability-unavailable; assert no secrets. |
| R02 | Responses terminal data ignored → reconcile terminal items, reject conflict, retain encrypted content/phase (`crates/core/src/wire/responses.rs:224–244`). | S–M / medium | Late encrypted_content, terminal-only items, conflicting final data; exact next tool-continuation replay. |
| R10 | Artifact durability + total disk growth → sync artifact and directory before durable reference, explicit quota/completion reserve, no silent history deletion (`crates/runtime/src/execution/tools.rs:379–394`, `crates/host/src/executor.rs:253–264`, `crates/host/src/session/journal.rs:231–234`). | M / medium | Fault artifact sync/dir sync: never publish durable success reference; simulate lost unsynced files, validate resume explanation; quota boundary reserves terminal diagnostic; coordinate compaction owner. |
| R03 | Aggregate EMFILE exposure → shared FD budgets/headroom/high-water diagnostics (`crates/runtime/src/transport.rs:98–100`, `crates/host/src/mcp.rs:214–229`). | M / medium | Low-RLIMIT subprocess many owners/MCP/watches; pre-open bounded refusal, reporting still works, churn baseline on macOS/Linux. |
| R04 | Detached MCP helper lifetime → owned/cancellable bounded helper teardown, cap live servers (`crates/host/src/mcp.rs:385–400`, :739–775). | M / high | Escaped descendant holds stderr/stdout; repeated restart cycles leave no helper/FD growth, never claim uncertain effect cancelled. |
| R05 | Short outage tolerance → elapsed/attempt budget, long Retry-After, jitter, durable RetryScheduled (`crates/engine/src/model.rs:137–148`, :438–440). | M / medium | 429 wait60s + minutes 503 then success with fake clock; immediate cancel; budget exhaustion durable; auth/400 no loop. |
| R06 | Display fragments become transcript → wire-specific interrupted disposition + reasoning capabilities (`crates/engine/src/model.rs:287–312`, :374–385). | M / high | Cancel/cut text/thinking/args on all wires; no partial tool dispatch; phase/reasoning-required continuation valid. |
| R07 | Owner state bag → typed phases, one transition path, delete resets (`crates/runtime/src/owner.rs:413–461`, :1144–1303). | L / high | Model admit/stop/force/detach/child/log-fault transitions; existing races; impossible idle+handle/wrong-run completion. |
| R08 | Hidden secondary/resource errors → absence/abandonment distinct from failure, preserve causal chain (`crates/host/src/session.rs:741–749`, `crates/engine/src/children.rs:364–369`, `crates/runtime/src/transport.rs:324–344`). | M / medium | Fault catalogue operations and delete-after-marker unlink: both causes visible/durable, failed delete stays marked; absent optional marker harmless; lost receiver never undoes committed work. |
| R09 | Inferred phase/fragmented timers → owner authoritative phase/time event+snapshot (`crates/runtime/src/owner/read.rs:473–484`, `crates/core/src/live.rs:10–20`). | M / medium | Requested→thinking→tool→approval→retry→done, attach midway correct elapsed, no double count. |
| R11 | Test/file complexity + repeated transactions → contract modules/common outcome (`crates/runtime/src/owner.rs:2237`, `crates/runtime/src/owner/settings.rs:112–132`). | M / low–medium | Same deterministic suites + fence/publication ordering, duplicate paths removed without behavior change. |

## Verification and gaps

* Performed source census, constructor/ignore/open sweeps, targeted control-flow reading, implemented-plan comparison and limited Pi/Codex comparison. No builds/tests/provider calls/FD sampling. This is research, not fix validation.
* No exact-resume promise: evidence recovery is strong but live stream/native effects/routing/warnings aren't checkpoints (`crates/engine/src/children.rs:193–238`, `crates/engine/src/lib.rs:66–72`, `crates/runtime/src/owner.rs:439–441`).
* Appendices are mechanical inventories, not compiler-derived exhaustiveness for dynamic strings or indirect ignored results. Remaining: artifact crash-ordering fault test, dynamic constructor caller trace, helper termination proof, captured failed OpenAI/Anthropic turn pair, real FD high-water/RLIMIT, macOS suspend timing. UI and deep history semantics intentionally delegated.

## Appendix A. Error producer inventory

This source scan covers literal `Error::new`/`Self::new` sites before each file’s inline test module in the six src trees; excluded dedicated test modules, retained synthetic scenario host (effect-free infrastructure). Constructor-shaped non-error Self::new entries are excluded below. It does not claim every arbitrary runtime-interned string is statically enumerable (`crates/core/src/error.rs:322–340`, `:371`).

Handling key for **every row**: **R** = name eligible for engine retry (status/budget/Retry-After still gate it); **H** = HttpStatus retry only 408/425/429/5xx; **T** = not engine-retried. A producer in config/core validation returns through its caller; during a turn → Done; during request/decode → Attempt then Done; native tool errors → ToolResult; preflight/control/CLI → request/CLI result, not necessarily session log. S2.2 lists erasure exceptions. These routing facts follow `crates/engine/src/model.rs:133–180`, `:395–417`, `crates/engine/src/serve.rs:58–74`, `crates/runtime/src/execution/tools.rs:329–361`. Thus T means **today no model retry**, not recommendation to stop on every tool failure.

| Name | Handling | Literal producer(s) |
|---|---|---|
| AdmissionRoute | T | `crates/runtime/src/execution/model.rs:69`, `crates/runtime/src/owner.rs:1973` |
| AdmissionRouteLimit | T | `crates/runtime/src/owner.rs:363` |
| AgentCycle | T | `crates/config/src/settings.rs:544` |
| AmbiguousSession | T | `crates/host/src/session/id.rs:107` |
| AuthAccountChanged | T | `crates/host/src/auth/chatgpt.rs:118` |
| AuthRefreshUncertain | T | `crates/host/src/auth/chatgpt.rs:216`, `crates/host/src/auth/chatgpt.rs:239` |
| AuthSaveUncertain | T | `crates/host/src/auth/chatgpt.rs:97` |
| Busy | T | `crates/runtime/src/owner/resident.rs:276`, `crates/runtime/src/owner/resident.rs:293`, `crates/runtime/src/owner/resident.rs:350`, `crates/runtime/src/owner/resident.rs:388` |
| ChildChanged | T | `crates/host/src/socket/watch.rs:329` |
| ChildFailed | T | `crates/runtime/src/owner.rs:1226` |
| ChildIntervalChanged | T | `crates/runtime/src/owner/children.rs:131`, `crates/runtime/src/owner/children.rs:173` |
| ChildNotAccepted | T | `crates/runtime/src/owner/children.rs:182` |
| ChildWatchChanged | T | `crates/runtime/src/execution/model.rs:134` |
| ChildWatchLimit | T | `crates/host/src/socket/watch.rs:375` |
| ConfigPathUnavailable | T | `crates/host/src/config.rs:330` |
| ConflictingResponse | T | `crates/core/src/wire/responses.rs:161`, `crates/core/src/wire/responses.rs:200`, `crates/core/src/wire/responses.rs:218`, `crates/core/src/wire/responses.rs:231` |
| ConnectFailed | R | `crates/host/src/http/stream.rs:392` |
| ConnectLimit | T | `crates/host/src/http/stream.rs:42` |
| Detached | T | `crates/lh/src/cli.rs:861` |
| DuplicateResponseItem | T | `crates/core/src/wire/responses.rs:313` |
| DuplicateToolCall | R | `crates/core/src/conversation.rs:825`, `crates/core/src/conversation.rs:963` |
| EditorLimit | T | `crates/host/src/client.rs:566`, `crates/host/src/client.rs:574`, `crates/host/src/client.rs:577`, `crates/runtime/src/owner/resident.rs:296` |
| EffectIdLimit | T | `crates/runtime/src/execution/tools.rs:94` |
| EmptySummary | T | `crates/engine/src/compaction.rs:102` |
| EndpointChanged | T | `crates/runtime/src/execution/agents.rs:621`, `crates/runtime/src/execution.rs:507` |
| HomeUnavailable | T | `crates/host/src/session/id.rs:73` |
| HttpStatus | H | `crates/engine/src/stream.rs:143`, `crates/host/src/http.rs:380`, `crates/host/src/warm.rs:119` |
| IncompatibleContinuation | T | `crates/core/src/wire/chat.rs:359`, `crates/core/src/wire.rs:553` |
| IncompleteResponse | T | `crates/core/src/wire/anthropic.rs:73`, `crates/core/src/wire/anthropic.rs:185`, `crates/core/src/wire/chat.rs:93`, `crates/core/src/wire/chat.rs:227`, `crates/core/src/wire/responses.rs:74`, `crates/core/src/wire/responses.rs:225`, `crates/core/src/wire/responses.rs:316` |
| IncompleteStream | R | `crates/core/src/wire/anthropic.rs:91`, `crates/core/src/wire/chat.rs:50`, `crates/core/src/wire/chat.rs:107`, `crates/core/src/wire/chat.rs:146`, `crates/core/src/wire/responses.rs:88`, `crates/core/src/wire.rs:850` |
| InconsistentFinish | T | `crates/core/src/wire/anthropic.rs:97`, `crates/core/src/wire/chat.rs:125` |
| InputChanged | T | `crates/core/src/input.rs:81` |
| InputIdLimit | T | `crates/host/src/client.rs:84` |
| InputLimit | T | `crates/host/src/config.rs:183`, `crates/host/src/file.rs:164`, `crates/config/src/settings.rs:382` |
| InputPending | T | `crates/runtime/src/execution.rs:403` |
| InputPendingLimit | T | `crates/core/src/input.rs:105`, `crates/engine/src/input.rs:69` |
| InputSequenceLimit | T | `crates/core/src/input.rs:53` |
| InvalidAccepted | T | `crates/core/src/input.rs:102` |
| InvalidAlias | T | `crates/core/src/command.rs:82` |
| InvalidApproval | T | `crates/core/src/policy.rs:43` |
| InvalidArgument | T | `crates/core/src/command.rs:208`, `crates/host/src/session/id.rs:80`, `crates/lh/src/cli.rs:1336` |
| InvalidArgv | T | `crates/core/src/argv.rs:23`, `crates/core/src/argv.rs:44`, `crates/core/src/argv.rs:49`, `crates/core/src/argv.rs:96` |
| InvalidArtifact | T | `crates/core/src/history.rs:620` |
| InvalidAuthResponse | T | `crates/host/src/auth/chatgpt.rs:368` |
| InvalidCertificate | T | `crates/host/src/http.rs:129`, `crates/host/src/http.rs:132`, `crates/host/src/http.rs:135` |
| InvalidChildPath | T | `crates/runtime/src/registry.rs:210` |
| InvalidClock | T | `crates/host/src/auth/chatgpt.rs:60` |
| InvalidConfig | T | `crates/core/src/wire/anthropic.rs:391`, `crates/config/src/document.rs:61`, `crates/config/src/document.rs:70`, `crates/config/src/settings.rs:47`, `crates/config/src/settings.rs:128`, `crates/config/src/settings.rs:134`, `crates/config/src/settings.rs:263`, `crates/config/src/settings.rs:266`, `crates/config/src/settings.rs:270`, `crates/config/src/settings.rs:273`, `crates/config/src/settings.rs:281`, `crates/config/src/settings.rs:289`, `crates/config/src/settings.rs:380`, `crates/config/src/settings.rs:394`, `crates/config/src/settings.rs:455`, `crates/config/src/settings.rs:467` |
| InvalidCredential | T | `crates/host/src/auth/chatgpt.rs:47`, `crates/host/src/auth/chatgpt.rs:52`, `crates/host/src/auth/chatgpt.rs:95`, `crates/host/src/auth/chatgpt.rs:114`, `crates/host/src/auth/chatgpt.rs:122`, `crates/host/src/auth/chatgpt.rs:131`, `crates/host/src/auth/chatgpt.rs:140`, `crates/host/src/auth/chatgpt.rs:142`, `crates/host/src/auth/chatgpt.rs:145`, `crates/host/src/auth/chatgpt.rs:154`, `crates/host/src/auth/chatgpt.rs:164`, `crates/host/src/auth.rs:28` |
| InvalidCredentialSource | T | `crates/config/src/settings.rs:321` |
| InvalidDirectory | T | `crates/host/src/file.rs:203` |
| InvalidDispatch | T | `crates/runtime/src/owner/read.rs:189` |
| InvalidEffectCompletion | T | `crates/runtime/src/execution/model.rs:302`, `crates/runtime/src/execution/model.rs:309` |
| InvalidEffort | T | `crates/config/src/settings.rs:335` |
| InvalidEndpoint | T | `crates/core/src/url.rs:24`, `crates/core/src/url.rs:91`, `crates/host/src/http/stream.rs:285` |
| InvalidExtraBody | T | `crates/config/src/settings.rs:473` |
| InvalidHeader | T | `crates/host/src/http.rs:347`, `crates/host/src/http.rs:356` |
| InvalidId | T | `crates/core/src/wire/responses.rs:278` |
| InvalidInputAck | T | `crates/core/src/input.rs:145` |
| InvalidInputFence | T | `crates/core/src/input.rs:153` |
| InvalidInputIdentity | T | `crates/core/src/input.rs:71`, `crates/engine/src/input.rs:65`, `crates/engine/src/serve.rs:40`, `crates/engine/src/serve.rs:153`, `crates/host/src/client.rs:728`, `crates/runtime/src/owner/admission.rs:20` |
| InvalidInputMessage | T | `crates/core/src/history.rs:292`, `crates/core/src/history.rs:298` |
| InvalidJson | T | `crates/core/src/error.rs:453` |
| InvalidKey | T | `crates/core/src/keys.rs:90` |
| InvalidMountName | T | `crates/config/src/settings.rs:122` |
| InvalidPath | T | `crates/host/src/client.rs:306`, `crates/host/src/client.rs:1619`, `crates/host/src/client.rs:1622`, `crates/host/src/client.rs:1737`, `crates/host/src/file.rs:367`, `crates/host/src/file.rs:369`, `crates/host/src/session/physical.rs:73`, `crates/host/src/session.rs:572`, `crates/host/src/session.rs:575`, `crates/host/src/socket/watch.rs:139`, `crates/config/src/document.rs:117`, `crates/config/src/document.rs:124`, `crates/lh/src/cli.rs:1299` |
| InvalidPeer | T | `crates/host/src/socket.rs:167`, `crates/host/src/socket.rs:176`, `crates/host/src/socket.rs:201` |
| InvalidPkce | T | `crates/host/src/auth/chatgpt.rs:399` |
| InvalidProfile | T | `crates/config/src/settings.rs:574`, `crates/config/src/settings.rs:578` |
| InvalidPrompt | T | `crates/host/src/client.rs:1946`, `crates/host/src/config.rs:282`, `crates/config/src/prompts.rs:51`, `crates/config/src/prompts.rs:57`, `crates/lh/src/cli.rs:650`, `crates/lh/src/cli.rs:654` |
| InvalidProxy | T | `crates/host/src/http/proxy.rs:86` |
| InvalidRecord | T | `crates/core/src/conversation.rs:860`, `crates/core/src/history.rs:274`, `crates/core/src/history.rs:306`, `crates/core/src/history.rs:625`, `crates/core/src/history.rs:669`, `crates/core/src/history.rs:747`, `crates/core/src/history.rs:844`, `crates/core/src/history.rs:862`, `crates/runtime/src/owner/read.rs:241`, `crates/runtime/src/settings.rs:107` |
| InvalidRecordBoundary | T | `crates/host/src/session.rs:674` |
| InvalidResponse | T | `crates/core/src/json.rs:169`, `crates/core/src/json.rs:174`, `crates/core/src/json.rs:181`, `crates/core/src/wire/anthropic.rs:338`, `crates/core/src/wire/chat.rs:113`, `crates/core/src/wire/chat.rs:245`, `crates/core/src/wire/chat.rs:246`, `crates/core/src/wire/chat.rs:318`, `crates/core/src/wire/responses.rs:294`, `crates/core/src/wire/responses.rs:297` |
| InvalidResponseIndex | T | `crates/core/src/wire.rs:532` |
| InvalidResponseItem | T | `crates/core/src/wire/responses.rs:183` |
| InvalidRule | T | `crates/core/src/policy.rs:207` |
| InvalidScenario | T | `crates/engine/src/synthetic.rs:797`, `crates/engine/src/synthetic.rs:814`, `crates/engine/src/synthetic.rs:815`, `crates/engine/src/synthetic.rs:823`, `crates/engine/src/synthetic.rs:895` |
| InvalidScenarioRequest | T | `crates/engine/src/synthetic.rs:974` |
| InvalidServerName | T | `crates/config/src/layer.rs:348` |
| InvalidSession | T | `crates/core/src/history.rs:240`, `crates/host/src/session/list.rs:40`, `crates/host/src/session/listing.rs:105`, `crates/host/src/session.rs:483`, `crates/host/src/session.rs:502`, `crates/host/src/session.rs:504`, `crates/host/src/session.rs:509`, `crates/host/src/view.rs:64`, `crates/host/src/view.rs:246`, `crates/runtime/src/execution/agents.rs:615`, `crates/runtime/src/owner/resident.rs:312`, `crates/runtime/src/owner/settings.rs:103` |
| InvalidSettings | T | `crates/host/src/client.rs:736`, `crates/runtime/src/owner/admission.rs:17`, `crates/runtime/src/owner/children.rs:214`, `crates/runtime/src/owner/settings.rs:98`, `crates/runtime/src/owner.rs:564`, `crates/runtime/src/settings.rs:34`, `crates/runtime/src/settings.rs:95` |
| InvalidSkill | T | `crates/host/src/config.rs:260`, `crates/host/src/config.rs:263`, `crates/config/src/prompts.rs:75` |
| InvalidStream | T | `crates/core/src/sse.rs:90`, `crates/core/src/wire/anthropic.rs:54`, `crates/core/src/wire/anthropic.rs:62`, `crates/core/src/wire/anthropic.rs:128`, `crates/core/src/wire/anthropic.rs:132`, `crates/core/src/wire/anthropic.rs:137`, `crates/core/src/wire/anthropic.rs:143`, `crates/core/src/wire/anthropic.rs:153`, `crates/core/src/wire/anthropic.rs:159`, `crates/core/src/wire/anthropic.rs:167`, `crates/core/src/wire/anthropic.rs:176`, `crates/core/src/wire/anthropic.rs:182`, `crates/core/src/wire/anthropic.rs:191`, `crates/core/src/wire/anthropic.rs:200`, `crates/core/src/wire/chat.rs:39`, `crates/core/src/wire/chat.rs:46`, `crates/core/src/wire/chat.rs:63`, `crates/core/src/wire/chat.rs:73`, `crates/core/src/wire/chat.rs:77`, `crates/core/src/wire/chat.rs:82`, `crates/core/src/wire/chat.rs:170`, `crates/core/src/wire/chat.rs:180`, `crates/core/src/wire/chat.rs:193`, `crates/core/src/wire/chat.rs:201`, `crates/core/src/wire/responses.rs:43`, `crates/core/src/wire/responses.rs:52`, `crates/core/src/wire/responses.rs:61`, `crates/core/src/wire/responses.rs:127`, `crates/core/src/wire/responses.rs:173`, `crates/core/src/wire/responses.rs:208`, `crates/core/src/wire/responses.rs:247`, `crates/core/src/wire/responses.rs:249` |
| InvalidTarget | T | `crates/lh/src/cli/control.rs:47`, `crates/lh/src/cli/control.rs:53`, `crates/lh/src/cli/control.rs:70` |
| InvalidToolArguments | T | `crates/core/src/history.rs:675` |
| InvalidToolCall | R | `crates/core/src/conversation.rs:80`, `crates/core/src/wire/anthropic.rs:282`, `crates/core/src/wire/anthropic.rs:326`, `crates/core/src/wire/anthropic.rs:511`, `crates/core/src/wire/chat.rs:116`, `crates/core/src/wire/chat.rs:219`, `crates/core/src/wire/chat.rs:293`, `crates/core/src/wire/responses.rs:324` |
| InvalidToolPattern | T | `crates/config/src/layer.rs:386` |
| InvalidToolResult | T | `crates/core/src/history.rs:758`, `crates/core/src/history.rs:918` |
| InvalidTranscript | T | `crates/core/src/conversation.rs:877`, `crates/core/src/conversation.rs:902`, `crates/core/src/conversation.rs:922`, `crates/core/src/conversation.rs:932`, `crates/core/src/conversation.rs:944`, `crates/core/src/conversation.rs:952`, `crates/core/src/conversation.rs:955`, `crates/core/src/wire/anthropic.rs:421`, `crates/core/src/wire/responses.rs:382` |
| InvalidTransport | T | `crates/config/src/settings.rs:317` |
| InvalidUsage | T | `crates/core/src/usage.rs:41`, `crates/core/src/usage.rs:63`, `crates/core/src/usage.rs:70`, `crates/core/src/usage.rs:71`, `crates/core/src/wire/anthropic.rs:289` |
| InvalidUtf8 | T | `crates/core/src/sse.rs:51`, `crates/host/src/file.rs:172`, `crates/lh/src/cli.rs:652` |
| InvalidWarmRequest | T | `crates/core/src/wire.rs:882`, `crates/core/src/wire.rs:885` |
| InvalidYaml | T | `crates/config/src/yaml.rs:71`, `crates/config/src/yaml.rs:75`, `crates/config/src/yaml.rs:83` |
| JsonLimit | T | `crates/core/src/json.rs:164`, `crates/host/src/session.rs:219` |
| KeyRejected | T | `crates/engine/src/model.rs:270` |
| LogFailed | T | `crates/engine/src/admission.rs:72`, `crates/host/src/session/journal.rs:197`, `crates/host/src/session/journal.rs:228`, `crates/host/src/session/journal.rs:262`, `crates/runtime/src/execution/preflight.rs:63` |
| LogOffsetOverflow | T | `crates/host/src/session/journal.rs:313`, `crates/host/src/session.rs:426`, `crates/host/src/session.rs:440`, `crates/host/src/session.rs:704` |
| LoginRequired | T | `crates/host/src/auth/chatgpt.rs:83`, `crates/host/src/auth/chatgpt.rs:211`, `crates/host/src/auth.rs:113` |
| LoginTimeout | T | `crates/host/src/auth/chatgpt.rs:300` |
| LookupFailed | R | `crates/host/src/http/stream.rs:375` |
| MediaChanged | T | `crates/runtime/src/execution/model.rs:563` |
| MessageCountOverflow | T | `crates/host/src/session.rs:700` |
| MissingChildFixture | T | `crates/engine/src/synthetic.rs:331`, `crates/engine/src/synthetic.rs:335` |
| MissingConfiguration | T | `crates/host/src/client.rs:741`, `crates/lh/src/cli.rs:1057` |
| MissingMedia | T | `crates/engine/src/synthetic.rs:640` |
| MissingProfile | T | `crates/engine/src/synthetic.rs:318`, `crates/config/src/settings.rs:589`, `crates/lh/src/cli.rs:1389` |
| MountLimit | T | `crates/host/src/config.rs:237` |
| NestedInclude | T | `crates/host/src/config.rs:418` |
| NoReply | T | `crates/engine/src/synthetic.rs:659` |
| NoSessions | T | `crates/host/src/view.rs:457`, `crates/host/src/view.rs:459` |
| NoSystemRoots | T | `crates/host/src/http.rs:156` |
| NotEventStream | T | `crates/engine/src/stream.rs:141`, `crates/host/src/warm.rs:118` |
| NotRegularFile | T | `crates/host/src/file.rs:187` |
| NothingToCompact | T | `crates/engine/src/compaction.rs:53` |
| NothingToRewind | T | `crates/host/src/view.rs:450`, `crates/runtime/src/owner/resident.rs:395`, `crates/runtime/src/owner/resident.rs:403` |
| OutsideSessions | T | `crates/host/src/session.rs:564` |
| PeerUnsupported | T | `crates/host/src/socket.rs:172` |
| PickerLimit | T | `crates/host/src/client.rs:595` |
| ProjectionEncoding | T | `crates/core/src/projection.rs:498` |
| ProjectionEpoch | T | `crates/host/src/session.rs:61` |
| ProjectionFragment | T | `crates/core/src/projection.rs:262`, `crates/core/src/projection.rs:282`, `crates/core/src/projection.rs:533`, `crates/core/src/projection.rs:541`, `crates/core/src/projection.rs:547`, `crates/core/src/projection.rs:594`, `crates/core/src/projection.rs:601`, `crates/core/src/projection.rs:631`, `crates/host/src/client.rs:497`, `crates/host/src/client.rs:527`, `crates/runtime/src/registry.rs:372`, `crates/runtime/src/registry.rs:383`, `crates/runtime/src/transport.rs:622` |
| ProjectionHead | T | `crates/core/src/projection.rs:616`, `crates/host/src/client.rs:390`, `crates/host/src/client.rs:401` |
| ProjectionLimit | T | `crates/core/src/projection.rs:507`, `crates/core/src/projection.rs:544`, `crates/host/src/client.rs:1735`, `crates/runtime/src/owner/read.rs:525`, `crates/runtime/src/transport.rs:561` |
| ProjectionOffset | T | `crates/core/src/projection.rs:489`, `crates/core/src/projection.rs:501`, `crates/core/src/projection.rs:505`, `crates/runtime/src/owner/read.rs:209`, `crates/runtime/src/owner/read.rs:255`, `crates/runtime/src/owner/read.rs:265`, `crates/runtime/src/owner/read.rs:295`, `crates/runtime/src/owner/read.rs:341`, `crates/runtime/src/owner/read.rs:535`, `crates/runtime/src/owner/read.rs:537` |
| ProjectionReply | T | `crates/host/src/client.rs:618`, `crates/runtime/src/execution/agents.rs:151`, `crates/runtime/src/owner/children.rs:83`, `crates/runtime/src/owner/read.rs:310`, `crates/runtime/src/owner/read.rs:348`, `crates/runtime/src/registry.rs:344`, `crates/runtime/src/registry.rs:368`, `crates/runtime/src/transport.rs:573` |
| ProjectionUnavailable | T | `crates/runtime/src/registry.rs:223`, `crates/runtime/src/registry.rs:413` |
| ProviderError | R | `crates/core/src/wire/anthropic.rs:122`, `crates/core/src/wire/chat.rs:57`, `crates/core/src/wire/chat.rs:156`, `crates/core/src/wire/responses.rs:55`, `crates/core/src/wire/responses.rs:117`, `crates/core/src/wire/responses.rs:165` |
| ProviderRefusal | T | `crates/core/src/wire/anthropic.rs:72`, `crates/core/src/wire/chat.rs:204`, `crates/core/src/wire/responses.rs:121`, `crates/core/src/wire/responses.rs:299` |
| ProxyRefused | T | `crates/host/src/http.rs:372` |
| QueueFull | T | `crates/runtime/src/owner.rs:358` |
| RandomFailed | T | `crates/host/src/file.rs:121` |
| ReauthenticationRequired | T | `crates/host/src/auth/chatgpt.rs:234` |
| RecordLimit | T | `crates/host/src/session/follow.rs:100`, `crates/host/src/session/follow.rs:136`, `crates/host/src/session/listing.rs:196`, `crates/host/src/session/listing.rs:277`, `crates/host/src/session.rs:385`, `crates/host/src/session.rs:409`, `crates/host/src/session.rs:688` |
| RecoveryCapability | T | `crates/runtime/src/owner/admission.rs:40`, `crates/runtime/src/owner.rs:595` |
| RecoveryObsolete | T | `crates/runtime/src/owner.rs:884`, `crates/runtime/src/owner.rs:892`, `crates/runtime/src/owner.rs:1601`, `crates/runtime/src/owner.rs:1897` |
| RemoteTurnFailed | T | `crates/core/src/authority.rs:186` |
| RemovedSetting | T | `crates/config/src/document.rs:86` |
| RequestLimit | T | `crates/host/src/http.rs:230`, `crates/runtime/src/execution/model.rs:555` |
| RequestTimeout | R | `crates/host/src/http/stream.rs:64`, `crates/host/src/http/stream.rs:77`, `crates/host/src/http/stream.rs:195`, `crates/host/src/http/stream.rs:201`, `crates/host/src/http/stream.rs:320`, `crates/host/src/http/stream.rs:382`, `crates/host/src/http/stream.rs:387`, `crates/host/src/http.rs:227`, `crates/host/src/warm.rs:75` |
| ResponseLimit | T | `crates/core/src/conversation.rs:909`, `crates/core/src/wire/anthropic.rs:242`, `crates/core/src/wire/anthropic.rs:311`, `crates/core/src/wire/chat.rs:252`, `crates/core/src/wire/chat.rs:265`, `crates/core/src/wire/responses.rs:196`, `crates/core/src/wire/responses.rs:307`, `crates/core/src/wire.rs:522`, `crates/core/src/wire.rs:538`, `crates/host/src/http.rs:404` |
| RuleLimit | T | `crates/core/src/policy.rs:197`, `crates/core/src/policy.rs:260` |
| RuntimeChanged | T | `crates/runtime/src/owner/admission.rs:35`, `crates/runtime/src/owner/settings.rs:25`, `crates/runtime/src/owner.rs:1989`, `crates/runtime/src/registry.rs:432`, `crates/runtime/src/registry.rs:434`, `crates/lh/src/cli/control.rs:76`, `crates/lh/src/cli/control.rs:183` |
| RuntimeClientLimit | T | `crates/runtime/src/owner.rs:127` |
| RuntimeCommandLimit | T | `crates/runtime/src/owner/read.rs:60`, `crates/runtime/src/owner/resident.rs:261`, `crates/runtime/src/owner.rs:835`, `crates/runtime/src/owner.rs:841` |
| RuntimeCursor | T | `crates/host/src/client.rs:962`, `crates/runtime/src/execution/preflight.rs:57`, `crates/runtime/src/owner.rs:846`, `crates/runtime/src/owner.rs:1433` |
| RuntimeEffectBusy | T | `crates/runtime/src/execution/effects.rs:228`, `crates/runtime/src/execution/effects.rs:256` |
| RuntimeEffectFailed | T | `crates/runtime/src/execution/effects.rs:201`, `crates/runtime/src/execution/effects.rs:221` |
| RuntimeEngineFailed | T | `crates/runtime/src/owner/admission.rs:118`, `crates/runtime/src/owner/admission.rs:161`, `crates/runtime/src/owner/children.rs:31`, `crates/runtime/src/owner/settings.rs:57`, `crates/runtime/src/owner/work.rs:101`, `crates/runtime/src/owner.rs:871`, `crates/runtime/src/owner.rs:1086`, `crates/runtime/src/owner.rs:1192` |
| RuntimeEnvironmentLimit | T | `crates/host/src/client.rs:1172`, `crates/host/src/client.rs:1185` |
| RuntimeFrameLimit | T | `crates/host/src/client.rs:1850`, `crates/host/src/client.rs:1892` |
| RuntimeIncarnation | T | `crates/host/src/client.rs:715`, `crates/host/src/client.rs:818`, `crates/runtime/src/transport.rs:473`, `crates/lh/src/cli/control.rs:73`, `crates/lh/src/cli/control.rs:89` |
| RuntimePathAlias | T | `crates/runtime/src/registry.rs:163`, `crates/runtime/src/registry.rs:177` |
| RuntimeReadTimeout | T | `crates/runtime/src/owner/children.rs:37`, `crates/runtime/src/owner/resident.rs:282` |
| RuntimeResourceLimit | T | `crates/runtime/src/reaper.rs:70` |
| RuntimeResultLost | T | `crates/lh/src/cli.rs:908` |
| RuntimeRoot | T | `crates/runtime/src/transport.rs:165` |
| RuntimeRunLimit | T | `crates/runtime/src/owner.rs:1130` |
| RuntimeSessionLimit | T | `crates/runtime/src/registry.rs:182` |
| RuntimeShutdownTimeout | T | `crates/runtime/src/transport.rs:375` |
| RuntimeSocketPathLimit | T | `crates/host/src/client.rs:1633` |
| RuntimeStarting | T | `crates/host/src/client.rs:1655` |
| RuntimeStartup | T | `crates/host/src/client.rs:1686` |
| RuntimeStopping | T | `crates/runtime/src/owner/admission.rs:26`, `crates/runtime/src/owner/admission.rs:207`, `crates/runtime/src/owner/children.rs:228`, `crates/runtime/src/owner/read.rs:57`, `crates/runtime/src/owner/settings.rs:19`, `crates/runtime/src/owner/work.rs:169`, `crates/runtime/src/owner.rs:568`, `crates/runtime/src/owner.rs:1982`, `crates/runtime/src/registry.rs:150`, `crates/runtime/src/transport.rs:160`, `crates/runtime/src/transport.rs:513` |
| RuntimeUnavailable | T | `crates/host/src/view.rs:391`, `crates/host/src/view.rs:431`, `crates/runtime/src/execution/agents.rs:386`, `crates/runtime/src/owner.rs:1844` |
| RuntimeView | T | `crates/runtime/src/owner/admission.rs:38`, `crates/runtime/src/owner.rs:593`, `crates/runtime/src/owner.rs:1593`, `crates/runtime/src/owner.rs:1620`, `crates/runtime/src/transport.rs:556`, `crates/runtime/src/transport.rs:707` |
| RuntimeViewLimit | T | `crates/runtime/src/owner.rs:571` |
| ScenarioPrefixChanged | T | `crates/engine/src/synthetic.rs:978` |
| ServerFailed | T | `crates/lh/src/cli.rs:1435` |
| SessionBusy | T | `crates/core/src/authority.rs:185`, `crates/host/src/session/journal.rs:124`, `crates/host/src/session/journal.rs:144`, `crates/host/src/view.rs:269`, `crates/runtime/src/owner/admission.rs:140`, `crates/runtime/src/owner/children.rs:231`, `crates/runtime/src/owner.rs:1975` |
| SessionChanged | T | `crates/core/src/authority.rs:184`, `crates/host/src/client.rs:425`, `crates/host/src/client.rs:586`, `crates/host/src/session/follow.rs:62`, `crates/host/src/session/follow.rs:106`, `crates/host/src/session/follow.rs:131`, `crates/host/src/session/listing.rs:64`, `crates/host/src/session/listing.rs:419`, `crates/host/src/session.rs:667`, `crates/host/src/session.rs:768`, `crates/host/src/view.rs:279`, `crates/host/src/view.rs:307`, `crates/host/src/view.rs:322`, `crates/runtime/src/execution/preflight.rs:76`, `crates/runtime/src/execution.rs:406`, `crates/runtime/src/live.rs:216`, `crates/runtime/src/owner/children.rs:94`, `crates/runtime/src/owner/resident.rs:304`, `crates/runtime/src/owner/resident.rs:358`, `crates/runtime/src/owner/resident.rs:401`, `crates/lh/src/cli.rs:945` |
| SessionIdLimit | T | `crates/lh/src/cli.rs:1198` |
| SessionLookupIncomplete | T | `crates/host/src/session/id.rs:118` |
| ShellFailed | T | `crates/host/src/view.rs:176` |
| ShellMissing | T | `crates/runtime/src/execution.rs:243` |
| SignalSetup | T | `crates/host/src/cancel.rs:143` |
| SkillLimit | T | `crates/host/src/config.rs:219`, `crates/config/src/prompts.rs:128` |
| SocketChanged | T | `crates/host/src/socket/watch.rs:42`, `crates/host/src/socket/watch.rs:101`, `crates/host/src/socket.rs:73` |
| SocketInUse | T | `crates/host/src/socket.rs:62`, `crates/host/src/socket.rs:69` |
| SocketPathLimit | T | `crates/host/src/socket.rs:52`, `crates/host/src/socket.rs:349` |
| SseLimit | T | `crates/core/src/sse.rs:57`, `crates/core/src/sse.rs:70`, `crates/core/src/sse.rs:78` |
| StaleInput | T | `crates/core/src/input.rs:85` |
| StatePathUnavailable | T | `crates/host/src/config.rs:304` |
| StoreBusy | T | `crates/host/src/file.rs:37` |
| SummaryToolCall | T | `crates/engine/src/compaction.rs:90` |
| SyntheticSyncFailed | T | `crates/engine/src/synthetic.rs:437`, `crates/engine/src/synthetic.rs:630` |
| Timeout | T | `crates/host/src/client.rs:1859`, `crates/host/src/client.rs:1914`, `crates/host/src/client.rs:1931`, `crates/host/src/socket.rs:259` |
| ToolLimit | R | `crates/core/src/conversation.rs:819`, `crates/core/src/wire/chat.rs:276` |
| TransportFailed | R | `crates/host/src/http/body.rs:243`, `crates/host/src/http/stream.rs:206`, `crates/host/src/http/stream.rs:209`, `crates/host/src/http/stream.rs:235`, `crates/host/src/http/stream.rs:282`, `crates/host/src/http/stream.rs:334`, `crates/host/src/http/stream.rs:343`, `crates/host/src/http/stream.rs:350`, `crates/host/src/http/stream.rs:369` |
| TransportSetup | T | `crates/host/src/http/stream.rs:190`, `crates/host/src/http/stream.rs:287`, `crates/host/src/http.rs:301` |
| UnexpectedToolResult | T | `crates/core/src/conversation.rs:939` |
| UnknownAction | T | `crates/core/src/keys.rs:299` |
| UnknownChild | T | `crates/runtime/src/execution/agents.rs:459` |
| UnknownCommand | T | `crates/core/src/command.rs:191`, `crates/host/src/view.rs:364` |
| UnknownProfile | T | `crates/config/src/settings.rs:514`, `crates/config/src/settings.rs:594` |
| UnknownServer | T | `crates/config/src/settings.rs:463`, `crates/lh/src/cli.rs:1402` |
| UnknownTool | T | `crates/lh/src/cli.rs:1354` |
| UnsafeBind | T | `crates/lh/src/cli.rs:1332` |
| UnsafePermissions | T | `crates/host/src/file.rs:385`, `crates/host/src/socket.rs:94`, `crates/host/src/socket.rs:142`, `crates/host/src/socket.rs:153` |
| UnsafeWarmCap | T | `crates/core/src/wire.rs:876` |
| UnsafeWarmThinking | T | `crates/core/src/wire/anthropic.rs:372` |
| UnscriptedTool | T | `crates/engine/src/synthetic.rs:297` |
| UnsupportedAuthRegion | T | `crates/host/src/auth/chatgpt.rs:160` |
| UnsupportedResponse | T | `crates/core/src/wire/chat.rs:208` |
| UnsupportedResponseEvent | T | `crates/core/src/wire/anthropic.rs:236` |
| UnsupportedResponseItem | T | `crates/core/src/wire/anthropic.rs:220`, `crates/core/src/wire/anthropic.rs:339`, `crates/core/src/wire/responses.rs:285` |
| UnsupportedScenarioStep | T | `crates/engine/src/synthetic.rs:889` |
| UnsupportedTool | T | `crates/core/src/wire/chat.rs:278` |
| UnsupportedVersion | T | `crates/host/src/session.rs:511` |
| UntrustedCertificate | T | `crates/host/src/http/stream.rs:368` |
| WarmCacheLifetimeUnknown | T | `crates/runtime/src/warming/request.rs:43` |
| WarmFrameMismatch | T | `crates/runtime/src/warming/request.rs:38` |
| WarmPriceUnavailable | T | `crates/runtime/src/warming/request.rs:55` |
| WarmRequestLimit | T | `crates/core/src/wire.rs:893` |
| WatchFailed | T | `crates/engine/src/synthetic.rs:574` |

### Nonliteral names and aliases

Compared error-name constants are defined at `crates/core/src/error.rs:211–234`; all map by the same table above: CANCELLED is terminal control, EMPTY_RESPONSE retryable, remaining constants terminal or uncertainty/conflict. I/O/JSON conversion and Class-only names are at `crates/core/src/error.rs:263–305`, `:455–495`; not all are made with a literal constructor. Constructor arguments below show additional origin paths (and a few non-error Self::new helpers, explicitly only candidates).

- `crates/core/src/authority.rs:183` — `Error::CANCELLED `
- `crates/core/src/conversation.rs:639` — `Status::Skipped `
- `crates/core/src/conversation.rs:653` — `Error::CANCELLED `
- `crates/core/src/conversation.rs:654` — `CAPTURE_FAILED `
- `crates/core/src/conversation.rs:655` — `CLEANUP_FAILED `
- `crates/core/src/conversation.rs:873` — `messages `
- `crates/core/src/error.rs:371` — `label(&name `
- `crates/core/src/error.rs:434` — `match error.kind( `
- `crates/core/src/keys.rs:62` — `Code::Char(ch `
- `crates/core/src/keys.rs:92` — `Code::Other `
- `crates/core/src/projection.rs:367` — `Error::RUNTIME_PROTOCOL `
- `crates/core/src/projection.rs:376` — `moved `
- `crates/core/src/wire/anthropic.rs:350` — `Error::EMPTY_RESPONSE `
- `crates/core/src/wire/chat.rs:129` — `Error::EMPTY_RESPONSE `
- `crates/core/src/wire/responses.rs:97` — `Error::EMPTY_RESPONSE `
- `crates/core/src/wire/responses.rs:257` — `Error::EMPTY_RESPONSE `
- `crates/core/src/wire/responses.rs:260` — `Error::EMPTY_RESPONSE `
- `crates/core/src/wire/responses.rs:337` — `Error::EMPTY_RESPONSE `
- `crates/engine/src/lib.rs:94` — `lh_core::error::Error::CANCELLED `
- `crates/engine/src/model.rs:326` — `match frame.wire { `
- `crates/engine/src/serve.rs:177` — `Error::CANCELLED `
- `crates/engine/src/synthetic.rs:336` — `frame, std::mem::take(&mut self.replies `
- `crates/engine/src/synthetic.rs:565` — `Error::CANCELLED `
- `crates/engine/src/synthetic.rs:676` — `Error::CANCELLED `
- `crates/engine/src/tools.rs:316` — `Error::APPROVAL_REQUIRED `
- `crates/engine/src/tools.rs:514` — `Error::CANCELLED `
- `crates/host/src/auth.rs:69` — `failed `
- `crates/host/src/cancel.rs:24` — `false `
- `crates/host/src/cancel.rs:118` — `Error::CANCELLED `
- `crates/host/src/client.rs:152` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:327` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:357` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:366` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:374` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:381` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:419` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:440` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:498` — `other `
- `crates/host/src/client.rs:606` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:633` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:664` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:702` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:763` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:772` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:789` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:824` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:828` — `Error::RUNTIME_DISCONNECTED `
- `crates/host/src/client.rs:849` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:881` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:919` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:953` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:971` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:992` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1015` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1034` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1076` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1079` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1086` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1093` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1099` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1105` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1488` — `Error::RUNTIME_IDENTITY `
- `crates/host/src/client.rs:1508` — `Error::RUNTIME_DISCONNECTED `
- `crates/host/src/client.rs:1513` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1550` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1571` — `Error::RUNTIME_EOF `
- `crates/host/src/client.rs:1580` — `Error::RUNTIME_AMBIGUOUS `
- `crates/host/src/client.rs:1592` — `lh_core::error::intern(&name `
- `crates/host/src/client.rs:1701` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1714` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1718` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1754` — `Error::RUNTIME_PROTOCOL `
- `crates/host/src/client.rs:1863` — `Error::RUNTIME_EOF `
- `crates/host/src/client.rs:1874` — `Error::RUNTIME_EOF `
- `crates/host/src/client.rs:1922` — `Error::RUNTIME_EOF `
- `crates/host/src/config.rs:349` — `Error::PATH_ALREADY_EXISTS `
- `crates/host/src/config.rs:362` — `Error::PATH_ALREADY_EXISTS `
- `crates/host/src/executor.rs:242` — `failed `
- `crates/host/src/executor.rs:247` — `failed `
- `crates/host/src/executor.rs:248` — `failed `
- `crates/host/src/executor.rs:262` — `CAPTURE_FAILED `
- `crates/host/src/executor.rs:310` — `CAPTURE_FAILED `
- `crates/host/src/executor.rs:631` — `self.full `
- `crates/host/src/file.rs:378` — `Error::FILE_NOT_FOUND `
- `crates/host/src/policy.rs:95` — `Error::CANCELLED `
- `crates/host/src/session/id.rs:93` — `Error::UNKNOWN_SESSION `
- `crates/host/src/session/id.rs:125` — `Error::UNKNOWN_SESSION `
- `crates/host/src/session/physical.rs:79` — `dir.file(name, Open::Read `
- `crates/host/src/session.rs:412` — `Error::INCOMPLETE_RECORD `
- `crates/host/src/session.rs:718` — `Error::FILE_NOT_FOUND `
- `crates/host/src/session.rs:796` — `Error::PATH_ALREADY_EXISTS `
- `crates/runtime/src/execution/agents.rs:146` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/execution/agents.rs:360` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/execution/agents.rs:471` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/execution/agents.rs:531` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/execution/agents.rs:553` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/execution/model.rs:368` — `Error::CANCELLED `
- `crates/runtime/src/execution/model.rs:538` — `error `
- `crates/runtime/src/execution.rs:376` — `match task { `
- `crates/runtime/src/lib.rs:277` — `Error::CANCELLED `
- `crates/runtime/src/live.rs:115` — `None `
- `crates/runtime/src/owner/read.rs:42` — `match error { `
- `crates/runtime/src/owner/read.rs:285` — `Error::RUNTIME_PROTOCOL `
- `crates/runtime/src/owner.rs:66` — `limit `
- `crates/runtime/src/owner.rs:1224` — `Error::CANCELLED `
- `crates/runtime/src/owner.rs:1663` — `Error::RUNTIME_QUESTION_LIMIT `
- `crates/runtime/src/owner.rs:1666` — `Error::RUNTIME_QUESTION_LIMIT `
- `crates/runtime/src/owner.rs:1781` — `Error::CANCELLED `
- `crates/runtime/src/owner.rs:1813` — `Error::CANCELLED `
- `crates/runtime/src/owner.rs:1848` — `Error::CANCELLED `
- `crates/runtime/src/owner.rs:2172` — `Error::CANCELLED `
- `crates/runtime/src/owner.rs:2175` — `Error::CANCELLED `
- `crates/runtime/src/registry.rs:56` — `Error::RUNTIME_QUESTION_LIMIT `
- `crates/runtime/src/registry.rs:231` — `Error::UNKNOWN_SESSION `
- `crates/runtime/src/registry.rs:341` — `Error::FILE_NOT_FOUND `
- `crates/runtime/src/registry.rs:425` — `Error::CANCELLED `
- `crates/runtime/src/transport.rs:359` — `Error::RUNTIME_INTERRUPTED `
- `crates/runtime/src/transport.rs:517` — `Error::RUNTIME_PROTOCOL `
- `crates/runtime/src/transport.rs:531` — `Error::RUNTIME_PROTOCOL `
- `crates/runtime/src/transport.rs:579` — `Error::RUNTIME_PROTOCOL `
- `crates/runtime/src/transport.rs:747` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli/control.rs:100` — `Error::UNKNOWN_SESSION `
- `crates/lh/src/cli.rs:245` — `Error::INVALID_INVOCATION `
- `crates/lh/src/cli.rs:612` — `Error::INVALID_INVOCATION `
- `crates/lh/src/cli.rs:773` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli.rs:787` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli.rs:789` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli.rs:873` — `Error::CANCELLED `
- `crates/lh/src/cli.rs:1168` — `Error::FILE_NOT_FOUND `
- `crates/lh/src/cli.rs:1272` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli.rs:1280` — `Error::RUNTIME_PROTOCOL `
- `crates/lh/src/cli.rs:1429` — `Error::CANCELLED `

Additional error carriers: record::Failure `{error,detail,at}` (`crates/core/src/record.rs:373–405`); authority::Diagnostic/Finished/Failure keep private reports, run/recorded/outcome/error/completion association (`crates/core/src/authority.rs:106–167`); wire::Failed is the redacted public failure presentation (`crates/core/src/wire.rs:469–491`). These are structs, not additional variant-bearing recovery enums. Standard io::Error/serde errors are converted at the boundaries above; MCP Failure and ToolResult variants are covered in S2.1.

## Appendix B. Ignore/default/error-erasure candidate census

Literal source sweep with context, **not all defects**. Every real-failure group is triaged in S2.2; repeated reply sends/abandoned raw pushes are expected drops, write! into String is infallible formatting, optional parses/defaults are often intentional. Includes `.ok()`, `let _ =`, defaults, negative-result collapse and partial enumeration; dedicated tests excluded, inline cfg(test) snippets and synthetic host may remain. Do not change these mechanically. Sources themselves below are the evidence.

### `crates/core/src/color.rs`

- `crates/core/src/color.rs:28` — `Self::Rgb(..) => encoder.serialize_str(&self.hex().unwrap_or_default()), `

### `crates/core/src/command.rs`

- `crates/core/src/command.rs:205` — `(Some(usage), Some(arg)) => usage != "[N]" || arg.parse::<usize>().is_ok(), `

### `crates/core/src/conversation.rs`

- `crates/core/src/conversation.rs:78` — `|| object(arguments, false).is_err() `
- `crates/core/src/conversation.rs:344` — `let value = json::strict(self.function.arguments.as_bytes()).ok()?; `
- `crates/core/src/conversation.rs:1101` — `let index: usize = digits.parse().ok()?; `

### `crates/core/src/error.rs`

- `crates/core/src/error.rs:124` — `let _ = write!(out, "\n  {label}: {value}"); `
- `crates/core/src/error.rs:127` — `let _ = write!(out, "\n  line: {line}, column {column}"); `
- `crates/core/src/error.rs:137` — `let _ = write!(out, "\n  {number} | {text}\n  {pad} | {caret}^"); `
- `crates/core/src/error.rs:141` — `let _ = write!(out, "\n  at: {}", self.at); `
- `crates/core/src/error.rs:151` — `let _ = write!(out, ": {}", io::Error::from_raw_os_error(*code)); `
- `crates/core/src/error.rs:154` — `let _ = write!(out, ": {}", plain(reason)); `

### `crates/core/src/history.rs`

- `crates/core/src/history.rs:158` — `let number: usize = name.parse().ok()?; `
- `crates/core/src/history.rs:193` — `let Tool::Agent(args) = self.pending(id)?.tool(true, true, true).ok()? else { `
- `crates/core/src/history.rs:361` — `Entry::Keep(n) => self.sources.get(*n).copied().unwrap_or_default(), `
- `crates/core/src/history.rs:440` — `let skip = skip.ok().flatten(); `
- `crates/core/src/history.rs:508` — `self.ended = Some(outcome.ok_or_else(|| error.unwrap_or_default())); `
- `crates/core/src/history.rs:644` — `self.batch_source = self.sources.last().copied().unwrap_or_default(); `
- `crates/core/src/history.rs:781` — `.is_some_and(|current| Transcript::sendable(current.iter()).is_ok()); `
- `crates/core/src/history.rs:790` — `Err(_) => unreachable!("commit follows check"), `
- `crates/core/src/history.rs:857` — `Url::endpoint(&state.endpoint).is_ok() && text::valid(&state.model, 256) `
- `crates/core/src/history.rs:1086` — `assert!(history.apply(Record::Warm(record.clone())).is_err()); `
- `crates/core/src/history.rs:1090` — `assert!(history.apply(Record::Warm(invalid)).is_err()); `
- `crates/core/src/history.rs:1151` — `assert!(serde_json::from_str::<Outcome>("\"unknown\"").is_err()); `
- `crates/core/src/history.rs:1166` — `assert!(serde_json::from_value::<Record>(record.clone()).is_ok()); `
- `crates/core/src/history.rs:1168` — `assert!(serde_json::from_value::<Record>(record.clone()).is_err()); `
- `crates/core/src/history.rs:1196` — `assert!(history.check_sendable(&base).is_ok()); `
- `crates/core/src/history.rs:1208` — `history.check_edit(&trailing).is_ok(), `
- `crates/core/src/history.rs:1224` — `assert!(history.check_edit(&result).is_ok()); `
- `crates/core/src/history.rs:1253` — `assert!(history.check_sendable(&still).is_ok(), "damage may stay"); `
- `crates/core/src/history.rs:1256` — `history.check_sendable(&repaired).is_ok(), `

### `crates/core/src/json.rs`

- `crates/core/src/json.rs:39` — `let fits = u32::try_from(n).ok().filter(|n| (MIN..=MAX).contains(n)); `

### `crates/core/src/media.rs`

- `crates/core/src/media.rs:136` — `.unwrap_or_default(); `

### `crates/core/src/policy.rs`

- `crates/core/src/policy.rs:143` — `let regex = rule.regex.as_deref().unwrap_or_default(); `
- `crates/core/src/policy.rs:187` — `let regex = rule.regex.as_deref().unwrap_or_default(); `

### `crates/core/src/projection.rs`

- `crates/core/src/projection.rs:497` — `if encoded.is_err() && !sink.more { `

### `crates/core/src/record.rs`

- `crates/core/src/record.rs:124` — `let outcome = result.as_ref().ok().copied(); `
- `crates/core/src/record.rs:235` — `let applies = self.shell.as_ref().is_none_or(|argv| argv.shell().is_ok()); `
- `crates/core/src/record.rs:262` — `Url::endpoint(&self.endpoint).is_ok() `
- `crates/core/src/record.rs:490` — `assert!(serde_json::from_value::<Record>(invalid).is_err()); `

### `crates/core/src/text.rs`

- `crates/core/src/text.rs:69` — `let _ = write!(out, "\\u{{{:x}}}", ch as u32); `

### `crates/core/src/url.rs`

- `crates/core/src/url.rs:65` — `digits.parse().ok().filter(|&n| n > 0).ok_or_else(invalid)? `

### `crates/core/src/usage.rs`

- `crates/core/src/usage.rs:341` — `self.encode.add(speed.encode.unwrap_or_default()); `
- `crates/core/src/usage.rs:342` — `self.decode.add(speed.decode.unwrap_or_default()); `
- `crates/core/src/usage.rs:452` — `rates.into_iter().flatten().all(valid) && above `

### `crates/core/src/wire/anthropic.rs`

- `crates/core/src/wire/anthropic.rs:278` — `let id = block["id"].as_str().unwrap_or_default().to_owned(); `
- `crates/core/src/wire/anthropic.rs:395` — `(system.content.as_deref().unwrap_or_default(), rest) `
- `crates/core/src/wire/anthropic.rs:423` — `let text = message.content.as_deref().unwrap_or_default(); `
- `crates/core/src/wire/anthropic.rs:429` — `let id = tool_id(message.tool_call_id.as_deref().unwrap_or_default(), digest); `
- `crates/core/src/wire/anthropic.rs:501` — `let id = tool_id(block["id"].as_str().unwrap_or_default(), digest); `

### `crates/core/src/wire/chat.rs`

- `crates/core/src/wire/chat.rs:302` — `*long |= append(arguments, text, conversation::ARGUMENT_LIMIT).is_err(); `
- `crates/core/src/wire/chat.rs:451` — `value[reasoning.field()] = thought.unwrap_or_default().into(); `
- `crates/core/src/wire/chat.rs:456` — `let id = message.tool_call_id.as_deref().unwrap_or_default(); `
- `crates/core/src/wire/chat.rs:496` — `let text = message.content.as_deref().unwrap_or_default(); `

### `crates/core/src/wire/responses.rs`

- `crates/core/src/wire/responses.rs:267` — `let id = item["call_id"].as_str().unwrap_or_default().to_owned(); `
- `crates/core/src/wire/responses.rs:396` — `let mut request = json!({"model":model,"instructions":instructions.unwrap_or_default(),"input":input,"stream":true,"store":false,"include":["reasoning.encrypted_content"],"parallel_tool_calls":true,"tools":tools}); `

### `crates/core/src/wire.rs`

- `crates/core/src/wire.rs:518` — `items.len() <= ITEM_LIMIT && crate::json::encode(&items, REPLAY_LIMIT).is_ok() `
- `crates/core/src/wire.rs:720` — `body.is_ok_and(|request| request.body.get(key).is_some()) `
- `crates/core/src/wire.rs:736` — `|| summary(replay).unwrap_or_default() == message.reasoning.as_deref().unwrap_or(""); `
- `crates/core/src/wire.rs:741` — `&& check(message).is_ok() `

### `crates/engine/src/admission.rs`

- `crates/engine/src/admission.rs:90` — `let next = host.history().inputs.next().ok(); `
- `crates/engine/src/admission.rs:94` — `.ok() `

### `crates/engine/src/children.rs`

- `crates/engine/src/children.rs:310` — `.flatten() `

### `crates/engine/src/compaction.rs`

- `crates/engine/src/compaction.rs:34` — `let summarized = self.summarize(host, run, prompt)?.is_ok(); `

### `crates/engine/src/model.rs`

- `crates/engine/src/model.rs:141` — `let wait = retry_after.unwrap_or_default(); `
- `crates/engine/src/model.rs:150` — `let timings = (result.as_ref().ok()) `
- `crates/engine/src/model.rs:340` — `cache_ttl: frame.cache_ttl.unwrap_or_default(), `
- `crates/engine/src/model.rs:381` — `.ok() `

### `crates/engine/src/serve.rs`

- `crates/engine/src/serve.rs:64` — `host.history().open && host.append(done.clone()).is_ok() && !host.failed(); `

### `crates/engine/src/stream.rs`

- `crates/engine/src/stream.rs:127` — `accounted = result.is_ok() && decoder.terminal(); `
- `crates/engine/src/stream.rs:151` — `if read.is_ok() `
- `crates/engine/src/stream.rs:171` — `let usage = accounted.then(|| decoder.usage().ok().flatten()).flatten(); `
- `crates/engine/src/stream.rs:239` — `.flatten() `
- `crates/engine/src/stream.rs:243` — `Err(_) if bytes.len() <= TEXT => std::str::from_utf8(bytes).ok()?.to_owned(), `
- `crates/engine/src/stream.rs:244` — `Err(_) => return None, `

### `crates/engine/src/synthetic.rs`

- `crates/engine/src/synthetic.rs:611` — `let _ = self.observe(Event::Record(end.done.clone())); `
- `crates/engine/src/synthetic.rs:653` — `let reply = self.replies.pop_front().unwrap_or_default(); `
- `crates/engine/src/synthetic.rs:788` — `for (field, value) in table["config"].as_object().into_iter().flatten() { `
- `crates/engine/src/synthetic.rs:792` — `for (field, value) in table["profile"].as_object().into_iter().flatten() { `
- `crates/engine/src/synthetic.rs:795` — `for (name, overrides) in table["profiles"].as_object().into_iter().flatten() { `
- `crates/engine/src/synthetic.rs:928` — `Err(_) => 1, `

### `crates/engine/src/tools.rs`

- `crates/engine/src/tools.rs:120` — `for (request, decision) in decided.iter().flatten() { `
- `crates/engine/src/tools.rs:445` — `}) => ("agent", profile.clone().unwrap_or_default(), &policy.agent), `
- `crates/engine/src/tools.rs:471` — `let arguments = call.arguments.clone().unwrap_or_default(); `

### `crates/engine/src/warming.rs`

- `crates/engine/src/warming.rs:538` — `.flatten() `

### `crates/host/src/auth/chatgpt.rs`

- `crates/host/src/auth/chatgpt.rs:73` — `let claims = key.and_then(|key| jwt(key).ok()); `
- `crates/host/src/auth/chatgpt.rs:74` — `let id = (claims.as_ref()).and_then(|claims| account(claims).ok().flatten()); `

### `crates/host/src/cancel.rs`

- `crates/host/src/cancel.rs:81` — `let _ = self.wake.set(Wake::new()?); `

### `crates/host/src/client.rs`

- `crates/host/src/client.rs:428` — `offset = part.next.unwrap_or_default(); `
- `crates/host/src/client.rs:845` — `if reply.is_err() { `
- `crates/host/src/client.rs:898` — `let _ = stream.shutdown(std::net::Shutdown::Both); `
- `crates/host/src/client.rs:1165` — `.is_none_or(|shell| shell.shell().is_ok()); `
- `crates/host/src/client.rs:1438` — `let _ = CURRENT.set(identity.clone()); `
- `crates/host/src/client.rs:1578` — `Err(_) => { `
- `crates/host/src/client.rs:1835` — `if child.wait().is_ok() { `

### `crates/host/src/clock.rs`

- `crates/host/src/clock.rs:374` — `.and_then(|file| fs::read_to_string(file).ok()) `
- `crates/host/src/clock.rs:375` — `.and_then(|text| text.trim().parse::<u64>().ok()); `

### `crates/host/src/config.rs`

- `crates/host/src/config.rs:361` — `if saved.symlink_metadata().is_ok() { `
- `crates/host/src/config.rs:373` — `let _ = std::fs::remove_file(&temporary); `
- `crates/host/src/config.rs:374` — `let _ = std::fs::remove_file(&saved); `
- `crates/host/src/config.rs:389` — `let _ = std::fs::remove_file(path); `
- `crates/host/src/config.rs:413` — `for name in root.includes().unwrap_or_default().to_vec() { `

### `crates/host/src/error.rs`

- `crates/host/src/error.rs:13` — `match (home.as_deref()).and_then(|home| path.strip_prefix(home).ok()) { `

### `crates/host/src/executor.rs`

- `crates/host/src/executor.rs:342` — `dir.file(&name, crate::file::Open::Read).ok()?; `
- `crates/host/src/executor.rs:703` — `if cancel::check(flag).is_err() { `
- `crates/host/src/executor.rs:709` — `Err(_) => return CLEANUP, `
- `crates/host/src/executor.rs:736` — `if self.streams().any(|s| s.sink.flush().is_err()) { `
- `crates/host/src/executor.rs:801` — `.is_err() `
- `crates/host/src/executor.rs:808` — `while !(capture.eof() && exited(self.pid()).unwrap_or(false)) { `
- `crates/host/src/executor.rs:818` — `if signal_group(self.pid(), libc::SIGKILL).is_err() { `
- `crates/host/src/executor.rs:824` — `let _ = child.kill(); `
- `crates/host/src/executor.rs:837` — `let _ = child.kill(); `
- `crates/host/src/executor.rs:838` — `let _ = child.wait(); `
- `crates/host/src/executor.rs:848` — `let (exit, signal) = UnixStream::pair().ok()?; `
- `crates/host/src/executor.rs:868` — `.ok()?; `

### `crates/host/src/file.rs`

- `crates/host/src/file.rs:88` — `let _ = dir.remove(&temporary); `
- `crates/host/src/file.rs:392` — `let _ = file.unlock(); `

### `crates/host/src/http/body.rs`

- `crates/host/src/http/body.rs:86` — `let text = std::str::from_utf8(digits).ok()?; `
- `crates/host/src/http/body.rs:178` — `let size = text.split(|&b| b == b';').next().unwrap_or_default(); `
- `crates/host/src/http/body.rs:240` — `u64::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok() `

### `crates/host/src/http/proxy.rs`

- `crates/host/src/http/proxy.rs:42` — `direct: (get("no_proxy").unwrap_or_default().split(',')) `
- `crates/host/src/http/proxy.rs:69` — `return inner.split(']').next().unwrap_or_default().into(); `

### `crates/host/src/http/stream.rs`

- `crates/host/src/http/stream.rs:138` — `blocked && self.socket.set_nonblocking(false).is_ok() `
- `crates/host/src/http/stream.rs:264` — `let state = conn.process_new_packets().ok()?; `
- `crates/host/src/http/stream.rs:385` — `if let Ok(socket) = TcpStream::connect_timeout(address, share) { `

### `crates/host/src/http.rs`

- `crates/host/src/http.rs:392` — `if let Some(idle) = clean.then(|| self.body.reader.get_mut().park()).flatten() { `

### `crates/host/src/mcp.rs`

- `crates/host/src/mcp.rs:344` — `let log = (logs.file(&log(name), Open::Either)).ok(); `
- `crates/host/src/mcp.rs:612` — `if pid.is_some_and(|pid| executor::exited(pid).unwrap_or(false)) { `
- `crates/host/src/mcp.rs:631` — `let _ = self.queue(line(&message)); `
- `crates/host/src/mcp.rs:725` — `if cancel::check(flag).is_err() { `
- `crates/host/src/mcp.rs:755` — `let _ = clock.sleep(&Flag::new(false), Duration::from_millis(5)); `
- `crates/host/src/mcp.rs:766` — `let _ = child.kill(); `
- `crates/host/src/mcp.rs:768` — `status: child.wait().ok(), `
- `crates/host/src/mcp.rs:826` — `let _ = sender.send(Incoming::Broken(why)); `
- `crates/host/src/mcp.rs:832` — `.is_err() `
- `crates/host/src/mcp.rs:851` — `Err(_) => None, `
- `crates/host/src/mcp.rs:856` — `if sender.send(Incoming::Messages { messages, batch }).is_err() { `
- `crates/host/src/mcp.rs:866` — `let _ = `
- `crates/host/src/mcp.rs:870` — `if sender.send(Incoming::Noise(why.into())).is_err() { `
- `crates/host/src/mcp.rs:892` — `.ok() `
- `crates/host/src/mcp.rs:899` — `let rest = file::line(reader, DRAIN_LIMIT).ok()?; `
- `crates/host/src/mcp.rs:913` — `if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() { `
- `crates/host/src/mcp.rs:924` — `let size = log.seek(SeekFrom::End(0)).ok()?; `
- `crates/host/src/mcp.rs:928` — `while let Ok(count @ 1..) = stderr.read(&mut bytes) { `
- `crates/host/src/mcp.rs:934` — `if file.set_len(0).and_then(|()| file.rewind()).is_err() { `
- `crates/host/src/mcp.rs:939` — `if file.write_all(&bytes[..count]).is_err() { `
- `crates/host/src/mcp.rs:957` — `let _ = self.write_all(text.as_bytes()); `
- `crates/host/src/mcp.rs:960` — `let _ = serde_json::to_writer_pretty(self, value); `
- `crates/host/src/mcp.rs:1004` — `for text in parts.into_iter().flatten().filter_map(text_part) { `
- `crates/host/src/mcp.rs:1020` — `.flatten() `
- `crates/host/src/mcp.rs:1103` — `let _ = serde_json::to_writer(&mut out, &tool.input_schema); `
- `crates/host/src/mcp.rs:1128` — `.unwrap_or_default(); `
- `crates/host/src/mcp.rs:1132` — `.flatten() `
- `crates/host/src/mcp.rs:1173` — `.map(|value| serde_json::to_string(value).ok()) `
- `crates/host/src/mcp.rs:1181` — `return serde_json::to_string(value).ok(); `
- `crates/host/src/mcp.rs:1263` — `let _ = serde_json::to_writer(&mut count, schema); `

### `crates/host/src/media.rs`

- `crates/host/src/media.rs:68` — `Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) `

### `crates/host/src/policy.rs`

- `crates/host/src/policy.rs:107` — `run.spawn_error.unwrap_or_default() `

### `crates/host/src/session/id.rs`

- `crates/host/src/session/id.rs:46` — `let name = (std::fs::read_dir(&path).ok()?) `
- `crates/host/src/session/id.rs:47` — `.filter_map(|entry| entry.ok()?.file_name().into_string().ok()) `
- `crates/host/src/session/id.rs:157` — `std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir()) `
- `crates/host/src/session/id.rs:163` — `let rel = path.strip_prefix(sessions).ok()?; `
- `crates/host/src/session/id.rs:181` — `let meta = std::fs::symlink_metadata(&path).ok()?; `

### `crates/host/src/session/journal.rs`

- `crates/host/src/session/journal.rs:271` — `let _ = began.send(()); `
- `crates/host/src/session/journal.rs:272` — `let _ = wait.recv(); `
- `crates/host/src/session/journal.rs:307` — `let _ = self.log.set_len(self.bytes); `
- `crates/host/src/session/journal.rs:314` — `self.stamp = self.stat().ok(); `

### `crates/host/src/session/list.rs`

- `crates/host/src/session/list.rs:75` — `let mut start = log.metadata().ok()?.len(); `
- `crates/host/src/session/list.rs:82` — `log.read_exact_at(&mut chunk, start).ok()?; `
- `crates/host/src/session/list.rs:89` — `if let Ok(record) = json::parse(&line) { `
- `crates/host/src/session/list.rs:124` — `.ok() `
- `crates/host/src/session/list.rs:130` — `let seen = dir.file(SEEN, Open::Read).ok().and_then(|file| { `
- `crates/host/src/session/list.rs:133` — `file.take(32).read_to_string(&mut text).ok()?; `
- `crates/host/src/session/list.rs:134` — `text.parse::<u64>().ok() `
- `crates/host/src/session/list.rs:148` — `let _ = Directory::open(path) `
- `crates/host/src/session/list.rs:220` — `.ok(); `
- `crates/host/src/session/list.rs:250` — `Err(_) => result.unavailable += 1, `
- `crates/host/src/session/list.rs:259` — `Err(_) => { `
- `crates/host/src/session/list.rs:274` — `if !child.file_type().is_ok_and(|f| f.is_dir()) { `

### `crates/host/src/session/listing.rs`

- `crates/host/src/session/listing.rs:227` — `Err(_) => self.uncertain_back = true, `
- `crates/host/src/session/listing.rs:299` — `Err(_) => self.uncertain_front = true, `
- `crates/host/src/session/listing.rs:457` — `dir.file(SEEN, Open::Read).ok()?, `
- `crates/host/src/session/listing.rs:464` — `input.read_to_string(&mut text).ok()?; `
- `crates/host/src/session/listing.rs:465` — `text.parse().ok() `

### `crates/host/src/session/physical.rs`

- `crates/host/src/session/physical.rs:28` — `let _ = (path, kind); `
- `crates/host/src/session/physical.rs:41` — `let _ = bytes; `

### `crates/host/src/session/spending.rs`

- `crates/host/src/session/spending.rs:93` — `if cancel::check(flag).is_err() || (query > 0 && self.nodes.len() == 1) { `
- `crates/host/src/session/spending.rs:113` — `if let Ok(facts) = read(&node.parts) { `
- `crates/host/src/session/spending.rs:144` — `if more || self.limited || cancel::check(flag).is_err() { `
- `crates/host/src/session/spending.rs:223` — `let stamp = fs::metadata(&dir).ok().map(|m| { `
- `crates/host/src/session/spending.rs:242` — `Err(_) => { `

### `crates/host/src/session.rs`

- `crates/host/src/session.rs:129` — `self.journal.unchanged().unwrap_or(false) `
- `crates/host/src/session.rs:300` — `Ok::<_, std::io::Error>(parent.join(path.file_name().unwrap_or_default())) `
- `crates/host/src/session.rs:333` — `let _ = began.send(()); `
- `crates/host/src/session.rs:334` — `let _ = wait.recv(); `
- `crates/host/src/session.rs:552` — `if recognized(&child).is_ok() { `
- `crates/host/src/session.rs:611` — `.is_ok() `
- `crates/host/src/session.rs:654` — `if let Ok(record) = json::parse(line) { `
- `crates/host/src/session.rs:744` — `let mut children: Vec<_> = (entries.flatten()) `
- `crates/host/src/session.rs:745` — `.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())) `
- `crates/host/src/session.rs:746` — `.filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path()))) `

### `crates/host/src/socket.rs`

- `crates/host/src/socket.rs:112` — `.is_ok_and(|meta| (meta.dev(), meta.ino()) == (self.dev, self.ino)) `
- `crates/host/src/socket.rs:114` — `let _ = self.directory.remove(&self.name); `
- `crates/host/src/socket.rs:211` — `owned(path).ok()?; `
- `crates/host/src/socket.rs:212` — `let stream = connect(path, Duration::from_secs(1)).ok()?; `
- `crates/host/src/socket.rs:213` — `peer(&stream).ok()?; `
- `crates/host/src/socket.rs:215` — `let pid = credentials(&stream).ok()?.pid; `

### `crates/host/src/view.rs`

- `crates/host/src/view.rs:212` — `shell: shell.map(Argv::line).unwrap_or_default(), `
- `crates/host/src/view.rs:373` — `if let Ok(names) = Config::shown(config, &cfg.name) { `
- `crates/host/src/view.rs:521` — `let Some(seconds) = i64::try_from(ms / 1000).ok().filter(|s| *s >= 0) else { `

### `crates/host/src/warm.rs`

- `crates/host/src/warm.rs:79` — `let confirmed = result.is_ok() && exchange.usage.is_some(); `
- `crates/host/src/warm.rs:127` — `exchange.usage = usage.as_ref().ok().copied().flatten(); `

### `crates/runtime/src/execution/agents.rs`

- `crates/runtime/src/execution/agents.rs:70` — `while self.ended.try_recv().is_ok() {} `
- `crates/runtime/src/execution/agents.rs:330` — `} => self.send(name, profile.as_deref().unwrap_or_default(), prompt), `
- `crates/runtime/src/execution/agents.rs:381` — `let _ = sender.send(label.clone()); `
- `crates/runtime/src/execution/agents.rs:475` — `Err(_) if here => return Ok(format!("{head}: running")), `

### `crates/runtime/src/execution/child_wait.rs`

- `crates/runtime/src/execution/child_wait.rs:131` — `if flag.is_some_and(|flag| cancel::check(flag).is_err()) `

### `crates/runtime/src/execution/effects.rs`

- `crates/runtime/src/execution/effects.rs:190` — `while let Ok(job) = receive.recv() { `
- `crates/runtime/src/execution/effects.rs:200` — `if result.is_err() { `
- `crates/runtime/src/execution/effects.rs:201` — `let _ = raw.push(Err(Error::new("RuntimeEffectFailed"))); `
- `crates/runtime/src/execution/effects.rs:276` — `let _ = job.raw.push(Err(error)); `
- `crates/runtime/src/execution/effects.rs:288` — `.flatten(), `
- `crates/runtime/src/execution/effects.rs:303` — `let _ = job.raw.push(Err(error.into())); `

### `crates/runtime/src/execution/host.rs`

- `crates/runtime/src/execution/host.rs:60` — `.is_ok_and(|m| identity == (m.dev(), m.ino())) `
- `crates/runtime/src/execution/host.rs:64` — `let identity = journal.and_then(|journal| journal.identity().ok()); `

### `crates/runtime/src/execution/model.rs`

- `crates/runtime/src/execution/model.rs:91` — `.ok() `
- `crates/runtime/src/execution/model.rs:144` — `let _ = self.clock.sleep( `
- `crates/runtime/src/execution/model.rs:155` — `intent: if cancel::check(&self.flag).is_err() { `
- `crates/runtime/src/execution/model.rs:228` — `if end.result.is_err() `
- `crates/runtime/src/execution/model.rs:235` — `let _ = self.emit(Event::Record(end.done.clone())); `
- `crates/runtime/src/execution/model.rs:408` — `let _ = self.report(Event::Warning { content }); `
- `crates/runtime/src/execution/model.rs:421` — `let command = (self.cfg.profile.api_key_command.as_deref()).unwrap_or_default(); `

### `crates/runtime/src/execution/preflight.rs`

- `crates/runtime/src/execution/preflight.rs:60` — `let next = history.inputs.next().ok(); `
- `crates/runtime/src/execution/preflight.rs:106` — `.ok() `
- `crates/runtime/src/execution/preflight.rs:111` — `.ok() `

### `crates/runtime/src/execution/tools.rs`

- `crates/runtime/src/execution/tools.rs:271` — `Err(_) => None, `
- `crates/runtime/src/execution/tools.rs:330` — `Err(_) => b"", `

### `crates/runtime/src/execution.rs`

- `crates/runtime/src/execution.rs:190` — `id: turn.start.input.clone().unwrap_or_default(), `
- `crates/runtime/src/execution.rs:209` — `let _ = (channels.emit)(Event::Warning { content }); `
- `crates/runtime/src/execution.rs:215` — `let _ = (channels.emit)(Event::Record(done)); `
- `crates/runtime/src/execution.rs:229` — `let _ = done_at; `
- `crates/runtime/src/execution.rs:625` — `let _ = self.emit(Event::Record(record)); `
- `crates/runtime/src/execution.rs:637` — `let _ = self.report(Event::Warning { content }); `

### `crates/runtime/src/lib.rs`

- `crates/runtime/src/lib.rs:49` — `.unwrap_or_default(); `
- `crates/runtime/src/lib.rs:53` — `format!("load {:?}", call.load.as_deref().unwrap_or_default()) `
- `crates/runtime/src/lib.rs:68` — `let tool = call.tool.as_deref().unwrap_or_default(); `
- `crates/runtime/src/lib.rs:72` — `let arguments = call.arguments.clone().unwrap_or_default(); `
- `crates/runtime/src/lib.rs:74` — `let pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default(); `
- `crates/runtime/src/lib.rs:100` — `profile.as_deref().unwrap_or_default(), `
- `crates/runtime/src/lib.rs:103` — `.unwrap_or_default() `
- `crates/runtime/src/lib.rs:192` — `let _ = maintenance.join(); `
- `crates/runtime/src/lib.rs:209` — `let _ = transport::serve(&root, None, clock); `
- `crates/runtime/src/lib.rs:291` — `let _ = note_panic(&root, &name, &line); `

### `crates/runtime/src/live.rs`

- `crates/runtime/src/live.rs:197` — `let through = usize::try_from(through).ok()?; `
- `crates/runtime/src/live.rs:201` — `let (next, line) = lines.joined(usize::try_from(index).ok()?, through)?; `

### `crates/runtime/src/owner/read.rs`

- `crates/runtime/src/owner/read.rs:20` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/read.rs:116` — `.flatten(); `
- `crates/runtime/src/owner/read.rs:354` — `h.sources.get(n).copied().unwrap_or_default(), `
- `crates/runtime/src/owner/read.rs:618` — `.unwrap_or_else(|| format!("load {:?}", a.load.unwrap_or_default())), `
- `crates/runtime/src/owner/read.rs:621` — `Err(_) => call.function.name.clone(), `

### `crates/runtime/src/owner/resident.rs`

- `crates/runtime/src/owner/resident.rs:108` — `while let Ok(operation) = receive.recv() { `
- `crates/runtime/src/owner/resident.rs:145` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:157` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:161` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:165` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:169` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:185` — `let _ = owner.apply_settings_on(&mut host); `
- `crates/runtime/src/owner/resident.rs:197` — `let _ = owner.dispatch(Operation::Service); `
- `crates/runtime/src/owner/resident.rs:202` — `let _ = reply.try_send(result); `
- `crates/runtime/src/owner/resident.rs:233` — `let _ = reply.try_send(facts); `
- `crates/runtime/src/owner/resident.rs:256` — `if resident.send.try_send(operation).is_err() { `
- `crates/runtime/src/owner/resident.rs:413` — `let prompt = message.content.clone().unwrap_or_default(); `
- `crates/runtime/src/owner/resident.rs:440` — `if self.dispatch(Operation::Maintain).is_err() `

### `crates/runtime/src/owner/settings.rs`

- `crates/runtime/src/owner/settings.rs:144` — `Err(_) => true, `
- `crates/runtime/src/owner/settings.rs:151` — `let _ = state.warn(format!("settings not saved: {}", error.name())); `
- `crates/runtime/src/owner/settings.rs:155` — `if result.is_err() || result.as_ref().is_ok_and(|(_, range)| range.is_some()) { `

### `crates/runtime/src/owner/work.rs`

- `crates/runtime/src/owner/work.rs:57` — `let pending = lock(&self.machine).pending.shell.clone().flatten(); `
- `crates/runtime/src/owner/work.rs:96` — `let panicked = result.is_err(); `
- `crates/runtime/src/owner/work.rs:140` — `outcome: result.as_ref().ok().copied(), `
- `crates/runtime/src/owner/work.rs:171` — `let _ = route.reply.try_send(reply); `

### `crates/runtime/src/owner.rs`

- `crates/runtime/src/owner.rs:682` — `if self.reaper.try_retire(servers).is_err() { `
- `crates/runtime/src/owner.rs:690` — `let _ = self.dispatch(Operation::RetireJournal); `
- `crates/runtime/src/owner.rs:723` — `.flatten(); `
- `crates/runtime/src/owner.rs:756` — `let _ = lock(&self.state).warn(content); `
- `crates/runtime/src/owner.rs:794` — `let _ = state.event(Event::Record(record), end); `
- `crates/runtime/src/owner.rs:800` — `let _ = state.warn(format!("cache warming not saved: {}", error.name())); `
- `crates/runtime/src/owner.rs:901` — `if result.is_ok() { `
- `crates/runtime/src/owner.rs:931` — `let _ = reply.try_send(result.clone()); `
- `crates/runtime/src/owner.rs:997` — `Err(_) => { `
- `crates/runtime/src/owner.rs:1328` — `let _ = state.warn(format!("follow-up not started: {}", error.name())); `
- `crates/runtime/src/owner.rs:1330` — `.ok() `
- `crates/runtime/src/owner.rs:1781` — `let _ = reply.try_send(Err(Error::new(Error::CANCELLED))); `
- `crates/runtime/src/owner.rs:1810` — `let _ = reply.try_send(if accepted { `
- `crates/runtime/src/owner.rs:2050` — `let _ = route.reply.try_send(result.map(AdmitReply::Admitted)); `
- `crates/runtime/src/owner.rs:2210` — `outcome: end.result.as_ref().ok().copied(), `

### `crates/runtime/src/reaper.rs`

- `crates/runtime/src/reaper.rs:124` — `let _ = worker.join(); `
- `crates/runtime/src/reaper.rs:146` — `let _ = entered.send(()); `
- `crates/runtime/src/reaper.rs:147` — `let _ = blocked.recv(); `

### `crates/runtime/src/registry.rs`

- `crates/runtime/src/registry.rs:632` — `.ok() `

### `crates/runtime/src/transport.rs`

- `crates/runtime/src/transport.rs:78` — `if stream.set_nonblocking(true).is_ok() { `
- `crates/runtime/src/transport.rs:79` — `let _ = stream.write(&frame); `
- `crates/runtime/src/transport.rs:130` — `.ok()?; `
- `crates/runtime/src/transport.rs:136` — `Err(_) => { `
- `crates/runtime/src/transport.rs:148` — `let _ = stream.shutdown(std::net::Shutdown::Both); `
- `crates/runtime/src/transport.rs:218` — `let _ = done.send(serve_with_registry( `
- `crates/runtime/src/transport.rs:236` — `assert!(answer.is_ok() || answer.unwrap_err().name() == "RuntimeInterrupted"); `
- `crates/runtime/src/transport.rs:297` — `let _ = ready.send(()); `
- `crates/runtime/src/transport.rs:335` — `if transport.track(&stream).is_err() { `
- `crates/runtime/src/transport.rs:340` — `let _ = thread::Builder::new() `
- `crates/runtime/src/transport.rs:343` — `let _ = handle(stream, &identity, &incarnation, &transport.shared); `
- `crates/runtime/src/transport.rs:350` — `if join.join().is_err() { `
- `crates/runtime/src/transport.rs:424` — `Err(_) => cleanup_failed = true, `

### `crates/runtime/src/warming.rs`

- `crates/runtime/src/warming.rs:68` — `Err(_) => { `
- `crates/runtime/src/warming.rs:178` — `let _ = send.send(result); `
- `crates/runtime/src/warming.rs:189` — `Err(_) => inner.lane.unavailable(), `
- `crates/runtime/src/warming.rs:288` — `if joined.is_err() { `

### `crates/config/src/layer.rs`

- `crates/config/src/layer.rs:435` — `paths.into_iter().flatten().try_for_each(at(field))?; `
- `crates/config/src/layer.rs:444` — `.flatten() `
- `crates/config/src/layer.rs:469` — `let mut keys = builtin().keys.unwrap_or_default(); `
- `crates/config/src/layer.rs:470` — `keys.extend(file.unwrap_or_default()); `

### `crates/config/src/settings.rs`

- `crates/config/src/settings.rs:116` — `let mounts = mounts.unwrap_or_default(); `
- `crates/config/src/settings.rs:145` — `tool_descriptions: layer.tool_descriptions.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:146` — `mcp_servers: layer.mcp_servers.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:148` — `policy: layer.policy.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:150` — `allow_http: layer.allow_http.unwrap_or_default(), `
- `crates/config/src/settings.rs:151` — `proxy_env: layer.proxy_env.unwrap_or_default(), `
- `crates/config/src/settings.rs:174` — `colors: layer.colors.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:176` — `&(layer.keys.take().unwrap_or_default().into_iter()) `
- `crates/config/src/settings.rs:180` — `commands: Aliases::new(&layer.commands.take().unwrap_or_default())?, `
- `crates/config/src/settings.rs:204` — `wire: layer.wire.unwrap_or_default(), `
- `crates/config/src/settings.rs:215` — `media: layer.media.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:216` — `mcp: layer.mcp.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:217` — `agents: layer.agents.take().unwrap_or_default(), `
- `crates/config/src/settings.rs:237` — `(self.wire == Wire::AnthropicMessages).then(|| self.cache_ttl.unwrap_or_default()) `
- `crates/config/src/settings.rs:251` — `let url = Url::endpoint(&frame.endpoint).ok()?; `
- `crates/config/src/settings.rs:272` — `if !self.reasoning_efforts.iter().flatten().all(offered) { `
- `crates/config/src/settings.rs:385` — `let mut profiles = file.profiles.take().unwrap_or_default(); `
- `crates/config/src/settings.rs:437` — `.unwrap_or_default() `
- `crates/config/src/settings.rs:445` — `shown(&fold(documents).profiles.unwrap_or_default(), current) `
- `crates/config/src/settings.rs:471` — `&& (json::encode(extra, 4096).is_err() || extra.keys().any(bad_key)) `

### `crates/config/src/show.rs`

- `crates/config/src/show.rs:33` — `let profiles = shared.profiles.take().unwrap_or_default(); `

### `crates/config/src/yaml.rs`

- `crates/config/src/yaml.rs:124` — `Err(_) => format!("{text:?}"), `

### `crates/lh/src/cli.rs`

- `crates/lh/src/cli.rs:220` — `&format!("--{key} {}", self.get(key).unwrap_or_default()), `
- `crates/lh/src/cli.rs:734` — `true => answer += message.content.as_deref().unwrap_or_default(), `
- `crates/lh/src/cli.rs:859` — `if cancel::check(&cancel::CANCELLED).is_err() { `
- `crates/lh/src/cli.rs:866` — `let _ = client.stop(run); `
- `crates/lh/src/cli.rs:911` — `if result.is_err() && cancel::requested() { `
- `crates/lh/src/cli.rs:915` — `let _ = client.stop(run); `
- `crates/lh/src/cli.rs:926` — `Err(_) => break, `
- `crates/lh/src/cli.rs:1065` — `let newest = session::list::inventory(&paths.sessions, 16).ok(); `
- `crates/lh/src/cli.rs:1093` — `let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug)); `
- `crates/lh/src/cli.rs:1096` — `let _ = files_hint(dir, config); `
- `crates/lh/src/cli.rs:1099` — `if cancel::check(&cancel::CANCELLED).is_err() { `
- `crates/lh/src/cli.rs:1114` — `.unwrap_or_default(); `
- `crates/lh/src/cli.rs:1276` — `Err(_) => 130, `

**Other ignored-return families:** deletion child recognition `is_ok()` erases its error (`crates/host/src/session.rs:553`);  raw signal/kill/sigaction/poke syscalls are not Results; primary supervisor cleanup marks CLEANUP on some failures but MCP group signals/Drop hooks are best effort (`crates/host/src/mcp.rs:745–766`, `crates/host/src/executor.rs:830–840`, `crates/host/src/cancel.rs:150–157`, `crates/host/src/clock.rs:289–312`). A full compiler/dataflow ignored-result proof is still a gap; this appendix is an auditable textual census, not that proof.

## Appendix C. Native open/spawn/watch source census

Leaf calls and call sites grouped by file; lifetime/bounds/ownership discussed in S3. Some are alternative platforms/modes, not simultaneous allocations. Formatting/JSON buffers and pure portable methods intentionally excluded. Direct tests excluded as in Appendix A.

### `crates/engine/src/synthetic.rs`

- `crates/engine/src/synthetic.rs:583` — `let watch = ChildWatch::new(self.operation); `

### `crates/host/src/auth.rs`

- `crates/host/src/auth.rs:87` — `let mut shell = Command::new("/bin/sh"); `

### `crates/host/src/client.rs`

- `crates/host/src/client.rs:830` — `hangup.0 = Some(connection.stream.try_clone()?); `
- `crates/host/src/client.rs:1435` — `digest: file::sha256_reader(File::open(&path)?)?, `
- `crates/host/src/client.rs:1792` — `let held = directory.file(&identity.lock_name(), Open::Either)?; `
- `crates/host/src/client.rs:1818` — `let mut command = Command::new(std::env::current_exe()?); `
- `crates/host/src/client.rs:1823` — `.stdin(Stdio::null()) `
- `crates/host/src/client.rs:1824` — `.stdout(Stdio::null()) `
- `crates/host/src/client.rs:1825` — `.stderr(Stdio::null()); `
- `crates/host/src/client.rs:1827` — `let mut child = command.spawn()?; `
- `crates/host/src/client.rs:1834` — `.spawn(move || { `

### `crates/host/src/clock.rs`

- `crates/host/src/clock.rs:243` — `if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 { `

### `crates/host/src/config.rs`

- `crates/host/src/config.rs:235` — `for (n, entry) in std::fs::read_dir(root)?.enumerate() { `
- `crates/host/src/config.rs:384` — `let mut options = std::fs::OpenOptions::new(); `
- `crates/host/src/config.rs:396` — `let synced = std::fs::File::open(dir).and_then(|dir| dir.sync_all()); `

### `crates/host/src/executor/inherited.rs`

- `crates/host/src/executor/inherited.rs:66` — `let directory = fs::read_dir(path)?; `

### `crates/host/src/executor.rs`

- `crates/host/src/executor.rs:103` — `let mut command = Command::new(&call.shell.program); `
- `crates/host/src/executor.rs:110` — `let command = (command, stdin.map(File::try_clone).transpose()?); `
- `crates/host/src/executor.rs:159` — `let (input, output) = UnixStream::pair()?; `
- `crates/host/src/executor.rs:169` — `command.stderr(Stdio::from(OwnedFd::from(output.try_clone()?))); `
- `crates/host/src/executor.rs:177` — `command.stdout(Stdio::null()); `
- `crates/host/src/executor.rs:180` — `let (input, stdout) = UnixStream::pair()?; `
- `crates/host/src/executor.rs:188` — `command.stdin(stdin.map_or_else(Stdio::null, Stdio::from)); `
- `crates/host/src/executor.rs:192` — `let child = command.spawn(); `
- `crates/host/src/executor.rs:226` — `command.stderr(Stdio::null()); `
- `crates/host/src/executor.rs:342` — `dir.file(&name, crate::file::Open::Read).ok()?; `
- `crates/host/src/executor.rs:848` — `let (exit, signal) = UnixStream::pair().ok()?; `
- `crates/host/src/executor.rs:867` — `.spawn(waiter) `

### `crates/host/src/file.rs`

- `crates/host/src/file.rs:55` — `let lock = dir.file("lock", if create { Open::Either } else { Open::Write })?; `
- `crates/host/src/file.rs:59` — `let Some(file) = missing(self.dir.file(name, Open::Read))? else { `
- `crates/host/src/file.rs:81` — `let mut file = dir.file(&temporary, Open::New)?; `
- `crates/host/src/file.rs:102` — `let mut options = OpenOptions::new(); `
- `crates/host/src/file.rs:182` — `let file = OpenOptions::new() `
- `crates/host/src/file.rs:232` — `let file = OpenOptions::new() `
- `crates/host/src/file.rs:265` — `Open::Read => libc::O_RDONLY, `
- `crates/host/src/file.rs:266` — `Open::Write => libc::O_RDWR, `
- `crates/host/src/file.rs:267` — `Open::New => libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, `
- `crates/host/src/file.rs:269` — `Open::Either => libc::O_RDWR | libc::O_CREAT, `
- `crates/host/src/file.rs:273` — `libc::openat( `
- `crates/host/src/file.rs:284` — `let file = unsafe { File::from_raw_fd(fd) }; `
- `crates/host/src/file.rs:333` — `for entry in std::fs::read_dir(&self.path).map_err(|e| Error::from(e).path(&self.path))? { `
- `crates/host/src/file.rs:363` — `(File::open(path).and_then(|dir| sync(&dir))).map_err(|error| Error::from(error).path(path)) `

### `crates/host/src/http/stream.rs`

- `crates/host/src/http/stream.rs:186` — `.spawn(move || { `
- `crates/host/src/http/stream.rs:385` — `if let Ok(socket) = TcpStream::connect_timeout(address, share) { `

### `crates/host/src/mcp.rs`

- `crates/host/src/mcp.rs:294` — `let mut command = Command::new(launch.program); `
- `crates/host/src/mcp.rs:299` — `.stdin(Stdio::piped()) `
- `crates/host/src/mcp.rs:300` — `.stdout(Stdio::piped()) `
- `crates/host/src/mcp.rs:302` — `Some(_) => Stdio::piped(), `
- `crates/host/src/mcp.rs:303` — `None => Stdio::inherit(), `
- `crates/host/src/mcp.rs:314` — `let child = command.spawn().map_err(|error| { `
- `crates/host/src/mcp.rs:344` — `let log = (logs.file(&log(name), Open::Either)).ok(); `
- `crates/host/src/mcp.rs:393` — `.spawn(task) `

### `crates/host/src/output.rs`

- `crates/host/src/output.rs:24` — `Ok(Self(unsafe { File::from_raw_fd(fd) })) `

### `crates/host/src/policy.rs`

- `crates/host/src/policy.rs:51` — `let mut stdin = dir.file(&name, Open::New)?; `
- `crates/host/src/policy.rs:60` — `let mut command = Command::new(&program.program); `

### `crates/host/src/session/cold_open.rs`

- `crates/host/src/session/cold_open.rs:44` — `let mut log = BufWriter::new(directory.file(LOG, file::Open::New).unwrap()); `

### `crates/host/src/session/follow.rs`

- `crates/host/src/session/follow.rs:64` — `let log = file::missing(dir.file(LOG, Open::Read))?.ok_or_else(changed)?; `

### `crates/host/src/session/id.rs`

- `crates/host/src/session/id.rs:46` — `let name = (std::fs::read_dir(&path).ok()?) `

### `crates/host/src/session/list.rs`

- `crates/host/src/session/list.rs:123` — `.file(LOG, Open::Read) `
- `crates/host/src/session/list.rs:130` — `let seen = dir.file(SEEN, Open::Read).ok().and_then(|file| { `
- `crates/host/src/session/list.rs:201` — `for (index, entry) in std::fs::read_dir(sessions)?.enumerate() { `
- `crates/host/src/session/list.rs:256` — `let children = match std::fs::read_dir(path.join("agents")) { `

### `crates/host/src/session/listing.rs`

- `crates/host/src/session/listing.rs:374` — `let log = File::new(dir.file(LOG, Open::Read)?, &path.join(LOG), Kind::Journal); `
- `crates/host/src/session/listing.rs:457` — `dir.file(SEEN, Open::Read).ok()?, `

### `crates/host/src/session/physical.rs`

- `crates/host/src/session/physical.rs:79` — `Ok(Self::new(dir.file(name, Open::Read)?, path, kind)) `

### `crates/host/src/session/spending.rs`

- `crates/host/src/session/spending.rs:239` — `let entries = match fs::read_dir(&dir) { `

### `crates/host/src/session.rs`

- `crates/host/src/session.rs:107` — `let log = dir.file(LOG, if created { Open::New } else { Open::Write })?; `
- `crates/host/src/session.rs:366` — `let Some(log) = file::missing(dir.file(LOG, Open::Read))? else { `
- `crates/host/src/session.rs:600` — `if let Some(log) = file::missing(dir.file(LOG, Open::Read))? { `
- `crates/host/src/session.rs:610` — `.and_then(|dir| dir.file(REMOVED, Open::Read)) `
- `crates/host/src/session.rs:616` — `Directory::open(path)?.file(LOG, Open::Read)?, `
- `crates/host/src/session.rs:741` — `let Ok(entries) = std::fs::read_dir(path.join("agents")) else { `
- `crates/host/src/session.rs:783` — `let mut copy = match dir.file(&name, Open::New) { `

### `crates/host/src/socket/watch.rs`

- `crates/host/src/socket/watch.rs:84` — `let file = fs::OpenOptions::new() `
- `crates/host/src/socket/watch.rs:126` — `let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) }; `
- `crates/host/src/socket/watch.rs:323` — `let held = fs::OpenOptions::new() `
- `crates/host/src/socket/watch.rs:377` — `let (event, done) = std::os::unix::net::UnixStream::pair()?; `
- `crates/host/src/socket/watch.rs:387` — `.spawn(move || { `
- `crates/host/src/socket/watch.rs:445` — `let fd = unsafe { libc::kqueue() }; `

### `crates/host/src/socket.rs`

- `crates/host/src/socket.rs:60` — `let held = directory.file(lock, Open::Either)?; `
- `crates/host/src/socket.rs:101` — `Watch::new( `
- `crates/host/src/socket.rs:332` — `let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) }; `
- `crates/host/src/socket.rs:337` — `let stream = unsafe { UnixStream::from_raw_fd(fd) }; `

### `crates/runtime/src/execution/agents.rs`

- `crates/runtime/src/execution/agents.rs:318` — `let file = cancel::check(&self.flag).and_then(|()| self.dir.file(&artifact, Open::New)); `

### `crates/runtime/src/execution/child_wait.rs`

- `crates/runtime/src/execution/child_wait.rs:51` — `let paths = Watch::paths(&logs)?; `
- `crates/runtime/src/execution/child_wait.rs:80` — `match LockWatch::new(log, identity) { `

### `crates/runtime/src/execution/effects.rs`

- `crates/runtime/src/execution/effects.rs:189` — `.spawn_scoped(scope, move || { `

### `crates/runtime/src/execution/model.rs`

- `crates/runtime/src/execution/model.rs:194` — `let watch = lh_engine::host::ChildWatch::new(self.next_operation()?); `
- `crates/runtime/src/execution/model.rs:550` — `file::missing(dir.file(&name, Open::Read))?.ok_or_else(|| fail("MissingMedia"))?; `

### `crates/runtime/src/execution/tools.rs`

- `crates/runtime/src/execution/tools.rs:52` — `.file(&file, Open::Read) `
- `crates/runtime/src/execution/tools.rs:286` — `let file = cancel::check(&self.flag).and_then(|()| self.dir.file(&artifact, Open::New)); `
- `crates/runtime/src/execution/tools.rs:381` — `.and_then(|()| dir.file(&artifact, Open::New)) `

### `crates/runtime/src/lib.rs`

- `crates/runtime/src/lib.rs:168` — `.spawn(move || { `
- `crates/runtime/src/lib.rs:208` — `.spawn(move || { `

### `crates/runtime/src/owner/resident.rs`

- `crates/runtime/src/owner/resident.rs:106` — `.spawn(move || { `

### `crates/runtime/src/reaper.rs`

- `crates/runtime/src/reaper.rs:59` — `.spawn(move || run(cleanup, clock))?; `

### `crates/runtime/src/transport.rs`

- `crates/runtime/src/transport.rs:99` — `lock(&self.shared.connections).insert(self.id, stream.try_clone()?); `
- `crates/runtime/src/transport.rs:217` — `scope.spawn(move || { `
- `crates/runtime/src/transport.rs:342` — `.spawn(move || { `
- `crates/runtime/src/transport.rs:419` — `.spawn(move || { `

### `crates/runtime/src/warming.rs`

- `crates/runtime/src/warming.rs:170` — `.spawn(move || { `
