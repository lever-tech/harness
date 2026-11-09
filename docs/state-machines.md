# Plan: close the live state-machine gaps

## Status

Final, reviewed through twelve rounds. Written against `33fd770`; no behavior was changed to write it.

## Scope

Close the seven machines where a wrong value is reachable today, in the smallest change that
does it, plus one cleanup. Each item names the defect, the change, the regression test, and
the risk.

Not in scope, with reasons at the end: the runtime owner's `State` bag, the front queue's
optimistic echo, the typed `Activity` refactor, the ChatGPT credential, the decoder flags,
the `serve` mirror, and the web transport's error name.

## Principles

1. One validator per direction. The write path accepts only what the request path can send;
   the read path keeps accepting what older writers wrote. Migrating a log format would
   need a `VERSION` bump and converters, which `AGENTS.md` forbids.
2. A field that is only meaningful in one phase moves into that phase's type.
3. A fix is one commit, with a test that fails before it; a shape-only cleanup has no such
   test.
4. No new sleeps, no wall clock in tests, no unbounded buffer (`AGENTS.md`).
5. Behavior changes are listed as such; shape-only items change none.

## Evidence base

The survey swept 512 structs and 118 enums and kept only machines where a wrong value or
interleaving is reachable. Where a claim could not be demonstrated against the code, the
machine was dropped or demoted. This plan inherits that filter.

---

## P1. Refuse an edit the request path cannot send

**Defect.** `Transcript` checks two things at two boundaries with different power.
`new` tracks `pending` (a tool result must answer the call at the front) and `ids`;
`authored` (`conversation.rs:839-863`) tracks only `ids`, drops the `bool` from
`ids.insert`, and never calls `validate_calls`. Edits are validated by `check_edit` with
`authored` (`history.rs:764`), so a result with no matching call, or a trailing unanswered
call, is accepted and written. The request path uses `new` and then requires an empty
pending (`engine/src/model.rs:332-336`); it fails with `UnrepresentableChatTranscript` /
`…Responses…` / `…Messages…`, and every later turn fails the same way until the user edits
again. The TUI's test asserts such an edit is legal (`edit.rs:805-817`), and the engine's
test documents the wedge (`engine/tests.rs:1154-1178`: append an unpaired edit, then
`UnrepresentableChatTranscript`).

**Why not tighten `check_edit`.** It is also the load-time validator (`history.rs:304-308`),
and the fold fails hard on any `History::check` error (`session.rs:422`, `:472-478`). A log
written before this change would stop opening. That is a format change, not a fix.

**Change.**

- Add `pub fn Transcript::sendable<'a>(messages: impl IntoIterator<Item = &'a Message>)`:
  `Self::new(messages)?`, then `Err(InvalidTranscript)` if `pending()` is non-empty. This is
  exactly what `model.rs:332-336` requires.
- In `history.rs`, split `check_edit` into `resolve_edit<'a>(&'a self, entries: &'a [Entry])
  -> Result<Vec<&'a Message>>` (the current per-entry checks, explicit lifetime because the
  result mixes borrows of `self.messages` and `entries`). It returns every checked message
  **including the system message at index 0**, and keeps today's guard: an empty list is
  `InvalidRecord`. Its two consumers are `check_edit` and a new `pub check_sendable`;
  `check_edit = Transcript::authored(messages[1..].iter().copied())` for the fold.
- `check_sendable` enforces the damage rule:
  - `let messages = resolve_edit(entries)?`; the guard makes `messages[1..]` safe.
  - If the current history is sendable (`self.messages.get(1..)` is `Some` and
    `Transcript::sendable(current.iter())` is Ok), then
    `Transcript::sendable(messages[1..].iter().copied())?`.
  - If the current history is already unsendable, allow anything: a removal that keeps the
    damage is partial repair, and refusing it would trap the user.
  This covers all four cases: sendable→sendable (ok), sendable→unsendable (refused),
  unsendable→sendable (repair, ok), unsendable→unsendable (progress, ok). A pure removal can
  damage (drop the assistant call, keep its result; or leave a trailing unanswered call), so
  the rule applies to every edit, not only one that adds a message.
- Call `writer.history.check_sendable(&messages)?` in `edit_on`
  (`runtime/src/owner/resident.rs:291-330`) before `append_with`; the method is `pub`
  because `edit_on` is in another crate. It is O(history), as `check_edit` is today. The
  TUI reaches this operation through the transport (`runtime/src/transport.rs:625-629`).
- A frame-only edit (`entries: None`) resolves to the current messages, so the rule is a
  no-op; it needs no special case.
- Do not gate the other edit writers: `rewind_on` (`resident.rs:410-420`) removes a
  suffix, so refusing it would trap a user in a bad state instead of repairing it, and
  compaction (`engine/src/compaction.rs:106-112`, `:137-143`) writes `Keep` entries only.
  `lh_host::session::edit` (`session.rs:760-775`) is a third writer, test-only today; it also
  stays on `check_edit`. If a future writer can add new messages, it must call
  `check_sendable`.
- Leave the TUI builder (`edit.rs:353`) and its test helper (`:1220`) on `authored`: they
  are early parse checks, and the authoritative error now comes back from the edit
  operation. The doc comment at
  `edit.rs:695` ("explicit call_id permits authored reuse or rebinding") stays true for
  rebinding; the plan adds a sentence that the pair must still balance and be ordered.

**Tests.**

- `history`: with `Entry::New` values, `check_sendable` rejects a `Role::Tool` message whose
  `tool_call_id` has no pending call and a trailing unanswered call; `check_edit` still
  accepts both (old-log path). `entries: []` is `InvalidRecord` from both. On an unsendable
  history that still has a system message (a trailing unanswered call), a repair that keeps
  it unsendable is accepted: the current side is unsendable, so the damage rule is open. A
  header-only history has no editable system message, so it reaches none of this.
- `runtime`: an edit operation that would turn a sendable history into an unsendable one
  returns the transcript's own error — `UnexpectedToolResult` for a result with no pending
  call, `InvalidTranscript` for a wrong order — appends no record, and leaves the log end
  unchanged. A rebinding edit (call and result both renamed) succeeds. A pure removal that
  drops the call but keeps the result is refused; a removal that drops a trailing
  unanswered call from an already unsendable history succeeds.
- Keep `engine/tests.rs:1154` as written: it appends directly to a test host, proving the
  fold stays lenient while the request path still refuses.

**Behavior change:** an edit that would make a sendable conversation unsendable is refused
at edit time, with the transcript's error. An edit that repairs or partially repairs an
unsendable conversation is allowed. Existing logs are unchanged.
**Size:** M.

---

## P2. One counting rule for an exchange

**Defect.** `UsageTotal` carries `complete`, `priced`, `estimated`, `unpriced`
(`usage.rs:245-256`), written by two functions for the same `Attempt`:

- `Warm::count` (`record.rs:365-374`) marks the bill incomplete and unpriced when
  `error.is_some()`.
- `Attempt::count` (`record.rs:343-345`) delegates to `RecordedAttempt::count`
  (`wire.rs:2254-2260`), which does not.

`cost()` prints `≥` only when `priced && unpriced` (`usage.rs:347-356`), and the view trusts
`complete` for the exact token counts of the turn and session totals
(`front/src/view.rs:679-688`); `/cache` prints the warming total without that gate. A stream
that broke after its usage frame therefore leaves the turn total exact and the warming total
`≥`/unpriced. The existing test shows the split: `record.rs:447-455` counts the same exchange
through `Attempt` (exact) and through `Warm` (incomplete).

**Change.** Move the rule into `RecordedAttempt::count`, and let `Warm::count` call it:

```rust
pub fn count(&self, total: &mut UsageTotal) {
    // A cancel that carries usage reports what it spent; one without usage is
    // unknown, and a broken or refused response may have metered only part of
    // its output. Both mark the total incomplete.
    let cancelled = self.error.as_deref() == Some(Error::CANCELLED);
    if self.error.is_some() && !(cancelled && self.usage.is_some()) {
        total.complete = false;
        total.unpriced = true;
    }
    if self.error.is_none() || self.usage.is_some() {
        total.add(self.usage, self.cost_usd_estimate);
        total.timed(self.speed());
    } else if self.output_ms.is_some() {
        total.add(None, None);
    }
}
```

`Warm::count` becomes `self.exchange.count(total)`; its own `error` check is deleted. Update
the `UsageTotal` field docs (`usage.rs:245-256`) and `cost()`'s (`:347-349`): a failed attempt
can be incomplete even when it reported usage.

**Impact, stated fully.** `History::usage` feeds the owner's facts
(`runtime/src/owner/read.rs:460`), the head (`read.rs:597`), the session status line
(`front/src/state.rs:3767`), the children's spend (`host/src/session/spending.rs:121-125`), the
agent report (`runtime/src/execution/agents.rs:536`) and the TUI resume line
(`tui/src/lib.rs:255-259`). The view's live turn total counts an `Attempt` directly
(`state.rs:3243`). `History::warming` (`read.rs:461`) feeds `core.warming_usage`
(`state.rs:245`, `:3266`) and the `/cache` numbers. Four deltas follow, all user-visible:

1. A failed metered attempt that is not a cancel now marks the session total `≥`/unknown
   for the rest of the session, where it used to stay exact. This is the fix.
2. A cancelled *warm* exchange that carries usage goes the other way, from `≥`/unknown to
   exact: a cancel that reported its spend is metered.
3. A cancel with no usage and no output (the ordinary Esc before the first token) now marks
   the total incomplete. Today the `Attempt` path leaves it complete although the input
   spend is unknown; the new rule is honest about it. This is a third delta, not a
   restatement of warm's behaviour.
4. A failed attempt that is not a cancel, with no usage and no output — a connect, auth or
   HTTP failure before any bytes — now marks the total incomplete too. Today the `Attempt`
   path changes nothing for it; the new rule does not know whether the provider metered the
   request. This is the largest visible delta for ordinary failures. (A failed attempt with
   output but no usage already takes `add(None, None)` and was already incomplete.)
   One subtlety: for exactly that no-usage, no-output failure, today's `Warm::count` calls
   `total.add` and clears `last`; the unified rule skips `add` there, so `last` keeps its
   previous value. The successful no-usage case still takes `if error.is_none()`. Nothing
   displays the warming total's `last`, but name the change in the commit.

**Tests.** Extend `record.rs:447` to assert the `Attempt` count also yields
`!complete && priced && unpriced`. Add `error: Some("Cancelled")` with usage: it stays
`complete`, so a metered cancel does not degrade the session total. Add
`error: Some("Cancelled")` with no usage and no output: it is `!complete` (delta 3). Add
`error: Some("ConnectFailed")`, `usage: None`, `output_ms: None`: `!complete` (delta 4).
Assert `front/src/view.rs:679-688` renders `unknown` for a failed `Attempt`; the TUI resume line's format is
covered by the `Resume:` assertion in `crates/lh/tests/binary/tui.rs` (around `:1213`), but no
test exercises the new `≥`/unknown totals through it.

**Behavior change:** the four deltas above; the turn and session totals show `≥`/unknown in
those cases where they used to show an exact count, except delta 2, where the warming and
session cost become exact.

**Size:** S.

---

## P3. Rebuild the request body only when another attempt will send it

**Defect.** `engine/src/model.rs:203-214` records shown text and rebuilds the body, then
decides whether a next attempt exists:

```rust
if (retryable || cancelled) && !empty && record_shown(host, frame.wire, content, reasoning, cancelled)?
{
    body = self.request(host, &frame).inspect_err(|_| run.request_failed = true)?;
}
let Some(delay) = delay else { run.request_failed = !cancelled; return Err(error); };
```

A cancel is not retryable (`model.rs:395-410`), so its `delay` is `None` — a racing stop
during a 401 renewal is the one exception (`:129`, `:136-137`), but a 401 carries no shown
text, so `record_shown` is false there. The rebuild is wasted, and a failure in it replaces
the cancel with a media error and sets `request_failed` (`:209`). The same waste happens on a
retryable failure at the retry limit: `delay` is `None` (`:144-148`), yet the body is rebuilt
before the decision. Gate the rebuild on `delay.is_some()`, the exact condition for another
attempt. The recorded text must stay: a cancelled reply is kept so the user's next prompt
follows it.

**Change.** Compute the decision first, and rebuild only for a real retry:

```rust
let keep = (retryable || cancelled) && !empty && record_shown(host, frame.wire, content, reasoning, cancelled)?;
if keep && delay.is_some() {
    body = self.request(host, &frame).inspect_err(|_| run.request_failed = true)?;
}
```

**Tests.** A cancel with streamed text and a failing `media()` read ends as `Cancelled`, not
the media error, and leaves `request_failed == false`. A retryable failure at the retry limit
with a failing `media()` read keeps its own error and `request_failed == true`. The retry and
`Event::Dropped` tests stay green.

**Behavior change:** a cancel with streamed text now ends as `Cancelled`, never as a media or
request error; a retryable failure on its last allowed attempt also skips the rebuild, so its
`media()` read can no longer replace its own error with a request error.

**Size:** S.

---

## P4. Return a stop that ends the child cleanup wait

**Defect.** `finish_children` (`engine/src/children.rs:332-363`) waits for owned children
after `Cancelled` or `ApprovalRequired`, then discards the wait's result:

```rust
run.stopped = cancelled;
let _ = self.wait_for(host, run, &owned, None, false, true);   // :355
```

On an `ApprovalRequired` end, `cancelled` is false, so `run.stopped` is false, and a user
stop ends the wait with `Err(CANCELLED)` (`run.boundary`, `lib.rs:90`). The error is
dropped; the children are stopped and `serve.rs:51-56` publishes `ApprovalRequired`. A
`Force` ends the same wait, and a forced run is cancelled too.

**Change.** Keep the wait's result, run the stop loop and the approval computation, then
return it:

```rust
let mut waited: lh_core::error::Result<Option<String>> = Ok(None);
if (cancelled || *result == Ok(lh_core::record::Outcome::ApprovalRequired)) && !owned.is_empty() {
    run.stopped = cancelled;
    waited = self.wait_for(host, run, &owned, None, false, true);
}
for name in &owned { host.stop_child(name); }
let approval = self.children(host, &names)?.approval_required || activity.approval_required;
if let Err(error) = waited
    && error.name() == lh_core::error::Error::CANCELLED
{
    return Err(error);
}
Ok(approval)
```

The stop loop must run before the return, so the owned children are stopped as they are
today. Propagating only `Err(CANCELLED)` matches how `run.boundary` ends a normal cancel and
keeps every other wait error dropped, as today; there is no `Outcome::Cancelled`
(`record.rs:49-52`), and a cancel is recorded as a `Done` error (`record.rs:122-133`).

**Tests.**

- `engine/tests.rs:1316` gains a table over `Intent::Stop`, close and `Intent::Force` during
  the approval wait, each with `run.stopped == false`: `finish_children` returns
  `Err(CANCELLED)` and `host.child_stops` still lists every owned child. The existing
  `Intent::Run` case keeps waiting; a normal `Ok(Outcome::Completed)` with running children
  does not wait.
- `a_stopped_run_waits_through_its_stop_for_its_children_until_close_or_force`
  (`engine/tests.rs:1353-1402`): the shared helper at `:1355-1370` returns `(host, result)`
  instead of asserting `!result.unwrap()`. Each call site asserts its own outcome: the plain
  stop (`:1372`) and the no-children case (`:1399`) are `Ok(false)`; `close` and
  `Intent::Force` (`:1394`) are `Err(CANCELLED)`.
- A published-end assertion goes through `Engine::serve` (`engine/tests.rs:638`), not the
  unit call: the recorded `Done` carries `error: "Cancelled"` and no outcome.

**Behavior change:** a stop, close, or force during approval cleanup now ends the turn
`Cancelled` instead of publishing `ApprovalRequired`.
**Risk.** Rare end state; otherwise the same cancellation path as an ordinary stop.
**Size:** S–M.

---

## P5. Refuse a journal write without the lock

**Defect.** `Journal` tracks `locked`, `failed`, `torn`, `bytes`, `durable`, `applied`
(`journal.rs:67-90`). `release()` clears `locked` (`:133`), but neither `write` (`:284`) nor
`sync` (`:248`) tests it. Every current caller holds the lock (`session.rs:221`, `:239-246`,
`:257`; `NativeHost::release` retains it, `runtime/src/execution/host.rs:109-116`), so the phase is a
convention. A future caller that appends after `release()` writes into a log another process
may hold.

**Change.** Add `fn held_lock(&self) -> Result<()>` and call it **first** in `write` and
`sync`, before `self.failed` is read or set, so a refused append does not poison the log:

```rust
fn held_lock(&self) -> Result<()> {
    if self.locked { Ok(()) } else { Err(Error::new("SessionBusy")) }
}
```

`applied()` and the offset getters stay unlocked: views read them.

**Tests.** `release(); append(..)` returns `SessionBusy`, writes no bytes, and leaves
`failed == false`, so `acquire(); append(..)` then succeeds. The fault-injection tests for
`failed` and `torn` stay green.

**Behavior change:** none for current callers, which all hold the lock; a caller that appends
after `release()` now gets `SessionBusy` instead of writing into a log it may not hold.
**Size:** S.

---

## P6. One place ends a turn in the front end

**Defect.** Five fields say a turn runs and what it does: `busy`, `since`, `following`,
`activity`, `model_activity` (`front/src/state.rs:233-240`; `busy` is at
`front/src/view.rs:53`). Clear paths differ:

- `Core::finished` clears all (`state.rs:3401-3405`);
- `Core::unfollowed` returns early unless `following` (`:925-932`);
- `View::stopped` calls `unfollowed`, then re-clears `following` and `since`
  (`view.rs:891-897`);
- the `Done` record arm clears `model_activity` and, when live, calls `unfollowed`
  (`state.rs:3312-3318`, `:3334-3336`);
- `View::fold` clears `busy` and `since` only (`view.rs:884-886`).

For a turn this view is not following (`following == false`), a `Done` therefore leaves
`activity` set. `title()` then says running (`view.rs:773`) while `phase_word()` says nothing
(`state.rs:1005-1020`), and `TurnCancel` stays available (`router.rs:208`, `:343`).

**Change.** Add `pub fn Core::end_turn()` that clears `activity`, `model_activity`, `since`, and
`following`. Call it from `Core::finished`, `Core::unfollowed` (inside its `following` guard),
the `Done` arm (keeping its `live` guard: a replayed `Done` must not clear what a snapshot
just set), and `Core::select` (`state.rs:3511-3514`). Add `pub fn View::end_turn()` that sets
`busy = false` and calls `core.end_turn()`; `View` is the only layer that owns both. Call it
from `View::stopped` (replacing its `following`/`since` clears, keeping `unanswered()`), the
`ends` branch of `View::fold` (replacing its existing `busy`/`since` clears; the `turns`
branch keeps calling `View::running()`, which is what starts a turn), `Ui::released`
(`tui/src/lib.rs:1436`), after
`self.state.finished(...)` in the TUI's `Message::Finished` branch
(`tui/src/lib.rs:1046-1063`), and `Ui::lost` (`tui/src/lib.rs:1372-1383`), replacing its two
hand-written clears. The TUI's `State::select` (`tui/src/state.rs:415-418`) also calls
`self.view.end_turn()` before `self.view.core.select(...)`: the Core method cannot clear
`busy`. `busy` is `pub(crate)` to `front`, so the TUI cannot clear it directly.
Keep `title()` and `phase_word()` as they are: after this, neither the stale `activity`,
`since`, nor `busy` survives an end. `title()` still reads `busy`, the authority's word;
`phase_word()` never did.

**Tests.** A local turn (`following == false`) that receives a stray `Text` and then `Done`
ends with `activity == None`; `title()` is not "running"; `TurnCancel` is unavailable. A
`Done` from another view's turn still clears it. A released turn and a `Message::Finished`
leave `ui.state.state().turn.busy == false`; a session switch with a turn running leaves the
same; a runtime loss while a turn ran leaves `title()` not "running" and `following == false`.
TUI string assertions are untouched.

**Behavior change:** a stale activity word or model word now clears at the next `Done` or
the next idle status (`View::stopped` also runs from a `busy: false` status poll,
`view.rs:420-423`); `released`, `Finished`, `select`, and `lost` also clear `busy`, and `lost`
drops the model word and no longer leaves `following` set. No other display change.
**Size:** S.

---

## P7. Warming publishes the end of its own work

**Defect.** `Lane` keeps `Activity` beside `active`, `paused`, `real_busy`, `finishing`,
`running`, `cancel`, `snapshot` (`engine/src/warming.rs:141-165`), and `Activity` is written
from the flags in `tick`, not owned by them. `finish()` (`:302-307`) sets `active = false`,
`real_busy = false`, `finishing = true` and leaves `activity` as it was until the next tick.
A status read in between shows a refresh that is not running. (`set_active` already settles
its own cases; do not change it: the `Blocked` lane's reason must survive,
`warming.rs:1058-1060`.)

**Change.** Settle in `finish()`, and make the status say a refresh still runs:

```rust
pub fn finish(&mut self) {
    self.cancel();
    self.active = false;
    self.real_busy = false;
    self.finishing = true;
    // A blocked lane keeps its reason; only a phase that still claims work
    // needs settling.
    if !matches!(self.activity, Activity::Blocked(_)) {
        let mut status = Status::inactive("writer handoff");
        if self.running.is_some() {
            status.state = State::Refreshing;
        }
        self.settle(status);
    }
}
```

`settle` wraps the status in `Activity::Refreshing` while `running.is_some()`, so the
variant `finished()` inspects survives and `status()` now returns the inner `Refreshing` too.
Without the explicit `state`, `settle` would keep the variant but `status()` would read
`Inactive` (`warming.rs:193-204`).

The next tick has the same handoff branch: `if self.finishing && seen.active` settles
`Status::inactive("writer handoff")` again (`warming.rs:313-315`), which would undo the state
one tick later. Use the same two lines there: set `status.state = State::Refreshing` before
`settle` when `self.running.is_some()`.

That leaves one more publish. `join_active` calls `lane.finish()` and then `finished()`
(`runtime/src/warming.rs:280-287`); `finished()` and `failed()` clone the settled status and
wrap it in `Armed`/`Idle` without resetting `state`, so they would keep reporting
`Refreshing` after the refresh is gone. In both, clone the status before the generation check
and set `state = State::Inactive` when the activity is `Refreshing`, so the mismatch branches
use the corrected status and `finished()`'s refreshed branch does too (`warming.rs:448-454`,
`:479-486`).

Do not assert `Activity::Real` implies `real_busy`: `real_usage` sets `real_busy = false`
while a preempted refresh keeps `running` (`warming.rs:283-291`).

**Tests.** `finish(); status()` is inactive before any tick when no refresh runs, and
`Refreshing` when one does; after `finished(true)` it is inactive again.
`a_stale_finish_moves_refreshing_to_idle` (`warming.rs:1114-1122`) gains
`assert_eq!(lane.status().state, State::Inactive)`; a new stale `failed()` case asserts the
same. The runtime `Real`-preemption test (`warming/tests.rs:215-219`) stays green.
`lane_characterization` (`warming.rs:1193-1194`) changes its post-`finished(true)` equality
from `launched(Phase::Streaming)` to the same status with `state: State::Inactive`. A blocked
lane's `Activity` stays `Blocked`; `status()` reads inactive with that reason.

**Behavior change:** between `finish()` and the next tick, `status()` reads inactive with the
reason "writer handoff" (an `Off` lane's "disabled" returns at the next tick that reports the run
inactive; a `Blocked` lane keeps its reason), or `Refreshing` while a refresh still runs; once that refresh's
`finished()` or `failed()` lands, it reads inactive.

**Size:** S.

---

## P8. Hygiene

- `web/composer.mjs`: `pending` is initialised at `:82`, cleared at `:88`, written at `:103`,
  and never read. Delete the three `pending` assignments; keep the `composing` early return.
  The header sentence "No prompt text is kept anywhere but the core and this field"
  (`composer.mjs:3`) is false either way: `held` and `base` also hold copies, and
  `this.field` names the textarea, not `held`. Rewrite it to name the core,
  `held`/`base`, and the textarea.
- `host/src/session/list.rs:159`: move "None is absent only when settings_known is true" from
  `settings_known` onto `settings`, where it applies.

**Behavior change:** none; shape-only.
**Size:** S.

---

## Deferred, with reasons

**D1. Runtime owner run phase** (`runtime/src/owner.rs:413`). `busy`, `finishing`,
`send_now`, `inserting`, `launch`, `restarted`, `pending`, `questions`, `handle`, `link`
are one phase machine; `publish` and the foreign-run branch reset them by hand
(`:1143-1215`), and `publishing_a_foreign_run_repairs_and_returns_to_idle` (`:2435`) builds
the illegal state explicitly at `:2441-2448`. The fix is
`run: Option<RunState>` with `begin/publish/end` as the only transitions. It touches every
admission, completion and shutdown path in a 7.3k-line module with concurrency tests.
Do a design spike first: inventory every read of the ten fields, group them by phase, and
prove the grouped type against the existing tests before moving code. Highest value and
highest risk; not a small-diff item.

**D2. Front queue** (`front/src/state.rs:256-264`). `pending` and `pending_admissions` are
joined by index, and `pending(texts)` clears the admissions while keeping the bodies
(`:716-723`), so `admitted()` can insert at index 0 ahead of a body with no receipt
(`:725-736`). The worker already has both halves (`tui/src/worker.rs:527`, `:985-989`) and
`replay.rs:337` copies both, so one `VecDeque<Queued>` is the right shape, but the ordering
rule for an unadmitted body is a product decision: it is the optimistic local echo for a
prompt whose receipt has not arrived, and two prompts with the same text are deliberately
indistinguishable. Specify that rule first, then migrate. Not a small safe item today.

**D3. Typed `Activity`** (`front/src/state.rs:233`). A `&'static str` with ten values, set
from eight places and asserted as a string in three TUI tests (`tui/src/lib.rs:3234`,
`:3523`, `:3793`). P6 fixes the only wrong state; the type is a shape refactor with test
churn and no failing input. Separate change.

**D4. ChatGPT credential** (`host/src/auth/chatgpt.rs:40`). `Ready`/`Refreshing` is a
write-ahead marker; a crash after the marker legitimately forces a re-login. Add
`Refreshing { at_ms }` only if the message needs the age; no state change until the product
decides that an old marker may be retried.

**D5. Decoder flags** (`core/src/wire/anthropic.rs:21-40`). The event order is one table
after `8cbf189`; the flags remain. No failing stream is known.

**D6. Web consumer failure** (`web/transport.mjs:215`). A fold failure stops the stream with
`onRefused("InvalidStream")`, the same terminal state as an authority refusal. Stopping is
correct (the cursor cannot advance past the bad frame); only the reason is wrong. Rename to
`ViewFailed` when the file is next touched.

**D7. `serve` `busy` mirror** (`serve/src/lib.rs:670`). `busy` duplicates `run.is_some()`
and is set at four sites, but every caller re-reads the authority first. Leave it; a future
change should delete one field, not add a check.

## Verification

- `mk check`: offline, lockfile-pinned, every crate; clippy `-D warnings` and the test
  targets. No new test sleeps; timing stays on the test clock.
- `mk test-client-js` for the page: it runs `web/app.test.mjs` and `web/page.test.mjs`
  (`Taskfile.lua:72-77`); plain `node --test web` is wrong because `lh.test.mjs` needs
  `LH_WASM`.
- Each item that changes behavior: its key regression test fails on `HEAD`, passes on the
  item; guard tests may pass on `HEAD`. P8 is shape-only; its gate is `mk check`.

## Ordering

1. P2, P3, P5, P7 (small, independent, no API change).
2. P1 (edit gate; touches history and the runtime edit path).
3. P4 (behavior change in a rare end state).
4. P6 (one clear path in the front end).
5. P8 (cleanup).

## Acceptance

Each item that changes behavior: its regression test green, `mk check` green, and no
behavior changed outside the sentence listed under that item. P8 has no test and changes no
behavior. A plan cannot be literally perfect; this one is done when a fresh review finds no
blocking finding against the criteria above.
