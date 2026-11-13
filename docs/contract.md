# The call and value contract

2026-11-13, written by the coordinator. Normative for the spine. It replaces the old shape in
`session/machine/batch.rs`, `machine/tools.rs`, `fold/addresses.rs` and the workers' `output`,
`mcp`, `agent`. Sources: D-21 to D-24 and `overhaul/dataflow-spec.md` on the integration branch.
What is not built yet is marked (later).

## 1. Three promises

1. **Durable.** A fact exists when its log line is on disk, and only then. Bytes a line names are
   on disk before the line is. After a crash the log alone says, for every call, one of: never
   started, may have run, ended with this result.
2. **Reproducible.** The log says exactly what went in and what came out of every step: what the
   model was sent, what each call was given, what the gate saw, what came back, what the model was
   shown of it, and what every name meant at every point. Bytes are named by their SHA-256, so a
   copy of a session can be checked against its log with `shasum`.
3. **Modular.** Each concern has one owner and a narrow interface. The machine knows calls, not
   tools. A tool is a planner (pure) and a target (I/O); a new one touches neither the machine, the
   fold nor the store.

## 2. Values

A **value** is immutable bytes in the session's object store, named by the SHA-256 of those bytes.
A **reference** to it is what records carry:

    {id: <64 hex>, kind: bytes | json, bytes: N, media?: "image/png", partial?: true}

- `id` is the digest of the stored bytes and nothing else. Kind and media are facts of the
  reference, not of the object: the same bytes may be text to one call and JSON to another.
- `json` means the stored bytes are one JSON value exactly as the target gave it. They are never
  re-serialized, sorted or coerced.
- `partial` means the capture stopped early (limit, timeout, kill, lost stream). A partial value can
  be read and loaded; nothing may present it as the whole.
- Empty bytes are a value. No value is the absence of the reference.
- Limits: 16 MiB per value, 64 KiB for a diagnostic part, 16 parts per result, 16 loads per call,
  64 MiB loaded per call. Each is tested at the limit and one over.

## 3. A call's result

    status, reason?, exit_code?, signal?, error?      how it ended (as today)
    started_ms, elapsed_ms                            when
    value?                                            the primary value
    parts: [{name, value}]                            the rest: "stderr", later MCP content parts
    bound?                                            the name `store` gave the primary value

`status` keeps `interrupted` for "the process that ran it is gone; it may have run". No status is
ever upgraded by guessing. What the model reads is the message's `content`, written once with the
result and never regenerated: it is a view of the value, and it is in the log verbatim.

Shell: value is stdout; stderr is the part `stderr`; `2>&1` in the command merges them by the
target's own means. MCP: value is `structuredContent` as given when present, else the text; every
content block is a part (children's work). Agent: only a completed wait on one child has a value,
the child's answer; send, stop and a wait on several have none and refuse `store`.

## 4. Names

A name resolves to a reference at one moment and is frozen there.

- `N`: the primary value of the call with ordinal N. Ordinals count every call ever made in the
  session from 0 and are never reused, whatever edits, rewinds and compaction do. `N/stderr` and
  other parts by name.
- A stored name: what the latest `store` of that name bound. Binding is a fact of the result line
  (`bound`), so it is atomic with the result and independent of the context: compaction cannot lose
  it, a rewind restores the bindings of its destination, and the fold can answer "what did `x` mean
  after record S" for any S.
- A name whose call produced no value keeps its previous binding in the log, but for the rest of
  that reply the name is refused: a later call must not read yesterday's `x` believing it is the one
  just asked for.
- An attachment name and a mounted file are not values until frozen: the host copies their bytes
  into the store first (section 5, step 2).
- (later) the tree of D-22: `scratch/`, `agents/NAME/last`, `log`, `context`, listings, ranges.

## 5. One call, in order

A reply's calls are taken one at a time, in order. For each:

1. **Plan** (pure). The tool's planner turns the call into: a label, the text its rules match, its
   loads (slot, name), its `store`, a timeout, and what the target needs. A call that cannot be
   planned gets an `invalid` result and the next call is taken.
2. **Freeze.** Every load is resolved to a reference. Names the log already binds resolve in the
   machine. A mount or an attachment goes to the host as one `Freeze` effect and comes back as
   references to snapshots. A name that resolves to nothing, or a failed snapshot, is an `invalid`
   result; the target does not run.
3. **Gate.** The rules see the plan and the frozen loads. A policy program gets the same as JSON:
   `loads: [{slot, name, value: {id, kind, bytes}, path}]`, where `path` is the value's object
   file, added by the host, which cannot change under the program. The approver is told the same
   loads with the question.
4. **Decide.** The decision is appended with the frozen loads:
   `policy {call, decision, rule?, why?, approval?, loads: [{slot, name, value}], ...}`.
   A decision that lets the call through is synced before the target is asked: from that line on
   the call "may have run". A decision that lets nothing through is followed at once by its result.
5. **Run.** The target gets the plan, the call's ordinal and the frozen loads. It never resolves a
   name and reads no log.
6. **Result.** The target's values are in the store and synced, then the result line is appended:
   the message with the result of section 3. The machine sets `bound` on that line, to the name
   the call was to store and only when there is a value; a target knows no names. The fold binds
   when it takes the line.

A stop, a halt or an approval nobody can give ends the reply as today: the calls not yet decided
get `not_run`, without a policy line.

## 6. Order on disk, and what a crash leaves

| The crash came | The log shows | Recovery writes |
| --- | --- | --- |
| before the policy line is synced | a call without a decision | `not_run` |
| after it, before the result line | an allowed call without a result | `interrupted`: it may have run; never retried by lh |
| after the values, before the result line | the same, plus unnamed objects | the same; unnamed objects are swept |
| after the result line | the result | nothing |

At most one call can be in the second or third row, because calls are decided one at a time.
A decision that let nothing through and has no result yet (a deny, an ask nobody answered) ends
as it says: recovery writes the skip the decision gives.

The fold refuses a log that breaks this, when it is written and when it is read back:

- a decision while an earlier decision has no result;
- a decision that decides nothing, or an approval that answers no ask;
- a result that ran, or may have run, without a decision that let it through;
- a skip whose reason is not the one its decision gives (`invalid` needs no decision);
- a load whose value is not what its name meant at that record (a file's snapshot is taken as
  the host gave it).
The object store's own order: write to a temporary file in the store, sync it, rename it to its
digest, sync the directory. An object is never opened for writing again. A reference the log holds
whose object is missing or does not hash to its name is reported as lost when read; nothing is put
in its place.

## 7. What the log must let a reader reconstruct

| Question | Where it is |
| --- | --- |
| What was the model sent? | `frame`, the context the fold gives at that record, `attempt.body_sha256` to check it |
| What did it answer? | the assistant `message`, `attempt` (request id, usage, timing, retries) |
| What was a call given? | its `policy` line: frozen loads by digest; the call's arguments in the reply |
| What did the gate see and say? | the same line: rule number, why, the approver's answer |
| What came back? | the result line: status, values and parts by digest, times |
| What was the model shown? | the result message's `content`, verbatim |
| What did a name mean, and when? | `bound` on result lines; the fold's binding history |
| Under which settings? | `settings`, `frame`; (later) the digest of the approved configuration closure |
| Who typed what, from where? | `input` with client, key, origin, time |

Nothing that decides behaviour may live only in memory or only in a file the log does not name.

## 8. Who owns what

| Module | Owns | Does not know |
| --- | --- | --- |
| `core::value` | the reference, its limits and checks | files, tools |
| `core` planners, one per tool | a call's plan: label, rule text, loads, store | the log, the store |
| `session::fold::names` | ordinals, bindings and their history | files, tools |
| `session::machine::call` | the six steps for one call, the crash table | which tool it is |
| `host::objects` | bytes on disk by digest: put, snapshot, open, check, sweep | calls, names |
| daemon targets, one per tool | running a planned call with frozen loads into the store | names, policy |

A tool is added by writing a planner and a target. A target is tested against the store and a fake
clock; the machine is tested with values only; the fold is tested with records only.
