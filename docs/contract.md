# The call and value contract

2026-11-13, written by the coordinator. Normative for the spine. It replaces the old shape in
`session/machine/batch.rs`, `machine/tools.rs`, `fold/addresses.rs` and the workers' `output`,
`mcp`, `agent`. Sources: D-21 to D-24 (`decisions.md`); the research behind it is `research/context.md`.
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

    {id: <64 hex>, kind: bytes | json, bytes: N, media?: "image/png", partial?: true, lines?: N}

- `id` is the digest of the stored bytes and nothing else. Kind and media are facts of the
  reference, not of the object: the same bytes may be text to one call and JSON to another.
- `json` means the stored bytes are one JSON value exactly as the target gave it. They are never
  re-serialized, sorted or coerced.
- `partial` means the capture stopped early (limit, timeout, kill, lost stream). A partial value can
  be read and loaded; nothing may present it as the whole.
- `lines` is the number of line feeds among the bytes, present when the bytes are UTF-8 from the
  first to the last, or to where a partial value was cut. Without it the value is not text.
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

### 3.1 What each target gives

A value of zero bytes is a value. A result that has none says so by having none. A call that ends
other than by exiting (timeout, cancel, signal, limit, failed, a process that left the group) keeps
what was read, marked `partial`.

**Shell.** The value is stdout, every byte up to the value limit, kind bytes. Stderr is the part
`stderr`, kept up to the diagnostic limit and present only when the command wrote some. The two
come through separate pipes, so their order against each other is not recorded; a command that
wants one stream says so in its own language (`2>&1`). Past the value limit on stdout the command
is stopped: status `limit`, the prefix a partial value. Past the diagnostic limit on stderr the
rest is read and dropped, the command goes on, and the part is partial.

**MCP.** A tool call keeps what the server returned.

- The value is `structuredContent` when the result has one: the bytes of that member as the server
  sent them, kind json. Otherwise it is the texts of the text blocks joined by one newline, kind
  bytes. A result with neither has no value.
- Every content block is a part, named by its position (`0`, `1`, ...): a text block is its text;
  an image or audio block its decoded bytes, `media` from `mimeType`; an embedded resource its text
  or its decoded blob, with its `media`; anything else (a resource link, an unknown type, base64
  that does not decode) the block itself as sent, kind json. Blocks past the sixteenth are not kept,
  and the text says how many.
- `isError: true` is a call that exited 1. Its value and parts are kept all the same.
- A listing or a description (no `tool`, or a `tool` without arguments) has the shown text as its
  value.
- Not kept: the result's `_meta`, the annotations of a block that was decoded, members the
  protocol does not name.

**Agent.** Only a wait that covers exactly one child and finds it idle with an answer has a value:
that answer, byte for byte, kind bytes. A send, a stop, a wait that covers several children, and a
wait that ends while the child still runs have none. `store` is refused when the call is planned
unless it is a wait that names one child: only then is it known beforehand what would be stored.

### 3.2 What the model reads

The headline and notes, a blank line, a view of the value, then the parts. A line in square
brackets is the harness speaking, never output.

- Shell: stdout, whole if it fits the shell's `output_bytes`, else cut in the middle with
  `[N lines omitted; "7" holds the whole output: read parts as stdin, e.g. …]`. When there is
  stderr: a line `[stderr]`, then stderr by the same rule and the same budget, its cut naming
  `"7/stderr"`; a partial one ends with `[stderr past 64 KiB was dropped]`. With `store`, the line
  `stored as "x": B bytes, L lines` stands for stdout; stderr is shown all the same. Of an output
  that a load alone would show cut, that line goes on to say how a part is read, as the cut does.
- MCP: the text blocks, joined, by the shell's rule, since a server writes text for a model and
  structured content for a program. If the value is structured content: with no text block it is
  shown pretty-printed; with text blocks one line says it exists,
  `[structured content: B bytes; load "7"]`. Every block that is not text is one line:
  `[1: image, image/png, B bytes; load "7/1"]`.
  With `store`, the `stored as` line stands for the view and for the text blocks; the lines of the
  other blocks follow.
- Agent: as the registry words it; the value, when there is one, is the answer inside it.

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
   planned gets an `invalid` result and the next call is taken. So does a call for what the grant
   does not hold (section 9): a server, a tool of it, a mount, a profile to start.
2. **Freeze.** Every load is resolved to a reference. Names the log already binds resolve in the
   machine. A mount or an attachment goes to the host as one `Freeze` effect and comes back as
   references to snapshots. A name that resolves to nothing, or a failed snapshot, is an `invalid`
   result; the target does not run.
3. **Gate.** The session's own layer answers, and no other (section 9). The rules see the plan and
   the frozen loads. A policy program gets the same as JSON:
   `loads: [{slot, name, value: {id, kind, bytes}, path}]`, where `path` is the value's object
   file, added by the host, which cannot change under the program. The approver is told the same
   loads with the question.
4. **Decide.** The decision is appended with the frozen loads:
   `policy {call, decision, layer?, rule?, why?, approval?, loads: [{slot, name, value}], ...}`.
   A decision that lets the call through is synced before the target is asked: from that line on
   the call "may have run". A decision that lets nothing through is followed at once by its result.
5. **Run.** The target gets the plan, the call's ordinal, the frozen loads and the grant the call
   was decided under. It never resolves a name and reads no log.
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
  the host gave it);
- a grant with no layer or more than 16, and a decision by a layer the grant in force has not.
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
| What did the gate see and say? | the same line: layer, rule number, why, the approver's answer |
| By whose rules, and which were they? | the last `grant` line before it: every layer whole, rules in order |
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
| `core::grant` | a session's own layer, carving, the gate over it, the depth bound | the log, config files |
| `host::objects` | bytes on disk by digest: put, snapshot, open, check, sweep | calls, names |
| daemon targets, one per tool | running a planned call with frozen loads into the store | names, policy |

A tool is added by writing a planner and a target. A target is tested against the store and a fake
clock; the machine is tested with values only; the fold is tested with records only.

## 9. Authority

A profile asks for things: rules for its calls, MCP servers and the tools of each, mounts, profiles
to start. That request is a **layer**. A session's authority is its **grant**: its own layer, the
values of its tree, and the layers of the sessions it was carved from.

```
grant {tree: {auto?, running, attended?},
       layers: [{profile, policy?, servers?, mounts?, agents?, agent_targets?}, ...]}
```

Its own layer comes first and is the whole say. Nothing another session's profile asks for reaches
it: no rule, no server, no mount, no profile it may start. Nor is anything merged or intersected —
one layer answers, and its answer stands.

- The servers a session reaches, the tools of each, the mounts `load` reads and the profiles it may
  start are those of its own layer, and of no other. A parent that has none of them changes
  nothing; a parent that has all of them adds nothing.
- A call's decision is its own layer's: the last rule that matches, else a program that layer
  names, else an ask. The policy line names that layer, which is always the session's own, 0.

**Carving.** A session a person starts has one layer, its profile's. A session another session
starts has its own layer, then every layer of its parent: it was carved out of its parent, and its
log says so. Those layers decide nothing of what it may do. What a parent keeps of the child is
the power to start it at all: the parent's own layer must name the child's profile, by that name
or under one of its own `agent_targets`, or the prompt that would start it is refused. The root's
profile is the statement of which sessions its tree holds, and nothing more.

**The tree's values** come from the root and reach every session beneath it: `auto` (what would ask
is allowed; a deny stands), `running` (how many sessions beneath the root may be in a turn at once)
and `attended` (a person answers what the tree asks: a call that asks waits for the answer, in
whichever session it is; without one it ends its turn and says so). A stop of a session stops every
session beneath it.

**Attended.** A client says once, in its `Hello`, whether a person is at it. A root it makes is
attended if so. A prompt it sends to a session that is not makes that session attended, before the
prompt is in the log: the person is here now. Nothing else a client sends does that, and looking at
a session does not. It never goes back: a question waits for a person who has left. The sessions
beneath learn of it as they learn of anything in a grant, with the next prompt their parent sends
them; one that is at work meanwhile and asks still ends its turn.

**In the log.** The grant in force is the last `grant` line. A machine writes its grant first; it
writes again only when the grant changed:

- when its owner starts it with another (the person edited a profile, or changed the session's);
- when an accepted prompt comes from an attended client and the session was unattended;
- when a parent's prompt arrives. Every prompt from a parent brings the parent's grant as it is
  then, the child is carved out of it again, and a changed grant is in the log before the prompt.
  A prompt from a parent that may not start the child's profile is refused.

A session reopened without its parent runs with its own layer as the profile says now, and the
layers its log holds behind it. So no session's authority depends on a file that changed since,
except through a line that says when.

Up to 16 layers: a session stands at most 16 deep from the root, and a child that would be deeper
cannot be started.

## 10. A turn and the agents it started

A turn is the work one prompt asked for, and that includes what its agents were sent to do. So a
turn does not end on the model's answer while an agent the session started may have more to say:
it **rests**.

- The answer is in the log and shown as any other. The turn's phase is `agents`.
- An agent that ended a turn by itself, of which the session was not told by a wait, is named to
  it in a prompt from the owner (`origin: children`): one line of how it stands, and the wait that
  gives what it said. The words of an agent reach the model only as a call's result, never as a
  prompt. Then the model is asked again.
- An agent that was stopped is no news: whoever stopped it knows.
- When no agent of the session runs and none is left to name, the turn ends as completed.
- A prompt from the user while the turn rests goes on with it, as during any turn. A stop ends it.
- A prompt with `origin: children` starts no turn: nobody asked for one.

Each agent is told of once, so a model that ignores the notice ends its turn at the next answer.
After a crash a resting turn is closed as any open turn is (section 6); what its agents said is
still theirs to give to a wait.

