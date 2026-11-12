# K3c: lifecycle decisions

Scope: document all seven topics; implement only settings and force stop.
Warming, send-now, media, renewal and steering are held for context-design review.
Evidence below refers to the old implementation at this slice's baseline.
Proposals are not claims that the new daemon already implements them.

## Warming (held)

Old behaviour:
- `crates/engine/src/warming.rs:15–80`: expected savings uses probability 1
  while streaming, 0.15 idle; needs known complete positive rates, including a
  write price for explicit writes; minimum saving $0.05. Refresh at 90% TTL,
  at least 10s before expiry. Active/idle limits are 1h/30min (lines 10–11).
- `crates/engine/src/warming.rs:228–552`: pause, generation invalidation,
  real-request snapshots, confirmed failures, deadlines and cumulative budget.
- `crates/runtime/src/warming/request.rs:27–111`: exact frame identity,
  known TTL/pricing, cap-only body, current key rather than routing affinity.
- `crates/runtime/src/warming.rs:122–200`: real-request hooks and one worker.
- `crates/host/src/warm.rs:15–74`: 30s bound; drain accounting even if the
  answer is unusable; bill separately from success; no retry or renewal.

Proposed machine shape:
- Reuse the pure engine lane rather than copy economics. Input Tick and a
  generation-tagged Warmed completion; a separate bounded Warm request effect.
- Record only confirmed billed usage as Warm, never context messages. Status
  is transient maintenance, never a turn or history narration.
- Invalidate on actual frame/context/settings changes; reject stale completion
  as a scheduling signal but retain its bill. One outstanding refresh.
- Recovery drops scheduling state; records retain metering. A crash before a
  metering record leaves an unknown bill, not proof of a free request.

Decisions: warm idle sessions at all, budget scope, and what exact bytes define
cache identity? Recommend retain the old economic limits only after the context
builder defines an immutable request snapshot; no implementation before review.

## Send-now (held)

Old behaviour:
- `crates/runtime/src/owner.rs:1340–1397`: authorize against the current run;
  require queued input, no existing stop/send-now/insertion; stop parent then
  restart FIFO with fresh control. Tests at 4072 and 4125 preserve identities.
- `crates/runtime/src/owner.rs:1399–1420`: ordinary Stop overrides send-now.

Proposed machine shape:
- Keyed SendNow input captures the active turn and eligible queued input IDs;
  reject stale/empty/duplicate requests. Reuse Abort/Kill for parent work.
- Keep Accepted identities; do not manufacture another prompt. A cancelled
  send-now turn must not use ordinary cancellation's queue withdrawal path.
- Finish the old turn before Started/Message records for the next. Status
  remains Stopping until completion; no synthetic history message.
- Recovery before Done closes the old turn interrupted; queued accepted inputs
  remain recoverable. After Done, restart from the durable queue. A durable
  send-now marker would be needed if restart intent must survive independently.

Decisions: exactly which queue snapshot is sent, child waiting policy, and
whether send-now intent survives a crash? Recommend FIFO existing identities,
ordinary Stop wins, and explicit durable intent only if recovery must distinguish
send-now from ordinary cancellation. Resolve context boundaries first.

## Force stop

Old behaviour:
- `crates/runtime/src/registry.rs:574–611`: first cancel stops parent work but
  leaves running children; returns Waiting with a direct-child count. Second
  still-stopping cancel captures linked descendant work intervals and cancels
  those exact intervals. It must not cancel independent subsequent starts.
- `crates/runtime/src/owner.rs:1399–1420`: repeated Stop is AlreadyStopping.
- `crates/host/src/cancel.rs:180–184`: second signal stops children too.
- `crates/tui/src/lib.rs:837–849`: AlreadyStopping says “still stopping”.
- `crates/host/src/executor.rs:795–837`: TERM/CONT/KILL process cleanup is
  already executor policy. Force stop is not a harder parent process signal.

Proposed machine shape:
- First Stop marks Stopping and aborts/kills parent work, preserving child
  waiting. A second Stop requests cancellation of the linked child intervals
  captured for that parent turn. Repeated inputs are idempotent.
- This needs an explicit child-cancellation effect and registry-owned interval
  identity (not a child name or a tool-call string). Worker completions still
  arrive; close each call once, then Done(Cancelled). No history chatter.
- Cancellation is live intent, not a replayable effect. Recovery closes an
  interrupted parent as Failed; it must never chase children by names or
  retarget a newly started interval. Registry recovery is a separate contract.

Decision needed to implement: permit the runtime owner to extend the protected
Effect enum and supply/capture exact child intervals, or leave second Stop in the
registry instead of the session machine? Recommend registry-owned interval
capture behind a typed effect. Current machine has no child liveness/interval
facts, and Kill only cancels an individual call (new daemon:
`crates/daemon/src/registry/agents.rs:111–120`). Repeating Kill/Abort cannot
faithfully implement force stop. Do not encode commands in Live or magic IDs.

## Media, messages and view images (held)

Old behaviour:
- `crates/runtime/src/execution/model.rs:556–605`: validate kind, size and
  digest; read/encode once. Host owns bytes, not portable session state.
- `crates/runtime/src/execution/tools.rs:405–445`: view captures stdout,
  persists the file and adds Message.files. Failed attachment gets an
  explanation without pretending the successful command failed.

Proposed machine shape:
- Admission takes bounded validated attachment metadata together with text;
  durable Accepted must retain it before acknowledgement. This changes the
  record schema and requires a VERSION bump, with no converters.
- Host prepares files, model worker resolves bytes. Tool completion carries
  Message.files only after persistence. No file I/O or encoded media in machine.
- Status is normal admission/tool work. Recovery uses durable metadata;
  missing/corrupt bytes fail explicitly, never silently drop an attachment.
  Crash before acceptance leaves unreferenced files for host cleanup; after
  acceptance requires retention through recovery, edits and history reads.

Decisions: durable attachment identity/storage retention, supported provider
kinds, per-item and aggregate limits, and whether missing media refuses a whole
request? Recommend immutable digest-checked metadata and whole-request refusal;
choose the context representation before changing Accepted or request builders.

## Credential renewal (held)

Old behaviour:
- `crates/engine/src/model.rs:117–139,211–214`: one 401 renewal per logical
  call if configured, within retry budget and attempt cap.
- `crates/engine/src/model.rs:260–275`: renewal clears affinity; same refused
  key fails KeyRejected, “the key command printed the refused key again”.
- `crates/runtime/src/execution/model.rs:340–353`: host owns credentials and
  comparison. Never log key bytes or copy them into portable state.

Proposed machine shape:
- Keep secret acquisition/comparison in the worker. Either worker owns the
  bounded renewal inside one Request, or add a secret-free Renew effect and
  Renewed input keyed to the current logical call. No credential in either.
- Preserve attempts/accounting, one-renewal cap, deadline and retry budget;
  discard stale completions. No renewal for warming. Status is existing request
  progress; no credential-specific history record. Recovery never replays a key
  command solely because an old attempt got 401; a new call starts a new budget.

Decision: worker-local renewal versus machine-visible scheduling? Recommend
worker-local until a measured scheduling need justifies another transition;
context review must define whether retried bodies are identical snapshots.

## Settings lifecycle

Old behaviour:
- `crates/runtime/src/settings.rs:15–78`: field-wise patch from base/desired;
  last update wins only for touched fields, not stale whole settings.
- `crates/runtime/src/owner/settings.rs:4–36,60–129`: validate, defer while
  busy, apply idle; ownership checks RuntimeStopping/RuntimeChanged; preserve
  logged shell; check effort against the sending frame's wire; invalidate warm.
- Same file, 174–197: changed Settings then changed Frame, Saved fence even
  for no-op retries. No duplicate records for no-op changes.
- `crates/runtime/src/owner/resident.rs:365–380`: busy whole reframe is Busy;
  stale revision/end is SessionChanged.
- `crates/tui/src/lib.rs:1159–1174,1199–1259`: effort and name may defer;
  profile/whole frame/instructions are idle-only Busy. Bad name is InvalidName.

Proposed machine shape:
- Keyed Settings input with explicit field-wise patch and optional resolved
  Frame/config. The host resolves profile/config; portable machine does no I/O.
- Refuse profile/shell/whole-frame changes while busy with Busy; validate the
  entire input before changing anything. Name/effort merge into one bounded
  pending patch. Apply after Done, before any queued turn begins.
- Append only changed Settings then changed Frame, fence before later work.
  Effort changes update the sending frame, checking its supported efforts.
  Shell fallback stays the header's shell unless explicitly changed.
- Settings are view facts, not conversation messages. Deferred intent is RAM
  only, as before; no fabricated durable acknowledgement of an applied change.
- Recovery trusts the durable prefix: before Settings neither change survives;
  between Settings and Frame only Settings survives; after Frame both do.
  Unrecorded arbitrary frame/config intent cannot be reconstructed. Reissue is
  required after a partial transaction; do not claim atomicity.

Decisions: should deferred intent become durable, and should Settings+Frame
become one atomic record? Recommend retain old prefix/reissue semantics for this
slice; separately design atomic intent if product needs crash-proof edits.
Input keys correlate refusals, not persistent settings-operation deduplication;
reissue remains idempotent when desired values equal the durable state.

## Steering (held)

Old behaviour:
- `crates/engine/src/serve.rs:178–225`: accumulate accepted inputs and insert
  at a safe model boundary, with compaction check before insertion; never abort
  a stream just to steer. New machine already queues inputs and delivers at step.

Proposed machine shape:
- Reuse Prompt/Accepted and safe-boundary Message consumption; no additional
  steering effect. Preserve FIFO identities and never mutate an in-flight body.
- Queue is bounded by existing admission limits. Status renders the recorded
  queue; no inferred “steering” phase. Withdrawal names exact queued IDs.
- Recovery after Accepted but before Message retains queue; after Message it
  remains context once only. Edits/compaction must not duplicate or lose it.

Decisions: whether compaction sees queued inputs and whether steering can cross
summary boundaries? Recommend freeze one context snapshot per request and decide
compaction/insertion ordering in the common context builder before changing it.
