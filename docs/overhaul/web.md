# Web client audit and Tauri feasibility

## Executive recommendation

**Make the semantic `front` client Tier 1; do not replace it with a terminal emulator.** Keep one portable reducer for commands, menus, keyboard contexts, trees, phase/timers and session navigation. Give it native terminal and DOM renderers. Keep WASM initially; restrict JavaScript to browser/platform adaptation. This evolves an existing foundation: `front` already exports `View`, `Msg`, `Cmd`, `Packet`, `Ui` and `Doc` (`crates/front/src/lib.rs:25-41`).

The gap is not “web has no shared state.” It already runs `front::View` in WASM (`crates/wasm/src/lib.rs:21-39`). The gap is a **row-oriented, terminal-influenced semantic projection, incomplete host effects/navigation, and insufficient real-browser acceptance coverage** (`crates/front/src/projection.rs:60-120`; `web/document.mjs:418-467`; `web/app.mjs:63-115`; `web/dom.test.mjs:1-16`). Preserve runtime ownership, observed-target fencing, redaction and authenticated ingress while simplifying adapters.

**Tauri v2 is feasible as a thin shell, not a UI fix.** Start with macOS desktop and an explicit runtime lifecycle. Mobile should be a remote client: Tauri's shell plugin allows only URL opening on Android/iOS, not desktop-style subprocess execution (<https://v2.tauri.app/plugin/shell/>). Linking a mobile execution runtime would be a different project, not a sidecar solution.

## Scope, method and confidence

- Research in `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`, branch `wt/overhaul-AGt0lS`; baseline observed `a591309`. Only this report was created; no code changed, no commit, no live provider calls, no Cargo builds.
- Read `AGENTS.md`, `Taskfile.lua`, `flake.nix` first. Relevant constraints: bounded buffers, offline deterministic tests and portable frontend crates (`AGENTS.md:3-11`). References below are repository-relative `file:line` or ranges. Proposals are not claims of implemented features.
- **No TUI implementation audit.** The parity table's terminal baseline is the documented shared command/key contract, not independently verified TUI behavior (`crates/core/src/command.rs:33-67`). Front owner should validate that column and own changes inside `front`.
- Current official Tauri v2 documentation was successfully retrieved over HTTPS. Packaging/signing was researched, not built. An optional Tailscale documentation request encountered HTTP 308 in the Python retriever; no Tailscale-specific deployment recipe is treated as verified.
- One offline JS gate invocation was attempted: `node --test web/app.test.mjs web/page.test.mjs`, piped to a TAP-summary-only `grep`. Filter returned 1 with no matching output; the pipeline did not preserve Node's exit status. Node was subsequently identified as v24.21.0. **Inconclusive check, not a passing verdict.** No repeat on unchanged inputs. Rust, real-WASM artifact, full-workspace and browser/device checks were not run.

## 1. Architecture map

### Processes and authority

`lh serve` validates/acquires local TCP or private Unix ingress, loads config/session selection, constructs `lh_serve::Serve` and runs it (`crates/lh/src/cli.rs:1287-1322`). It is a persistent **transport listener**, not the session execution owner (`crates/serve/src/lib.rs:260-272`). Per-session adapters attach using `lh_host::client::Client` / `lh_host::view::open` (`crates/serve/src/lib.rs:694-768`). Production runtime is a separate `__runtime` process; runtime tests instead start a server thread (`crates/runtime/src/lib.rs:198-212`).

The cache holds at most eight adapters, with leases protecting pinned entries (`crates/serve/src/lib.rs:153-211`). Idle unpinned adapters detach; listener shutdown ends transport ownership, not accepted execution (`crates/serve/src/lib.rs:451-498`). A WASM `View` is a third object: **per-page portable presentation state**, not server adapter or runtime owner (`crates/wasm/src/lib.rs:21-39`). Rename these concepts at the architecture boundary.

Custom synchronous TCP/Unix HTTP has bounded handlers, stream-close monitors and runtime-watch machinery; this is not an async web-framework application (`crates/serve/src/http.rs:36-40`, `crates/serve/src/http.rs:224-237`; `crates/serve/src/lib.rs:2519-2553`, `crates/serve/src/lib.rs:2617-2755`). Routing implements SSE, **no WebSocket endpoint** (`crates/serve/src/lib.rs:1522-1755`).

### Endpoint inventory

`B = /s/ID`, including nested IDs. Except public static shells/assets, authorization precedes lookup (`crates/serve/src/lib.rs:1263-1274`, `crates/serve/src/lib.rs:1530-1552`).

| Method/path | Purpose | Source |
| --- | --- | --- |
| `GET /` | Public inert boot shell; local Authorization changes response to authenticated landing navigation | `crates/serve/src/lib.rs:1533-1543` |
| `GET B/`, `GET B/app.html` | Static session shell, access metadata, no session facts | `crates/serve/src/lib.rs:1553-1569` |
| `GET /assets/<bundle-hash>/<name>` | Embedded modules/CSS/WASM, build-addressed | `crates/serve/src/lib.rs:1276-1333` |
| `GET B/ui` | Authenticated public UI settings subset | `crates/serve/src/lib.rs:1661-1668` |
| `POST B/receive` | Create/refresh per-tab recipient; max 16 per adapter | `crates/serve/src/lib.rs:1575-1617` |
| `GET B/view?from=…` | SSE; Last-Event-ID takes precedence; x-lh-view identifies recipient | `crates/serve/src/lib.rs:2519-2533` |
| `POST B/ack` | Exact retained-input application delivery acknowledgment | `crates/serve/src/lib.rs:1619-1637` |
| `POST B/prompt` | Prompt admission/slash commands, observed incarnation/run/seen | `crates/serve/src/lib.rs:1669-1675`, `crates/serve/src/lib.rs:2800-2889` |
| `POST B/pick` | Choices for effort/session/rewind only | `crates/serve/src/lib.rs:1651-1659` |
| `POST B/read` | Public head/before/after/live/record projection reads; stale is typed 200 | `crates/serve/src/lib.rs:1677-1706` |
| `POST B/link` | Deferred source-identified link resolution | `crates/serve/src/lib.rs:1708-1712`, `crates/serve/src/lib.rs:2892-2954` |
| `POST B/answer`, `POST B/cancel` | Identity-fenced approval/cancellation | `crates/serve/src/lib.rs:1713-1727` |
| `POST B/send-now` | Interrupt/send queued work for observed run | `crates/serve/src/lib.rs:1639-1649` |
| `GET B/artifact/N` | Numeric session artifact, at most 16 MiB, returned as text | `crates/serve/src/lib.rs:3000-3008` |
| `B/sessions`, `B/commands` | Explicitly not separate discovery APIs | `crates/serve/src/lib.rs:1733` |

### Why `lib.rs` is 8,490 lines

Not 8,490 production lines: production ends at 3010; tests begin at 3012, with build-script tests attached at 8488-8490 (`crates/serve/src/lib.rs:3011-3012`, `crates/serve/src/lib.rs:8488-8490`). Still, ~3,000 production lines own many responsibilities:

| Region | Responsibility |
| --- | --- |
| `crates/serve/src/lib.rs:51-151` | HTML/module embedding, command handler registry |
| `crates/serve/src/lib.rs:153-556` | Cache/leases, ingress, reservation/navigation, listener maintenance/lifecycle |
| `crates/serve/src/lib.rs:607-1219` | Adapter state, attach/admit/settings/commands |
| `crates/serve/src/lib.rs:1223-1755` | Access/asset policy, request DTOs, routing |
| `crates/serve/src/lib.rs:1763-2510` | Cursor/stream state, snapshots/live reads/redaction/framing |
| `crates/serve/src/lib.rs:2512-3008` | Blocking watch/stream loop and operation handlers |
| `crates/serve/src/lib.rs:3012-8486` | Offline tests/fixtures and transport helpers |

Already separate: HTTP parsing/listening/responses, loopback capability/startup-file handling, private Unix ingress (`crates/serve/src/http.rs:24-40`; `crates/serve/src/local.rs:1-20`; `crates/serve/src/socket.rs:1-28`). Split by ownership, not arbitrary line targets.

### WASM exports

Six C-ABI exports, ABI3: `lh_abi_version`, `lh_new`, `lh_step`, `lh_dispose`, `lh_alloc`, `lh_dealloc` (`crates/wasm/src/lib.rs:12-19`, `crates/wasm/src/lib.rs:200-302`).

- `lh_new`: bounded JSON environment: meta/program labels/settings/size/transcript budget; sixteen generation-tagged slots prevent stale handle revival (`crates/wasm/src/lib.rs:67-137`, `crates/wasm/src/lib.rs:144-198`).
- `lh_step`: one typed `Msg` fold, JSON packet chunk output; zero-length input drains continuations before next message (`crates/wasm/src/lib.rs:45-64`, `crates/wasm/src/lib.rs:231-272`).
- Owned/range-checked scratch: 32 MiB aggregate, 128 allocations; foreign addresses are lookup keys, not dereferenced allocations (`crates/wasm/src/memory.rs:4-9`, `crates/wasm/src/memory.rs:27-82`). No Rust memory-unsafety defect established.
- Output chunks are 64 KiB, but packet is first materialized as `serde_json::Value`; chunking does **not** bound total memory independent of packet size (`crates/wasm/src/lib.rs:52-59`; `crates/wasm/src/stream.rs:5-23`).

### Every `web/*.mjs`

| File | Role / evidence |
| --- | --- |
| `app.mjs` | Start core/page, synchronous folds, RAF chrome, effects, lifecycle, accessibility shell (`web/app.mjs:17-179`, `web/app.mjs:277-335`) |
| `document.mjs` | Row grouping, markdown/tool DOM, source spans, incremental reconciliation, anchors/copy/save/link controls (`web/document.mjs:1-49`, `web/document.mjs:93-148`, `web/document.mjs:235-260`, `web/document.mjs:418-467`, `web/document.mjs:598-680`) |
| `composer.mjs` | UTF-16/UTF-8 offsets, diff/patch, native textarea undo/paste/IME, key vocabulary (`web/composer.mjs:6-60`, `web/composer.mjs:68-115`) |
| `transport.mjs` | Capability bootstrap/fetch, bounded SSE, receive/ACK, reconnect/backoff, POST adapters (`web/transport.mjs:7-84`, `web/transport.mjs:92-239`, `web/transport.mjs:242-328`) |
| `boot.mjs` | Root-to-session fragment handoff (`web/boot.mjs:1-30`) |
| `lh.mjs` | Instantiate WASM/check ABI3, marshal scratch/drain/dispose (`web/lh.mjs:1-84`) |
| `json.mjs` | Native lossless integer JSON: source-context/BigInt/rawJSON, bounded UTF-8 assembly (`web/json.mjs:1-47`) |
| `app.test.mjs` | Document/composer/theme/transport tests, initial grouping/markdown cases (`web/app.test.mjs:1-110`) |
| `page.test.mjs` | Fake-core integration: fold/RAF, displayed targets, ACK/IME, navigation/rewind, reads (`web/page.test.mjs:1-25`, `web/page.test.mjs:27-112`, `web/page.test.mjs:244-344`) |
| `lh.test.mjs` | Real prebuilt-WASM ABI/semantics, exact IDs, memory/slots/continuations (`web/lh.test.mjs:20-165`) |
| `dom.test.mjs` | Hand-written DOM fixture, **not browser coverage** (`web/dom.test.mjs:1-16`; imported at `web/page.test.mjs:9`) |

### Build, serve and test

No required JS bundler: `include_str!` embeds modules/CSS; build script embeds WASM from `LH_WASM` or optional `web/lh.wasm`. Native development may have no WASM; explicitly missing/empty artifacts fail (`crates/serve/src/lib.rs:99-118`; `crates/serve/build.rs:4-43`). Bundle hash includes modules/CSS/WASM and rewrites shell paths (`crates/serve/src/lib.rs:1276-1333`). `mk wasm` builds/copies optimized WASM; `mk build` embeds it in release binary (`Taskfile.lua:94-117`). Nix shares one WASM derivation with distribution (`flake.nix:11-33`, `flake.nix:44-54`).

Test layers:

1. Offline budgeted Rust serve/front/wasm targets (`Taskfile.lua:31-37`, `Taskfile.lua:55-68`). Serve cases cover stale targets/ACK, shared approvals/queue/cancel, reconnect, bounded/redacted snapshots, ingress/assets (`crates/serve/src/lib.rs:5633-5888`, `crates/serve/src/lib.rs:6217-6505`, `crates/serve/src/lib.rs:6683-6810`, `crates/serve/src/lib.rs:7564-7700`, `crates/serve/src/lib.rs:8022-8359`). These are source-observed cases, not results from this audit.
2. JS app/page gate needs no WASM; explicit `LH_WASM` adds ABI tests (`Taskfile.lua:69-76`). Fake DOM cannot establish browser layout/focus/IME/native undo/CSP behavior (`web/dom.test.mjs:1-16`).
3. Standalone real-WASM tests; Nix uses immutable shared artifact (`Taskfile.lua:98-103`; `flake.nix:143-150`).
4. Lint safety/style gate and portable-target compilation, neither equivalent to browser acceptance or linking browser module (`Taskfile.lua:77-103`).

### Runtime event → DOM

```text
runtime public authority projection
 → host Client seed/status/watch/read
 → serve session adapter + per-stream cursor/recipient
 → redacted AuthorityEvent SSE
 → fetch reader + bounded SSE parser
 → WASM lh_step(Msg::Authority) → front::View
 → Packet { doc, ui, commands }
 → Transcript.accept / prompt sync / host effects
 → RAF: Transcript.flush + chrome + Msg::Presented
```

Evidence: read bridge (`crates/serve/src/lib.rs:1677-1706`), framing/settings/delivery (`crates/serve/src/lib.rs:1994-2040`), bounded live reads (`crates/serve/src/lib.rs:2464-2507`), writes outside lock (`crates/serve/src/lib.rs:2586-2605`), fold-before-cursor (`web/transport.mjs:105-120`, `web/transport.mjs:201-218`), fold/paint/presentation (`web/app.mjs:33-54`). Reverse path: `Cmd → JS → HTTP → runtime → SSE`; completion vocabulary is typed (`web/app.mjs:63-115`; `crates/front/src/machine.rs:134-157`).

## 2. Contract with `front`

| Boundary | Shared contract | Browser adapter |
| --- | --- | --- |
| Environment | Meta/settings/transcript byte budget; configured keys/aliases (`crates/front/src/env.rs:9-25`, `crates/front/src/env.rs:48-66`) | Fetch `/ui`; one guest, fixed 80×24 and 1 MiB window (`web/app.mjs:129-135`) |
| Input/state | `View::step(Msg) → Packet`: edits/reconcile/keys/time/authority/transport/actions/completions (`crates/front/src/machine.rs:167-237`; `crates/front/src/view.rs:757`) | Native textarea/IME/byte offset adaptation, consult shared bindings (`web/composer.mjs:68-115`; `web/app.mjs:147-152`) |
| Effects | Scroll/pager/pick/send-now/latest/read/submit/answer/cancel/snippet/notify/command with identity/correlation (`crates/front/src/machine.rs:57-132`) | HTTP/platform delivery, Done/Failed. Snippet absent from switch (`web/app.mjs:63-115`) |
| Document | Schema/gen, changed suffix, retained window start, detached/older/newer, earlier marker, rows/live (`crates/front/src/projection.rs:193-206`) | Reconcile logical rows, not terminal grid (`web/document.mjs:115-148`) |
| Rows | Kind, runs/styles, links, spacing, origin/part, action/fold/joins/revision/live-source (`crates/front/src/projection.rs:60-120`) | Group into paragraphs/lists/fences/tables/calls/source spans (`web/document.mjs:10-49`, `web/document.mjs:598-680`) |
| Chrome | Banner/identity/session/elapsed/status/usage/prompt/conflict/queue/approval/pick/ACK/send/labels/bound keys/announcement (`crates/front/src/projection.rs:313-349`) | Native controls/ARIA from semantic actions (`web/app.mjs:304-333`) |
| Presentation/recovery | Presented/Unpresented and exact delivery generation (`crates/front/src/machine.rs:168-183`; `crates/front/src/projection.rs:313-318`) | Report painted state; ACK after draft applied outside IME/conflict (`web/app.mjs:33-60`, `web/app.mjs:166-178`) |
| Terminal frame | Grid/Frame/rows/spans/cursor/size exported too (`crates/front/src/lib.rs:29-35`) | Not used by web: web consumes packet.doc/ui (`web/app.mjs:40-47`) |

Already partly semantic. Extend with stable **item/tree/menu/navigation** identities/capabilities rather than screenshots or JS rediscovery of domain meaning. Keep DOM layout, pixel anchors, UTF-16 and safe areas outside portable Rust.

### Duplicated/split logic

| Concern | Current overlap | Simpler ownership |
| --- | --- | --- |
| Structure | Rust kinds/joins/spacing; JS families/groups/open blocks (`crates/front/src/projection.rs:60-120`; `web/document.mjs:10-49`, `web/document.mjs:188-225`) | Shared block/item boundaries; DOM owns elements/layout |
| Tree | Tool/status/fold/action shared, JS detects `├`/`└` text (`web/document.mjs:440-455`) | Explicit parent/depth/last-child/expanded |
| Markdown decoration | Headings/list items retain terminal markers (`web/document.mjs:421-436`, `web/document.mjs:575-584`) | Semantic content/source ranges separate from terminal decoration |
| Draft | Rust prompt + textarea + held/IME base (`web/composer.mjs:1-4`, `web/composer.mjs:81-114`) | Necessary adapter mirror; specify invariants, test native IME |
| Viewport | Shared seams plus follow/anchors/backfill (`crates/front/src/projection.rs:193-206`; `web/app.mjs:117-126`; `web/document.mjs:235-260`) | Shared source window/navigation; renderer pixel anchors |
| Commands | Cmd plus server table/special cases plus JS rewind/shell grammar (`crates/front/src/machine.rs:123-157`; `crates/serve/src/lib.rs:130-150`, `crates/serve/src/lib.rs:2807-2874`; `web/app.mjs:77-86`) | Typed effects/replies, explicit supported capabilities |
| Settings/choices | Shared keys/menus; host endpoint restricts choices (`crates/front/src/env.rs:48-66`; `crates/serve/src/lib.rs:1651-1668`, `crates/serve/src/lib.rs:2767-2797`) | Shared operation vocabulary, host supplies data not menu behavior |
| Colour | JS contrast/mixing of shared values (`web/app.mjs:207-275`) | Appropriate DOM accessibility/theme adaptation |
| Keys | Shared bindings plus Meta/IME/selection/line-edge filtering (`web/composer.mjs:70-98`; `web/app.mjs:147-150`) | Shared focus/action contexts; documented native editor exceptions |

## 3. Feature parity

Legend: **shared**, **partial**, **divergent**, **missing**. Terminal baseline is shared documentation, pending front-owner validation, not a TUI internals audit. The future unified tree/full-screen menus/phase model are requirements, not current parity.

| Feature | Terminal/shared baseline | Web assessment | Evidence |
| --- | --- | --- | --- |
| History | Retained transcript/paging | **Shared; divergent surface**: window/seam reads, DOM not cells | `crates/front/src/projection.rs:193-206`; `web/app.mjs:117-126`; `web/document.mjs:115-148` |
| Markdown | Shared kinds/runs | **Shared parsing**, native-ish headings/lists/quotes/fences/tables; terminal markers remain | `crates/front/src/projection.rs:85-108`; `web/document.mjs:360-409`, `web/document.mjs:421-436` |
| Tools/folding | Calls/open actions | **Shared + partial semantics**: click/status/copy/save, textual tree connectors | `crates/front/src/projection.rs:109-113`; `web/document.mjs:440-467` |
| Agents | Shared tool-call identity/jobs | **Partial**: call representation, no dedicated unified workspace | `crates/front/src/projection.rs:109-113`; `web/app.mjs:277-335` |
| Sessions/menu/switch | Session picker/child folding/busy stepping documented | **Partial/divergent**: shared picker, filtered choices, hard page navigation | `crates/core/src/command.rs:43-59`; `crates/serve/src/lib.rs:2767-2797`, `crates/serve/src/lib.rs:2807-2825`; `web/app.mjs:111-114` |
| Multiple sessions | Session navigation | **Partial**: one guest/base per page, different tabs possible, eight adapters | `web/app.mjs:27-29`, `web/app.mjs:129-135`; `web/transport.mjs:22-25`; `crates/serve/src/lib.rs:153-155` |
| Slash commands | Shared aliases/vocabulary | **Partial**: new/name/session/effort/shell/rewind/compact/cache/help; profile/archive/delete/quit unsupported; transcript local | `crates/serve/src/lib.rs:120-150`, `crates/serve/src/lib.rs:2807-2874`; `web/app.mjs:68-86` |
| Queue/send-now | Empty Enter interrupt/send | **Shared** receipt/queued state and identity-fenced send-now | `crates/core/src/command.rs:33`; `web/app.mjs:76-89`; `crates/serve/src/lib.rs:1639-1649` |
| Approvals/cancel | Shared authority/target | **Shared**, semantic actions/stale buttons, cross-view tests | `web/app.mjs:316-322`; `crates/serve/src/lib.rs:6645-6810` |
| Whole-conversation edit | VISUAL/EDITOR documented | **Missing web equivalent** in effect adapter | `crates/core/src/command.rs:36`; `web/app.mjs:63-115` |
| Rewind | Drop prompts/edit first | **Shared** private reply/no reload, newer typing/IME tests | `crates/serve/src/lib.rs:2838-2854`; `web/page.test.mjs:126-242` |
| Fork | No explicit fork in shared help | **Baseline unestablished; no explicit web UI**, not proven web-only regression | `crates/core/src/command.rs:53-67`; `web/app.mjs:277-335` |
| Compaction | Compact with optional prompt | **Shared command, partial display granularity**: generic rows/status, no dedicated inspector | `crates/core/src/command.rs:63`; `crates/serve/src/lib.rs:2868-2872`; `crates/front/src/projection.rs:85-120`, `crates/front/src/projection.rs:320-343` |
| Status/timers/usage/price | Shared tokens/turn state | **Shared model**, browser ticks, no JS price reconstruction in chrome | `crates/front/src/projection.rs:253-268`, `crates/front/src/projection.rs:329-343`; `web/app.mjs:49-50`, `web/app.mjs:315` |
| Attachments/images | Baseline not established here | **Missing dedicated upload/image/composer flow**; numeric artifact download exists | `crates/serve/src/lib.rs:1574-1743`, `crates/serve/src/lib.rs:3000-3008`; `web/app.mjs:136-140`, `web/app.mjs:277-335` |
| Mount snippets | `$` completion documented | **Missing host effect**, Cmd exists but unsupported JS fallback | `crates/core/src/command.rs:50`; `crates/front/src/machine.rs:110-117`; `web/app.mjs:63-115` |
| Keyboard | Configured common router | **Partial/divergent**: textarea bindings, only global Escape, Meta ignored/native exceptions | `web/app.mjs:147-164`; `web/composer.mjs:70-98` |
| Mouse/touch | Different native surfaces | **Appropriately divergent** semantic controls/source links/selection, not grid hits | `web/document.mjs:440-467`, `web/document.mjs:598-680`; `web/app.mjs:304-333` |
| Scroll/follow | Page/latest actions | **Partial native**: half-page pixels, source anchors, backfill/latest; no viewport virtualization | `web/app.mjs:90-96`, `web/app.mjs:117-126`; `web/document.mjs:188-260` |
| Errors | Shared failures | **Partial**: generic startup unavailable/AdapterFailed obscures recovery | `web/app.mjs:37`, `web/app.mjs:115`, `web/app.mjs:129-145` |
| Reconnect/recovery | Cursor/authority identities | **Substantial** parser/resume/backoff/recipient/ACK; no offline outbox | `web/transport.mjs:92-239`; `web/app.mjs:53-60`; `web/page.test.mjs:87-110` |
| Transcript pager | Retained transcript | **Shared data**, native dialog, not whole-log export | `crates/core/src/command.rs:65`; `web/app.mjs:68-69`, `web/app.mjs:294-303` |
| Notifications | Portable effect | **Partial**: hidden page + already-granted permission only | `web/app.mjs:98-100`; `web/page.test.mjs:253-264` |
| Mobile/accessibility | Not pixel parity | **Partial foundation** ARIA/skip/status/safe-area; no demonstrated actual-device acceptance | `web/app.mjs:279-333`; `web/lh.css:242`, `web/lh.css:367-391`; `web/dom.test.mjs:1-16` |

## 4. Ranked defects, robustness and security

Priorities describe product/safety impact, not remotely exploitable vulnerability claims. No offensive reproduction attempted. “Visible” means source-established; risks needing browser/device measurement are qualified.

| Priority | Finding / source | Consequence and simpler correction |
| --- | --- | --- |
| P1 | **Client waits lack deadlines**: fetch/POST body reads have no timeout; SSE has lifecycle abort but no read-stall watchdog (`web/transport.mjs:68-84`, `web/transport.mjs:163-239`, `web/transport.mjs:274-292`; `web/app.mjs:118-120`, `web/app.mjs:129-135`). Server's 30s socket bound is not a client/proxy/network bound (`crates/serve/src/http.rs:30-31`). | Stalled initialization/effect/reconnect may never resolve. Inject deadlines for finite requests, heartbeat timeout above ping interval, bounded cancellation scopes; never silently retry uncertain mutation. |
| P1 | **Host capabilities not represented explicitly**: shared help advertises editor/profile/archive/delete/snippets, web supports subset (`crates/core/src/command.rs:36`, `crates/core/src/command.rs:50-62`; `crates/serve/src/lib.rs:130-150`; `web/app.mjs:63-115`). | Same keymap can lead to dead operation. Project supported effects/alternatives explicitly and implement coherent web editor/session operations, not only hide gaps. |
| P1 | **Keyboard routing depends on textarea focus**, global listener accepts only Escape; Meta discarded (`web/app.mjs:162-165`; `web/composer.mjs:70-71`). Visible behavior. | Buttons/transcript focus loses most app shortcuts. Shared focus/key contexts with intentional native browser exceptions; real focus-navigation tests. |
| P2 | **No per-viewport DOM budget**: 1 MiB core window, all groups rendered; filters/flattens/scans retained rows/source nodes (`web/app.mjs:134`; `web/document.mjs:122-142`, `web/document.mjs:197-253`). | Byte bound ≠ element/frame-work bound. Dense tiny rows can be expensive. Measure then stable blocks + bounded visible-range DOM/overscan. |
| P2 | **WASM chunking still materializes/copies synchronously**: packet→Value→chunks→JS strings→parse; JS assembly cap proportional to WASM high-water memory (`crates/wasm/src/lib.rs:52-59`; `web/lh.mjs:35-68`; `web/json.mjs:26-45`). | Large permitted effect/document risks UI-thread stalls/peak memory. Measure, then direct serialization or smaller typed deltas with work budgets. |
| P2 | **Reconnect backoff resets before useful progress**; successful headers set wait=0, EOF retries minimum delay indefinitely (`web/transport.mjs:198-201`, `web/transport.mjs:235-238`). | Repeated short streams can loop at 500ms. Progress-aware backoff/jitter/long-outage state/manual reconnect. Persistent reconnect may be intentional, but retry count is not bounded. |
| P2 | **Module-global transport singleton** owns base/recipient/fetch (`web/transport.mjs:22-25`, `web/transport.mjs:62-63`, `web/transport.mjs:165-174`). | Fine for current single page, second embedded session supersedes first. Instance-owned connection/session transports; retain owner fencing. |
| P2 | **Opaque startup failure** collapses storage/auth/settings/WASM errors to generic unavailable (`web/app.mjs:129-135`), despite safe actionable transport messages (`web/transport.mjs:47-56`). | Render typed safe error and recovery action; never include credentials. |
| P2 | **JSON engine capabilities assumed**: source-context reviver + rawJSON used without probe (`web/json.mjs:3-17`). | Older installed WebView can fail only when wide ID arrives. Declare/probe engine minimum or use decimal-string IDs in greenfield wire. MDN marks rawJSON across latest browsers since March 2025, not all installed WebViews: <https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/JSON/rawJSON>. |
| P3 | **False copy success without Clipboard API**: optional-chained writeText then unconditional copied announcement (`web/app.mjs:145`). | Check method exists and await actual success; otherwise unavailable/failure. |
| P3 | **Late platform effects outlive disposal**: copy/save/link callbacks lack abort/after-await stopped-origin fence, unlike read/correlated effects (`web/app.mjs:101-114`, `web/app.mjs:136-145`). | Disposed page may download/open late response or feed stale feedback. Scope all platform callbacks to page/session cancellation and identity. |

Do not regress correctness already present: cursor advances only after successful fold; invalid stream becomes permanent refusal, not cursor skipping (`web/transport.mjs:116-120`, `web/transport.mjs:210-218`). Observed target and receipt/application ACK are not socket delivery acknowledgment (`crates/serve/src/lib.rs:1619-1649`, `crates/serve/src/lib.rs:2838-2854`, `crates/serve/src/lib.rs:2593-2595`). Never invent “exactly once” admission after uncertain POST.

### Bounds/backpressure

| Resource | Existing limit / qualification |
| --- | --- |
| Ingress | 8 KiB head, 32 headers, encoded body `6*PROMPT_LIMIT+4096`, 30s stall, 16 connections (`crates/serve/src/http.rs:24-34`) |
| Cache/recipients | Eight adapters; 16 recipients/adapter; 300s disconnected-recipient grace (`crates/serve/src/lib.rs:153-155`, `crates/serve/src/lib.rs:607`, `crates/serve/src/lib.rs:1596-1597`) |
| Notes/warnings | 64 notes/256 warnings; overflow does not promise complete warning replay (`crates/serve/src/lib.rs:55-57`, `crates/serve/src/lib.rs:650-657`) |
| SSE work | Live loop ~2 MiB fragment budget, writes outside view lock; 25s ping/3 reseeds (`crates/serve/src/lib.rs:2464-2507`, `crates/serve/src/lib.rs:2512-2515`, `crates/serve/src/lib.rs:2586-2605`) |
| Browser SSE | 16 MiB+4 KiB frame bound; lines/data charged to frame size, not separately to object count (`web/transport.mjs:15-16`, `web/transport.mjs:92-145`) |
| Browser model/paint | 1 MiB transcript, one RAF; events still fold synchronously when hidden; reads yield after 2 MiB (`web/app.mjs:33-51`, `web/app.mjs:101-110`, `web/app.mjs:134`). No explicit per-frame CPU budget. |
| Artifacts | Server ≤16 MiB; browser blob/object URL retained temporarily; callback has no concurrent-download quota (`crates/serve/src/lib.rs:53`, `crates/serve/src/lib.rs:3000-3008`; `web/app.mjs:137-140`) |

SSE uses the same 16 connection budget as actions, without a declared reserved control slot (`crates/serve/src/http.rs:32-34`). Test busy/refusal behavior and choose quotas before promising many users/tabs. Each SSE also gets a close-monitor thread (`crates/serve/src/lib.rs:2540-2553`): bounded small-scale design, not arbitrary fanout. Do not replace with async machinery without measured requirements.

Multi-client correctness has substantial source-observed tests: stale run/incarnation/seen, recipient-specific delivery/ACK, private rewind and cross-view approval resolution (`crates/serve/src/lib.rs:5633-5888`, `crates/serve/src/lib.rs:6683-6810`, `crates/serve/src/lib.rs:7082-7144`). Those are cases, not audit test results. No persistent offline admission outbox is implemented in browser adapters (`web/transport.mjs:242-292`; `web/app.mjs:76-89`).

### Served endpoint security

**Local mode is not unauthenticated `0.0.0.0`.** CLI rejects nonstandard loopback/port 80; server acquires both loopback families before minting random `lh-….localhost:port` origin and independent capability (`crates/lh/src/cli.rs:1324-1338`; `crates/serve/src/lib.rs:221-230`; `crates/serve/src/local.rs:15-40`, `crates/serve/src/local.rs:136-155`). No SO_REUSEPORT sharing (`crates/serve/src/local.rs:60-62`).

Startup URL secret lives in private local HTML; stderr announces path, not token/URL. Tab transfers fragment to sessionStorage and strips fragment before requests; local-mode fetch uses bearer headers, omits cookies, prevents redirects/referrer (`crates/serve/src/local.rs:170-197`; `crates/serve/src/lib.rs:238-240`; `web/transport.mjs:34-84`). Capability is per listener, not device-revocable login (`crates/serve/src/local.rs:205-207`). Same-user native programs and same-origin scripts remain trusted; not protection from a compromised user account.

Exact Host/Origin checks on all routes; POST requires Origin/JSON; duplicate-sensitive headers and Sec-Fetch-Site checks with navigation exceptions (`crates/serve/src/lib.rs:1334-1406`). Public shell/assets do not contain session facts (`crates/serve/src/lib.rs:1263-1274`, `crates/serve/src/lib.rs:1553-1569`). No permissive CORS in routing/response path (`crates/serve/src/lib.rs:1334-1394`; `crates/serve/src/http.rs:574-578`). Preserve guards; do not disable Origin to make Tauri work.

**Proxy mode delegates identity/TLS entirely to authenticated same-host reverse proxy.** Exact configured HTTPS origin and private Unix parent permissions, no independent end-user auth (`crates/serve/src/lib.rs:1247-1259`; `crates/serve/src/socket.rs:1-27`). Misconfigured unauthenticated proxy exposes authority operations: deployment invariant, not discovered bypass. Host/Origin must be forwarded unchanged (`crates/serve/src/lib.rs:507-515`).

DOM avoids HTML parsing and only permits HTTP(S) links (`web/document.mjs:1-4`, `web/document.mjs:51-58`). CSP: no inline scripts/workers/frames/external connections/form actions; same-origin resources and WASM eval; nosniff/DENY/no-referrer (`crates/serve/src/http.rs:532-537`, `crates/serve/src/http.rs:574-578`). Public-wire reasoning/provider-state redaction has explicit tests (`crates/serve/src/lib.rs:7660-7700`). Preserve source-bound links and refusal to expose native/private reads (`crates/serve/src/lib.rs:1679-1688`, `crates/serve/src/lib.rs:2892-2954`).

## 5. Target architecture options

Design judgments, assuming existing portable reducer survives:

| Option | Gain | Honest costs/limits | JS/WASM/tests |
| --- | --- | --- | --- |
| **A: same cell grid**, canvas/DOM terminal | Close visual parity; one wrapping/hit layout, useful regression reference | Terminal layout becomes web API; weak native selection/accessibility/touch/responsive content. Pixels do not supply IME/clipboard/file effects “for free.” | WASM + terminal adapter still needed; grid goldens plus real input/accessibility acceptance |
| **B: semantic view model**, native TUI/DOM | Behavior parity, stable actions, web/mobile affordances | Front API work for blocks/trees/menus/navigation/key contexts, not merely text rows. Two geometry renderers still need tests. | Keep WASM reducer; JS limited to DOM, textarea/IME, pixel scroll, fetch/lifecycle/platform services. Shared semantic corpus + surface tests. |
| **C: hybrid** semantic DOM + grid/reference view | Migration bridge and terminal oracle/specialist surface | Permanent dual product UI multiplies focus/selection/mobile/accessibility combinations; temptation to patch gaps with terminal widgets | Use grid as reference/test strategy, not default widget inside page |

**Recommend B with C's migration/test strategy, not two permanent product UIs.** Existing Doc is a stepping stone. Request from front owner:

1. Stable blocks/tree IDs independent of wrapping; source ranges/revisions; parent/children/expanded state, no text-inferred actions.
2. One searchable/foldable/loading/error menu model and focus/key-context reducer. Terminal full-screen vs DOM dialog/mobile sheet: same action identity, not pixels.
3. One phase/timer/usage model, injected time, no JS price/busy reconstruction.
4. One session/navigation model: per-session drafts/cursors/follow, busy/approval indicators; transport distinct from pane lifetime.
5. Typed capabilities/effects/replies for editor, session management, attachments and deliberate unavailable states.

Foundation exists in actions/source rows/chrome/effects (`crates/front/src/projection.rs:10-44`, `crates/front/src/projection.rs:60-75`, `crates/front/src/projection.rs:313-349`; `crates/front/src/machine.rs:57-157`). Coordinate API, not front internals.

### Simplicity, performance, mobile and offline

- **Less JS, not zero JS:** no second store/parser/menu/key registry. Native text/IME adapter is legitimate (`web/composer.mjs:81-114`); tree glyph parsing is not (`web/document.mjs:445-446`). Keep framework-free until measured total complexity favors a library.
- **Keep WASM now:** removing it means server-latency-dependent input or duplicate JS reducer. Measure startup, fold latency, peak memory and device support before reconsidering.
- **Long histories:** separate resident source-data budget from visible DOM/overscan budget. Preserve seams/source anchors/selection/folds; benchmark tiny rows, giant code and nested tools first. Current seam model is useful (`crates/front/src/projection.rs:193-206`).
- **Mobile:** same actions, narrow layout/sheets, touch-discoverable alternative to every key-only action. Actual WebView tests for keyboard/IME/orientation/safe area/selectable code/tables. CSS already has safe-area/mobile rules, not acceptance proof (`web/lh.css:242`, `web/lh.css:367-391`).
- **Offline:** keep draft, clearly stale read view; no automatic admission/approval replay. Bound cache by bytes/records and exclude secrets/private records. Reconnect via snapshot/incarnation/observed target. Durable outbox, if required, needs authority-owned deduplication contract.
- **Deterministic tests:** replay same authority/input/injected-time fixtures through Rust and real WASM; compare items/actions, not pixels. Browser tests use fake authority and virtual timers; add Chromium/WebKit/device smoke for native behavior. Keep providers inaccessible.

## 6. Tauri v2 feasibility

### Retrieved current documentation

| Topic | Established mechanism / official URL |
| --- | --- |
| Sidecar | bundle.externalBin, target-triple-suffixed binaries, scoped execute/spawn; Rust can supervise without exposing generic JS shell: <https://v2.tauri.app/develop/sidecar/> |
| Mobile | Android/iOS shell plugin only URL opening, not subprocess execution: <https://v2.tauri.app/plugin/shell/> |
| Frontend | Static/SPA/MPA supported, not native SSR; plain JS possible: <https://v2.tauri.app/start/frontend/>, <https://v2.tauri.app/develop/> |
| Native bridge | Narrow invoke commands: <https://v2.tauri.app/develop/calling-rust/> |
| Security | Capabilities by window/platform/permission; remote origins explicit: <https://v2.tauri.app/security/capabilities/> |
| Toolchains | Linux WebKitGTK/system libraries; Windows tooling/WebView; macOS Xcode; mobile SDK/NDK/JDK/Xcode prerequisites: <https://v2.tauri.app/start/prerequisites/> |
| Distribution | Bundles/platform signing are distinct work: <https://v2.tauri.app/distribute/> |
| Updater | Signed artifacts/public key, signatures cannot be disabled, production TLS by default: <https://v2.tauri.app/plugin/updater/> |
| Signing | macOS notarization: <https://v2.tauri.app/distribute/sign/macos/>; Windows: <https://v2.tauri.app/distribute/sign/windows/>; iOS provisioning/certificates: <https://v2.tauri.app/distribute/sign/ios/>; Android keystore/Gradle: <https://v2.tauri.app/distribute/sign/android/> |

### Desktop: sidecar versus linked library

**Prefer sidecar-managed listener first, retaining independent runtime authority.** Rust shell supervisor packages/launches lh, gets typed readiness, passes connection metadata securely. Document gets no generic shell. Sidecar packaging is provided; readiness/auth/ownership must be designed (<https://v2.tauri.app/develop/sidecar/>). Current CLI announces a private startup-file pathname and installs global signals, not an embeddable supervisor API (`crates/serve/src/lib.rs:500-515`). Add narrow readiness/control channel; no token-in-argv or stderr scraping.

Two deliberate loading choices:

- **Serve same-origin page in desktop WebView:** easiest reuse of auth/relative routing. Grant document no powerful Tauri capability. Secure handoff of private launch capability; verify fragment/storage and random localhost handling on actual WebView, unproved here.
- **Bundle static assets locally, connect API:** better offline shell/version control, but client assumes location-based relative same-origin API and CSP connect-src self; native custom origin rejected (`web/transport.mjs:22-31`, `web/transport.mjs:68-84`; `crates/serve/src/http.rs:535-537`; `crates/serve/src/lib.rs:1365-1380`). Requires explicit transport/auth/CORS design or narrow native bridge, not unrestricted fetch proxy or disabled Origin.

**Linked-library alternative:** fewer listener process steps, potentially narrow in-process IPC, but more lifecycle work. Serve run owns signals/stderr/blocking listener; cancellable internal entry points are private (`crates/serve/src/lib.rs:500-555`). Runtime library Host destruction interrupts/drains work (`crates/runtime/src/lib.rs:186-195`): embedding it changes persistence semantics. Do not accidentally tie accepted work to window lifetime.

**Lifecycle proposal:** window owns presentation; app may own listener; runtime owns accepted jobs/log writer. Last-window close detaches, not cancels. Explicit stop-work/runtime is separate/confirmed. Reattach after crash by authority identity; never kill preexisting discovered daemon. Agree idle expiry/update restart with runtime owner. Existing serve shutdown already separates transport/execution (`crates/serve/src/lib.rs:483-498`).

**Platform qualification:** Tauri Windows support ≠ local lh Windows portability. Serve uses Unix streams/FD/filesystem APIs (`crates/serve/src/http.rs:36-40`; `crates/serve/src/local.rs:8-11`; `crates/serve/src/socket.rs:9`). Start macOS, then Linux. Windows remote-only is smaller than porting host/runtime.

**Updates/signing:** shell/sidecar/assets versioned together; no forced runtime replacement while work/other clients active. Pin/refuse incompatible protocol. Keep updater/platform private keys outside repo/Nix store outputs. Greenfield no converters does not mean ignoring running daemon. Desktop updater signatures, platform code signing and mobile store distribution are distinct release concerns (<https://v2.tauri.app/plugin/updater/>, <https://v2.tauri.app/distribute/>).

### Mobile: remote client, not local harness

Android/iOS shell plugin excludes process spawning (<https://v2.tauri.app/plugin/shell/>). Tauri can execute Rust on mobile; this does not establish feasibility of this Unix/process/tool harness there. **Recommended scope: remote viewing/control plus local draft.**

Proposed requirements:

1. User registers authenticated HTTPS endpoint. QR/deep link holds short-lived one-use pairing secret, not permanent server-wide capability. Device credential revocable/rotatable; platform-protected storage; explicit browser session policy.
2. LAN reachability is not changing bind: current CLI rejects nonloopback (`crates/lh/src/cli.rs:1324-1338`). Start private Unix backend behind authenticated TLS proxy (`crates/serve/src/socket.rs:1-27`).
3. Tailscale is a candidate network/reachability layer, not proposed substitute for app auth/Origin/TLS. Exact recipe remains **unverified** here (retrieval redirect noted). No unauthenticated public listener.
4. Browser can keep page/API same-origin at proxy. Packaged mobile assets require deliberate remote transport/credential contract; current proxy-cookie mode is not already a mobile pairing protocol (`web/transport.mjs:30-33`, `web/transport.mjs:68-84`).
5. Treat suspend/reactivation/network transitions as loss/reseed, not guaranteed continuous JS execution. Actual-device activation/resume tests. Tauri has distinct device development/network-permission requirements (<https://v2.tauri.app/develop/>).

### Conditions for one codebase

- Inject transport/navigation/clipboard/download/notification/credential/lifecycle services; no Tauri calls inside shared rendering/reducer.
- Connection origin/session independent of window.location; typed navigation, not assumed `/s/ID` reloads.
- Capability-minimal shell; remote content gets no local tools/filesystem, narrow app-owned commands only (<https://v2.tauri.app/security/capabilities/>).
- Declared/probed WebView capability floor for WASM/lossless JSON/dialog/clipboard; native mobile text editing.
- Reproducible assets paired with WASM/schema, typed version negotiation, bounded offline cache, no credentials in cached assets.

### Nix / Taskfile integration

Flake targets Darwin/Linux, provisions Rust/Cargo/Node/lld/binaryen, shares WASM artifact; no desktop/mobile SDK packaging in shown environment (`flake.nix:8-33`, `flake.nix:87-96`). Reuse existing WASM/build boundary (`Taskfile.lua:14`, `Taskfile.lua:94-117`).

Proposed after feasibility spike:

- `desktop-dev`/`desktop-build` consume same optimized WASM and deterministic static directory/index. HTML currently embedded in Rust, not standalone web/index.html (`crates/serve/src/lib.rs:60-93`): one page-generation source, not duplicated shells.
- Pin Tauri CLI/crates/plugins with workspace lock policy. Add optional desktop devshell and conditional Linux dependencies. Keep normal harness gate independent of GUI/mobile SDK install (<https://v2.tauri.app/start/prerequisites/>).
- Xcode/provisioning, Android SDK/NDK/JDK/Gradle explicit opt-in builds, not claims existing Nix binary derivation creates signed mobile apps. Signing release secrets/jobs separate from offline tests (<https://v2.tauri.app/distribute/sign/ios/>, <https://v2.tauri.app/distribute/sign/android/>).
- Same immutable WASM for browser/binary/shell; packaging checks asset versions/presence, capability manifest, target-suffixed sidecar, no secret leakage.

### Smallest real first step / alternatives

After web contract fixture, **macOS-only Tauri v2 attach spike**: same web assets in WebView at existing authenticated same-origin serve. No local tool/FS/shell document permissions. Test textarea/IME, source selection/copy, SSE reconnect, exact approvals, attach/detach without losing fake-provider accepted job. No updater/mobile runtime/framework first. Next: typed sidecar readiness/lifecycle and signing. A developer shell is not yet distribution.

**PWA-first:** cheapest packaging, validates mobile web before native; manifest/service-worker/offline work still required and current CSP forbids workers (`crates/serve/src/http.rs:535-537`; <https://developer.mozilla.org/en-US/docs/Web/Progressive_web_apps>). **wry directly:** less framework, but repo owns lifecycle/IPC/security/packaging; choose only with measured net complexity benefit (<https://docs.rs/wry/latest/wry/>). Tauri earns its place for managed local runtime/native distribution/services, not putting an unchanged poor page in a window.

## 7. Structural problems ranked by payoff

| Rank | Problem / evidence | Simpler design | Cost/caution |
| --- | --- | --- | --- |
| 1 | Semantic parity leaks into text/unsupported effects (`web/document.mjs:440-446`; `web/app.mjs:63-115`; `crates/serve/src/lib.rs:130-150`) | Shared items/trees/menus/key-context/capability API, thin renderers | Front/coordinator agreement; no second browser Core |
| 2 | Navigation/location/singleton transport coupled (`web/transport.mjs:22-31`; `web/app.mjs:111-114`) | App connection/session model, instance transports/per-session drafts/windows | Preserve identity fencing |
| 3 | Adapter/auth/routes/projection/fixtures in one file (`crates/serve/src/lib.rs:153-1755`, `crates/serve/src/lib.rs:1763-3012`) | Ingress/access, assets, adapters, public projection/stream, typed handlers; nearby tests/shared fixtures | Preserve auth-before-lookup and writer ownership; no abstraction per route |
| 4 | Command interpretation across reducer/JS/server (`crates/front/src/machine.rs:123-157`; `web/app.mjs:77-86`; `crates/serve/src/lib.rs:2807-2874`) | Typed effects/replies/capabilities, shared registry | Backend authorization independent of UI |
| 5 | Chunked encoding not bounded packet CPU/copies (`crates/wasm/src/lib.rs:52-59`; `web/lh.mjs:35-68`) | Measure/direct serializer or bounded block deltas, retain small ABI/handle discipline | No speculative binary protocol/custom JSON engine |
| 6 | Byte window not DOM-work bound (`web/document.mjs:122-142`, `web/document.mjs:197-253`) | Source window + measured DOM virtualization/stable blocks | Selection/screen reader/anchor integrity |
| 7 | Bootstrap/assets/auth coupled to generated HTML (`crates/serve/src/lib.rs:60-118`, `crates/serve/src/lib.rs:1276-1333`; `web/app.mjs:129-135`) | Shared static entry + safe bootstrap DTO/injected connection | Do not weaken Origin for packaging |
| 8 | Fake DOM masks native failures (`web/dom.test.mjs:1-16`) | Small browser/device acceptance over deterministic fake runtime | Keep fast unit gate/no providers |

## 8. Proposed sequence and coordinator questions

### Small verifiable steps

1. **Agree parity/capabilities with front/runtime owners.** Validate terminal baseline/editor/fork/attachments and unified tree/menu/phase/navigation. Acceptance: every documented action maps to capability + operation or deliberate unavailable state; DTO/action fixtures before implementation.
2. **Freeze correctness fixtures.** Wide IDs, stale targets, multi-tab approvals, returned-input ACK/IME, rewind while typing, eviction/reseed/redaction, dense history. Native + real-WASM replay before restructuring. Existing anchors: `web/lh.test.mjs:41-160`; `crates/serve/src/lib.rs:5633-5888`, `crates/serve/src/lib.rs:7564-7700`.
3. **Bound browser I/O/lifecycle.** Instance transports, injected timeouts/abort, progress-aware reconnect, safe actionable startup errors, clipboard fix. Acceptance: virtual-time tests for every deadline/dispose path, no mutation replay.
4. **Real-browser acceptance harness.** Static assets + fake authority; focus/keys/selection/IME, scroll geometry, dialogs/downloads/CSP. Acceptance: offline browser-engine and macOS WebView smoke with no provider credentials.
5. **Semantic API vertical slice with front owner.** One session chooser/tool tree across both surfaces before generalizing. Acceptance: same fixture→same actions/selection/folding; geometry alone differs.
6. **Native web power-user shell.** Contextual global shortcuts, discoverable menu, coherent session switching preserving drafts/follow; agreed editor/management capabilities. Acceptance: complete workflow by keyboard and touch without hidden necessary commands.
7. **Measure/limit dense history.** Peak memory/elements/fold/paint/key-to-frame/attach/backfill on desktop/mobile. Add only necessary virtualization. Acceptance: fixed worst-case budgets, selection/source anchors survive.
8. **Tauri macOS attach then sidecar.** Shared client, lifecycle/security/IME before packaging. Acceptance: close doesn't cancel accepted work, restart reattaches, remote content no local tool permission, secret-safe typed readiness.
9. **Remote/mobile.** First browser/private proxy, then pairing/mobile shell. Acceptance: revocation/expired pairing/TLS/LAN failure/suspend/incarnation change/offline draft paths covered.
10. **Distribution after daily-use parity.** Reproducible bundles, signed updater, platform signing/notarization; upgrade with active daemon/other clients. Release SDK/signing outside fast offline gate.

### Coordinator decisions

1. Single-user multi-device or distinct remote users/tenants? Proxy backend assumes same-user trusted native programs/proxy auth (`crates/serve/src/socket.rs:1-3`). Do not silently expand trust model.
2. Extend row model or stabilize blocks/trees/menus/navigation? Who owns cross-surface focus/key contexts and platform modifier policy?
3. Session draft/scroll persistence across switches/restarts? One fast switcher or simultaneous panes?
4. Exact editor/rewind/fork scope: is fork non-destructive branching? Attachments mean uploads, conversation assets, mounts, images, or all?
5. Are profile/archive/delete remotely disallowed by policy or unfinished? Which observed-target confirmation for multi-view destructive operations?
6. Runtime/listener quit/close/idle/update policy with independently attached TUI clients?
7. macOS first? Windows remote-only until host portability funded?
8. TLS/auth proxy versus device auth; LAN/Tailscale/public Internet? Ownership of pairing/revocation/storage/deployment support?
9. Minimum Safari/iOS/Android WebView and accessibility target? Keep engine-native wide JSON or decimal-string wire IDs?
10. Tier-1 measured latency/memory/history/client/session budgets? Eight adapters/16 connections are implementation limits, not product SLA (`crates/serve/src/lib.rs:153-155`; `crates/serve/src/http.rs:32-34`).

## Handoff / change and checks

- Worktree: `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`.
- Branch: `wt/overhaul-AGt0lS` (coordinator-supplied shared overhaul worktree).
- Change: only add `docs/overhaul/web.md`; no code changes/commit.
- Research/source review/official documentation retrieval, no builds/providers. Attempted JS verdict inconclusive as explained above; no suite pass asserted. Browser/device/Tauri builds remain proposed, not completed validation.

Report integrity check: all eight requested sections present; every repository reference path and line range validated against this checkout (zero invalid ranges). This checks citation structure, not semantic correctness or application behavior.

## Implementation journal — W1

Implementation sources: instance/auth/request scopes (`web/transport.mjs:57-261`), reconnect (`web/transport.mjs:263-375`), bounded bodies/frames (`web/transport.mjs:412-495`), page lifecycle and downloads (`web/app.mjs:146-256`), virtual clock (`web/clock.test.mjs:1-28`). The earlier audit sections describe the baseline revision, not the post-W1 implementation.

Decision: preserve the existing loopback capability / exact Origin policy and private authenticated-proxy mode. No new listener, login scheme, CORS exemption, or change to authority ownership. The mobile pairing design remains a later slice.

Transport is now an instance returned by `session`, not an armed module singleton. A page owns cancellation, one replaceable stream, credentials and recipient. Finite requests (including assets and response bodies) have a 30s injected deadline; streams require a complete valid frame/heartbeat within 60s (server ping: 25s). Requests, readers, sleeps, startup, ticks, yielded reads and downloads are cancelled/released on their owning lifecycle boundary. Cancellation is not runtime cancellation.

Reconnect uses injected monotonic time and jitter: 500ms exponential ceiling to 10s, equal jitter (half to full ceiling), reset only on an advancing successfully folded cursor, not headers/EOF/heartbeat. An outage has a five-minute elapsed budget, including requests. 408/425/429/5xx and stale recipient cursors retry; permanent refusals stop. Retry-After is honoured only inside the remaining elapsed budget; a longer wait stops rather than retrying too early. Mutations never replay, and a lost/timed-out reply remains uncertain.

Bounds: eight concurrent requests per instance; outgoing bodies match HTTP's 1,576,960-byte limit; finite responses/SSE frames cap at 16 MiB + 4 KiB. Response slabs and frame byte storage no longer accumulate one string/object per arbitrary network chunk; SSE also caps lines at 1,024 (the server emits single-data-line frames). Eight live download object URLs, each released after 30s or on disposal. Tests cover exact boundaries and one beyond using virtual time/byte streams. The existing HTTP deadline boundary test now uses the test clock; binding/auth/Origin behavior stays covered by existing serve tests.

Startup shows safe, actionable authorization/storage/build/timeout recovery text. JavaScript owns these pre-core adapter failures; it does not invent runtime phases or semantic rendering. Semantic DOM/menu work remains deferred to the front contract.

## Implementation journal — W2

Extracted only the embedded page/asset responsibility, because it removes actual duplication: one manifest now drives byte storage, MIME types, lookup, bundle identity and HTTP fixture enumeration (`crates/serve/src/assets.rs:10-115`). Bundle identity hashes names, MIME types and per-file digests, avoiding the former temporary concatenation of the complete WASM plus JavaScript/CSS. Build-addressed URLs intentionally change; no compatibility route is kept.

Deleted the separate JavaScript/CSS constants, duplicated hash input list, MIME dispatch match, copied HTTP-test asset list, `wasm_asset`/`asset_bytes` wrappers and superseded storage-owner test. Deleted unused `lh-unavailable` HTML metadata and its `front::Labels` replacement, made dead by W1's pre-core startup diagnostics. Added manifest uniqueness/dependency/exact-path/storage-identity tests (`crates/serve/src/assets.rs:150-181`); retained full HTTP asset/security/ETag/optional-WASM assertions in `lib.rs`.

`lib.rs` is 8,331 lines after this slice, not artificially reduced to a target. The remaining runtime adapter/projection/watch code is coupled to active front/runtime work; moving it or thousands of fixtures into new files without deleting a second mechanism would be cosmetic. No such shuffling was done. No other owner's implementation files were edited.

### W1 + W2 handoff checks

Rebased onto integration `e2ce3fa` before the required `nix develop -c mk check`. The gate **did not pass**: `lh` binary integration tests exceeded their fixed 13s window (13,017ms), and the runner stopped. No failed test assertion was reported before timeout. The gate completed TUI (184 passed, 3 ignored), serve (115 passed), runtime (238 passed), and CLI unit tests (14 passed). Later targets and lint/clippy/fmt/client gate steps were not reached; no claim of their gate success is made.

Before that gate, targeted JS virtual-time/byte-budget/page-lifecycle checks, the HTTP deadline boundary test, the two asset-manifest tests and the full HTTP asset/ETag/policy case passed. A fixture typo (`clock` referenced before definition) found by the JS run was corrected and only its three failed read tests rerun successfully. Web lint was checked separately before W2. No repeated full run, timing-window increase, or edits to another owner's tests were attempted. Coordinator must resolve the binary gate budget before a green integration verdict; W3/W4 have not started.

## Implementation journal — W3

Added `mk test-browser`, separate from `mk check`. Provision once with `nix develop .#browser`; the task then selects that shell with `--offline`. The browser component is pinned by the existing Nixpkgs input: `playwright-driver.components.chromium-headless-shell`. Node's built-in streams/CDP pipe are the driver; no npm dependencies, Playwright runner, browser bundle or automation server. On aarch64-darwin the component's complete closure is **213,064,288 bytes (203.2 MiB)**, with **89.8 MiB** cache download; Node is already in the default shell. Nixpkgs provides this component on aarch64-darwin and both Linux architectures, not x86_64-darwin; no unsupported shell is advertised there. The fixture needs no provider or credentials. Browser network background services are disabled, nonloopback traffic goes to a closed loopback proxy, and page CSP admits only the fixture origin.

The harness serves the real app/composer/transcript/transport/CSS against a finite fake HTTP authority. An injected recording core echoes native edits; it deliberately does **not** duplicate front semantics or claim real-WASM parity (the existing ABI tests own that). A real Chromium engine drives focus, physical Escape, text insertion, CDP IME-shaped preedit/commit, UTF-8 reconciliation, textarea selection/native Ctrl+C routing, DOM source selection and actual scroll geometry. A cut SSE resumes from the folded cursor only after 500ms of injected time, preserves the draft and reading position, then disposes the core and all transport timers. It awaits protocol replies/events/RAF, never sleeps to guess readiness. CDP pending calls (16), messages (1 MiB), diagnostics (8 KiB), fixture events/requests/connections and a 45s safety deadline are bounded. Boundary/one-over tests cover the CDP framing and admission limits, and process exit rejects all pending calls.

The real engine exposed a production defect missed by fake-fetch tests: calling native browser fetch as `this.fetch(...)` supplies a non-Window receiver and fails before any request. Transport now calls the injected function lexically. This is a browser-adapter correction, not a semantic DOM change. The failed startup initially caused a readiness timeout; the harness now waits on explicit module completion and asserts startup success, so that failure is immediate and actionable. A fixture root missing the actual `#lh` flex style and an expected-object missing an explicit `undefined` property were corrected, not worked around in production.

Final W3 task: two CDP unit tests passed; browser acceptance passed, **1,089ms** including offline shell selection. Kept separate despite that warm measurement: its additional optional 203 MiB engine closure and platform qualification are not prerequisites of the fast Rust/JS gate. No Safari/iOS/real IME OS-service qualification is claimed by CDP IME-shaped input.

## Implementation journal — W4: macOS attach qualification

`nix develop -c mk desktop-attach` builds an **unsigned macOS .app**, without a GUI session, using only the existing pinned Nixpkgs input. Run its `Contents/MacOS/lh-attach PRIVATE-STARTUP-FILE` executable from a terminal. The argument is the private **path**, never a URL/token; the shell reads the existing bounded HTML entry, not a second readiness protocol. It opens the running server's same-origin page and therefore consumes that server's exact static/WASM bundle. It has no embedded alternative client, sidecar, invocation handlers, plugins or document capabilities. Navigation is confined to the initial exact origin and new windows are denied. Failures printed by the shell never include framework errors or the credential-bearing URL. This is a qualification spike, not a signed distributable or a replacement startup browser.

Decision: reuse Nixpkgs' Tauri source/lockfile/vendor derivation and replace its `helloworld` example entry/config, instead of maintaining a parallel framework lockfile, npm build or CLI installation for this spike. The pinned CLI source release is 2.12.4, containing Tauri **2.12.5**; this is explicit, not an unpinned Cargo dependency. The only manifest addition is already-locked libc for nonblocking/no-follow private-file opens. Source provisioning downloaded 13.7 MiB; the complete vendor archive downloaded 144.2 MiB (1.2 GiB unpacked). The finished app's Nix closure is **50,086,024 bytes**, excluding macOS system frameworks. Framework compilation and these downloads stay outside the fast shell/gate. A future maintained desktop package should own its small application manifest/lock once the attach transport is qualified; this source-example reuse is intentionally just groundwork.

Build and offline sandbox tests **passed on aarch64-darwin**. The private-file test covers valid input, exact 16 KiB and one-over, bad scheme/host/path/query/credential shape, nonprivate permissions, symlink refusal and nonblocking FIFO refusal. Initial compilation found Tauri's implicit `icons/icon.png` requirement; selecting the existing pinned upstream icon corrected the config. No SDK/Xcode GUI dependency blocked the Nix build. The result is at `/nix/store/lpg9j0l4c34bd1pmkvsd5xif0s3ycqrc-lh-attach-0.0.0/Applications/lh attach.app`.

**Qualification is still open, not silently bypassed.** The existing private startup page explicitly qualifies only Chrome/Brave for arbitrary random `lh-<160-bit>.localhost` resolution and excludes Safari/iOS. A compiled WKWebView shell does not establish that resolver guarantee or the native JSON feature floor on an installed macOS. This spike preserves the random origin/capability and exact Host/Origin checks; it does not substitute `127.0.0.1`, add CORS, ignore certificate errors or claim a successful live WebView attachment. Before promoting it, exercise actual WKWebView startup/storage/lossless JSON/SSE/IME on the supported macOS floor. If random localhost cannot be qualified, coordinator must choose a separately authenticated private HTTPS proxy origin or fund a narrow native transport design. The real Chromium acceptance harness is not evidence for WKWebView. OS-service IME, signing, mobile builds and sidecar supervision remain out of this slice.

### Runtime lifecycle decision

Closing a browser tab or attach window releases only that client's transport/readers/timers. It **does not cancel accepted work, send a runtime cancel, stop the listener, or kill a runtime child**. This shell starts no runtime, so there is no process-parent lifetime to confuse with execution ownership. Cancellation remains an explicit observed-target action. A lost admission reply remains uncertain; reopening must observe authority, never replay the mutation.

Restart the shell with the current private startup file: authorize a fresh page, obtain a recipient and reconstruct from the running runtime's snapshot/stream. No saved process id or invented phase is recovery state. A listener restart means a new origin/capability and a fresh startup file, not reuse of an old credential. Accepted work belongs to the runtime even when all clients detach; daemon shutdown/update policy belongs to its owner and is not inferred from window count. Per-session draft/reading-position persistence across client restarts is a separate front/storage contract, not supplied by this spike.

### Pairing/auth design — private remote clients (not implemented)

- Scope: one user, multiple devices on private LAN/Tailscale; **no tenants and no public Internet listener**. Keep `lh serve`'s private Unix backend behind an explicit authenticated HTTPS gateway. Do not turn its local capability listener into `0.0.0.0`, forward the startup bearer to devices, or weaken exact Host/Origin/fetch-metadata/CSRF checks. The gateway's trusted native identity and allowed authority origin are configured explicitly.
- Pair only after local approval on an already trusted device. Mint a cryptographically random 256-bit, single-use pairing nonce, five-minute expiry, at most eight outstanding; QR handoff uses a fragment, stripped before requests, never a long-lived credential in a query/log. At most 32 failed claims in a five-minute global admission window; revoke/consume atomically. Validate against injected owner time and test expiry, double-claim, admission bounds and approval denial before shipping.
- Enrol at most 16 named devices. The gateway owns durable device ids, credential hashes and revocation; native refresh credentials belong in the OS keychain, not JS storage, argv, environment or Nix outputs. Browser authentication uses Secure/HttpOnly/SameSite=Strict cookies on the exact gateway origin. Short-lived access (15 minutes), bounded refresh and explicit expiry/re-pair UX; no generic bearer exposed to remote scripts or native tool permissions. This authorizes this one user's control plane, not another user's namespace.
- Require validated TLS on a stable private hostname, with a trusted certificate (including a properly configured private/Tailscale origin). Never accept arbitrary certificates or use cleartext LAN fallback. Enforce exact Origin on mutations and same-origin fetch; no wildcard CORS. Pairing records and diagnostics contain only bounded device ids/labels, never nonce/credential material. Remote documents receive no Tauri local capabilities.
- Revocation cuts the device's live streams and rejects future refresh/admission immediately. It does not secretly cancel already accepted runtime work. Resume/network loss obtains fresh authority with bounded backoff, fences incarnation/observed targets and retains unresolved mutation uncertainty. Device removal, expiry, gateway restart, stream revocation and suspend/reseed need offline gateway/client fixtures before remote control is enabled. This section is a design boundary, not an implemented pairing endpoint or a deployment claim.

### W3 + W4 final handoff checks

Rebased onto integration `da66667` (owner-produced runtime Status). The scaled gate `LH_BUDGET_SCALE=4 nix develop -c mk check` **passed, exit 0**: format, clippy, all default Rust targets (five pre-existing ignored tests), 73 JS tests, portable WASM check and web lint. No provider or ignored slow test was invoked. After final platform-path inspection corrected the ARM Linux archive directory, the path was checked by Nix evaluation and the scaled gate passed on that final flake input as well. The earlier scaled-gate ephemeral-port assertion was a separate real test race: a dropped port can immediately belong to another parallel test. Removed only that post-drop network probe, retaining held-port exclusion/private-file checks; resolved the same hunk on rebase, not by changing listener behavior.

Final browser task passed: three CDP resource/cleanup unit tests and real-engine acceptance, 1,013ms including offline shell selection. A final cleanup audit added the failed-spawn case: shutdown must settle on the process `error` event even if no `exit` follows; that case passed narrowly, then the complete separate browser task passed. This touched only the non-gated browser driver/tests; gated implementation stayed unchanged. The Nix macOS app build and its private-entry test passed as recorded above; live WKWebView qualification remains explicitly open. No restricted front/TUI/core/host/runtime/engine implementation files were edited. Shared ownership edits are limited to `flake.nix` and `Taskfile.lua` build/task wiring.

## K4t / W5a — a connection on the new spine

`daemon::connection::Connection` owns the Hello identity, one replaceable roster watch and up to 64 replaceable session subscriptions. It creates no thread and does no byte I/O. Every action goes through `Sender<Post>` by session id. Leave/replacement/drop and a single refused Down invalidate old sinks; another client's `Refused` is filtered before delivery. Wrong-version/invalid/reserved-client Hello receives the owner's VERSION, then closes. Read replies own `Arc<Record>` and preserve their request tags; pages are limited to four records so the local framing has a calculable bound.

Foundation change required: `Post::Create.reply` is now `Sink<Result<String>>`, just as `Mail::Read.reply` already is. A channel-only reply cannot reach a passive connection without either blocking `take`, a helper thread, or polling that never fires when no further Up arrives. This minimal field/match change lets the registry answer through a callback; existing channel callers use `.into()`. No registry/session algorithm was restructured. Shared Played/Echo/Threads fixtures were moved from `tests/registry.rs` into `tests/common/mod.rs`. Seven connection tests (including a real-actor Mirror) and nine registry tests passed; missing fixture imports found by compilation were fixed before the connection tests ran.

Gaps deliberately not changed in the foundation: `Input::Compact` has client/key/focus but no origin field, so it cannot carry `InputOrigin::View` separately; the existing machine defines its origin semantics. Registry/actor mailboxes remain the foundation's unbounded `Sender`s: bounding a transport writer does not bound admitted owner work. Protocol v1 does not advertise page/subscription limits; clients of this transport must use pages of at most four until the protocol owner chooses a negotiated limit. No protocol JSON/schema/version was changed.

## K4t / W5b — local Up/Down bytes

`daemon::socket::{Server, Peer, Client}` is the local transport. `Server::accept` is driven by its listener owner and starts one reader and one writer per accepted peer, never per subscription. Keep/reap the returned Peer guards: they hold the admission permits until dropped, so at most 16 peers/32 transport threads exist. Dropping a peer shuts down its socket, wakes both an idle read and an idle queue receiver, then joins both threads. The synchronous Client owns no thread and makes no automatic retry/admission replay. Its caller supplies the connect/read/write safety wait; the server writer has a five-second OS inactivity timeout. Idle server reads are lifetime-bound by the Peer guard and socket shutdown, not by periodic polling or a clock that invents protocol heartbeats. Integrating the accept loop and reaping guards into the daemon entrypoint belongs to the runtime/CLI owner, not this slice.

The private directory is 0700, the socket 0600; host's `PrivateSocket` supplies the persistent lock, stale-only replacement, identity-safe unlink and same-user peer checks. Bind first rejects an unsafe final directory, then canonicalizes its path before `safe_ancestors`: macOS `/var` is an alias, not an unsafe-ancestor exemption. This fixed all four initial socket test failures without weakening host's checks. A live socket is never replaced. No host leaf was rewritten or edited.

The wire is exactly one JSON Up/Down per newline, with no extra JSON-string encoding. Incoming Up is limited to `log::RECORD_LIMIT` JSON bytes (16 MiB); Down is limited to **67,174,400 JSON bytes (64 MiB + 64 KiB)**, excluding its delimiter. A page admits at most four records; each serializes exactly as in its at-most-16-MiB log line, and the remaining 64 KiB more than covers session id/tag/from/envelope punctuation. A test actually encodes four maximum log records as a page. Encoding is bounded *during* serialization, not checked after an unbounded temporary; decoding checks each buffered chunk before appending. Empty/bad JSON, incomplete final lines and oversize lines close a peer. An oversize non-page Down (e.g. a very large Head/roster) also closes rather than truncating authority; snapshot/roster batching is a protocol-owner gap.

The outgoing backlog is bounded by bytes, not message count. A sink encodes Down with the line limit before offering its bytes to an unbounded channel; an atomic counter includes queued lines and the line being written. An empty backlog accepts one maximum line (including its newline); otherwise the total must fit LINE_LIMIT. Overflow, encoding failure or a disconnected writer immediately shuts down the peer. Only the socket thread writes, subtracting each line after delivery; registry/actor threads never wait for a client. Close markers cost no bytes and follow accepted lines. Accepted backlog plus encoding scratch stays below twice LINE_LIMIT apart from delimiters and allocator/channel overhead. A daemon-wide owner-mailbox/read-memory budget remains needed in the foundation before admitting hostile/high-volume clients; the local same-user socket is not a multi-user boundary.

Checks so far: five socket integration cases cover a real-actor Mirror disconnect, a turn completed while absent, reconnect/backfill and exact equality of all received records to the owner's log/history ids/glance; wrong-version Hello before EOF; malformed JSON; permissions/live/stale paths; idle shutdown/join; and 16+1 admission/release. Six codec/backlog unit tests cover exact/one-over frame/encode limits, all four maximum records, byte overflow shutdown, a maximum line on an empty backlog, a 10,000-message burst delivered in order with the byte counter returning to zero, and admission release. Node is deliberately not Serializable in the foundation; the reconnect test compares the actual read-back records and stable node ids, not a new history wire format. Targeted tests passed. Strict all-target clippy for lh-daemon and lh-session passed.

## K4t / W5c — browser and shell transport proposal (design only)

The new spine replaces the old serve view vocabulary. `Up`/`Down`, protocol VERSION and the session Mirror remain the only session contract. Connection owns identity/routing; transports authenticate and frame bytes, not interpret prompts, reconstruct phases or perform registry work. No browser endpoint, WebSocket or Tauri IPC is implemented by W5.

| Carrier | What is reused | Additional cost / risk |
| --- | --- | --- |
| WebSocket, one per page | One lifetime and ordered duplex channel map directly to one Connection; every Down is a tagged JSON text frame. Static bundle, exact Host/Origin policy and capability verification can stay. | A pinned bounded WebSocket implementation and HTTP upgrade path are new dependencies. Native browser WebSocket cannot add an Authorization header, has no receive backpressure API, and permits large internal buffers. Authentication, pre-auth capacity, frame/fragment size, outbound `bufferedAmount` and receiver overload need explicit limits/tests. Do not hand-roll framing or add a whole async web stack just for it. |
| SSE + POST | Most W1 HTTP fetch/SSE parsing, bearer headers, deadlines and retry mechanics; existing listener/security/static assets. Down can be event data, Up a POST body. | The two HTTP directions must find **one** Connection, not instantiate it per request. Requires a short-lived, credential-scoped connection handle, expiry/stream replacement and serialization of concurrent POSTs (including Hello). HTTP success means routing/admission, not a prompt receipt. EventSource cannot set bearer headers: keep streaming fetch. More connection-routing state than WebSocket; old SSE cursors are not new-spine record positions. |
| Tauri IPC to a native Unix client | W5b Client and OS peer authentication; no browser DNS, local HTTP capability hop or random-localhost WebView qualification. Trusted packaged assets can use the same WASM/view renderer. | A narrow app-owned bridge and its capabilities, bounded native-to-WebView delivery, and bundle export/qualification are new work. IPC calls/events carry JSON **text**, parsed with the existing lossless JSON module; converting u64 tags/keys/sequences to JS Numbers in an IPC framework would corrupt identity. No arbitrary socket paths, filesystem/shell commands or remote-content permissions. |

**Recommendation:** one bounded WebSocket per ordinary browser page; Tauri desktop uses a narrow IPC adapter over the already-built Unix Client. Remote/mobile Tauri uses the browser's authenticated HTTPS/WSS path, not a local execution runtime. This buys a single ordered browser connection without inventing SSE connection-address/POST ordering machinery, and lets desktop avoid the unresolved WKWebView random-localhost route. SSE+POST is the fallback only if measurement shows the WebSocket dependency/runtime cost outweighs that extra state; do not build both carriers in parallel. Select and measure the WebSocket crate/closure when implementation is authorized, not an unpinned npm/JS framework now.

### Localhost authentication and lifetimes

Keep both loopback families owned before minting the existing random origin; exact Host/Origin checks precede upgrade. A client id from Hello is a deduplication namespace, **not authentication**. A browser on another origin, missing/null Origin, an unqualified hostname or an unauthenticated socket cannot reach Connection or registry. Do not replace the random origin with a shared `127.0.0.1:port` origin to accommodate WebKit.

For local browser WebSocket, reuse W1's private capability handoff and fragment stripping/session storage. Send the capability in a **bounded first transport-auth frame**, not a URL/query/subprotocol/log; verify it before passing the subsequent Up::Hello to Connection. This pre-protocol auth frame is separate from and does not change Up's JSON. Cap and deadline pre-auth upgrades; test bad/expired capability, wrong Host/Origin, full pre-auth budget and a peer that never authenticates, with injected time. Using a bootstrap HttpOnly cookie could remove this frame later, but Secure-cookie support on arbitrary HTTP `.localhost` origins is not yet qualified: do not silently assume it. Private remote WSS uses the authenticated HTTPS gateway/cookie/device-revocation design above, not the local startup capability. Native desktop IPC relies on the private Unix path/same-user peer check and app-owned capability scope instead.

Close/tab suspend/native-window close releases only that Connection and its sinks. Accepted work is still owned by the daemon. On reconnect, Hello, Watch and Subscribe restore the active set; Head plus bounded Read/Page rebuild each Mirror. The old serve cursor/recipient/delivery-ACK protocol is not wrapped as a compatibility shim. Never replay a lost Prompt/Compact/Stop/Answer automatically. Persist a client id with its monotone key counter atomically, or mint a fresh client namespace when that counter is lost; independently reusing an old key can silently deduplicate new intent. Tags and record numbers stay lossless across JS/WASM/native boundaries.

### Backpressure, reuse and remaining decisions

W1's instance ownership, injected clocks/cancellation, bounded retries and outage budget, no mutation replay, startup errors, disposal and lossless JSON are reusable **policies/helpers**, not the old endpoints/authority model. W2's asset manifest/fingerprint remains the bundle source of truth. W3 supplies the pinned offline real-engine/fake-authority harness: extend it with literal Up/Down transcripts, multiple sessions, native disconnect/reseed, auth and overload—not a second semantic reducer. W4 supplies reproducible shell build plumbing and the close/reattach decision; it does not yet supply the IPC bridge or a portable static entry/bundle exporter. Rendering remains the new view owner's work.

The browser cannot exert read backpressure on a native WebSocket. Decode bounded frames and process synchronously; if a bounded ingress/paint budget cannot keep up, close and re-subscribe rather than silently dropping records or adding unlimited promises. This is not solved by the native writer queue alone and needs real-browser overload measurement. For IPC prefer a single outstanding typed `receive` pull over unacknowledged event emission; keep the native queue bounded and refuse concurrent reads, so the framework's hidden event queue cannot grow. Cancellation must wake the pending pull. Sending JSON text costs copies/UTF-16 expansion; pages of four pathological records can approach 64 MiB even before that expansion. Smaller page/byte budgets, oversized Head/roster batching and daemon-wide mailbox/read-memory admission need agreement with the protocol/runtime owners before enabling this gateway for untrusted volume. Preserve VERSION 1 until those owners decide a contract change; do not invent truncation, convert records to display rows or add fields to the foundation here.

### K4t final checks and size

On the `wt/spine-web` branch based on `cdd993b`, the requested scoped checks passed: `cargo fmt --all -- --check`; `cargo clippy --offline --locked -p lh-daemon -p lh-session --all-targets -- -D warnings`; `cargo test --offline --locked -p lh-daemon` (46 passed, zero failed/ignored); `cargo check --offline --locked -p lh-session --target wasm32-unknown-unknown`. The full daemon suite ran once at completion; targeted checks earlier covered only changed cases. No browser suite, unrelated full-workspace gate, provider or GUI was invoked for this slice. Builds reused only this worktree's ordinary `target/`; no extra target directory was created.

Production size (physical lines, excluding socket's `#[cfg(test)]` module): `connection.rs` **236**, `socket.rs` **316**; nonblank/noncomment code lines **218** and **276** respectively. Existing production edits are the two module exports, the Create callback field/match and one already-pinned serde dependency/lock entry. Prohibited worker/open/sessions/scan/CLI/fold/machine/history/usage/view files were not edited. W5c is documentation only. Foundation decisions still requested: retain the Create Sink callback; decide negotiated page/byte limits, bounded roster/Head delivery and daemon-wide mailbox/read-memory admission; clarify Compact's origin contract rather than adding a field here.
