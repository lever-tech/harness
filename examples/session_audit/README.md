# Offline session auditor

Run in the offline Nix devshell:

```sh
mk audit -- --help
mk audit -- snapshot --output /private/audit-1 --lines parent=200 --lines parent/review=119 parent
mk audit -- report --manifest /private/audit-1/manifest.json --output /private/audit-2
mk test-audit
```

This example is not a runtime command, session replay engine, or source of
execution state. No providers, artifacts, subprocesses, or recorded commands
are invoked. No source writes, locks, repairs, raw-prefix copies, or repricing.

## Inputs and reproducibility

`--help` is the complete grammar. Source sessions must have private 0600 (or read-only 0400),
owned, singly linked regular logs. Directory traversal opens every component
relative to a held descriptor with no-follow; lookup/discovery is bounded and
sorts names. The small traversal wrapper is necessary: the current public
Directory API checks only the final directory component, and public find/children
collect unbounded directory entries. Directory enumerations are cached per physical directory across the batch.
The wrapper mirrors exact-first lookup,
first-component lowercase/i/l-to-1/o-to-0 folding, then exact `agents/NAME`.
It reuses runtime strict JSON, record/attempt types, bounded line reading,
file permission checks, ID rules and XDG discovery. Canonical metadata validators
are shared; no new replay API is exposed.

Only the current session format (10) is accepted, with or without tracing;
known record bodies use the current typed schema. Unknown records,
unknown fields, duplicate keys, malformed known values and unsupported versions
fail with numeric log/line evidence, never input contents or paths. This is
structural/accounting validation, not full transcript replay validation.

Every physical log is counted once, retaining all input-root associations and
source locators. Duplicate parent/child inputs do not double global totals.
Child-discovery labels are pinned privately at collection, not reconstructed
from relocatable source paths; exported edges remain numeric.
Root totals can overlap; only `totals_unique_logs` is additive. Discovery is
non-atomic and follows only real `agents` directories, not log references.
Unavailable children/agents and the depth bound are disclosed. Other resource
limits fail closed. Open turns mean missing Done, not running or crashed.

`--lines` pins one physical log's inclusive complete-line boundary, including
the session header. Descendants are NOT automatically clipped by parent time.
Every descendant without its own explicit boundary is listed. Torn-tail byte
counts and excluded complete lines are retained as collection observations.
Later append-only growth is allowed and never changes the frozen report.
Rewrites, truncation, symlink replacement, or changed prefix hashes fail.
Collection additionally rejects inode replacements even with matching content;
report permits moved/read-only copies with identical prefixes. Reopen checks
catch replacements even when an earlier descriptor still refers to an old file.
Aliases hash once per current physical prefix in each verification pass;
separate copied files hash separately. Each pass is bounded to 256 MiB of
reads and 128 held source-directory bindings. Verified directory descriptors
stay held through report creation and output writing, never rebound from
source pathnames. There is inevitably a race after the final verification:
no atomic-tree claim.

The manifest pins the named `RECIPE_INPUTS`: auditor sources/tests/runbook,
shared `src` files and resources, Cargo files, the lookup fixture and build
script. A test enforces source-tree coverage. A different compiled recipe
refuses it; retain the compiled auditor to rerun. The hash is not a claim
of toolchain or operating-system identity. Reports contain no collection or rerun
clock timestamps. Moving a frozen dataset requires adjusting private manifest
source paths; hashes, cutoffs and options must remain unchanged. Inodes are
collection evidence, not a requirement for copied datasets. No raw data is
archived automatically. Manifests are private but not authenticated: do not
accept a modified/untrusted manifest as proof of collection completeness.

## Field/question inventory

| Question | Recorded evidence | Summary rule / missing evidence |
| --- | --- | --- |
| Cost and usage? | Attempt usage and logged estimate | One fold per physical attempt; reported cost wins, else estimate, else unknown. Never current prices. |
| Retries / partial failures? | Attempt index, retry delay, error presence, output spans | Group at index 1; inconsistent sequences marked ambiguous; all failures lacking cost enter an explicit unaccounted bucket, even without output. |
| Effective settings? | Frame, not Settings override | Local frame/model equality groups, allowlisted effort, per-frame metrics; no labels/endpoints. |
| Turn elapsed / work? | Started/completion wall times when present, Done duration; attempt/tool durations | Elapsed spans require explicit Done.at_ms; historical Done.ms has a different origin and is not used to invent end times. No exact tool start times. |
| Requests / compaction? | Attempt reset; compact prompt through following Edit | Inferred purpose, never invented request telemetry. Edit contents are not folded again. |
| Tools and waits? | Assistant calls and tool results | Numeric tool IDs and line ranges; statuses, durations, sizes, agent wait/send/stop counts. No artifact loading. |
| Repetition? | Equal command plus input, internally SHA-256 compared | Batch-local group numbers and ranges ONLY, no command digests. Candidates, not verdicts; no guessed setup/review labels. |
| Delegation? | Real agents tree, child records, flat trace origin | Counts and edges; origin matches exact immediate-parent Started ordinal, call and policy byte boundary, otherwise remains unresolved. No child summary costs folded. |
| Build/rates/limits? | One flat Trace record per turn | Numeric x.y.z version only, hex build revision, dirty boolean, typed recorded rates and numeric limits; absent trace is unknown. Rates never fill missing attempt cost. |

Frame/model/request-body equality groups are local to a log; repeated-command
groups are batch-local. All other IDs are numeric. Raw call IDs are used only
in memory for joins, never printed. Reports omit task text, descriptions,
commands, command hashes, model/profile/child labels, endpoints, errors,
reasoning, outputs, provider state and arbitrary build-version strings.
Build identity is recorded provenance, never the auditor checkout's revision.
Private manifests necessarily contain sensitive absolute source paths and
prefix hashes. Hashes are not anonymization and reports are not certified safe
for public export.

Output directories must be new, private, and outside every selected session
subtree. Validation holds the destination parent and source directory
descriptors through creation and rechecks their ancestry; directory renames
cannot redirect creation through a substituted pathname. Parent directories must exist and contain no symlinks. Files are
created exclusively at 0600 in a 0700 directory, never overwritten. A write
failure can leave a partial expendable output directory; no automatic cleanup
or retries alter the sources.

## Verification and limits

Tests use temporary, synthetic private logs only. `test = true` registers the
example for normal Cargo/Nix test runs; `mk test-audit` is the focused hook,
normal `mk check` runs it once through Cargo. Bounds are pinned in manifest options and help.
No private acceptance batch, quality evaluation, representative machine budget,
performance measurements, or independent review is implied by unit-test passes.
This baseline deliberately omits broad setup/review heuristics, automatic
historical parent-child time attribution, and interactive drilldown. Machine
reports carry detailed frame/request/attempt/tool rows; text is compact.

The shared synthetic lookup fixture `tests/fixtures/session-lookup.json` has
`directories` (relative directory paths), `symlinks` (link-to-target relative
paths), and `cases` (`id`, `expected` relative path or null). It has no private
session data. It covers exact/fold precedence, child case, nested children,
non-prefix matching and refusals of linked parents, agents and child entries.

## Tracing records

Set `"tracing": true` in the config file or a profile to record additional
local execution metadata. It is **off by default**; the effective setting `false` adds
no trace records or collection work. Unset/`null` inherits normally. Each child resolves its own setting,
independently of its parent. A change applies on the next turn, including a
resume; turning it off does not remove earlier data. Ordinary conversation,
usage, and tool logging always continues.

A traced turn adds one `trace` record after `started`, plus the completion wall
time `at_ms` on `done`. The provenance record contains only:

- Build version, source revision and dirty status, when available.
- The rates used for estimates (including tiers), or unknown when the
  retained model cannot be priced by the current profile.
- Retry, timeout, output, compaction, and child-concurrency limits.
- For a dispatched child, its immediate parent's turn number and tool-call
  ID and parent-log byte boundary. The boundary distinguishes IDs reused
  after edits. Turn numbers count every `started`, including interrupted turns.
  Directly resumed turns have no dispatch origin.

Historical `Done.ms` counts invocation time, including preflight before `Started`.
It cannot reconstruct an end wall timestamp. Traced completion `at_ms` fills
that demonstrated gap; old spans remain unknown rather than guessed.
`Done.at_ms` is advisory wall-clock metadata, not a monotonic runtime
invariant; the auditor marks an end earlier than its start as incomplete.

Frozen historical v9 review prefixes also cannot reconstruct the running
build, historical rate table or effective execution limits from frames. These
snapshots answer which retry/idle/command cutoffs, output limits, child capacity
and compaction threshold applied when diagnosing configuration inefficiencies.
A per-turn snapshot avoids inheriting stale metadata across untraced turns or
resumes, without fingerprinting config or adding change-tracking state.

Request groups, retries, compaction purpose, tool timings and sizes already
have log evidence and are not duplicated. Tracing never changes provider
requests, prompts, caches, or the conversation. Both UIs hide its records;
`lh run --json` includes them in the normal record stream. A metadata write
failure stops the turn before further model work, through normal log errors.

Build provenance is captured at compile time, not from the running task's
checkout. A dirty revision identifies only the base commit, not the exact
uncommitted source. The dirty bit covers the watched build inputs (`src`,
Cargo files, `build.rs`, and `flake.nix`). Builds without Git metadata, such
as source archives and sandboxed Nix builds, report unknown revision/status.
No per-turn subprocess, executable hashing, or provider call is added.

Nothing is uploaded. No new bodies, headers, credentials, environments,
commands, or full config snapshots are collected. Existing session logs and
artifacts still contain private prompts, code and outputs: tracing does not
make them safe to share. Everything stays in the existing private log;
there is no second log, retention cleanup, or background analysis.

Tracing does not itself change the format. The current writer and auditor
require version 10, including the session's saved command launcher. Earlier
formats, including version 9, are rejected, never converted or rewritten.
Older binaries cannot read version 10, with or without tracing.

