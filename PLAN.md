# Scope and next work

## Purpose

An understandable, auditable, resource-conscious native agent for humans and
programs. Features must justify their implementation, context, dependency, and
maintenance cost. Shell execution is the only model tool. Composition uses
ordinary programs, files, streams, and exit statuses—not an extension framework.

The Zig project remains a historical artifact. The Rust migration deliberately
has no prototype compatibility promise. There are no migration adapters or
parallel legacy implementation paths.

## Current implementation

One Cargo package and one executable. Serial headless infer/run, independent
Chat Completions and Responses codecs, bounded SSE/HTTP, caller-owned regex
policy, fresh-shell process groups, private JSONL sessions and artifacts,
inspection, cross-invocation conversation continuation, native experimental
ChatGPT login/refresh, catalog discovery, endpoint-bound credential capture and
separate configuration publication backed by a private credential store, one
configuration file with named provider/model profiles selected by `--profile`
or in the TUI, and
line-oriented setup. Bare `harness`
opens a minimal terminal transcript/input/status UI with XDG configuration and
per-call approve-once/deny for `ask` rules;
scripted commands stay headless. `run` submits
one new user message: create the named session if absent, otherwise validate and
continue its closed history. The TUI resumes sessions by directory or ID and
offers a session picker; `run` has no separate resume verb or flag. See README
for contracts and DEPENDENCIES for evidence.

| Modules | Responsibility |
| --- | --- |
| `main`, `cli`, `setup` | Process boundary, explicit grammar, exit statuses, bounded prompts, no-clobber publication |
| `app`, `inference`, `conversation` | Serial progression, preparation vs attempted request, whole-batch validation, neutral transcript and shell contract |
| `chat`, `responses`, `sse` | Separate wire semantics and opaque replay; framing does not prove completion |
| `http`, `cancel` | One owned exchange raced against cancellation/deadline; scoped signal handling |
| `policy`, `executor` | Compile all rules before work; evaluate first match; own child identity, capture, and cleanup |
| `session`, `output`, `private` | Distinct persistence/presentation guarantees and small shared Unix file primitives |
| `auth`, `credentials`, `login`, `models` | Selected credential stores, durable rotation, explicit authorization, bounded discovery |
| `config`, `json`, `error` | Validated input, profile selection/merge, duplicate/depth checks using Serde, redacted diagnostics |
| `tui`, `tui_config` | Plain transcript, collapsed command output, bounded editor, profile/session pickers, terminal lifecycle, XDG paths, optional usage estimates |

Do not merge auth rotation, session append, and setup publication into a generic
store: their guarantees differ. No speculative workspace, library ABI, plugin
registry, or async application framework. Tokio is confined to HTTP transport.

## Next milestones, in order

1. **Explicit recovery.** Normal continuation is implemented. Design recovery of
   interrupted/damaged sessions separately: preserve originals, reject corrupt
   interior records, expose missing outcomes. Never automatically rerun tools,
   restore approvals, or infer process identity from stale PIDs. Continue
   conversation, not filesystem/OS state. Resolve policy and credentials anew.
2. **Explicit compaction.** Only between completed user cycles. Keep the latest
   cycle and replay intact; retain history and the covered boundary. Summary calls
   have no tools. Failure leaves prior context usable. Summaries are fallible data,
   never policy, instructions, or a filesystem ledger.

Inline approval is implemented in the existing TUI: each immutable prepared call
uses a fresh single-use reply channel, has an explicit approve-once/deny review,
and records the decision before execution. No permission cache, policy edits,
automatic approval from paste, or execution of historical pending calls. Terminal
closure/cancellation fails closed; headless `ask` still stops. Expansion remains
display-only. No full-screen widget framework or general-purpose editor.

Expand provider qualification separately: permitted Anthropic Messages API,
OpenCode Go's actual wire/headers, OpenRouter, and existing local servers. No
consumer-token workarounds, universal feature superset, silent history conversion,
or account/billing fallback. Mock compatibility is not provider qualification.

Persistent execution, external process control, images, arbitrary cross-provider
resume, and multiple clients need demonstrated workflows before architecture.
No queues, task graphs, subagent registries, or multiplexing framework by default.

## Acceptance

Keep tests offline with synthetic secrets, owned loopback peers, disposable
files, and exact-PID cleanup. Test failure and cancellation before claiming a
slice complete. Keep active context bounded as history grows. Measure startup,
idle/peak memory, long context, output floods, slow consumers, and concurrent
instances; separate the harness from shell/model/helper costs. Resource goals
are ambitions to measure, not excuses to weaken guarantees.

Live smoke requests, platform qualification, distribution licensing, and any
public release remain explicit follow-up work, not implied by this migration.
