# Evidence: local lh durability and usage

Research snapshot: **2026-11-12T08:29:41+00:00**. Checkout `a591309`, branch `wt/overhaul-AGt0lS`; worktree `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`. Read-only investigation; this report is the only created file. No builds, tests, commits, socket connections, or provider calls. Running sessions can append during the scan; numbers are a bounded snapshot, not an atomic filesystem backup.

## Method and interpretation

Read the session/header/replay implementation, core history/conversation/record types, compaction, retries, socket/watch lifecycle, and diagnostics producers before interpreting records. Python standard-library scans parse JSON records and replay message-index `edit` operations; they do **not** claim to execute Rust semantic validation on legacy formats. Positions below are **1-based physical JSONL lines**, including the header. IDs are relative to `~/.local/state/lh/sessions/`, so `ID/agents/NAME` identifies the child exactly. A smoke-test session outside that directory retains its full relative path. Weeks are ISO weeks in UTC, assigned by the latest `started.at_ms` (header time before the first turn). Provider means the recorded endpoint hostname, not a guessed model vendor.

Credentials were excluded: no traversal or content reads of `~/.local/state/lh/chatgpt`, no configuration file bodies or API-key values read. Configuration directory/file names only were inventoried. Session frame endpoints were reduced to hostnames in aggregates. Tool artifacts/media were counted by metadata, **not** decoded: arbitrary shell output is neither reliably an lh error nor safe to indiscriminately reproduce. Thus “every error” here means every structured harness error/outcome in conversation/live logs plus all available lh diagnostic logs, not every occurrence of the English word “error” inside source code, prompts, or command output. Duplicate attempt/done/tool echoes are reported separately, not called independent incidents.

## 1. Inventory and format compatibility

| File kind | Count | Bytes | Meaning |
| --- | --- | --- | --- |
| runtime-*.lock | 21 | 0 | Per-executable-build ownership lock (persistent inode) |
| runtime-*.sock | 1 | 0 | Unix runtime socket |
| runtime.lock | 1 | 0 | Legacy ownership lock |
| conversation.jsonl | 620 | 790884961 | Append-only session records; authoritative durable history |
| tool-*.bin | 46712 | 542894714 | Raw saved tool output, indexed by artifact number |
| media.png | 163 | 36827269 | Media attachment |
| .seen | 106 | 513 | Session picker read marker |
| mcp-*.log | 23 | 0 | MCP stderr; all observed logs empty |
| media.pdf | 7 | 3009848 | Media attachment |
| live-*.jsonl | 654 | 81255215 | Historical per-run streaming sidecars; current runtime stores live lines in memory |
| media.jpg | 4 | 601101 | Media attachment |
| .removed | 53 | 0 | Soft-removal tombstone |

Non-credential inventory: **48,365 files, 1,455,473,621 logical bytes** (not allocated blocks). Sessions: **620**, 100 root logs and 520 child logs; depth distribution `{1: 520, 0: 100}`. Root directory count and session count differ because child sessions are nested. Created range **2026-10-19T10:01:39+00:00 → 2026-11-12T08:23:26+00:00**; latest recorded timestamp **2026-11-12T08:24:27+00:00**. Tombstones remain part of this population; their underlying logs are deliberately included.

| Format version | Sessions | Current loader |
| --- | --- | --- |
| 9 | 172 | UnsupportedVersion at header line 1; expected 17 |
| 10 | 20 | UnsupportedVersion at header line 1; expected 17 |
| 12 | 118 | UnsupportedVersion at header line 1; expected 17 |
| 14 | 33 | UnsupportedVersion at header line 1; expected 17 |
| 15 | 54 | UnsupportedVersion at header line 1; expected 17 |
| 16 | 223 | UnsupportedVersion at header line 1; expected 17 |

**All 620 logs are rejected by this checkout before body validation.** `crates/host/src/session.rs:40` defines VERSION=17; `:502–528` rejects every other version, intentionally with no converters. This is not JSON corruption. JSON/index scan anomalies: **0**; unterminated final lines: **0**. No Rust loader was run (no build; all headers already deterministically fail). Other legacy-schema/state validation failures cannot be ruled out past this first failure. Full per-session identities/version/size/end-state inventory is in Appendix A.

Configuration names observed: `~/.config/lh/{config.yaml,config.yaml.bak,config.yaml.before-output-max-k6xoj8a3,config.yaml.before-mcp-default}` and directories `mcp-migration`, `skill`, `prompts`. Contents intentionally excluded; historical frame/trace records supply actual request model and pricing instead.

State-directory top-level names: `sessions/`, `crew-sonnet-upgrade-smoke-20261019/`, excluded `chatgpt/`, and runtime ownership/socket names. The smoke area is included in session counts; it is not representative daily interactive usage.

Other diagnostics: `crates/host/src/mcp.rs:91–93,918–940` names/bounds `mcp-NAME.log`; `crates/runtime/src/lib.rs:285–309` writes one `runtime-BUILD.panic` location-only note on panic. **No panic file found**, and all 23 MCP log files have zero bytes. Current `crates/runtime/src/live.rs:1–8,124–127` retains only latest-run live events in bounded memory, so old sidecars are historical artifacts, not evidence that today’s runtime persistently journals every UI event. `session/journal.rs:296–307` preserves a torn log before truncating its unfinished suffix; no such backup file appeared in this inventory.

## 2. Error population

Counts include benign cancellation and ordinary command nonzero exits, explicitly distinguished from harness faults. An attempt error followed by a done error can describe the same failed invocation. Structured errors with no detail field have only the recorded class name as their verbatim message; absence of a provider explanation is itself evidence.

| Class | Total records | attempt | done | tool |
| --- | --- | --- | --- | --- |
| CommandNonzero | 2329 | 0 | 0 | 2329 |
| Cancelled | 312 | 140 | 172 | 0 |
| ProviderError | 164 | 143 | 21 | 0 |
| TransportFailed | 57 | 56 | 1 | 0 |
| ChildBusy | 45 | 0 | 0 | 45 |
| HttpStatus | 29 | 29 | 0 | 0 |
| ToolCancelled | 28 | 0 | 0 | 28 |
| ServerFailed | 27 | 0 | 0 | 27 |
| ToolTimeout | 23 | 0 | 0 | 23 |
| RequestTimeout | 22 | 22 | 0 | 0 |
| IncompleteResponse | 12 | 6 | 6 | 0 |
| InvalidToolArguments | 11 | 0 | 0 | 11 |
| LookupFailed | 9 | 8 | 1 | 0 |
| ProjectionChangedTool | 9 | 0 | 0 | 9 |
| ProjectionChanged | 9 | 0 | 9 | 0 |
| InvalidViewOutput | 8 | 0 | 0 | 8 |
| ToolSkipped:not_run | 7 | 0 | 0 | 7 |
| ArgumentsTooLarge | 6 | 0 | 0 | 6 |
| IoError | 1 | 0 | 1 | 0 |
| InvalidResponseIndex | 1 | 1 | 0 | 0 |

Exposure: **42,700 HTTP attempts**, **2,161 started turns**, **2,154 done records**. Attempt failures 405; done errors 211. Done outcomes `{'completed': 1943, 'Cancelled': 172, 'ProviderError': 21, 'IoError': 1, 'LookupFailed': 1, 'IncompleteResponse': 6, 'TransportFailed': 1, 'ProjectionChanged': 9}`.

The 405 failed attempts include 140 cancellations: **265 non-cancellation attempt errors / 42,700 attempts (0.62%)**. Terminal done errors excluding cancellation: **39 / 2,161 started turns (1.80%)**; 21 ProviderError, 9 ProjectionChanged, 6 IncompleteResponse, and one each IoError/LookupFailed/TransportFailed. These are turn-level outcomes, not permanently dead sessions. Across retry edges, **129 / 233** eventually reached a successful attempt; this is edge-weighted, not a unique-request recovery percentage.

### Provider/model error distribution

| Endpoint host | Model | Recorded error classes (all surfaces) |
| --- | --- | --- |
| 10.53.41.21 | selfhost-ai | CommandNonzero=9, InvalidToolArguments=3, InvalidViewOutput=1 |
| api.anthropic.com | claude-fable-5-2 | Cancelled=55, CommandNonzero=48, IncompleteResponse=12, ToolCancelled=6, TransportFailed=4, InvalidViewOutput=4, RequestTimeout=3, InvalidToolArguments=2, ProviderError=2, ChildBusy=2, ToolSkipped:not_run=2, IoError=1 |
| api.anthropic.com | claude-haiku-5-5 | CommandNonzero=18, Cancelled=13, ToolCancelled=3, ToolTimeout=1, InvalidViewOutput=1 |
| api.anthropic.com | claude-opus-5-5 | CommandNonzero=278, Cancelled=44, ProjectionChangedTool=9, ProjectionChanged=9, TransportFailed=8, ToolTimeout=8, ToolCancelled=6, RequestTimeout=6, ToolSkipped:not_run=4, InvalidViewOutput=2, InvalidToolArguments=2, ServerFailed=2, ArgumentsTooLarge=1, ChildBusy=1 |
| chatgpt.com | gpt-6-luna | CommandNonzero=13 |
| chatgpt.com | gpt-6.1-sol | CommandNonzero=1963, Cancelled=200, ProviderError=162, TransportFailed=45, ChildBusy=42, HttpStatus=29, ServerFailed=25, ToolTimeout=14, ToolCancelled=13, RequestTimeout=13, LookupFailed=9, ArgumentsTooLarge=5, InvalidToolArguments=4, InvalidResponseIndex=1, ToolSkipped:not_run=1 |

### Endpoint/model × week backend-error breakdown

Only attempt/done error records are included here (tool failures are in the all-surface table above). Counts are duplicate-preserving; weeks use latest started time.

| Endpoint | Model | ISO week UTC | Classes |
| --- | --- | --- | --- |
| api.anthropic.com | claude-fable-5-2 | 2026-W46 | Cancelled=55, IncompleteResponse=12, TransportFailed=4, RequestTimeout=3, ProviderError=2, IoError=1 |
| api.anthropic.com | claude-haiku-5-5 | 2026-W43 | Cancelled=12 |
| api.anthropic.com | claude-haiku-5-5 | 2026-W44 | Cancelled=1 |
| api.anthropic.com | claude-opus-5-5 | 2026-W43 | Cancelled=9, TransportFailed=1 |
| api.anthropic.com | claude-opus-5-5 | 2026-W44 | RequestTimeout=6, TransportFailed=4, Cancelled=4 |
| api.anthropic.com | claude-opus-5-5 | 2026-W45 | Cancelled=31, ProjectionChanged=9, TransportFailed=3 |
| chatgpt.com | gpt-6.1-sol | 2026-W43 | Cancelled=54, ProviderError=35, TransportFailed=34, HttpStatus=27, LookupFailed=9, RequestTimeout=1 |
| chatgpt.com | gpt-6.1-sol | 2026-W44 | Cancelled=34, RequestTimeout=12, TransportFailed=5, HttpStatus=1 |
| chatgpt.com | gpt-6.1-sol | 2026-W45 | Cancelled=23 |
| chatgpt.com | gpt-6.1-sol | 2026-W46 | ProviderError=127, Cancelled=89, TransportFailed=6, InvalidResponseIndex=1, HttpStatus=1 |

### Errors per week (same population; no double-count correction)

| Class | 2026-W43 | 2026-W44 | 2026-W45 | 2026-W46 |
| --- | --- | --- | --- | --- |
| CommandNonzero | 475 | 683 | 269 | 902 |
| Cancelled | 75 | 39 | 54 | 144 |
| ProviderError | 35 | 0 | 0 | 129 |
| TransportFailed | 35 | 9 | 3 | 10 |
| ChildBusy | 20 | 15 | 4 | 6 |
| HttpStatus | 27 | 1 | 0 | 1 |
| ToolCancelled | 3 | 5 | 3 | 17 |
| ServerFailed | 0 | 0 | 0 | 27 |
| ToolTimeout | 3 | 7 | 3 | 10 |
| RequestTimeout | 1 | 18 | 0 | 3 |
| IncompleteResponse | 0 | 0 | 0 | 12 |
| InvalidToolArguments | 4 | 0 | 3 | 4 |
| LookupFailed | 9 | 0 | 0 | 0 |
| ProjectionChangedTool | 0 | 0 | 9 | 0 |
| ProjectionChanged | 0 | 0 | 9 | 0 |
| InvalidViewOutput | 3 | 0 | 0 | 5 |
| ToolSkipped:not_run | 2 | 0 | 3 | 2 |
| ArgumentsTooLarge | 0 | 0 | 1 | 5 |
| IoError | 0 | 0 | 0 | 1 |
| InvalidResponseIndex | 0 | 0 | 0 | 1 |

### Concrete examples and subsequent evidence

Two or three examples per class where present; singleton classes have their only observed example. “Later turn” proves session reuse, not the UI action or who clicked retry. “No later turn” means inactivity at the snapshot, **not** proven process death. Auto-recovery is defined as a subsequent successful attempt in the same retry chain.

#### CommandNonzero — 2329 records

- `0rthybm2/agents/audit-builder:25` (tool, chatgpt.com/gpt-6.1-sol): “exit 1”. Next: **next boundary: attempt ok**.
- `0rthybm2/agents/bench-facts:21` (tool, api.anthropic.com/claude-haiku-5-5): “exit 5 ⏎  ⏎ 64 of the 127 rows on the board are means of two or more runs (24 of the 28 in the default view); the rest are single runs. 41 configurations have now been run three times at identical settings - same model, prompt, harness, route, effort flag and …”. Next: **next boundary: attempt ok**.
- `0rthybm2/agents/config-builder:37` (tool, chatgpt.com/gpt-6.1-sol): “exit 2 ⏎ output saved as "harness-config-tests-callers": 89 bytes, 2 lines”. Next: **next boundary: attempt ok**.

#### Cancelled — 312 records

- `0rthybm2/agents/audit-builder:50` (attempt, chatgpt.com/gpt-6.1-sol): “Cancelled”. Next: **next boundary: done Cancelled**.
- `0rthybm2/agents/design-review:186` (done, api.anthropic.com/claude-opus-5-5): “Cancelled”. Next: **later turn recorded (actor not proven)**.
- `0rthybm2:565` (attempt, chatgpt.com/gpt-6.1-sol): “Cancelled”. Next: **next boundary: done Cancelled**.

#### ProviderError — 164 records

- `3hsqmjb8/agents/ada-vale-links:640` (attempt, chatgpt.com/gpt-6.1-sol): “ProviderError”. Next: **automatic retry → success**.
- `3hsqmjb8/agents/alloc-lab:228` (attempt, chatgpt.com/gpt-6.1-sol): “ProviderError”. Next: **automatic retry → failed ProviderError**.
- `3hsqmjb8/agents/campaign2:44` (attempt, chatgpt.com/gpt-6.1-sol): “ProviderError”. Next: **automatic retry → failed ProviderError**.

#### TransportFailed — 57 records

- `0rthybm2/agents/config-builder:274` (attempt, chatgpt.com/gpt-6.1-sol): “TransportFailed”. Next: **automatic retry → success**.
- `328seckz/agents/send-now-backend:108` (attempt, chatgpt.com/gpt-6.1-sol): “TransportFailed”. Next: **automatic retry → success**.
- `328seckz/agents/send-now-sol-review:42` (attempt, chatgpt.com/gpt-6.1-sol): “TransportFailed”. Next: **automatic retry → success**.

#### ChildBusy — 45 records

- `0rthybm2:198` (tool, chatgpt.com/gpt-6.1-sol): “not run: effort-facts is still on its last message: wait for it, or stop it”. Next: **next boundary: attempt ok**.
- `328seckz:280` (tool, chatgpt.com/gpt-6.1-sol): “not run: send-now-backend is still on its last message: wait for it, or stop it”. Next: **next boundary: attempt HttpStatus**.
- `4ce4rm9j:70` (tool, chatgpt.com/gpt-6.1-sol): “not run: m21 is still on its last message: wait for it, or stop it”. Next: **next boundary: attempt ok**.

#### HttpStatus — 29 records

- `328seckz/agents/send-now-backend:11` (attempt, chatgpt.com/gpt-6.1-sol): “HttpStatus · status 503”. Next: **automatic retry → success**.
- `328seckz/agents/send-now-sol-review:23` (attempt, chatgpt.com/gpt-6.1-sol): “HttpStatus · status 503”. Next: **automatic retry → success**.
- `328seckz/agents/spinner-review:56` (attempt, chatgpt.com/gpt-6.1-sol): “HttpStatus · status 503”. Next: **automatic retry → success**.

#### ToolCancelled — 28 records

- `3hsqmjb8/agents/dod-lab:481` (tool, chatgpt.com/gpt-6.1-sol): “cancelled by the user”. Next: **next boundary: done Cancelled**.
- `3hsqmjb8/agents/hardcases-lab:278` (tool, chatgpt.com/gpt-6.1-sol): “cancelled by the user”. Next: **next boundary: done Cancelled**.
- `3hsqmjb8/agents/incr-lab:242` (tool, chatgpt.com/gpt-6.1-sol): “cancelled by the user”. Next: **next boundary: done Cancelled**.

#### ServerFailed — 27 records

- `204b2mmf:60` (tool, chatgpt.com/gpt-6.1-sol): “the MCP server failed ⏎ server "atlassian": it exited before it answered (exit 1); its stderr is in mcp-atlassian.log in the session directory”. Next: **next boundary: attempt ok**.
- `80ejqg1j/agents/slack-investigator:11` (tool, chatgpt.com/gpt-6.1-sol): “the MCP server failed ⏎ server "slack": MCP error -32000”. Next: **next boundary: attempt ok**.
- `d62dt5zm/agents/jira-jql-md:11` (tool, chatgpt.com/gpt-6.1-sol): “the MCP server failed ⏎ server "atlassian": it exited before it answered (exit 1); its stderr is in mcp-atlassian.log in the session directory”. Next: **next boundary: attempt ok**.

#### ToolTimeout — 23 records

- `3hsqmjb8/agents/cand3b:59` (tool, chatgpt.com/gpt-6.1-sol): “timed out ⏎ time limit 1800s; timeout can be up to 1800”. Next: **next boundary: attempt ok**.
- `3hsqmjb8/agents/diag-lab:71` (tool, chatgpt.com/gpt-6.1-sol): “timed out ⏎ time limit 180s; timeout can be up to 1800”. Next: **next boundary: attempt ok**.
- `3hsqmjb8/agents/dod-lab:214` (tool, chatgpt.com/gpt-6.1-sol): “timed out ⏎ time limit 600s; timeout can be up to 1800”. Next: **next boundary: attempt ok**.

#### RequestTimeout — 22 records

- `4ce4rm9j/agents/m21:1318` (attempt, chatgpt.com/gpt-6.1-sol): “RequestTimeout”. Next: **automatic retry → success**.
- `4ce4rm9j/agents/m22-design:2484` (attempt, chatgpt.com/gpt-6.1-sol): “RequestTimeout”. Next: **automatic retry → success**.
- `b5rb3tf1:37` (attempt, chatgpt.com/gpt-6.1-sol): “RequestTimeout”. Next: **automatic retry → success**.

#### IncompleteResponse — 12 records

- `cxvs9a86:424` (attempt, api.anthropic.com/claude-fable-5-2): “IncompleteResponse · request id req_011CguwnAY533zJS5WgG2PGE”. Next: **next boundary: done IncompleteResponse**.
- `ke20128r:76` (attempt, api.anthropic.com/claude-fable-5-2): “IncompleteResponse · request id req_011Cgv1nytcEq5z3ZGsTtMmv”. Next: **next boundary: done IncompleteResponse**.
- `cxvs9a86:425` (done, api.anthropic.com/claude-fable-5-2): “IncompleteResponse · request id req_011CguwnAY533zJS5WgG2PGE”. Next: **later turn recorded (actor not proven)**.

#### InvalidToolArguments — 11 records

- `3hsqmjb8:1814` (tool, api.anthropic.com/claude-fable-5-2): “not run: no child is named "unify-lab"; the children are accessor, ada-vale-links, alloc-b, alloc-lab, arenas, build-research, bulk-lab, campaign2, campaign3, campaign4, cand3, cand3-b, cand3-c, cand3-d, cand3-e, cand3-f, cand3-g, cand3b, cand3b-eval, cand4-a,…”. Next: **next boundary: attempt ok**.
- `4ce4rm9j:5938` (tool, chatgpt.com/gpt-6.1-sol): “not run: m21-design is a new child: give its profile; the profiles are sol-child”. Next: **next boundary: attempt ok**.
- `bjxs5g6s/agents/shared-integration-review-sol:152` (tool, chatgpt.com/gpt-6.1-sol): “not run: input must be a saved output's name or number, not "/tmp/lh-shared-review-8sbt3ko7/current-r1/AGENTS.md"”. Next: **next boundary: attempt ok**.

#### LookupFailed — 9 records

- `7ewadqnt/agents/spawn-measurement-review:45` (attempt, chatgpt.com/gpt-6.1-sol): “LookupFailed · host chatgpt.com:443”. Next: **automatic retry → success**.
- `bjxs5g6s:3556` (attempt, chatgpt.com/gpt-6.1-sol): “LookupFailed · host chatgpt.com:443”. Next: **automatic retry → failed LookupFailed**.
- `7ewadqnt/agents/spawn-measurement-review:46` (attempt, chatgpt.com/gpt-6.1-sol): “LookupFailed · host chatgpt.com:443”. Next: **automatic retry → success**.

#### ProjectionChangedTool — 9 records

- `kfj3nfzk:6987` (tool, api.anthropic.com/claude-opus-5-5): “failed: ProjectionChanged”. Next: **next boundary: done ProjectionChanged**.
- `p73xygk2:493` (tool, api.anthropic.com/claude-opus-5-5): “failed: ProjectionChanged”. Next: **next boundary: done ProjectionChanged**.
- `kfj3nfzk:7309` (tool, api.anthropic.com/claude-opus-5-5): “failed: ProjectionChanged”. Next: **next boundary: done ProjectionChanged**.

#### ProjectionChanged — 9 records

- `kfj3nfzk:6989` (done, api.anthropic.com/claude-opus-5-5): “ProjectionChanged”. Next: **later turn recorded (actor not proven)**.
- `p73xygk2:494` (done, api.anthropic.com/claude-opus-5-5): “ProjectionChanged”. Next: **later turn recorded (actor not proven)**.
- `kfj3nfzk:7311` (done, api.anthropic.com/claude-opus-5-5): “ProjectionChanged”. Next: **later turn recorded (actor not proven)**.

#### InvalidViewOutput — 8 records

- `d62dt5zm:694` (tool, api.anthropic.com/claude-fable-5-2): “exit 0 ⏎ no file attached: stdout is not PNG, JPEG, WebP, GIF, or PDF: convert it; it starts "[\"All\",\"Uncategorized\",\"Trash\|0\",\"dir1\|0\",\"dir10\|0\",\"dir11\|1\",\"dir12\|3\",\"dir13\|0\",\"dir14\|1\",\"Show 18 more\",\"Design\|1\",\"Finance\|1\",\"I…”. Next: **next boundary: attempt ok**.
- `e1c280mx/agents/overlay-research:134` (tool, api.anthropic.com/claude-opus-5-5): “exit 0 ⏎ no file attached: stdout is not PNG, JPEG, WebP, GIF, or PDF: convert it; it starts "meter.img: JPEG image data, JFIF standard 1.01, aspect ratio, density 1x1, segment length 16, progressive, precision 8, 1280x832"”. Next: **next boundary: attempt ok**.
- `s19qe558:206` (tool, 10.53.41.21/selfhost-ai): “exit 0 ⏎ no file attached: stdout is not PNG, JPEG, WebP, or GIF: convert it; it starts "-rw-r--r--@ 1 max  wheel  28605 Oct 20 15:18 /tmp/showcase/thumb.jpg\n\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xdb\x00C\x00\x0e\n\x0b\r\x0b…”. Next: **next boundary: attempt ok**.

#### ToolSkipped:not_run — 7 records

- `0rthybm2/agents/design-review:185` (tool, api.anthropic.com/claude-opus-5-5): “not run ⏎ the turn stopped before this call ran”. Next: **next boundary: done Cancelled**.
- `bjxs5g6s/agents/saved-env-eval-review-opus:48` (tool, api.anthropic.com/claude-opus-5-5): “not run ⏎ the turn stopped before this call ran”. Next: **next boundary: done Cancelled**.
- `kfj3nfzk:6988` (tool, api.anthropic.com/claude-opus-5-5): “not run ⏎ the turn stopped before this call ran”. Next: **next boundary: done ProjectionChanged**.

#### ArgumentsTooLarge — 6 records

- `cxvs9a86/agents/res-comptime:125` (tool, chatgpt.com/gpt-6.1-sol): “not run: the arguments passed 64 KiB, so they were replaced with {}. They began: "{\"command\":\"python3 - <<'PY'\\nfrom pathlib import Path\\np=Path('/Users/max/.local/share/worktrees/lang-a6ca9cb5/research/comptime.md')\\np.write_text(r'''# Compile-time exec…”. Next: **next boundary: attempt ok**.
- `cxvs9a86/agents/res-core:127` (tool, chatgpt.com/gpt-6.1-sol): “not run: the arguments passed 64 KiB, so they were replaced with {}. They began: "{\"command\":\"cat > /Users/max/.local/share/worktrees/lang-a6ca9cb5/research/core.md <<'EOF'\\n# Core language mechanics: evidence dossier\\n\\n**Scope:** errors, bugs/panics, c…”. Next: **next boundary: attempt ok**.
- `cxvs9a86/agents/rev-effects:221` (tool, chatgpt.com/gpt-6.1-sol): “not run: the arguments passed 64 KiB, so they were replaced with {}. They began: "{\"command\":\"cd /Users/max/.local/share/worktrees/lang-a6ca9cb5/foundation-wCCMmV && cat > /Users/max/.local/share/worktrees/lang-a6ca9cb5/research/effects.md <<'EOF'\\n# Capab…”. Next: **next boundary: attempt ok**.

#### IoError — 1 records

- `3hsqmjb8:1976` (done, api.anthropic.com/claude-fable-5-2): “IoError: Too many open files (os error 24)”. Next: **later turn recorded (actor not proven)**.

#### InvalidResponseIndex — 1 records

- `cxvs9a86/agents/res-refs:240` (attempt, chatgpt.com/gpt-6.1-sol): “InvalidResponseIndex”. Next: **next boundary: attempt ok**.

### Other persisted live diagnostics (separate, not additive incidents)

Historical live types: `{'state': 36405, 'turn_end': 654, 'delta': 864146, 'compacted': 157, 'note': 9}`. Last-record types: `{'turn_end': 654}`. All observed sidecars end in `turn_end`; retained files are therefore biased toward completed/retained runs.

- `sessions/4ce4rm9j/agents/m23-design/live-2gDU3-d0pB8iZXAaIxFvaG2wl72QLS26BrGW4UupEg8-134.jsonl:23`: `{'run': 134, 'turn': 13, 'at': 24759217, 'type': 'compacted', 'removed': 0, 'failure': {'error': 'Cancelled', 'at': 'src/cancel.rs:11:13'}}`. This is a compaction event, not necessarily a failed overall turn; failure rollback is described below.
- `sessions/zc6b2p9m/agents/fresh-quality/live-C88AIymKoqzhycK7Mn57bPove_HFmC5ry77BSAMicCw-42.jsonl:8196`: `{'run': 42, 'turn': 1, 'at': 1319854, 'type': 'compacted', 'removed': 0, 'failure': {'error': 'SummaryToolCall', 'at': 'src/turn/compact.rs:73:28'}}`. This is a compaction event, not necessarily a failed overall turn; failure rollback is described below.
- `sessions/zc6b2p9m/agents/fresh-quality/live-C88AIymKoqzhycK7Mn57bPove_HFmC5ry77BSAMicCw-42.jsonl:8202`: `{'run': 42, 'turn': 1, 'at': 1511478, 'type': 'compacted', 'removed': 0, 'failure': {'error': 'SummaryToolCall', 'at': 'src/turn/compact.rs:73:28'}}`. This is a compaction event, not necessarily a failed overall turn; failure rollback is described below.

Nine live warning notes (not error-level events) say “the reply is too long to show while it is written”. They show a streamed-view cap, not lost durable session text. No MCP stderr errors could be recovered: the log files are empty.

## 3. Targeted hunts

### (a) EMFILE / Too many open files

**1 structured recorded occurrence**: `3hsqmjb8:1976`, done `IoError: Too many open files (os error 24)`, source `crates/host/src/socket/watch.rs:97:52`, elapsed 4,461,827 ms (~74.4 minutes). This is a real harness-side failure, not a command’s stderr. See §4 for live fd measurements and §5 for mechanism.

Observed continuation: later turn recorded (actor not proven).

### (b) ProviderError and self-caused malformed requests

**164 ProviderError records** (143 attempt, 21 done). HTTP status population: `{0: 42, 200: 42629, 401: 1, 503: 27, 507: 1}`. **1 4xx attempt(s)**; below are all of them.

- `mtrk4kfv:1573`: `{'type': 'attempt', 'attempt': 1, 'http_status': 401, 'error': 'HttpStatus', 'detail': 'HttpStatus · status 401', 'at': 'crates/engine/src/stream.rs:143:29', 'bytes': 346, 'ms': 385, 'retry_ms': 0, 'output_ms': None, 'answer_ms': None, 'usage': None, 'timings': None, 'body_sha256': 'f6977481a4303c9e'}`; automatic retry → success.

**No structured 400, 413, 422, missing-reasoning-item, unpaired tool-call/result, invalid-signature/encrypted-content, bad-cache-marker, or oversized-request rejection was recorded.** This is not proof they never occurred. Most ProviderErrors are HTTP 200 stream-level errors with **no provider words saved**. Attempt records retain a body hash, not request/response bodies; `ProviderError` and generic class/location alone cannot distinguish invalid replay state from provider internal failures. Prompts/assistant text mentioning these strings were not promoted to incident evidence. The logs cannot substantiate the specific claim “the harness dropped required provider state” for this population.

Current replay state (`conversation.rs:467–488,505–518`) stores endpoint/wire/model/output/prefix; request generation conditionally replays it. Current attempts additionally record `unsent_thinking` (`engine/model.rs:176`), but historical records may predate that field. Persisting a safe provider error code/parameter and replay omission reason would materially improve diagnosis without logging credentials. Current `engine/stream.rs:128–135` emits sanitized provider words as a live Warning rather than adding them to the durable attempt detail. Today’s in-memory live channel is lost on runtime exit; historical retained sidecars contain no provider-warning examples in this population.

### (c) Compaction proximity and preservation

**266 compact-prompt records across 88 sessions**. A stricter replay distinguishes **256 prompt-associated successful compaction-shaped edits** from **10 prompt-associated rollback/other edits**. The success rule requires a new compact prompt since the previous edit, a reducing edit retaining system + compact prompt + assistant-only summary, and no tools in that summary. It is a structural inference rather than an explicit purpose field. **225 resume-prompt records** are recorded; resume is evidence of automatic continuation, but absence of resume does not prove a manual command. Total edits: **332**. No compact prompt remains awaiting its next edit at the scan boundary. Historical live files independently record 157 compacted events: 154 success, 2 SummaryToolCall, 1 Cancelled; they cover only part of the history.

An initial broad proxy counted 284 reducing edits with any compact prompt left in active history. **That overcounts** by including rollback/manual edits and is not used for the primary proximity analysis below.

After the **256 successful compaction-shaped edits**, attempt/done errors in the next **5 physical lines: 0**; next **10: 6**, class mix `{'Cancelled': 2, 'ProjectionChanged': 2, 'HttpStatus': 1, 'ProviderError': 1}`. This is entry distance, not elapsed time; zero within five entries is not proof no post-compaction failure. All six within-ten examples follow:

- `3hsqmjb8` edit 398 → attempt 407 (+9) `Cancelled`.
- `3hsqmjb8` edit 398 → done 408 (+10) `Cancelled`.
- `kfj3nfzk` edit 6981 → done 6989 (+8) `ProjectionChanged`.
- `bjxs5g6s` edit 9036 → attempt 9046 (+10) `HttpStatus`; retry scheduled 500 ms.
- `bjxs5g6s/agents/runtime-builder` edit 1482 → attempt 1492 (+10) `ProviderError`; retry scheduled 500 ms.
- `p73xygk2` edit 549 → done 559 (+10) `ProjectionChanged`.

**The strongest complaint-correlated example lies just outside that narrow window:** `3hsqmjb8:1964` is a successful compaction edit `[0,243,244]`; `:1965` is the resume prompt; `:1967` batches three shell commands and `agent {"timeout":0,"wait":[]}`; `:1976` ends with EMFILE, **12 entries after compaction**. The parent had already dispatched **112 distinct children** by that exact point. `:1977` records accepted text “continue”, `:1978` starts another turn, and `:2490` eventually records a completed done. This is a concrete compaction→wait/watch→resource-failure sequence, **not evidence that the summary itself corrupted provider state**. It supports a downstream child-watch resource hypothesis (high confidence on sequence; medium on full fd-pressure attribution).

Within compact-prompt→next-edit intervals, **19 failed attempt records** occur: `{'Cancelled': 5, 'ProviderError': 11, 'TransportFailed': 2, 'InvalidResponseIndex': 1}`. Some intervals are hundreds of entries long, so these are **interval-associated**, not necessarily failed summary HTTP requests. Examples: `kfj3nfzk` compact prompt `:7604`, Cancelled attempt `:7605`, restoring edit `:7607`; `cxvs9a86/agents/res-refs` compact prompt `:239`, InvalidResponseIndex attempt `:240`, restoring edit `:241`. The historical sidecars are the only explicit persisted compaction-failure labels (two SummaryToolCall and one Cancelled).

Representative disk edits:

- `4ce4rm9j/agents/m23-design:160`: `{"type":"edit","messages":[0, 76, 77]}`; active message count 78 → 3. Compact prompt lines in this session: [157, 430, 791, 1075, 1510, 1861, 2198, 2509]. Earlier physical lines remain in the same file (53,503,262 bytes).
- `4ce4rm9j/agents/m21:314`: `{"type":"edit","messages":[0, 154, 155]}`; active message count 156 → 3. Compact prompt lines in this session: [311, 670, 1026, 1415, 1769, 2104, 2446, 2716]. Earlier physical lines remain in the same file (49,773,943 bytes).
- `bjxs5g6s:509`: `{"type":"edit","messages":[0, 242, 243]}`; active message count 244 → 3. Compact prompt lines in this session: [506, 962, 1357, 1781, 2298, 2701, 3119, 3743]. Earlier physical lines remain in the same file (38,560,215 bytes).

**Fact:** compaction appends a prompt, attempt, assistant summary, then an index-based `edit`; it does not truncate/rewrite preceding physical records. **Fact from current code:** `engine/compaction.rs:99–114` keeps system + compact prompt + summary; `core/history.rs:355–378,477–483,787–815` rebuilds the active message/display projection on edit. Therefore the author’s “messages before it disappear in history” is consistent with **projection removal, not destruction of the append log** (high confidence). A separate archival-history UI is needed to expose physical past content; parser success alone cannot show that the UI preserved scrollback. Failure rollback appends an edit restoring old indices (`compaction.rs:136–151`); SummaryToolCall is deliberately rejected, never executed.

### (d) Abrupt endings and (f) state-machine evidence

**7 sessions have a final started turn with no later done**; **0 started-over-started occurrences in 0 sessions**. **All seven are the currently running overhaul parent `2tm5w4s2` and its six research children; no older session in this population is left structurally open.** The fold explicitly allows another start after a crash (`core/history.rs:491–499`). These are interruption candidates, not proven crashes: active runs and ongoing research belong here too.

| Session | Last line/type | Latest started/created evidence | Last content metadata |
| --- | --- | --- | --- |
| 2tm5w4s2/agents/compaction | 151/message | 2026-11-12T08:23:26+00:00 | {'type': 'message'} |
| 2tm5w4s2/agents/evidence | 82/policy | 2026-11-12T08:23:26+00:00 | Active research tool policy; current evidence scan |
| 2tm5w4s2/agents/front | 71/message | 2026-11-12T08:23:26+00:00 | {'type': 'message'} |
| 2tm5w4s2/agents/runtime | 99/message | 2026-11-12T08:23:26+00:00 | {'type': 'message'} |
| 2tm5w4s2/agents/ux | 130/message | 2026-11-12T08:24:27+00:00 | {'type': 'message'} |
| 2tm5w4s2/agents/web | 151/message | 2026-11-12T08:23:26+00:00 | {'type': 'message'} |
| 2tm5w4s2 | 74/message | 2026-11-12T08:20:10+00:00 | {'type': 'message'} |

Done records lacking `at_ms`: **88 / 2154**. Duration `ms` is still available. Session end times are derived from latest timestamp, not a durable session-close marker. Historical live files end cleanly, but current busy/working state lives in runtime memory; disk alone cannot demonstrate “working forever” or reconstruct the UI spinner/timer. `ProjectionChanged` occurs on both failed child results and done records (see counts), a concrete consistency symptom rather than a provider fault.

### (e) Retries

**233 failed attempts scheduled a retry**; these are retry edges, not unique user actions. Extra attempt records (`attempt > 1`): **233**. Retry outcome table follows; each edge is scored against the remaining same-chain attempts, so one eventual success can recover multiple earlier failed edges.

| Class | Scheduled edges | Subsequent chain outcome |
| --- | --- | --- |
| ProviderError | 120 | {'automatic retry → success': 24, 'automatic retry → failed ProviderError': 92, 'automatic retry → failed Cancelled': 2, 'automatic retry → failed IncompleteResponse': 2} |
| TransportFailed | 55 | {'automatic retry → success': 54, 'automatic retry → failed TransportFailed': 1} |
| HttpStatus | 29 | {'automatic retry → success': 29} |
| RequestTimeout | 22 | {'automatic retry → success': 19, 'automatic retry → failed TransportFailed': 3} |
| LookupFailed | 7 | {'automatic retry → success': 3, 'automatic retry → failed LookupFailed': 4} |

User retry cannot be counted exactly: later starts/prompts show resumption but no durable “retry button/command/source” event identifies it. Current policy is bounded exponential backoff, retry_max+1 attempts, plus one credential renewal on 401 (`engine/model.rs:81–176,385–407`); provider errors are broadly retryable, incomplete semantic replies are not.

## 4. Runtime files, live processes, and file descriptors

Observed initial process snapshot: PID **1693** (`lh`, terminal parent) and PID **1695** (`/etc/profiles/per-user/max/bin/lh`, runtime). `lsof -nP ~/.local/state/lh/runtime*` identifies only **runtime-37d676a24816.lock** (PID 1695 fd 6) and its socket (fd 7 listener plus connected/duplicated stream fds 15–18). The wildcard lsof returned a nonzero status because most paths have no open-file match, **not** because access was denied.

**22 lock files**: 21 per-build `runtime-*.lock`, one legacy `runtime.lock`; all zero bytes. **1 socket**, currently live and owned. Thus **21 lock paths have no observed live holder**, while **zero stale sockets were observed**. Empty locks contain no PID to inspect; ownership comes from lsof, not the file’s age. This snapshot contradicts the assumption that the ~20 residual names are all leaked active runtime sockets.

Lifecycle: `host/client.rs:1425–1455` hashes the executable and uses the first six digest bytes for the name, so new builds coexist rather than adopting an incompatible old runtime. `host/socket.rs:48–87` creates/locks a stable ownership inode and replaces an existing socket only after ECONNREFUSED + identity checks. `:108–123` removes its own socket and unlocks on Drop, **does not unlink the lock file**. Persistent lock inodes are intentional (unlinking while waiters hold the inode can split ownership). Hard crash can bypass Drop and leave a socket, cleaned by the next same-build bind. Different-build abandoned sockets are not global garbage-collected here. Legacy `runtime.lock` is a historical leftover; its exact producing revision is not established.

Limits measured in the research shell: **`ulimit -n` = 256**; **`launchctl limit maxfiles` = soft 256 / hard unlimited**. These are launch/default-shell evidence, **not a direct query of the live process’s RLIMIT_NOFILE**. No limits were changed.

### Fresh fd census (`lsof -nP -F ftn -p PID`)

PID **1693**: 9 numbered descriptors, highest fd 11; `{'device': 4, 'pipe': 2, 'Unix socket': 3}`. Non-numbered cwd/text/mapped-image lsof rows excluded.

| Repeated path/type | Descriptor count |
| --- | --- |
| /dev/ttys000 | 4 |
| ->0xe7d84b5b0456fca3 | 2 |
| ->0xa78d6492df455503 | 1 |
| ->0xb72523080ede3ac | 1 |
| ->0xae118c4b7e42936c | 1 |

PID **1695**: 81 numbered descriptors, highest fd 80; `{'device': 3, 'pipe': 8, 'directory/vnode watch or directory handle': 31, 'runtime lock': 1, 'Unix socket': 12, 'kqueue': 2, 'session log': 13, 'NPOLICY': 1, 'systm': 1, 'network socket': 7, 'REG': 2}`. Non-numbered cwd/text/mapped-image lsof rows excluded.

| Repeated path/type | Descriptor count |
| --- | --- |
| /Users/max/.local/state/lh/runtime-37d676a24816.sock | 5 |
| /dev/null | 3 |
| /Users/max/.local/state/lh | 3 |
| /Users/max/.local/state/lh/sessions/2tm5w4s2/agents/evidence | 3 |
| /Users/max/.local/state/lh/sessions/2tm5w4s2/agents/compaction | 3 |
| count=0, state=0xa | 2 |
| /Users/max/.local/state | 2 |
| /Users/max/.local | 2 |
| /Users/max | 2 |
| /Users | 2 |
| / | 2 |
| /Users/max/.local/state/lh/sessions/2tm5w4s2 | 2 |

An earlier sample of runtime PID 1695 had 86 lsof rows and a highest fd of 72; naive whitespace parsing undercounts unnamed kqueues/pipes/unix rows, so the field-mode census above is authoritative. `/Users/max`, `/Users`, `/`, state roots and child directories/logs recur: each independent macOS watch holds vnode fds. No snapshot approached 256 today; this does not refute historical exhaustion under much higher child fan-out.

**EMFILE lead (high confidence on mechanism, medium on historical sole cause):** `runtime/execution/child_wait.rs:36–51` watches each selected child log; `host/socket/watch.rs:49–65` expands/deduplicates paths+ancestors within one watch; `:68–117` opens and retains one O_EVTONLY fd for every existing non-socket pathname plus a kqueue. This is O(number of children + unique ancestor directories), including completed children selected for waiting, not merely active model requests. The recorded EMFILE source is exactly this open-error path. With 112 children, a single all-child watch can require approximately 224 child-directory/log fds plus shared ancestors and a kqueue, before ordinary runtime/request descriptors; that approaches/exceeds a 256 inherited budget. This is a calculated mechanism, not a historical measurement. File count on disk consumes no fds by itself; persistent empty runtime locks do **not** explain EMFILE.

## 5. Code traces and root-cause hypotheses (no fixes)

| Failure family | Producing/propagating path in current checkout | Hypothesis and confidence |
| --- | --- | --- |
| IoError / EMFILE | host/socket/watch.rs:84–97 ← runtime/execution/child_wait.rs:36–51 ← execution/model.rs:187–196 | High: native path-watch fan-out exhausts small fd budget. Medium: dominant historical cause; no historical fd census. |
| ProviderError | core/wire/responses.rs:55,117,165; anthropic.rs:122; chat.rs:57,156 → engine/stream.rs:128 → engine/model.rs:160–176 | High: decoder maps provider error/failure to generic name. Low: whether missing replay items caused it; provider details absent. |
| TransportFailed / LookupFailed / RequestTimeout | host/http/stream.rs:64,195–209,369–387 (deadline/transport/DNS adapter) → engine/stream.rs → engine/model.rs:141–176 | Medium: transport/network/DNS interruption, possibly shared outage. Not enough detail to exclude resource pressure or deadline tuning. |
| HttpStatus | engine/stream.rs:143; engine/model.rs:405 | High: observed HTTP 503/507 backend/service problems, and one 401 auth rejection. No recorded malformed-request 4xx. |
| IncompleteResponse | core/wire/anthropic.rs:63–74; responses.rs:74,225,316; chat.rs:93,227 | High for Anthropic samples: explicit provider stop at output limit, not broken tool replay. Nonretryable semantic finish by design. |
| InvalidResponseIndex | core/wire.rs:532 | Medium: inconsistent streaming response item index; one recorded occurrence. Cannot tell malformed provider stream from decoder bug without event payload. |
| ProjectionChanged / ProjectionChangedTool | Historical crates/runtime/src/owner/read.rs:210:22 (from recorded at); current core/history.rs:44–48,355–378; runtime/owner/resident.rs:324,414 | Medium: a concurrent edit/read invalidated projection coordinates; surfaced during child result retrieval. Current production code contains no literal ProjectionChanged producer; exact historical producer is identified by the recorded at, not reproducible from this checkout. No definitive interleaving recorded. |
| Cancelled / ToolCancelled | host/cancel.rs cancellation checks; engine/model.rs:194–215; engine input completion → core/record.rs:125–139 | High: cancellation classification, often intentional; not evidence of a durability defect or specific keypress. |
| CommandNonzero | host/executor.rs:321,948,983 → core/conversation.rs:562–618 | High: shell command exited nonzero; searches/checks may intentionally do so. Not automatically lh failures. |
| ServerFailed | host/mcp.rs:658–679 → runtime/execution/tools.rs:334–350 | High: MCP server start/protocol/exit failure (examples exit 1). Low on actual server cause: promised stderr logs all empty. |
| ToolTimeout | host/executor.rs:498,712 → core/conversation.rs:562–574 | High: bounded command time limit; whether user expectations or bad timeout default cannot be inferred. |
| ChildBusy | engine/children.rs:105 (busy admission); runtime/execution/agents.rs:334; core/conversation.rs:762–804 | High: attempting another send to a busy child is rejected; may indicate poor tool ergonomics. Not proof child was stuck. |
| InvalidToolArguments / ArgumentsTooLarge / ToolSkipped | core/conversation.rs:16,438–451,758–815; runtime/execution/tools.rs validation | High: invalid combinations/unknown child/oversized generated JSON repaired to {}; ordinary validation, with potential usability cost. |
| InvalidViewOutput | host/media.rs:29–40; runtime/execution/tools.rs:410–437 | High: mixed/nonmedia stdout sent with view=true; data examples show text preceding PNG/JPEG. |
| SummaryToolCall (live) | engine/compaction.rs:86–90,136–151 | High: model called a tool during summary-only request; rollback expected. Not a lost conversation log. |
| Live display warning | runtime/live.rs:24–28,147+ | High: bounded streaming display truncation; current code uses in-memory caps rather than durable UI journal. |

Line numbers refer to this worktree; recorded historical `at` locations are preserved in the examples when available. A source trace identifies the class producer, not proof the current revision shares every historical bug. No code or configuration was modified.

## 6. Usage patterns and interaction-journal gaps

### Session length, work shape, and compaction

**All sessions:** turns n=620; min 1.00; median 2.00; p90 5.00; max 87.00; typed user-message records n=620; min 1.00; median 2.00; p90 5.00; max 91.00; recorded invocation wall time seconds n=620; min 0.00; median 403.32; p90 3,387.44; max 89,974.89; lifetime span hours n=620; min 0.00; median 0.17; p90 6.44; max 45.88; billed prompt tokens n=620; min 0.00; median 1,281,437.50; p90 13,441,593.00; max 353,092,619.00; completion tokens n=620; min 0.00; median 18,909.00; p90 130,737.00; max 1,890,813.00; compact prompts/session n=620; min 0.00; median 0.00; p90 1.00; max 30.00.

**Roots:** turns n=100; min 1.00; median 3.00; p90 20.00; max 79.00; typed user-message records n=100; min 1.00; median 3.00; p90 20.00; max 91.00; recorded invocation wall time seconds n=100; min 0.86; median 275.65; p90 10,604.33; max 89,974.89; lifetime span hours n=100; min 0.00; median 0.15; p90 11.47; max 45.88; billed prompt tokens n=100; min 0.00; median 474,477.00; p90 32,077,857.00; max 353,092,619.00; completion tokens n=100; min 0.00; median 11,568.00; p90 231,959.00; max 1,691,380.00; compact prompts/session n=100; min 0.00; median 0.00; p90 2.00; max 21.00.

**Children:** turns n=520; min 1.00; median 2.00; p90 4.00; max 87.00; typed user-message records n=520; min 1.00; median 2.00; p90 4.00; max 87.00; recorded invocation wall time seconds n=520; min 0.00; median 418.07; p90 2,756.06; max 44,282.20; lifetime span hours n=520; min 0.00; median 0.17; p90 5.37; max 44.58; billed prompt tokens n=520; min 1,316.00; median 1,461,543.00; p90 12,643,239.00; max 283,002,689.00; completion tokens n=520; min 8.00; median 19,620.50; p90 120,146.00; max 1,890,813.00; compact prompts/session n=520; min 0.00; median 0.00; p90 1.00; max 30.00.

Prompt-token totals sum reported usage on every attempt, including failed attempts where accounting survived; they are **not** distinct user text or context-window length. Summed done.ms across parallel children double-counts overlapping real time; lifetime spans include idle gaps. No session-close duration is recorded.

Direct child fan-out over root sessions: n=100; min 0.00; median 0.00; p90 10.00; max 112.00. Largest parent fan-outs:

| Parent | Direct children | Child dispatch records | Compact prompts |
| --- | --- | --- | --- |
| 3hsqmjb8 | 112 | 249 | 4 |
| bjxs5g6s | 91 | 219 | 21 |
| m86d7t6w | 42 | 61 | 1 |
| mtrk4kfv | 36 | 63 | 3 |
| zc6b2p9m | 33 | 60 | 4 |
| kfj3nfzk | 31 | 48 | 16 |
| 0rthybm2 | 26 | 63 | 2 |
| 7ewadqnt | 17 | 33 | 2 |
| rnsqv66v | 17 | 23 | 0 |
| w1gkpspz | 14 | 24 | 2 |

### Tools, policies, and recorded commands

Tool-call mix: `{'agent': 3015, 'shell': 43172, 'mcp': 599}`. Policy decisions: `{'allow': 46121, 'ask': 616}`. Approval fields: `{'None': 46121, 'allow_once': 612, 'cancelled': 4}`. Approval-required done outcomes: 0. These are durable decisions, not counts of approval-dialog impressions or approval keystrokes. Accepted records: 1059; typed message records: 2208; dispatch records: 1439. Typed child prompts mostly originate from parents, not human typing.

Slash-command invocations are **not reliably recorded as commands**: settings/frame/edit/compact entries retain effects, not necessarily which command/menu/key produced them. No exact slash-command use ranking is defensible. `/compact`, `/name`, `/profile`, `/effort`, `/shell`, edits and rewind can sometimes be inferred from effects, but that is not command telemetry. Raw command-looking text in user prompts can be pasted examples rather than executed UI commands.

### Actual endpoint/model and accounting mix

| Endpoint | Model | Attempts | Failed attempts | Prompt tokens | Completion tokens | Estimated USD |
| --- | --- | --- | --- | --- | --- | --- |
| chatgpt.com | gpt-6.1-sol | 27267 | 330 | 2902552304 | 21880238 | 1008.2820 |
| api.anthropic.com | claude-opus-5-5 | 13299 | 32 | 1572103852 | 11036011 | 816.2397 |
| api.anthropic.com | claude-fable-5-2 | 1179 | 38 | 141389951 | 1772752 | 162.8952 |
| api.anthropic.com | claude-haiku-5-5 | 709 | 5 | 35162785 | 838602 | 1.6655 |
| chatgpt.com | gpt-6-luna | 131 | 0 | 5231130 | 46912 | 0.4234 |
| 10.53.41.21 | selfhost-ai | 114 | 0 | 6971679 | 70314 | 0.0000 |
| api.anthropic.com | claude-sonnet-5-5 | 1 | 0 | 2008 | 8 | 0.0081 |

Aggregate usage fields: `{'prompt_tokens': 4663413709, 'completion_tokens': 35644837, 'cached_tokens': 4353016641, 'cache_write_tokens': 43534951, 'cache_write_1h_tokens': 41335341, 'reasoning_tokens': 10244986}`. Sum of persisted `cost_usd_estimate`: **$1,989.5139**; attempts with estimate 42185 / 42700. Estimates use historical profile rate snapshots, not invoice reconciliation (in particular chatgpt.com subscription endpoint estimates are not evidence of incremental cash charges); usage/cost missing on failed streams means this may undercount spend. Provider-reported cost, if present in usage fields, is shown separately in the aggregate rather than added blindly to estimates.

### What is already measured, versus missing

Recorded: session creation, turn start, done duration (usually completion timestamp), accepted input on newer formats, assistant/tool text, tool calls/results/status/duration/output bytes, policy/approval decision, child dispatch, frame model/endpoint, request attempts/status/retry delay/bytes/body hash, usage/cost estimates, output/answer timing ranges, some speed/trace configuration, and historical streaming state transitions. These permit backend latency and recovery analysis, **not** a faithful interaction timeline.

| Not durably recorded / not reconstructable | Minimum local journal evidence needed |
| --- | --- |
| Keys and input editing | Semantic action + UI surface; optional coarse key category, never raw key/text recording by default. |
| Slash commands and command palette/menu use | Action name, source (typed/palette/menu/shortcut), opened/selected/dismissed, success/failure. |
| Session switches, tabs, windows and viewport navigation | Pseudonymous view/window ID, session ID, attach/detach/focus/switch, scroll/history expand actions; not screen contents. |
| Aborted actions / cancelled dialogs / drafts | Action begin/end/cancel with reason; distinguish user cancel from process stop/network drop. |
| Approval presentation and deliberation | Prompt displayed/resolved timestamps, rule/call identity, chosen decision, no secret arguments. |
| Spinners/timers after state change | Owner run/turn ID + state version, transition emitted/received/rendered, monotonic elapsed base, terminal disposition. |
| Error dialogs and retries | Stable error correlation ID, class/safe provider code/parameter, surface shown/dismissed, user retry versus automatic retry. |
| End-to-end perceived latency | Input submitted/accepted, queue start, request start, first event/text, first render, completion/render timestamps, monotonic clock + wall anchor. |
| Crash/disconnect attribution | Process/build/incarnation, safe exit reason, heartbeat or bounded activity snapshot, lost-event counter, last terminal state. |
| Compaction provenance and old-history access | Explicit automatic/manual trigger, source boundary, old/new message counts, rollback/completion, archival-history opened, projection generation. |
| Replay omission diagnosis | Count and safe reason for omitted provider state/thinking; provider request ID/error code; no signed/encrypted payloads or credentials. |
| Historical fd/resource pressure | Periodic/threshold fd counts by type, configured fd soft limit, child watch paths/count and active child count on EMFILE. |

Journal design implication: append a small versioned, bounded, local-only semantic-action stream with rotation/retention, monotonic timestamps, build/runtime/view/run correlation and dropped-event counters. No provider calls, raw keystrokes, prompt copies, tokens, API keys, or payload dumps are needed. Keep UI action journals separate from authoritative conversation logs so logging cannot block execution or mutate provider context. Disclose recording controls; do not mistake inferred edits for explicit user intent.

## 7. Ranked improvement opportunities (evidence, not fixes)

1. **Fd-budget native watches and high-fan-out child waits.** One exact EMFILE at watch registration, 256 default limit, and large measured child trees make this the strongest robustness lead. Resource diagnostics matter more than deleting empty lock files.

2. **Keep an archival-history view distinct from active model context.** Append logs retain pre-compaction records, but edits replace the visible projection. User-visible disappearance is a product/representation problem even without disk loss.

3. **Persist safe provider diagnostics.** 164 generic ProviderError records cannot explain malformed replay versus backend failure. Safe code/parameter/request-ID/omission reason beats an opaque class and hash.

4. **Make format-version durability an explicit product policy.** All 620 historical logs fail the current version gate; do not label that corruption, but provide a clear supported archival/read-only strategy or documented prior-build access.

5. **Surface recovery and cancellations honestly.** Automatic retries recover many errors; raw error frequency overstates terminal failures. Separate cancel, command exit, recoverable attempt, terminal turn, and session reuse in UI/journal.

6. **Audit MCP stderr retention at startup failure.** 27 ServerFailed tool results point to logs that are all empty; investigate whether there truly was no stderr versus cleanup/logging timing.

7. **Give compaction/state transitions durable correlation.** Compact events, projection edits, live states and done records live on different surfaces; replaying a spinner complaint currently requires inference.

8. **Improve agent-tool and oversized-argument ergonomics.** Busy-child and invalid combination errors plus 64 KiB repairs are measurable wasted round trips.

9. **Retention/space visibility.** Tens of thousands of saved outputs plus legacy live sidecars consume substantial local space; distinguish durable evidence retention from disposable streaming debris without erasing recoverable history.

## Limits, verification, and handoff

Read-only checks performed: header/version census; complete JSONL decode; active edit-index replay; structural started/done scan; error classification across conversation and live logs; inventory reconciliation; ps/lsof process/ownership/fd snapshots; shell/launchd limit queries; source traces. No cargo build/test/full suite: research-only with no code changes, as requested. Snapshot scans can differ slightly as the ongoing overhaul appends evidence. Configuration contents, credentials, arbitrary binary output/media, UI screen state, historical process limits/fds and provider-side request logs were not available/read; those exclusions bound conclusions. Exact user retries, key/menu activity, historical spinner correctness and specific missing-state provider rejection root causes remain unmeasurable.

### Appendix A — complete session population

All entries below have a valid JSON header but fail current format=17 at physical line 1. `open` means latest started has no subsequent done, not necessarily dead. Times UTC. Child nesting is encoded in the session ID.

| Session ID | v | Bytes | Lines | Turns | Compact prompts | Final open | Created UTC |
| --- | --- | --- | --- | --- | --- | --- | --- |
| crew-sonnet-upgrade-smoke-20261019/agents/smoke | 9 | 6379 | 8 | 1 | 0 | False | 2026-10-19T10:14:28+00:00 |
| crew-sonnet-upgrade-smoke-20261019 | 9 | 18521 | 17 | 1 | 0 | False | 2026-10-19T10:14:21+00:00 |
| 0rthybm2/agents/audit-builder | 9 | 951746 | 140 | 3 | 0 | False | 2026-10-19T11:53:00+00:00 |
| 0rthybm2/agents/bench-facts | 9 | 133597 | 30 | 1 | 0 | False | 2026-10-19T10:06:44+00:00 |
| 0rthybm2/agents/config-builder | 9 | 1074316 | 309 | 3 | 0 | False | 2026-10-19T11:52:44+00:00 |
| 0rthybm2/agents/config-scout | 9 | 175922 | 60 | 1 | 0 | False | 2026-10-19T11:50:47+00:00 |
| 0rthybm2/agents/correctness-review | 9 | 2146486 | 536 | 4 | 1 | False | 2026-10-19T12:17:59+00:00 |
| 0rthybm2/agents/cost-policy-correctness | 9 | 273797 | 55 | 3 | 0 | False | 2026-10-19T13:26:08+00:00 |
| 0rthybm2/agents/cost-policy-design | 9 | 179019 | 51 | 2 | 0 | False | 2026-10-19T13:26:15+00:00 |
| 0rthybm2/agents/cost-policy-plan | 9 | 36769 | 9 | 1 | 0 | False | 2026-10-19T13:22:01+00:00 |
| 0rthybm2/agents/design | 9 | 430786 | 138 | 1 | 0 | False | 2026-10-19T11:51:17+00:00 |
| 0rthybm2/agents/design-review | 9 | 694430 | 231 | 4 | 0 | False | 2026-10-19T12:18:06+00:00 |
| 0rthybm2/agents/efficiency-correctness | 9 | 911673 | 201 | 4 | 0 | False | 2026-10-19T10:43:05+00:00 |
| 0rthybm2/agents/efficiency-design | 9 | 409492 | 128 | 3 | 0 | False | 2026-10-19T10:43:15+00:00 |
| 0rthybm2/agents/effort-facts | 9 | 159915 | 66 | 1 | 0 | False | 2026-10-19T10:17:11+00:00 |
| 0rthybm2/agents/model-receipts | 9 | 140493 | 40 | 1 | 0 | False | 2026-10-19T10:07:52+00:00 |
| 0rthybm2/agents/openbench-longcoding | 9 | 394758 | 120 | 2 | 1 | False | 2026-10-19T10:33:26+00:00 |
| 0rthybm2/agents/openbench-terminal-swe | 9 | 355966 | 106 | 2 | 1 | False | 2026-10-19T10:33:13+00:00 |
| 0rthybm2/agents/review-session-facts | 9 | 185112 | 48 | 1 | 0 | False | 2026-10-19T10:33:00+00:00 |
| 0rthybm2/agents/runtime-scout | 9 | 255157 | 92 | 1 | 0 | False | 2026-10-19T11:50:51+00:00 |
| 0rthybm2/agents/security-review | 9 | 1697646 | 363 | 5 | 1 | False | 2026-10-19T12:18:14+00:00 |
| 0rthybm2/agents/session-audit-plan-critique | 9 | 121059 | 34 | 3 | 0 | False | 2026-10-19T11:06:12+00:00 |
| 0rthybm2/agents/session-audit-plan-review | 9 | 484253 | 91 | 6 | 0 | False | 2026-10-19T11:17:29+00:00 |
| 0rthybm2/agents/setup-plan | 9 | 234328 | 78 | 1 | 0 | False | 2026-10-19T10:08:17+00:00 |
| 0rthybm2/agents/tracing-config-review | 9 | 58677 | 33 | 2 | 0 | False | 2026-10-19T13:16:49+00:00 |
| 0rthybm2/agents/upgrade-correctness | 9 | 713841 | 231 | 4 | 0 | False | 2026-10-19T10:16:44+00:00 |
| 0rthybm2/agents/upgrade-design | 9 | 329529 | 118 | 3 | 0 | False | 2026-10-19T10:16:52+00:00 |
| 0rthybm2/agents/workflow-plan2 | 9 | 107363 | 22 | 1 | 0 | False | 2026-10-19T10:36:53+00:00 |
| 0rthybm2 | 9 | 5338650 | 1823 | 20 | 2 | False | 2026-10-19T10:01:39+00:00 |
| 0w9my8q9 | 10 | 15026 | 15 | 2 | 0 | False | 2026-10-23T06:48:23+00:00 |
| 0yjj29ja | 16 | 55323 | 61 | 4 | 0 | False | 2026-11-10T16:45:11+00:00 |
| 13784yjc | 9 | 27797 | 13 | 1 | 0 | False | 2026-10-21T11:00:16+00:00 |
| 204b2mmf/agents/bulk-pr-refinement | 16 | 636877 | 82 | 2 | 0 | False | 2026-11-10T10:11:02+00:00 |
| 204b2mmf/agents/bulk-slack-followups | 16 | 435109 | 172 | 2 | 0 | False | 2026-11-10T10:11:02+00:00 |
| 204b2mmf/agents/prs | 16 | 121813 | 32 | 2 | 0 | False | 2026-11-10T09:54:22+00:00 |
| 204b2mmf | 16 | 1265531 | 415 | 6 | 0 | False | 2026-11-10T09:51:48+00:00 |
| 23m4d9g7 | 16 | 22682 | 29 | 2 | 0 | False | 2026-11-09T14:50:07+00:00 |
| 2kzv3pta | 15 | 27641 | 30 | 1 | 0 | False | 2026-11-03T13:58:03+00:00 |
| 2tm5w4s2/agents/compaction | 16 | 670404 | 151 | 1 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2/agents/evidence | 16 | 464484 | 82 | 1 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2/agents/front | 16 | 564314 | 71 | 1 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2/agents/runtime | 16 | 697735 | 99 | 1 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2/agents/ux | 16 | 654003 | 130 | 2 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2/agents/web | 16 | 502999 | 151 | 1 | 0 | True | 2026-11-12T08:23:26+00:00 |
| 2tm5w4s2 | 16 | 238400 | 74 | 2 | 0 | True | 2026-11-12T08:11:58+00:00 |
| 328seckz/agents/queue-design | 10 | 381315 | 105 | 3 | 0 | False | 2026-10-23T12:05:04+00:00 |
| 328seckz/agents/send-now-backend | 10 | 1179161 | 274 | 2 | 0 | False | 2026-10-23T12:11:01+00:00 |
| 328seckz/agents/send-now-opus-review | 10 | 627147 | 221 | 1 | 0 | False | 2026-10-23T12:25:43+00:00 |
| 328seckz/agents/send-now-sol-review | 10 | 770456 | 239 | 1 | 0 | False | 2026-10-23T12:25:43+00:00 |
| 328seckz/agents/spinner-review | 10 | 375218 | 95 | 2 | 0 | False | 2026-10-23T11:59:23+00:00 |
| 328seckz | 10 | 1494417 | 482 | 1 | 0 | False | 2026-10-23T11:44:32+00:00 |
| 3h0hkbk9 | 9 | 12929 | 8 | 1 | 0 | False | 2026-10-21T09:36:11+00:00 |
| 3hmc5b57 | 16 | 158116 | 78 | 3 | 0 | False | 2026-11-10T09:13:56+00:00 |
| 3hsqmjb8/agents/accessor | 16 | 516336 | 114 | 1 | 0 | False | 2026-11-11T14:13:18+00:00 |
| 3hsqmjb8/agents/ada-vale-links | 16 | 2963334 | 674 | 10 | 1 | False | 2026-11-11T08:11:53+00:00 |
| 3hsqmjb8/agents/alloc-b | 16 | 2145954 | 384 | 5 | 0 | False | 2026-11-11T22:59:02+00:00 |
| 3hsqmjb8/agents/alloc-lab | 16 | 1629568 | 366 | 5 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/arenas | 16 | 567299 | 147 | 3 | 0 | False | 2026-11-11T16:11:25+00:00 |
| 3hsqmjb8/agents/build-research | 16 | 632644 | 97 | 2 | 0 | False | 2026-11-11T21:18:35+00:00 |
| 3hsqmjb8/agents/bulk-lab | 16 | 3262653 | 513 | 3 | 1 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/campaign2 | 16 | 173929 | 49 | 1 | 0 | False | 2026-11-11T14:13:58+00:00 |
| 3hsqmjb8/agents/campaign3 | 16 | 166102 | 76 | 2 | 0 | False | 2026-11-11T14:17:47+00:00 |
| 3hsqmjb8/agents/campaign4 | 16 | 251829 | 85 | 2 | 0 | False | 2026-11-11T14:22:57+00:00 |
| 3hsqmjb8/agents/cand3 | 16 | 351968 | 95 | 3 | 0 | False | 2026-11-11T16:11:25+00:00 |
| 3hsqmjb8/agents/cand3-b | 16 | 103943 | 45 | 2 | 0 | False | 2026-11-11T16:27:47+00:00 |
| 3hsqmjb8/agents/cand3-c | 16 | 585764 | 206 | 1 | 0 | False | 2026-11-11T16:29:39+00:00 |
| 3hsqmjb8/agents/cand3-d | 16 | 723733 | 196 | 1 | 0 | False | 2026-11-11T16:41:13+00:00 |
| 3hsqmjb8/agents/cand3-e | 16 | 180150 | 65 | 1 | 0 | False | 2026-11-11T16:53:00+00:00 |
| 3hsqmjb8/agents/cand3-f | 16 | 254453 | 77 | 1 | 0 | False | 2026-11-11T16:57:03+00:00 |
| 3hsqmjb8/agents/cand3-g | 16 | 154353 | 59 | 1 | 0 | False | 2026-11-11T17:57:51+00:00 |
| 3hsqmjb8/agents/cand3b | 16 | 1322400 | 329 | 2 | 0 | False | 2026-11-11T16:53:00+00:00 |
| 3hsqmjb8/agents/cand3b-eval | 16 | 152269 | 58 | 1 | 0 | False | 2026-11-11T18:13:24+00:00 |
| 3hsqmjb8/agents/cand4-a | 16 | 511945 | 130 | 1 | 0 | False | 2026-11-11T20:45:20+00:00 |
| 3hsqmjb8/agents/cand4-b | 16 | 513535 | 122 | 1 | 0 | False | 2026-11-11T20:55:03+00:00 |
| 3hsqmjb8/agents/cand4-c | 16 | 529110 | 106 | 1 | 0 | False | 2026-11-11T21:04:05+00:00 |
| 3hsqmjb8/agents/caps-lab | 16 | 2894277 | 461 | 5 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/capture-lab | 16 | 2815025 | 355 | 3 | 0 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/cleanup-notes | 16 | 284360 | 70 | 1 | 0 | False | 2026-11-11T13:04:14+00:00 |
| 3hsqmjb8/agents/closures | 16 | 524859 | 94 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/comptime | 16 | 1095951 | 250 | 1 | 0 | False | 2026-11-11T21:18:35+00:00 |
| 3hsqmjb8/agents/conc | 16 | 643224 | 154 | 1 | 0 | False | 2026-11-11T20:22:36+00:00 |
| 3hsqmjb8/agents/consolidate | 16 | 836151 | 249 | 2 | 0 | False | 2026-11-11T13:44:49+00:00 |
| 3hsqmjb8/agents/copies | 16 | 513303 | 161 | 2 | 0 | False | 2026-11-11T14:13:18+00:00 |
| 3hsqmjb8/agents/correct-lab | 16 | 3589014 | 615 | 5 | 1 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/diag-lab | 16 | 2438745 | 636 | 5 | 0 | False | 2026-11-11T22:41:15+00:00 |
| 3hsqmjb8/agents/docs-draft | 16 | 191660 | 45 | 2 | 0 | False | 2026-11-11T13:04:14+00:00 |
| 3hsqmjb8/agents/dod-lab | 16 | 3094490 | 517 | 5 | 1 | False | 2026-11-11T23:06:18+00:00 |
| 3hsqmjb8/agents/enumerate | 16 | 334011 | 98 | 1 | 0 | False | 2026-11-11T19:48:48+00:00 |
| 3hsqmjb8/agents/enumerate2 | 16 | 197624 | 54 | 1 | 0 | False | 2026-11-11T20:13:13+00:00 |
| 3hsqmjb8/agents/enumerate3 | 16 | 486559 | 98 | 1 | 0 | False | 2026-11-11T20:22:36+00:00 |
| 3hsqmjb8/agents/errors | 16 | 765395 | 188 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/exhaustive | 16 | 101681 | 33 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/facts-check | 16 | 227185 | 53 | 1 | 0 | False | 2026-11-11T11:45:09+00:00 |
| 3hsqmjb8/agents/fnvals | 16 | 497081 | 106 | 1 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/generics | 16 | 604785 | 153 | 2 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/goose-link | 16 | 2251584 | 430 | 6 | 1 | False | 2026-11-11T08:11:53+00:00 |
| 3hsqmjb8/agents/hardcases-b | 16 | 2841643 | 467 | 3 | 0 | False | 2026-11-11T22:50:35+00:00 |
| 3hsqmjb8/agents/hardcases-c | 16 | 2577612 | 353 | 3 | 1 | False | 2026-11-11T22:51:22+00:00 |
| 3hsqmjb8/agents/hardcases-lab | 16 | 1919333 | 354 | 3 | 0 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/hylo-design | 16 | 1019861 | 226 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/hylo-repo | 16 | 749698 | 258 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/hylocases | 16 | 924535 | 194 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/incr-lab | 16 | 2428424 | 509 | 4 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/interfaces-lab | 16 | 2622048 | 517 | 3 | 1 | False | 2026-11-11T22:39:59+00:00 |
| 3hsqmjb8/agents/interop | 16 | 388882 | 86 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/interop-lab | 16 | 2514340 | 492 | 5 | 1 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/iter | 16 | 835071 | 206 | 1 | 0 | False | 2026-11-11T20:22:36+00:00 |
| 3hsqmjb8/agents/lab-acct | 16 | 399032 | 141 | 2 | 0 | False | 2026-11-11T11:22:25+00:00 |
| 3hsqmjb8/agents/lab-final | 16 | 778015 | 255 | 3 | 0 | False | 2026-11-11T10:53:50+00:00 |
| 3hsqmjb8/agents/lab-fuzz | 16 | 61241 | 41 | 2 | 0 | False | 2026-11-11T09:40:33+00:00 |
| 3hsqmjb8/agents/lab-note | 16 | 233743 | 69 | 2 | 0 | False | 2026-11-11T11:38:00+00:00 |
| 3hsqmjb8/agents/lab-note2 | 16 | 417039 | 77 | 2 | 0 | False | 2026-11-11T14:30:55+00:00 |
| 3hsqmjb8/agents/lab-note3 | 16 | 222975 | 57 | 2 | 0 | False | 2026-11-11T15:53:46+00:00 |
| 3hsqmjb8/agents/lab-note4 | 16 | 144968 | 37 | 2 | 0 | False | 2026-11-11T18:16:51+00:00 |
| 3hsqmjb8/agents/lab-note5 | 16 | 560799 | 125 | 2 | 0 | False | 2026-11-11T20:45:20+00:00 |
| 3hsqmjb8/agents/lab-note6 | 16 | 1427003 | 392 | 7 | 0 | False | 2026-11-11T22:20:48+00:00 |
| 3hsqmjb8/agents/lab-note7 | 16 | 2185656 | 461 | 7 | 1 | False | 2026-11-11T22:59:02+00:00 |
| 3hsqmjb8/agents/lab-study | 16 | 209875 | 78 | 1 | 0 | False | 2026-11-11T11:22:25+00:00 |
| 3hsqmjb8/agents/lab-test | 16 | 1124697 | 300 | 3 | 0 | False | 2026-11-11T09:43:13+00:00 |
| 3hsqmjb8/agents/lean-lab | 16 | 1977791 | 358 | 3 | 0 | False | 2026-11-11T22:50:35+00:00 |
| 3hsqmjb8/agents/modes-lab | 16 | 3243359 | 361 | 3 | 1 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/modules-lab | 16 | 2589754 | 440 | 3 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/native | 16 | 902620 | 285 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/native-cand4 | 16 | 1356416 | 307 | 2 | 0 | False | 2026-11-11T21:18:35+00:00 |
| 3hsqmjb8/agents/native2 | 16 | 1401031 | 273 | 2 | 0 | False | 2026-11-11T20:45:20+00:00 |
| 3hsqmjb8/agents/numbers-lab | 16 | 2406905 | 313 | 5 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/parsplit | 16 | 493859 | 122 | 1 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/perf | 16 | 268472 | 58 | 1 | 0 | False | 2026-11-11T13:44:49+00:00 |
| 3hsqmjb8/agents/pipelines-lab | 16 | 2800188 | 610 | 3 | 1 | False | 2026-11-11T22:42:39+00:00 |
| 3hsqmjb8/agents/places | 16 | 727915 | 170 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/places2 | 16 | 675880 | 142 | 1 | 0 | False | 2026-11-11T20:22:36+00:00 |
| 3hsqmjb8/agents/ports-rust | 16 | 295109 | 66 | 1 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/ports-zig | 16 | 279395 | 74 | 1 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/proof-lab | 16 | 2624705 | 370 | 3 | 0 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/qbe-lab | 16 | 2635792 | 577 | 3 | 1 | False | 2026-11-11T22:34:43+00:00 |
| 3hsqmjb8/agents/rectypes | 16 | 557920 | 171 | 3 | 0 | False | 2026-11-11T16:11:25+00:00 |
| 3hsqmjb8/agents/reflect | 16 | 475072 | 102 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/rules-spec | 16 | 240051 | 64 | 2 | 0 | False | 2026-11-11T16:11:25+00:00 |
| 3hsqmjb8/agents/rules-spec2 | 16 | 200504 | 66 | 1 | 0 | False | 2026-11-11T18:16:51+00:00 |
| 3hsqmjb8/agents/scanloop | 16 | 605529 | 108 | 1 | 0 | False | 2026-11-11T21:41:03+00:00 |
| 3hsqmjb8/agents/sendable-b | 16 | 2445300 | 391 | 4 | 0 | False | 2026-11-11T22:54:11+00:00 |
| 3hsqmjb8/agents/sendable-lab | 16 | 689577 | 153 | 1 | 0 | False | 2026-11-11T22:39:59+00:00 |
| 3hsqmjb8/agents/stack-notes | 16 | 243164 | 70 | 1 | 0 | False | 2026-11-11T13:04:14+00:00 |
| 3hsqmjb8/agents/stack-proto | 16 | 199235 | 54 | 1 | 0 | False | 2026-11-11T13:04:14+00:00 |
| 3hsqmjb8/agents/stack3 | 16 | 492477 | 138 | 1 | 0 | False | 2026-11-11T15:17:03+00:00 |
| 3hsqmjb8/agents/std2 | 16 | 1016716 | 225 | 2 | 0 | False | 2026-11-11T15:17:03+00:00 |
| 3hsqmjb8/agents/stdcore | 16 | 805588 | 222 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/structure | 16 | 830262 | 178 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/structure-lab | 16 | 478147 | 78 | 1 | 0 | False | 2026-11-11T21:18:35+00:00 |
| 3hsqmjb8/agents/surface | 16 | 1196199 | 205 | 2 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/syntax-a | 16 | 2892633 | 468 | 3 | 1 | False | 2026-11-11T23:02:34+00:00 |
| 3hsqmjb8/agents/syntax-b | 16 | 1705068 | 470 | 5 | 0 | False | 2026-11-11T23:02:34+00:00 |
| 3hsqmjb8/agents/syntax-c | 16 | 2733956 | 408 | 3 | 0 | False | 2026-11-11T23:03:21+00:00 |
| 3hsqmjb8/agents/talk | 16 | 404029 | 74 | 1 | 0 | False | 2026-11-11T14:05:38+00:00 |
| 3hsqmjb8/agents/threads-lab | 16 | 1990265 | 385 | 5 | 0 | False | 2026-11-11T22:22:57+00:00 |
| 3hsqmjb8/agents/trusted | 16 | 405411 | 113 | 2 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/twopass | 16 | 509433 | 102 | 1 | 0 | False | 2026-11-11T21:18:35+00:00 |
| 3hsqmjb8/agents/typekernel | 16 | 823790 | 206 | 1 | 0 | False | 2026-11-11T19:45:26+00:00 |
| 3hsqmjb8/agents/typekernel2 | 16 | 862350 | 166 | 1 | 0 | False | 2026-11-11T20:22:36+00:00 |
| 3hsqmjb8/agents/types-meta | 16 | 551155 | 78 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/unsafe-evidence | 16 | 824801 | 218 | 1 | 0 | False | 2026-11-11T19:10:46+00:00 |
| 3hsqmjb8/agents/usage | 16 | 428772 | 116 | 1 | 0 | False | 2026-11-11T15:17:03+00:00 |
| 3hsqmjb8/agents/views-struct | 16 | 658420 | 130 | 1 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/views-sugar | 16 | 264032 | 93 | 2 | 0 | False | 2026-11-11T13:24:48+00:00 |
| 3hsqmjb8/agents/zig-links | 16 | 1741037 | 270 | 6 | 0 | False | 2026-11-11T08:11:53+00:00 |
| 3hsqmjb8 | 16 | 6189549 | 2490 | 32 | 4 | False | 2026-11-11T08:10:59+00:00 |
| 3pd9zrnr | 9 | 189491 | 59 | 2 | 0 | False | 2026-10-19T13:12:03+00:00 |
| 46wnt6n7 | 12 | 8588 | 8 | 1 | 0 | False | 2026-10-31T13:09:04+00:00 |
| 4ce4rm9j/agents/closure-audit | 12 | 22824407 | 3365 | 80 | 13 | False | 2026-10-31T13:48:55+00:00 |
| 4ce4rm9j/agents/m21 | 12 | 49773943 | 8173 | 78 | 26 | False | 2026-10-31T13:48:13+00:00 |
| 4ce4rm9j/agents/m22-design | 12 | 33362136 | 5236 | 86 | 19 | False | 2026-10-31T13:48:33+00:00 |
| 4ce4rm9j/agents/m23-design | 12 | 53503262 | 8330 | 87 | 30 | False | 2026-10-31T14:26:57+00:00 |
| 4ce4rm9j | 12 | 32621766 | 7595 | 33 | 16 | False | 2026-10-31T13:43:05+00:00 |
| 4fc5rhre | 9 | 12955 | 8 | 1 | 0 | False | 2026-10-21T18:26:28+00:00 |
| 4gm8986h | 10 | 15049 | 15 | 2 | 0 | False | 2026-10-23T06:49:15+00:00 |
| 4jp5yxwf | 9 | 156934 | 67 | 3 | 0 | False | 2026-10-19T14:12:05+00:00 |
| 4mwzzq5q | 16 | 8147 | 10 | 1 | 0 | False | 2026-11-10T09:46:11+00:00 |
| 5grj0k0t | 16 | 195959 | 147 | 8 | 0 | False | 2026-11-10T21:30:39+00:00 |
| 5ygpachs | 10 | 99294 | 63 | 3 | 0 | False | 2026-10-23T07:20:15+00:00 |
| 695g7w8y | 9 | 127691 | 45 | 1 | 0 | False | 2026-10-21T18:26:39+00:00 |
| 6me9gkra/agents/design-audit | 15 | 1053662 | 271 | 3 | 0 | False | 2026-11-05T19:13:17+00:00 |
| 6me9gkra/agents/primitive-design | 15 | 905839 | 127 | 3 | 0 | False | 2026-11-05T19:13:47+00:00 |
| 6me9gkra/agents/runtime-research | 15 | 654122 | 128 | 3 | 0 | False | 2026-11-05T19:13:33+00:00 |
| 6me9gkra/agents/sandbox-research | 15 | 642883 | 306 | 1 | 0 | False | 2026-11-05T19:38:16+00:00 |
| 6me9gkra | 15 | 1355976 | 479 | 6 | 0 | False | 2026-11-05T19:11:48+00:00 |
| 6ps5f6r7 | 14 | 79810 | 37 | 2 | 0 | False | 2026-11-01T15:42:19+00:00 |
| 6sgske5t/agents/badge-review | 9 | 158710 | 31 | 1 | 0 | False | 2026-10-19T13:49:41+00:00 |
| 6sgske5t | 9 | 139341 | 68 | 2 | 0 | False | 2026-10-19T13:47:08+00:00 |
| 6v6wetgm | 16 | 385614 | 212 | 5 | 0 | False | 2026-11-11T09:54:12+00:00 |
| 7d7fe32r | 9 | 381133 | 113 | 6 | 0 | False | 2026-10-21T18:33:55+00:00 |
| 7ewadqnt/agents/checkpoint-checks | 9 | 210998 | 91 | 3 | 0 | False | 2026-10-21T13:46:27+00:00 |
| 7ewadqnt/agents/checkpoint-scope | 9 | 331299 | 73 | 1 | 0 | False | 2026-10-21T13:47:05+00:00 |
| 7ewadqnt/agents/handoff-opus | 9 | 210506 | 61 | 2 | 0 | False | 2026-10-21T13:33:00+00:00 |
| 7ewadqnt/agents/handoff-sol | 9 | 368645 | 103 | 2 | 0 | False | 2026-10-21T13:33:00+00:00 |
| 7ewadqnt/agents/lifecycle-opus | 9 | 198867 | 55 | 3 | 0 | False | 2026-10-21T12:57:27+00:00 |
| 7ewadqnt/agents/lifecycle-sol | 9 | 371577 | 77 | 3 | 0 | False | 2026-10-21T12:57:27+00:00 |
| 7ewadqnt/agents/refactor-opus | 9 | 289110 | 101 | 2 | 0 | False | 2026-10-21T13:14:26+00:00 |
| 7ewadqnt/agents/refactor-sol | 9 | 455206 | 99 | 2 | 0 | False | 2026-10-21T13:14:26+00:00 |
| 7ewadqnt/agents/remote-design-opus | 9 | 313037 | 95 | 2 | 0 | False | 2026-10-21T11:10:35+00:00 |
| 7ewadqnt/agents/remote-design-sol | 9 | 586325 | 87 | 1 | 0 | False | 2026-10-21T11:10:26+00:00 |
| 7ewadqnt/agents/shared-control-critique | 9 | 337285 | 91 | 3 | 0 | False | 2026-10-21T11:27:39+00:00 |
| 7ewadqnt/agents/shared-control-sol | 9 | 702057 | 79 | 2 | 0 | False | 2026-10-21T11:27:49+00:00 |
| 7ewadqnt/agents/spawn-measurement-review | 9 | 292383 | 50 | 1 | 0 | False | 2026-10-21T14:13:31+00:00 |
| 7ewadqnt/agents/storage-context | 9 | 416890 | 58 | 1 | 1 | False | 2026-10-21T11:01:52+00:00 |
| 7ewadqnt/agents/tests-audit-context | 9 | 806858 | 145 | 2 | 2 | False | 2026-10-21T11:01:34+00:00 |
| 7ewadqnt/agents/transport-context | 9 | 783105 | 94 | 2 | 1 | False | 2026-10-21T11:01:21+00:00 |
| 7ewadqnt/agents/ui-context | 9 | 914388 | 84 | 1 | 1 | False | 2026-10-21T11:01:27+00:00 |
| 7ewadqnt | 9 | 4123056 | 1147 | 18 | 2 | False | 2026-10-21T11:00:57+00:00 |
| 80ejqg1j/agents/slack-investigator | 16 | 309261 | 147 | 4 | 0 | False | 2026-11-11T09:50:01+00:00 |
| 80ejqg1j | 16 | 61450 | 54 | 3 | 0 | False | 2026-11-11T09:49:51+00:00 |
| 889hxt55 | 15 | 293422 | 104 | 1 | 0 | False | 2026-11-06T09:44:02+00:00 |
| 8vxhz8jh | 12 | 336523 | 116 | 3 | 0 | False | 2026-10-30T14:49:51+00:00 |
| 9efaz0ew | 15 | 1885758 | 796 | 4 | 1 | False | 2026-11-03T13:40:28+00:00 |
| ayd5cwka/agents/dnd-preview | 16 | 155061 | 46 | 1 | 0 | False | 2026-11-11T08:23:16+00:00 |
| ayd5cwka | 16 | 273064 | 126 | 4 | 0 | False | 2026-11-11T08:17:33+00:00 |
| b5rb3tf1/agents/native-driver | 12 | 484338 | 69 | 1 | 0 | False | 2026-11-02T00:37:40+00:00 |
| b5rb3tf1/agents/native-review | 12 | 470859 | 99 | 2 | 0 | False | 2026-11-02T00:47:49+00:00 |
| b5rb3tf1/agents/native-runner | 12 | 462863 | 62 | 2 | 0 | False | 2026-11-02T00:38:40+00:00 |
| b5rb3tf1/agents/native-sorts | 12 | 404096 | 53 | 1 | 0 | False | 2026-11-02T00:37:13+00:00 |
| b5rb3tf1/agents/native-tests | 12 | 752403 | 131 | 3 | 0 | False | 2026-11-02T00:39:30+00:00 |
| b5rb3tf1/agents/sorting-algorithms | 12 | 351970 | 55 | 2 | 0 | False | 2026-11-01T23:49:57+00:00 |
| b5rb3tf1/agents/sorting-review | 12 | 394635 | 63 | 2 | 0 | False | 2026-11-01T23:58:00+00:00 |
| b5rb3tf1/agents/sorting-tests | 12 | 786676 | 157 | 3 | 0 | False | 2026-11-01T23:50:09+00:00 |
| b5rb3tf1 | 12 | 1937676 | 421 | 9 | 0 | False | 2026-11-01T23:42:38+00:00 |
| bjxs5g6s/agents/agent-compaction-papers | 9 | 193294 | 59 | 2 | 0 | False | 2026-10-21T18:30:37+00:00 |
| bjxs5g6s/agents/approval-sync-review | 9 | 231545 | 49 | 1 | 0 | False | 2026-10-22T18:07:29+00:00 |
| bjxs5g6s/agents/atlas-review-sol | 9 | 468820 | 115 | 2 | 0 | False | 2026-10-23T11:31:48+00:00 |
| bjxs5g6s/agents/big-design-opus | 9 | 321559 | 93 | 2 | 0 | False | 2026-10-23T08:12:29+00:00 |
| bjxs5g6s/agents/big-runtime-scout | 9 | 855779 | 114 | 1 | 0 | False | 2026-10-23T08:05:55+00:00 |
| bjxs5g6s/agents/big-test-scout | 9 | 550551 | 87 | 1 | 0 | False | 2026-10-23T08:07:48+00:00 |
| bjxs5g6s/agents/big-transport-scout | 9 | 586584 | 141 | 1 | 0 | False | 2026-10-23T08:05:55+00:00 |
| bjxs5g6s/agents/browser-qualification | 9 | 614117 | 145 | 3 | 0 | False | 2026-10-23T00:37:13+00:00 |
| bjxs5g6s/agents/compaction-design | 9 | 409258 | 115 | 1 | 0 | False | 2026-10-21T15:00:55+00:00 |
| bjxs5g6s/agents/compaction-eval-builder | 9 | 1481366 | 183 | 3 | 0 | False | 2026-10-22T11:38:38+00:00 |
| bjxs5g6s/agents/compaction-eval-design | 9 | 198107 | 57 | 1 | 0 | False | 2026-10-22T11:33:21+00:00 |
| bjxs5g6s/agents/compaction-media-builder | 9 | 781584 | 227 | 1 | 0 | False | 2026-10-22T20:29:00+00:00 |
| bjxs5g6s/agents/compaction-opus | 9 | 317051 | 137 | 2 | 0 | False | 2026-10-21T15:19:08+00:00 |
| bjxs5g6s/agents/compaction-papers | 9 | 151725 | 47 | 2 | 0 | False | 2026-10-21T15:41:37+00:00 |
| bjxs5g6s/agents/compaction-quality-design | 9 | 186243 | 51 | 1 | 0 | False | 2026-10-22T20:25:02+00:00 |
| bjxs5g6s/agents/compaction-quality-disposition | 9 | 31320 | 9 | 1 | 0 | False | 2026-10-23T02:12:38+00:00 |
| bjxs5g6s/agents/compaction-sol | 9 | 602339 | 81 | 1 | 0 | False | 2026-10-21T15:18:55+00:00 |
| bjxs5g6s/agents/confinement-bootstrap-critique | 9 | 43847 | 9 | 1 | 0 | False | 2026-10-22T05:58:28+00:00 |
| bjxs5g6s/agents/control-owner-builder | 9 | 684224 | 100 | 2 | 0 | False | 2026-10-22T18:17:14+00:00 |
| bjxs5g6s/agents/control-review-opus | 9 | 586856 | 185 | 2 | 0 | False | 2026-10-22T18:39:08+00:00 |
| bjxs5g6s/agents/control-review-sol | 9 | 793555 | 129 | 2 | 0 | False | 2026-10-22T18:38:59+00:00 |
| bjxs5g6s/agents/dependency-scout | 9 | 102011 | 41 | 1 | 0 | False | 2026-10-21T15:19:19+00:00 |
| bjxs5g6s/agents/fd-facts | 9 | 151167 | 43 | 1 | 0 | False | 2026-10-22T15:36:29+00:00 |
| bjxs5g6s/agents/fd-hygiene-builder | 9 | 644696 | 87 | 2 | 0 | False | 2026-10-22T15:33:56+00:00 |
| bjxs5g6s/agents/fd-hygiene-design | 9 | 62995 | 21 | 3 | 0 | False | 2026-10-22T14:51:42+00:00 |
| bjxs5g6s/agents/fd-review-opus | 9 | 451109 | 163 | 2 | 0 | False | 2026-10-22T17:23:58+00:00 |
| bjxs5g6s/agents/fd-review-sol | 9 | 527082 | 129 | 2 | 0 | False | 2026-10-22T17:23:58+00:00 |
| bjxs5g6s/agents/foundation-opus | 9 | 372452 | 189 | 3 | 0 | False | 2026-10-21T15:40:48+00:00 |
| bjxs5g6s/agents/foundation-sol | 9 | 607372 | 129 | 2 | 0 | False | 2026-10-21T15:40:35+00:00 |
| bjxs5g6s/agents/guidance-opus | 9 | 125438 | 63 | 2 | 0 | False | 2026-10-21T15:02:19+00:00 |
| bjxs5g6s/agents/guidance-sol | 9 | 233550 | 89 | 2 | 0 | False | 2026-10-21T15:02:11+00:00 |
| bjxs5g6s/agents/host-contract-critique | 9 | 157890 | 27 | 1 | 0 | False | 2026-10-21T15:41:53+00:00 |
| bjxs5g6s/agents/http-candidates | 9 | 835414 | 315 | 1 | 0 | False | 2026-10-21T17:10:19+00:00 |
| bjxs5g6s/agents/inbound-final-opus | 9 | 297554 | 109 | 2 | 0 | False | 2026-10-22T07:33:23+00:00 |
| bjxs5g6s/agents/inbound-final-sol | 9 | 558537 | 115 | 2 | 0 | False | 2026-10-22T07:33:17+00:00 |
| bjxs5g6s/agents/inbound-framing-design | 9 | 152570 | 39 | 1 | 0 | False | 2026-10-22T07:12:18+00:00 |
| bjxs5g6s/agents/inbound-http-evaluation | 9 | 1301219 | 255 | 2 | 0 | False | 2026-10-22T05:57:16+00:00 |
| bjxs5g6s/agents/isolation-next-boundary | 9 | 192070 | 25 | 2 | 0 | False | 2026-10-22T15:35:35+00:00 |
| bjxs5g6s/agents/late-log-design | 9 | 251286 | 80 | 1 | 0 | False | 2026-10-21T18:44:23+00:00 |
| bjxs5g6s/agents/late-log-review-opus | 9 | 310048 | 129 | 2 | 0 | False | 2026-10-21T19:07:29+00:00 |
| bjxs5g6s/agents/late-log-review-sol | 9 | 572294 | 115 | 2 | 0 | False | 2026-10-21T19:07:22+00:00 |
| bjxs5g6s/agents/lean-approvals-builder | 9 | 524036 | 85 | 1 | 0 | False | 2026-10-23T06:48:33+00:00 |
| bjxs5g6s/agents/lean-review-opus | 9 | 500553 | 207 | 2 | 0 | False | 2026-10-23T07:14:41+00:00 |
| bjxs5g6s/agents/lean-review-sol | 9 | 772238 | 113 | 2 | 0 | False | 2026-10-23T07:14:41+00:00 |
| bjxs5g6s/agents/live-child-spending | 9 | 691203 | 93 | 1 | 0 | False | 2026-10-22T20:07:05+00:00 |
| bjxs5g6s/agents/owner-decisions-opus | 9 | 355926 | 90 | 4 | 0 | False | 2026-10-22T11:05:34+00:00 |
| bjxs5g6s/agents/owner-decisions-sol | 9 | 304049 | 73 | 4 | 0 | False | 2026-10-22T11:05:34+00:00 |
| bjxs5g6s/agents/paste-boundary-opus | 9 | 151901 | 55 | 1 | 0 | False | 2026-10-21T18:11:45+00:00 |
| bjxs5g6s/agents/paste-boundary-sol | 9 | 298894 | 69 | 1 | 0 | False | 2026-10-21T18:11:45+00:00 |
| bjxs5g6s/agents/phase34-opus-review | 9 | 430121 | 139 | 2 | 0 | False | 2026-10-21T17:42:39+00:00 |
| bjxs5g6s/agents/phase34-sol-review | 9 | 881347 | 109 | 2 | 0 | False | 2026-10-21T17:42:39+00:00 |
| bjxs5g6s/agents/phone-entry-binary-tests | 9 | 2311118 | 351 | 7 | 1 | False | 2026-10-22T20:23:09+00:00 |
| bjxs5g6s/agents/phone-entry-design | 9 | 211702 | 53 | 1 | 0 | False | 2026-10-22T20:04:14+00:00 |
| bjxs5g6s/agents/provider-branches | 9 | 253877 | 73 | 1 | 0 | False | 2026-10-21T15:54:09+00:00 |
| bjxs5g6s/agents/provider-fixtures | 9 | 669072 | 120 | 2 | 0 | False | 2026-10-21T16:04:24+00:00 |
| bjxs5g6s/agents/provider-opus | 9 | 850183 | 315 | 4 | 0 | False | 2026-10-21T15:57:13+00:00 |
| bjxs5g6s/agents/provider-sol | 9 | 1204879 | 289 | 3 | 0 | False | 2026-10-21T15:57:13+00:00 |
| bjxs5g6s/agents/reference-opus-review | 9 | 527524 | 239 | 2 | 0 | False | 2026-10-21T17:57:03+00:00 |
| bjxs5g6s/agents/reference-sol-review | 9 | 800168 | 213 | 2 | 0 | False | 2026-10-21T17:57:03+00:00 |
| bjxs5g6s/agents/release-gate-opus | 9 | 465893 | 213 | 3 | 0 | False | 2026-10-23T06:13:50+00:00 |
| bjxs5g6s/agents/release-gate-sol | 9 | 497551 | 123 | 3 | 0 | False | 2026-10-23T06:13:37+00:00 |
| bjxs5g6s/agents/release-record-facts | 9 | 164613 | 57 | 1 | 0 | False | 2026-10-23T06:12:37+00:00 |
| bjxs5g6s/agents/requirements-scout | 9 | 189449 | 31 | 1 | 0 | False | 2026-10-21T14:57:59+00:00 |
| bjxs5g6s/agents/revised-runtime-design | 9 | 49046 | 9 | 1 | 0 | False | 2026-10-21T17:03:28+00:00 |
| bjxs5g6s/agents/runtime-builder | 9 | 9802008 | 1605 | 14 | 5 | False | 2026-10-22T19:28:35+00:00 |
| bjxs5g6s/agents/runtime-contract-critique | 9 | 244517 | 35 | 2 | 0 | False | 2026-10-22T08:38:29+00:00 |
| bjxs5g6s/agents/runtime-contract-opus | 9 | 266514 | 69 | 2 | 0 | False | 2026-10-21T17:14:28+00:00 |
| bjxs5g6s/agents/runtime-environment | 9 | 1160366 | 131 | 2 | 0 | False | 2026-10-22T19:28:49+00:00 |
| bjxs5g6s/agents/runtime-guidance-sol | 9 | 174317 | 33 | 1 | 0 | False | 2026-10-21T17:14:28+00:00 |
| bjxs5g6s/agents/runtime-next-design | 9 | 162897 | 39 | 1 | 0 | False | 2026-10-21T17:43:09+00:00 |
| bjxs5g6s/agents/runtime-seams-facts | 9 | 501376 | 162 | 3 | 1 | False | 2026-10-22T08:37:46+00:00 |
| bjxs5g6s/agents/runtime-size-opus | 9 | 300503 | 123 | 4 | 0 | False | 2026-10-23T06:33:31+00:00 |
| bjxs5g6s/agents/runtime-size-sol | 9 | 428586 | 69 | 1 | 0 | False | 2026-10-23T06:33:20+00:00 |
| bjxs5g6s/agents/runtime-target-review-opus | 9 | 618125 | 183 | 4 | 0 | False | 2026-10-22T10:09:35+00:00 |
| bjxs5g6s/agents/runtime-target-review-sol | 9 | 838810 | 139 | 4 | 0 | False | 2026-10-22T10:09:28+00:00 |
| bjxs5g6s/agents/saved-env-eval-review-opus | 9 | 850062 | 305 | 4 | 0 | False | 2026-10-22T14:40:07+00:00 |
| bjxs5g6s/agents/saved-env-eval-review-sol | 9 | 1259681 | 253 | 3 | 0 | False | 2026-10-22T14:39:59+00:00 |
| bjxs5g6s/agents/saved-environment-design | 9 | 190645 | 44 | 2 | 0 | False | 2026-10-22T11:23:40+00:00 |
| bjxs5g6s/agents/saved-environment-tests | 9 | 583784 | 179 | 1 | 0 | False | 2026-10-22T11:27:09+00:00 |
| bjxs5g6s/agents/session-worker-builder | 9 | 1462200 | 359 | 1 | 0 | False | 2026-10-23T08:19:20+00:00 |
| bjxs5g6s/agents/shared-browser-builder | 9 | 7000035 | 1144 | 12 | 3 | False | 2026-10-22T19:44:44+00:00 |
| bjxs5g6s/agents/shared-integration-review-opus | 9 | 1758071 | 565 | 6 | 0 | False | 2026-10-22T21:46:22+00:00 |
| bjxs5g6s/agents/shared-integration-review-sol | 9 | 3435193 | 636 | 5 | 2 | False | 2026-10-22T21:46:04+00:00 |
| bjxs5g6s/agents/shared-runtime-binary-tests | 9 | 2217129 | 360 | 5 | 1 | False | 2026-10-22T19:29:13+00:00 |
| bjxs5g6s/agents/shared-runtime-design | 9 | 1101550 | 227 | 10 | 0 | False | 2026-10-22T18:13:13+00:00 |
| bjxs5g6s/agents/spawn-wall-measure-review | 9 | 249524 | 53 | 1 | 0 | False | 2026-10-21T18:36:07+00:00 |
| bjxs5g6s/agents/terminal-candidate-facts | 9 | 134284 | 57 | 1 | 0 | False | 2026-10-21T17:50:32+00:00 |
| bjxs5g6s/agents/width-candidate | 9 | 757781 | 193 | 2 | 0 | False | 2026-10-21T17:10:45+00:00 |
| bjxs5g6s/agents/width-design-opus | 9 | 66737 | 27 | 1 | 0 | False | 2026-10-21T17:23:22+00:00 |
| bjxs5g6s/agents/worker-review-opus | 9 | 1108728 | 263 | 4 | 0 | False | 2026-10-23T08:55:31+00:00 |
| bjxs5g6s/agents/worker-review-sol | 9 | 935337 | 136 | 3 | 0 | False | 2026-10-23T08:55:31+00:00 |
| bjxs5g6s | 9 | 38560215 | 9621 | 28 | 21 | False | 2026-10-21T14:54:25+00:00 |
| caeajhzq | 12 | 300922 | 112 | 3 | 0 | False | 2026-10-30T23:56:09+00:00 |
| csr2dhy0 | 15 | 178067 | 107 | 2 | 0 | False | 2026-11-05T16:45:20+00:00 |
| cx4edjhh | 15 | 173533 | 84 | 3 | 0 | False | 2026-11-03T14:30:20+00:00 |
| cxvs9a86/agents/res-comptime | 16 | 1066870 | 195 | 3 | 0 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/res-concurrency | 16 | 1688489 | 280 | 4 | 1 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/res-core | 16 | 1315749 | 177 | 3 | 0 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/res-generics | 16 | 1603227 | 352 | 3 | 0 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/res-ir | 16 | 1337121 | 192 | 3 | 0 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/res-refs | 16 | 2129046 | 343 | 3 | 2 | False | 2026-11-10T19:11:20+00:00 |
| cxvs9a86/agents/rev-compiler | 16 | 1954739 | 529 | 3 | 1 | False | 2026-11-10T18:49:30+00:00 |
| cxvs9a86/agents/rev-effects | 16 | 1683375 | 275 | 3 | 0 | False | 2026-11-10T18:49:30+00:00 |
| cxvs9a86/agents/rev-governance | 16 | 1604547 | 262 | 4 | 0 | False | 2026-11-10T18:49:30+00:00 |
| cxvs9a86/agents/rev-safety | 16 | 1474963 | 251 | 3 | 0 | False | 2026-11-10T18:49:30+00:00 |
| cxvs9a86 | 16 | 1777619 | 549 | 22 | 2 | False | 2026-11-10T17:42:21+00:00 |
| d62dt5zm/agents/figma-design | 16 | 523507 | 144 | 1 | 0 | False | 2026-11-10T14:25:28+00:00 |
| d62dt5zm/agents/jira-jql-md | 16 | 11411 | 14 | 1 | 0 | False | 2026-11-10T13:53:15+00:00 |
| d62dt5zm/agents/jira-misc | 16 | 94582 | 65 | 2 | 0 | False | 2026-11-10T13:53:15+00:00 |
| d62dt5zm/agents/jira-retry | 16 | 52600 | 52 | 3 | 0 | False | 2026-11-10T13:50:56+00:00 |
| d62dt5zm/agents/jira-rovo | 16 | 67735 | 28 | 1 | 0 | False | 2026-11-10T13:53:15+00:00 |
| d62dt5zm/agents/pr-9968-review | 16 | 332260 | 94 | 1 | 0 | False | 2026-11-10T15:42:00+00:00 |
| d62dt5zm/agents/slack-design | 16 | 80173 | 63 | 2 | 0 | False | 2026-11-10T13:33:50+00:00 |
| d62dt5zm | 16 | 1946059 | 996 | 22 | 1 | False | 2026-11-10T13:33:24+00:00 |
| das0cq7k/agents/prompt-opus-review | 9 | 147079 | 45 | 2 | 0 | False | 2026-10-19T13:56:34+00:00 |
| das0cq7k/agents/prompt-sol-review | 9 | 108523 | 38 | 3 | 0 | False | 2026-10-19T13:56:06+00:00 |
| das0cq7k | 9 | 266943 | 113 | 2 | 0 | False | 2026-10-19T13:52:37+00:00 |
| e1c280mx/agents/native-research | 9 | 950300 | 219 | 3 | 0 | False | 2026-10-22T18:38:29+00:00 |
| e1c280mx/agents/overlay-research | 9 | 472357 | 205 | 4 | 0 | False | 2026-10-22T18:38:34+00:00 |
| e1c280mx | 9 | 488261 | 199 | 5 | 0 | False | 2026-10-22T18:33:24+00:00 |
| ecf6ggvt | 9 | 1111595 | 406 | 10 | 0 | False | 2026-10-21T09:54:26+00:00 |
| fcsxz0cq/agents/voice-boundary-review | 12 | 451044 | 73 | 1 | 0 | False | 2026-11-01T11:06:38+00:00 |
| fcsxz0cq | 12 | 343832 | 61 | 1 | 0 | False | 2026-11-01T11:06:10+00:00 |
| fzswq046/agents/garden-review | 15 | 261042 | 126 | 1 | 0 | False | 2026-11-05T22:03:48+00:00 |
| fzswq046/agents/rewrite-plan-review | 15 | 668697 | 192 | 3 | 0 | False | 2026-11-05T22:29:17+00:00 |
| fzswq046/agents/rust-docs | 15 | 476891 | 102 | 1 | 0 | False | 2026-11-06T08:48:51+00:00 |
| fzswq046/agents/rust-filesystem-review | 15 | 644759 | 97 | 2 | 0 | False | 2026-11-06T08:59:36+00:00 |
| fzswq046/agents/rust-html | 15 | 721633 | 109 | 2 | 0 | False | 2026-11-06T08:42:54+00:00 |
| fzswq046/agents/rust-output | 15 | 1327366 | 113 | 2 | 0 | False | 2026-11-06T08:43:06+00:00 |
| fzswq046/agents/rust-render-review | 15 | 763708 | 136 | 3 | 0 | False | 2026-11-06T08:56:03+00:00 |
| fzswq046/agents/rust-source | 15 | 1254065 | 117 | 2 | 0 | False | 2026-11-06T08:42:40+00:00 |
| fzswq046/agents/rust-tests | 15 | 490601 | 102 | 1 | 0 | False | 2026-11-06T08:45:21+00:00 |
| fzswq046 | 15 | 2099711 | 863 | 5 | 0 | False | 2026-11-05T22:02:47+00:00 |
| h0hhjajs | 10 | 492882 | 103 | 2 | 0 | False | 2026-10-23T13:58:41+00:00 |
| hr6s9s2j | 10 | 187603 | 65 | 1 | 0 | False | 2026-10-23T11:23:35+00:00 |
| hz75dxvs | 15 | 126265 | 53 | 2 | 0 | False | 2026-11-05T16:55:23+00:00 |
| k77d35ws | 16 | 101054 | 64 | 3 | 0 | False | 2026-11-11T16:57:12+00:00 |
| ke20128r | 16 | 230869 | 83 | 2 | 0 | False | 2026-11-10T22:10:09+00:00 |
| kfj3nfzk/agents/c-front | 14 | 1459539 | 649 | 3 | 1 | False | 2026-11-02T22:24:25+00:00 |
| kfj3nfzk/agents/c-runtime | 14 | 695565 | 252 | 1 | 0 | False | 2026-11-02T21:46:22+00:00 |
| kfj3nfzk/agents/c-views | 14 | 1864008 | 619 | 1 | 1 | False | 2026-11-02T22:24:56+00:00 |
| kfj3nfzk/agents/cancel-two-step | 14 | 996438 | 486 | 2 | 0 | False | 2026-11-02T19:52:23+00:00 |
| kfj3nfzk/agents/distill-eng | 14 | 213754 | 76 | 1 | 0 | False | 2026-11-02T18:50:37+00:00 |
| kfj3nfzk/agents/distill-history | 14 | 264337 | 120 | 1 | 0 | False | 2026-11-02T18:50:37+00:00 |
| kfj3nfzk/agents/distill-plan | 14 | 340879 | 106 | 1 | 0 | False | 2026-11-02T18:50:37+00:00 |
| kfj3nfzk/agents/distill-usage | 14 | 241931 | 74 | 1 | 0 | False | 2026-11-02T18:50:37+00:00 |
| kfj3nfzk/agents/f-flakes | 14 | 2277471 | 1128 | 2 | 1 | False | 2026-11-03T00:00:38+00:00 |
| kfj3nfzk/agents/r-net | 14 | 318937 | 136 | 1 | 0 | False | 2026-11-02T23:31:26+00:00 |
| kfj3nfzk/agents/r-text | 14 | 305725 | 128 | 1 | 0 | False | 2026-11-02T23:31:26+00:00 |
| kfj3nfzk/agents/reload-parity | 14 | 654316 | 233 | 2 | 0 | False | 2026-11-02T19:53:37+00:00 |
| kfj3nfzk/agents/rt-tests-dedup | 14 | 519484 | 222 | 1 | 0 | False | 2026-11-02T16:07:07+00:00 |
| kfj3nfzk/agents/s-front | 14 | 518443 | 178 | 1 | 0 | False | 2026-11-02T21:02:47+00:00 |
| kfj3nfzk/agents/s-layers | 14 | 357184 | 156 | 1 | 0 | False | 2026-11-02T21:02:47+00:00 |
| kfj3nfzk/agents/s-transport | 14 | 168009 | 64 | 1 | 0 | False | 2026-11-02T21:02:47+00:00 |
| kfj3nfzk/agents/shell-research | 14 | 279520 | 110 | 1 | 0 | False | 2026-11-03T12:07:00+00:00 |
| kfj3nfzk/agents/shell-review | 14 | 187268 | 72 | 1 | 0 | False | 2026-11-03T11:52:05+00:00 |
| kfj3nfzk/agents/simplify-front-tui | 14 | 605747 | 218 | 1 | 0 | False | 2026-11-02T15:35:48+00:00 |
| kfj3nfzk/agents/simplify-host-serve | 14 | 552584 | 226 | 1 | 0 | False | 2026-11-02T15:35:48+00:00 |
| kfj3nfzk/agents/simplify-runtime | 14 | 610178 | 120 | 1 | 0 | False | 2026-11-02T15:35:48+00:00 |
| kfj3nfzk/agents/study-engine | 14 | 2035114 | 947 | 7 | 1 | False | 2026-11-02T16:54:23+00:00 |
| kfj3nfzk/agents/study-ui-core | 14 | 2249275 | 851 | 5 | 1 | False | 2026-11-02T16:54:23+00:00 |
| kfj3nfzk/agents/t-binary | 14 | 2515627 | 505 | 1 | 1 | False | 2026-11-02T21:01:43+00:00 |
| kfj3nfzk/agents/t-core | 14 | 2462501 | 543 | 1 | 1 | False | 2026-11-02T21:07:07+00:00 |
| kfj3nfzk/agents/t-front | 14 | 2363371 | 493 | 1 | 1 | False | 2026-11-02T21:01:43+00:00 |
| kfj3nfzk/agents/t-host | 14 | 1308414 | 254 | 1 | 0 | False | 2026-11-02T21:07:07+00:00 |
| kfj3nfzk/agents/t-runtime | 14 | 2987616 | 618 | 1 | 2 | False | 2026-11-02T21:01:43+00:00 |
| kfj3nfzk/agents/t-serve | 14 | 2331202 | 750 | 2 | 1 | False | 2026-11-02T21:01:43+00:00 |
| kfj3nfzk/agents/t-tui | 14 | 5167969 | 1517 | 2 | 3 | False | 2026-11-02T21:01:43+00:00 |
| kfj3nfzk/agents/warming-research | 14 | 377273 | 140 | 1 | 0 | False | 2026-11-02T19:48:29+00:00 |
| kfj3nfzk | 14 | 19756324 | 10774 | 57 | 16 | False | 2026-11-02T10:25:21+00:00 |
| kn6f8e4h | 10 | 292613 | 118 | 7 | 0 | False | 2026-10-23T07:25:21+00:00 |
| m86d7t6w/agents/arch-scout | 12 | 437821 | 119 | 1 | 0 | False | 2026-10-31T00:02:32+00:00 |
| m86d7t6w/agents/architect | 12 | 2260534 | 325 | 5 | 1 | False | 2026-10-31T00:59:17+00:00 |
| m86d7t6w/agents/bug-cli | 12 | 2739642 | 951 | 2 | 2 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-core | 12 | 991307 | 267 | 1 | 0 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-runtime | 12 | 3701324 | 1319 | 3 | 2 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-tests | 12 | 716409 | 279 | 1 | 0 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-tools | 12 | 2357828 | 1059 | 2 | 1 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-tui | 12 | 3976227 | 1282 | 2 | 3 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-turn | 12 | 1970900 | 630 | 2 | 1 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/bug-warming | 12 | 1861827 | 515 | 2 | 1 | False | 2026-10-31T00:59:53+00:00 |
| m86d7t6w/agents/bug-web | 12 | 833572 | 197 | 1 | 0 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/caps | 12 | 3047728 | 1080 | 2 | 2 | False | 2026-10-31T00:41:58+00:00 |
| m86d7t6w/agents/claims-engine | 12 | 307129 | 137 | 1 | 0 | False | 2026-10-30T23:22:25+00:00 |
| m86d7t6w/agents/claims-host | 12 | 523909 | 287 | 1 | 0 | False | 2026-10-30T23:22:25+00:00 |
| m86d7t6w/agents/crates | 12 | 1475177 | 670 | 2 | 1 | False | 2026-10-31T00:41:58+00:00 |
| m86d7t6w/agents/dirty-slice | 12 | 202717 | 67 | 1 | 0 | False | 2026-10-30T23:22:25+00:00 |
| m86d7t6w/agents/dx | 12 | 2314684 | 1114 | 3 | 1 | False | 2026-10-31T00:41:58+00:00 |
| m86d7t6w/agents/executability | 12 | 221168 | 47 | 1 | 0 | False | 2026-10-30T23:22:25+00:00 |
| m86d7t6w/agents/impl-m00 | 12 | 520447 | 235 | 1 | 0 | False | 2026-10-31T01:51:06+00:00 |
| m86d7t6w/agents/impl-m01 | 12 | 356522 | 191 | 1 | 0 | False | 2026-10-31T02:01:08+00:00 |
| m86d7t6w/agents/impl-m02 | 12 | 1525532 | 510 | 1 | 1 | False | 2026-10-31T02:07:54+00:00 |
| m86d7t6w/agents/impl-m03 | 12 | 941244 | 416 | 1 | 0 | False | 2026-10-31T02:33:55+00:00 |
| m86d7t6w/agents/impl-m04 | 12 | 640462 | 289 | 1 | 0 | False | 2026-10-31T02:52:08+00:00 |
| m86d7t6w/agents/impl-m05 | 12 | 2888987 | 1404 | 1 | 2 | False | 2026-10-31T03:02:50+00:00 |
| m86d7t6w/agents/impl-m06 | 12 | 1358374 | 614 | 1 | 1 | False | 2026-10-31T03:53:41+00:00 |
| m86d7t6w/agents/impl-m07 | 12 | 2717283 | 1169 | 2 | 2 | False | 2026-10-31T04:44:37+00:00 |
| m86d7t6w/agents/journal-scout | 12 | 385526 | 155 | 1 | 0 | False | 2026-10-31T00:02:32+00:00 |
| m86d7t6w/agents/product | 12 | 538044 | 247 | 1 | 0 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/product-scout | 12 | 384452 | 129 | 1 | 0 | False | 2026-10-31T00:02:32+00:00 |
| m86d7t6w/agents/r5-accuracy | 12 | 522000 | 298 | 1 | 0 | False | 2026-10-31T00:16:38+00:00 |
| m86d7t6w/agents/r5-coherence | 12 | 384257 | 83 | 1 | 0 | False | 2026-10-31T00:16:38+00:00 |
| m86d7t6w/agents/rev-accuracy | 12 | 844081 | 375 | 1 | 0 | False | 2026-10-31T01:18:44+00:00 |
| m86d7t6w/agents/rev-coverage | 12 | 423478 | 107 | 1 | 0 | False | 2026-10-31T01:18:44+00:00 |
| m86d7t6w/agents/rev-exec | 12 | 521426 | 163 | 1 | 0 | False | 2026-10-31T01:18:44+00:00 |
| m86d7t6w/agents/rev-final | 12 | 380430 | 169 | 1 | 0 | False | 2026-10-31T01:44:08+00:00 |
| m86d7t6w/agents/rev-simplicity | 12 | 427368 | 81 | 1 | 0 | False | 2026-10-31T01:18:44+00:00 |
| m86d7t6w/agents/simplify-front | 12 | 788352 | 266 | 1 | 0 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/simplify-native | 12 | 2021451 | 874 | 2 | 1 | False | 2026-10-31T00:46:32+00:00 |
| m86d7t6w/agents/structure-scout | 12 | 532378 | 165 | 1 | 0 | False | 2026-10-31T00:02:32+00:00 |
| m86d7t6w/agents/tests-scout | 12 | 310024 | 107 | 1 | 0 | False | 2026-10-31T00:02:32+00:00 |
| m86d7t6w/agents/tuiperf | 12 | 3768376 | 1497 | 2 | 2 | False | 2026-10-31T00:41:58+00:00 |
| m86d7t6w/agents/uxperf | 12 | 3017340 | 1285 | 2 | 2 | False | 2026-10-31T00:41:58+00:00 |
| m86d7t6w | 12 | 2470322 | 1144 | 8 | 1 | False | 2026-10-30T23:20:11+00:00 |
| msx0vdcm | 9 | 152983 | 109 | 1 | 0 | False | 2026-10-22T07:54:45+00:00 |
| mtrk4kfv/agents/claude-helper-review | 16 | 600132 | 69 | 2 | 0 | False | 2026-11-09T12:32:21+00:00 |
| mtrk4kfv/agents/compat-adapter | 16 | 990259 | 159 | 3 | 0 | False | 2026-11-09T13:18:00+00:00 |
| mtrk4kfv/agents/compat-adapter-finish | 16 | 392346 | 66 | 1 | 0 | False | 2026-11-09T14:38:08+00:00 |
| mtrk4kfv/agents/compat-design-review | 16 | 426990 | 70 | 1 | 0 | False | 2026-11-09T13:20:59+00:00 |
| mtrk4kfv/agents/compat-http-session | 16 | 275159 | 117 | 2 | 0 | False | 2026-11-09T13:17:26+00:00 |
| mtrk4kfv/agents/compat-launch-review | 16 | 821309 | 97 | 2 | 0 | False | 2026-11-09T14:27:56+00:00 |
| mtrk4kfv/agents/compat-policy-review | 16 | 714086 | 122 | 1 | 0 | False | 2026-11-09T14:34:45+00:00 |
| mtrk4kfv/agents/fix-mcp-adapter-review | 16 | 707452 | 149 | 2 | 0 | False | 2026-11-09T15:36:45+00:00 |
| mtrk4kfv/agents/fix-mcp-auth-review | 16 | 839433 | 135 | 2 | 0 | False | 2026-11-09T15:35:40+00:00 |
| mtrk4kfv/agents/fix-mcp-cli-io-review | 16 | 664481 | 102 | 1 | 0 | False | 2026-11-09T15:35:56+00:00 |
| mtrk4kfv/agents/fix-mcp-remote-review | 16 | 1045583 | 140 | 3 | 0 | False | 2026-11-09T15:35:20+00:00 |
| mtrk4kfv/agents/latest-mcp-review-plan | 16 | 1415504 | 192 | 3 | 0 | False | 2026-11-09T09:11:19+00:00 |
| mtrk4kfv/agents/mcp-auth-research | 16 | 146866 | 38 | 1 | 0 | False | 2026-11-09T08:54:10+00:00 |
| mtrk4kfv/agents/mcp-cli-call | 16 | 1122337 | 231 | 4 | 0 | False | 2026-11-09T12:20:38+00:00 |
| mtrk4kfv/agents/mcp-final-adapter-review | 16 | 719716 | 113 | 2 | 0 | False | 2026-11-09T15:50:26+00:00 |
| mtrk4kfv/agents/mcp-final-io-review | 16 | 633134 | 85 | 2 | 0 | False | 2026-11-09T15:49:29+00:00 |
| mtrk4kfv/agents/mcp-final-security-review | 16 | 625719 | 106 | 3 | 0 | False | 2026-11-09T15:49:14+00:00 |
| mtrk4kfv/agents/mcp-independent-auth-security | 16 | 971679 | 84 | 1 | 0 | False | 2026-11-09T15:22:04+00:00 |
| mtrk4kfv/agents/mcp-independent-expert-review | 16 | 1181554 | 120 | 1 | 0 | False | 2026-11-09T15:21:12+00:00 |
| mtrk4kfv/agents/mcp-independent-protocol-review | 16 | 782058 | 182 | 1 | 0 | False | 2026-11-09T15:22:15+00:00 |
| mtrk4kfv/agents/mcp-keychain-adapter | 16 | 730952 | 85 | 2 | 0 | False | 2026-11-09T10:15:40+00:00 |
| mtrk4kfv/agents/mcp-lean-adapter-audit | 16 | 569930 | 90 | 1 | 0 | False | 2026-11-09T22:34:35+00:00 |
| mtrk4kfv/agents/mcp-lean-budget-implementation | 16 | 274784 | 42 | 1 | 0 | False | 2026-11-09T22:41:05+00:00 |
| mtrk4kfv/agents/mcp-lean-docs-implementation | 16 | 804259 | 105 | 2 | 0 | False | 2026-11-09T22:44:12+00:00 |
| mtrk4kfv/agents/mcp-lean-final-review | 16 | 1075992 | 129 | 2 | 0 | False | 2026-11-09T22:54:43+00:00 |
| mtrk4kfv/agents/mcp-lean-guard-implementation | 16 | 859951 | 118 | 1 | 0 | False | 2026-11-09T22:40:40+00:00 |
| mtrk4kfv/agents/mcp-lean-native-audit | 16 | 1162832 | 135 | 2 | 0 | False | 2026-11-09T22:34:09+00:00 |
| mtrk4kfv/agents/mcp-lean-scope-audit | 16 | 587578 | 74 | 1 | 0 | False | 2026-11-09T22:34:49+00:00 |
| mtrk4kfv/agents/mcp-onboarding-now | 16 | 455715 | 140 | 1 | 0 | False | 2026-11-09T10:53:47+00:00 |
| mtrk4kfv/agents/mcp-service-onboarding | 16 | 348023 | 66 | 1 | 0 | False | 2026-11-09T10:15:56+00:00 |
| mtrk4kfv/agents/mcp-services-research | 16 | 11268 | 13 | 1 | 0 | False | 2026-11-09T08:48:03+00:00 |
| mtrk4kfv/agents/mcp-static-headers | 16 | 439651 | 89 | 1 | 0 | False | 2026-11-09T12:30:35+00:00 |
| mtrk4kfv/agents/native-mcp | 16 | 1978719 | 287 | 4 | 0 | False | 2026-11-09T09:09:56+00:00 |
| mtrk4kfv/agents/oauth-onboarding-gaps | 16 | 864531 | 149 | 2 | 0 | False | 2026-11-09T11:09:09+00:00 |
| mtrk4kfv/agents/proxy-protocol-review | 16 | 235678 | 46 | 1 | 0 | False | 2026-11-09T13:08:20+00:00 |
| mtrk4kfv/agents/remote-mcp-implementation | 16 | 294414 | 64 | 2 | 0 | False | 2026-11-09T08:53:59+00:00 |
| mtrk4kfv | 16 | 8826225 | 2285 | 27 | 3 | False | 2026-11-09T08:42:58+00:00 |
| n31hm5dt/agents/activity-design | 10 | 213930 | 83 | 1 | 0 | False | 2026-10-23T13:43:12+00:00 |
| n31hm5dt/agents/footer-review | 10 | 185873 | 39 | 1 | 0 | False | 2026-10-23T13:40:11+00:00 |
| n31hm5dt | 10 | 799500 | 262 | 3 | 0 | False | 2026-10-23T13:35:59+00:00 |
| nm6wmp7p | 16 | 10500 | 17 | 2 | 0 | False | 2026-11-09T12:12:42+00:00 |
| nw19qkx5 | 9 | 210616 | 57 | 1 | 0 | False | 2026-10-21T09:39:19+00:00 |
| nymeq7sw/agents/quality-correctness | 9 | 812567 | 159 | 4 | 0 | False | 2026-10-19T10:12:27+00:00 |
| nymeq7sw/agents/quality-design | 9 | 347621 | 190 | 3 | 0 | False | 2026-10-19T10:12:35+00:00 |
| nymeq7sw | 9 | 736427 | 337 | 4 | 0 | False | 2026-10-19T10:10:36+00:00 |
| p73xygk2/agents/cmp-codex-cline | 15 | 374084 | 186 | 2 | 0 | False | 2026-11-05T21:21:18+00:00 |
| p73xygk2/agents/cmp-dsh-fx | 15 | 390878 | 152 | 1 | 0 | False | 2026-11-05T21:21:18+00:00 |
| p73xygk2/agents/cmp-pi-opencode | 15 | 281693 | 157 | 2 | 0 | False | 2026-11-05T21:21:18+00:00 |
| p73xygk2/agents/deep-research | 15 | 884023 | 306 | 1 | 0 | False | 2026-11-05T18:16:52+00:00 |
| p73xygk2/agents/r-code | 15 | 345617 | 156 | 1 | 0 | False | 2026-11-05T17:22:47+00:00 |
| p73xygk2/agents/r-codemode | 15 | 223933 | 70 | 1 | 0 | False | 2026-11-05T17:22:47+00:00 |
| p73xygk2/agents/r-interp | 15 | 199537 | 100 | 1 | 0 | False | 2026-11-05T17:22:47+00:00 |
| p73xygk2/agents/r-wasm | 15 | 145946 | 70 | 1 | 0 | False | 2026-11-05T17:22:47+00:00 |
| p73xygk2/agents/warm-build | 15 | 10702 | 14 | 1 | 0 | False | 2026-11-05T22:24:50+00:00 |
| p73xygk2 | 15 | 3853279 | 1677 | 38 | 2 | False | 2026-11-05T16:51:33+00:00 |
| psqger97 | 10 | 841274 | 368 | 11 | 1 | False | 2026-10-23T12:59:22+00:00 |
| q1j6hhqe/agents/pedantic-drag-review | 16 | 190841 | 38 | 1 | 0 | False | 2026-11-10T13:26:47+00:00 |
| q1j6hhqe | 16 | 294610 | 181 | 12 | 0 | False | 2026-11-10T13:09:39+00:00 |
| qdzmbfv8 | 9 | 12884 | 8 | 1 | 0 | False | 2026-10-21T18:27:58+00:00 |
| qn7dqgfm/agents/lh-map | 16 | 1906566 | 545 | 7 | 1 | False | 2026-11-10T16:52:44+00:00 |
| qn7dqgfm/agents/lit-arch | 16 | 168941 | 70 | 1 | 0 | False | 2026-11-10T17:31:36+00:00 |
| qn7dqgfm/agents/lit-code | 16 | 591422 | 278 | 1 | 0 | False | 2026-11-10T17:31:36+00:00 |
| qn7dqgfm/agents/lit-minimal | 16 | 465155 | 160 | 3 | 0 | False | 2026-11-10T17:31:36+00:00 |
| qn7dqgfm/agents/refs | 16 | 1614879 | 282 | 4 | 1 | False | 2026-11-10T16:52:44+00:00 |
| qn7dqgfm | 16 | 885217 | 307 | 8 | 0 | False | 2026-11-10T16:51:52+00:00 |
| rc9kzedc/agents/pnpm-setup | 16 | 108967 | 38 | 1 | 0 | False | 2026-11-11T08:43:06+00:00 |
| rc9kzedc/agents/visual-check | 16 | 293454 | 86 | 1 | 0 | False | 2026-11-11T08:46:02+00:00 |
| rc9kzedc | 16 | 432688 | 201 | 8 | 0 | False | 2026-11-11T08:33:58+00:00 |
| rnsqv66v/agents/core-review | 15 | 782933 | 109 | 2 | 0 | False | 2026-11-06T10:00:13+00:00 |
| rnsqv66v/agents/final-review | 15 | 598021 | 106 | 1 | 0 | False | 2026-11-06T10:09:01+00:00 |
| rnsqv66v/agents/integration-review | 15 | 555125 | 82 | 1 | 0 | False | 2026-11-06T10:00:27+00:00 |
| rnsqv66v/agents/integration-round2 | 15 | 804466 | 141 | 2 | 0 | False | 2026-11-06T10:04:41+00:00 |
| rnsqv66v/agents/review-disposable-1 | 15 | 453095 | 70 | 1 | 0 | False | 2026-11-06T11:44:36+00:00 |
| rnsqv66v/agents/review1 | 15 | 832302 | 106 | 1 | 0 | False | 2026-11-06T10:25:17+00:00 |
| rnsqv66v/agents/review2 | 15 | 754086 | 130 | 1 | 0 | False | 2026-11-06T10:33:23+00:00 |
| rnsqv66v/agents/review3 | 15 | 614974 | 94 | 1 | 0 | False | 2026-11-06T10:42:04+00:00 |
| rnsqv66v/agents/review4 | 15 | 516685 | 70 | 1 | 0 | False | 2026-11-06T10:46:11+00:00 |
| rnsqv66v/agents/simplify-docs | 15 | 171727 | 45 | 1 | 0 | False | 2026-11-06T11:42:08+00:00 |
| rnsqv66v/agents/simplify-files | 15 | 585910 | 127 | 2 | 0 | False | 2026-11-06T10:14:38+00:00 |
| rnsqv66v/agents/simplify-final | 15 | 460337 | 90 | 1 | 0 | False | 2026-11-06T10:19:50+00:00 |
| rnsqv66v/agents/simplify-html | 15 | 185707 | 42 | 1 | 0 | False | 2026-11-06T11:38:52+00:00 |
| rnsqv66v/agents/simplify-orchestration | 15 | 387097 | 70 | 1 | 0 | False | 2026-11-06T10:14:56+00:00 |
| rnsqv66v/agents/simplify-render | 15 | 439680 | 81 | 2 | 0 | False | 2026-11-06T10:14:33+00:00 |
| rnsqv66v/agents/simplify-round2 | 15 | 549245 | 101 | 2 | 0 | False | 2026-11-06T10:18:09+00:00 |
| rnsqv66v/agents/template-review | 15 | 875747 | 165 | 2 | 0 | False | 2026-11-06T10:00:18+00:00 |
| rnsqv66v | 15 | 2110625 | 897 | 16 | 0 | False | 2026-11-06T10:00:02+00:00 |
| rqe5wejk | 9 | 715029 | 162 | 3 | 0 | False | 2026-10-21T09:18:44+00:00 |
| s19qe558/agents/fontbuild | 9 | 68222 | 65 | 2 | 0 | False | 2026-10-20T13:13:09+00:00 |
| s19qe558 | 9 | 661479 | 361 | 6 | 0 | False | 2026-10-20T12:43:59+00:00 |
| s2gw57bg | 10 | 285106 | 89 | 1 | 0 | False | 2026-10-23T12:52:09+00:00 |
| shh9ay8y | 9 | 45966 | 74 | 1 | 0 | False | 2026-10-20T13:16:13+00:00 |
| swa1vmpj | 12 | 370295 | 120 | 3 | 0 | False | 2026-10-30T15:22:32+00:00 |
| tv9c9sv1 | 16 | 282279 | 172 | 7 | 0 | False | 2026-11-10T09:56:48+00:00 |
| tzv639q7 | 9 | 12926 | 8 | 1 | 0 | False | 2026-10-21T09:52:43+00:00 |
| v2etkgpv | 10 | 13191 | 12 | 1 | 0 | False | 2026-10-23T13:02:13+00:00 |
| vg094z1r | 9 | 348587 | 119 | 3 | 0 | False | 2026-10-21T09:01:29+00:00 |
| vvnyj710 | 15 | 80963 | 65 | 2 | 0 | False | 2026-11-05T16:57:10+00:00 |
| vwwvh97b | 9 | 542745 | 153 | 5 | 0 | False | 2026-10-21T10:46:22+00:00 |
| w1gkpspz/agents/affinity-implementation-review | 12 | 255880 | 49 | 1 | 0 | False | 2026-10-30T22:43:19+00:00 |
| w1gkpspz/agents/cache-implementation-review | 12 | 431586 | 67 | 2 | 0 | False | 2026-10-30T23:01:43+00:00 |
| w1gkpspz/agents/cache-lifecycle-review | 12 | 487085 | 79 | 2 | 0 | False | 2026-10-30T22:53:58+00:00 |
| w1gkpspz/agents/cache-research-review | 12 | 34988 | 9 | 1 | 0 | False | 2026-10-30T22:26:40+00:00 |
| w1gkpspz/agents/cache-source | 12 | 673947 | 188 | 3 | 0 | False | 2026-10-30T21:55:06+00:00 |
| w1gkpspz/agents/opencode-affinity-review | 12 | 627434 | 229 | 1 | 0 | False | 2026-10-30T22:31:35+00:00 |
| w1gkpspz/agents/pi-affinity-review | 12 | 467303 | 173 | 1 | 0 | False | 2026-10-30T22:31:35+00:00 |
| w1gkpspz/agents/warming-accounting-audit | 12 | 1873529 | 229 | 3 | 1 | False | 2026-10-30T23:25:37+00:00 |
| w1gkpspz/agents/warming-lane-tests | 12 | 548722 | 69 | 1 | 0 | False | 2026-10-31T00:05:08+00:00 |
| w1gkpspz/agents/warming-owner | 12 | 659890 | 93 | 1 | 0 | False | 2026-10-30T23:59:49+00:00 |
| w1gkpspz/agents/warming-policy-config | 12 | 691671 | 113 | 1 | 0 | False | 2026-10-30T23:55:33+00:00 |
| w1gkpspz/agents/warming-review | 12 | 877574 | 119 | 2 | 0 | False | 2026-10-31T00:02:22+00:00 |
| w1gkpspz/agents/warming-ui | 12 | 951500 | 171 | 2 | 0 | False | 2026-10-30T23:59:17+00:00 |
| w1gkpspz/agents/warming-wire-audit | 12 | 1546783 | 195 | 3 | 0 | False | 2026-10-30T23:25:37+00:00 |
| w1gkpspz | 12 | 5180730 | 1233 | 12 | 2 | False | 2026-10-30T21:54:42+00:00 |
| wa6ntmbv/agents/dnd | 16 | 4667574 | 1691 | 33 | 2 | False | 2026-11-10T11:35:30+00:00 |
| wa6ntmbv/agents/jira-fix | 16 | 469212 | 236 | 3 | 0 | False | 2026-11-12T07:23:06+00:00 |
| wa6ntmbv/agents/reviewer | 16 | 3271844 | 987 | 17 | 2 | False | 2026-11-10T12:03:22+00:00 |
| wa6ntmbv/agents/stack | 16 | 9488898 | 2906 | 32 | 5 | False | 2026-11-10T11:35:30+00:00 |
| wa6ntmbv | 16 | 4381017 | 2591 | 79 | 3 | False | 2026-11-10T11:25:25+00:00 |
| wmy4rf3a | 16 | 172463 | 77 | 3 | 0 | False | 2026-11-12T07:18:47+00:00 |
| wqtt0jfz | 10 | 29742 | 35 | 4 | 0 | False | 2026-10-23T07:15:40+00:00 |
| wwy46bee | 12 | 153384 | 87 | 5 | 0 | False | 2026-11-02T14:46:11+00:00 |
| x10p19td | 12 | 242498 | 85 | 3 | 0 | False | 2026-10-30T14:56:59+00:00 |
| x2vb1g3z | 16 | 141559 | 88 | 3 | 0 | False | 2026-11-10T09:46:59+00:00 |
| x9d8k1ad/agents/quality-architecture | 12 | 325978 | 45 | 1 | 0 | False | 2026-11-01T14:14:47+00:00 |
| x9d8k1ad/agents/quality-reliability | 12 | 364229 | 53 | 1 | 0 | False | 2026-11-01T14:14:54+00:00 |
| x9d8k1ad/agents/quality-tests | 12 | 313278 | 51 | 2 | 0 | False | 2026-11-01T14:15:02+00:00 |
| x9d8k1ad | 12 | 528383 | 125 | 3 | 0 | False | 2026-11-01T14:08:27+00:00 |
| xthbq8h9 | 16 | 95656 | 67 | 3 | 0 | False | 2026-11-10T11:28:44+00:00 |
| y174xesw | 15 | 573693 | 267 | 5 | 0 | False | 2026-11-05T21:31:38+00:00 |
| ycqajcpb | 15 | 389216 | 159 | 3 | 0 | False | 2026-11-05T17:00:44+00:00 |
| ys4xjyqx | 9 | 12926 | 8 | 1 | 0 | False | 2026-10-21T10:59:58+00:00 |
| yv2mmj17 | 9 | 114214 | 51 | 2 | 0 | False | 2026-10-20T11:32:59+00:00 |
| yw8jtv4r/agents/code-audit | 16 | 783933 | 312 | 1 | 0 | False | 2026-11-10T10:27:12+00:00 |
| yw8jtv4r/agents/ds-code | 16 | 646687 | 268 | 1 | 0 | False | 2026-11-10T10:45:36+00:00 |
| yw8jtv4r/agents/ds-figma | 16 | 282328 | 144 | 1 | 0 | False | 2026-11-10T10:45:36+00:00 |
| yw8jtv4r/agents/figma-audit | 16 | 444913 | 298 | 1 | 0 | False | 2026-11-10T10:27:12+00:00 |
| yw8jtv4r/agents/jira-audit | 16 | 499915 | 348 | 1 | 0 | False | 2026-11-10T10:27:12+00:00 |
| yw8jtv4r/agents/plan-review | 16 | 795398 | 278 | 1 | 0 | False | 2026-11-10T10:58:43+00:00 |
| yw8jtv4r/agents/slack-audit | 16 | 527303 | 224 | 1 | 0 | False | 2026-11-10T10:27:12+00:00 |
| yw8jtv4r | 16 | 902339 | 249 | 5 | 0 | False | 2026-11-10T10:25:38+00:00 |
| z8pv2hww | 15 | 45270 | 40 | 3 | 0 | False | 2026-11-03T16:32:41+00:00 |
| zc6b2p9m/agents/control-design-review | 12 | 328436 | 56 | 1 | 0 | False | 2026-10-30T18:52:41+00:00 |
| zc6b2p9m/agents/control-integration-tests | 12 | 914250 | 119 | 2 | 0 | False | 2026-10-30T19:02:42+00:00 |
| zc6b2p9m/agents/core-boundaries | 12 | 764734 | 163 | 2 | 0 | False | 2026-10-30T15:58:47+00:00 |
| zc6b2p9m/agents/crate-design | 12 | 637987 | 75 | 2 | 0 | False | 2026-10-30T15:59:11+00:00 |
| zc6b2p9m/agents/esp32-c6-feasibility | 12 | 526111 | 153 | 2 | 0 | False | 2026-10-30T20:38:01+00:00 |
| zc6b2p9m/agents/feature-purpose | 12 | 687658 | 93 | 1 | 0 | False | 2026-10-30T15:58:59+00:00 |
| zc6b2p9m/agents/fresh-core | 12 | 2499469 | 398 | 3 | 1 | False | 2026-10-30T16:26:08+00:00 |
| zc6b2p9m/agents/fresh-quality | 12 | 2732928 | 396 | 2 | 3 | False | 2026-10-30T16:37:48+00:00 |
| zc6b2p9m/agents/live-control-review | 12 | 982159 | 159 | 4 | 0 | False | 2026-10-30T19:01:37+00:00 |
| zc6b2p9m/agents/metrics-audit | 12 | 1007720 | 167 | 2 | 0 | False | 2026-10-30T17:09:47+00:00 |
| zc6b2p9m/agents/plan-r1-engine | 12 | 688780 | 101 | 1 | 0 | False | 2026-10-30T19:28:37+00:00 |
| zc6b2p9m/agents/plan-r1-product | 12 | 793631 | 117 | 1 | 0 | False | 2026-10-30T19:28:37+00:00 |
| zc6b2p9m/agents/plan-r1-systems | 12 | 795278 | 181 | 1 | 0 | False | 2026-10-30T19:28:37+00:00 |
| zc6b2p9m/agents/plan-r1-zig | 12 | 752058 | 85 | 1 | 0 | False | 2026-10-30T19:28:37+00:00 |
| zc6b2p9m/agents/plan-r2-contract | 12 | 628993 | 73 | 1 | 0 | False | 2026-10-30T19:38:55+00:00 |
| zc6b2p9m/agents/plan-r2-durability | 12 | 661736 | 71 | 1 | 0 | False | 2026-10-30T19:38:55+00:00 |
| zc6b2p9m/agents/plan-r2-execution | 12 | 535820 | 81 | 1 | 0 | False | 2026-10-30T19:38:55+00:00 |
| zc6b2p9m/agents/plan-r3-product | 12 | 673423 | 103 | 2 | 0 | False | 2026-10-30T19:50:01+00:00 |
| zc6b2p9m/agents/plan-r3-semantics | 12 | 823639 | 111 | 2 | 0 | False | 2026-10-30T19:50:01+00:00 |
| zc6b2p9m/agents/plan-r3-whole-system | 12 | 811057 | 183 | 2 | 0 | False | 2026-10-30T19:50:01+00:00 |
| zc6b2p9m/agents/product-boundaries | 12 | 554535 | 87 | 2 | 0 | False | 2026-10-30T15:33:17+00:00 |
| zc6b2p9m/agents/product-challenge | 12 | 406365 | 45 | 1 | 0 | False | 2026-10-30T15:33:30+00:00 |
| zc6b2p9m/agents/product-countercheck | 12 | 717238 | 93 | 1 | 0 | False | 2026-10-30T17:47:40+00:00 |
| zc6b2p9m/agents/product-surface | 12 | 689914 | 101 | 1 | 0 | False | 2026-10-30T17:47:31+00:00 |
| zc6b2p9m/agents/product-workflow | 12 | 498680 | 49 | 1 | 0 | False | 2026-10-30T15:33:06+00:00 |
| zc6b2p9m/agents/runtime-quality | 12 | 1153125 | 138 | 4 | 0 | False | 2026-10-30T14:49:37+00:00 |
| zc6b2p9m/agents/rust-plan-pivot | 12 | 579621 | 104 | 2 | 0 | False | 2026-10-30T20:38:01+00:00 |
| zc6b2p9m/agents/tests-quality | 12 | 762994 | 118 | 2 | 0 | False | 2026-10-30T14:49:45+00:00 |
| zc6b2p9m/agents/third-engine | 12 | 942679 | 123 | 1 | 0 | False | 2026-10-30T17:26:03+00:00 |
| zc6b2p9m/agents/third-systems | 12 | 904415 | 111 | 1 | 0 | False | 2026-10-30T17:26:19+00:00 |
| zc6b2p9m/agents/ui-quality | 12 | 1005287 | 122 | 4 | 0 | False | 2026-10-30T14:49:30+00:00 |
| zc6b2p9m/agents/vercel-fx | 12 | 3095383 | 450 | 3 | 1 | False | 2026-10-30T16:26:18+00:00 |
| zc6b2p9m/agents/zig-review | 12 | 2381848 | 278 | 3 | 1 | False | 2026-10-30T16:26:29+00:00 |
| zc6b2p9m | 12 | 10033808 | 1793 | 25 | 4 | False | 2026-10-30T14:49:01+00:00 |
| zdnhne7t | 16 | 11173 | 10 | 1 | 0 | False | 2026-11-09T14:48:39+00:00 |
| znyrzrae | 15 | 101404 | 66 | 5 | 0 | False | 2026-11-05T17:08:46+00:00 |
| zstsm6tc | 16 | 147360 | 128 | 7 | 0 | False | 2026-11-09T11:26:38+00:00 |
| zx0chk6n | 10 | 200834 | 81 | 1 | 0 | False | 2026-10-23T11:37:06+00:00 |
| zychdt42 | 9 | 91315 | 85 | 3 | 0 | False | 2026-10-21T18:30:21+00:00 |
| zzaxms0a | 9 | 6749 | 9 | 1 | 0 | False | 2026-10-20T12:36:58+00:00 |

