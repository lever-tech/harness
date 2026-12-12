Durability, process lifetime, clocks, and where agent programs run.
Measured cache lifetimes and platform traps that constrain changes here.

## What survives a crash?

- The append-only session log is truth; compaction and rewind change context,
  not archived facts. One actor owns its locked writer; its lock is innermost.
  `daemon/actor.rs` syncs records before publishing or dispatching effects.
- Objects reach digest names after file sync, rename, and directory sync;
  only then may a result name them (`host/objects.rs`). Log-cut tests cover
  recovery, not a power-loss/fault-injection proof.
- Opening validates the header before repairing a torn final line or sweeping
  temporary objects. Interior corruption fails; a foreign-version log stays
  byte-for-byte unchanged (`daemon/log.rs`). There are no converters.
- Recovery marks allowed unfinished calls interrupted, undecided calls not
  run, and ends the old turn failed `Interrupted`. It never replays a possibly
  executed effect (`session/machine.rs`). `continue` is explicit, not exact
  automatic continuation after a crash.
- Remote exactly-once effects need remote idempotency or reconciliation.
  Interpreter snapshots cannot supply it. Temporal also separates retryable
  activities: https://docs.temporal.io/activities
- Temporary objects are swept; digest-named objects committed but never
  referenced are not collected. Verification and consumption open separately:
  same-user mutation between them is not excluded (`host/objects.rs`).
- Attempts retain accounting and faults, not a request killed before its
  result. The interaction journal records client faults/refusals too; its own
  write failures remain best-effort, not durable evidence.

## Why does the daemon leave, stay, or change builds?

- A client starts the owner on demand. Accepted work outlives disconnection;
  otherwise unattended and remote use would depend on a terminal staying up.
  No clients and no running turns starts a 300 s rest; zero disables exit.
- Another build yields only with no other client and no running turn; an
  in-use owner serves a compatible client or explains the protocol mismatch.
  Identity uses device, inode, size and change time, not a version string
  (`daemon/client.rs`, `connection.rs`).
- Reconnect retains client identity and prompt key: resending an uncertain
  submission admits it once. Retry starts immediately, then doubles 500 ms
  to 8 s. Drafts stay unsent while disconnected [X29].
- SIGTERM reaps command groups and records cancellation (two-session process
  test). SIGKILL leaves commands alive: no owner survives to reap them.
  A pipe-watching helper per command waits for an actual need [X43].
- Keep stable lock inodes: unlinking one with waiters can split ownership.
  Empty lock files are not active owners or descriptor leaks. Unlink only
  the socket still bearing the owner's identity (`host/socket.rs`).

## What does sleep do to deadlines?

- macOS `Instant` stops during sleep; command/request deadlines count awake
  time. Displayed ages are corrected from wall time; cache age uses recorded
  wall time. Tests use the injected clock (`host/clock.rs`).
- Wall/monotonic jump detection to abort requests was rejected: short sleep
  can preserve a connection; aborting throws away a paid reply [X114].
- TCP keepalive asks after 15 s idle, every 5 s, with 3 unanswered probes.
  Dead routes should fail in about 30 s awake, also after network/VPN changes.
  System `TimedOut` is failure, not an idle tick (`host/http/stream.rs`).
  Options are unit-tested; real lid-close/network-loss recovery is untested.

## Which bounds prevent a quiet hang?

- Admission allows 256 connections; excess peers still see only a close.
  The 32-live-session budget is soft: subscribed/busy actors can stay.
  There is no summed descriptor admission count across independent roots.
- Startup raises the soft FD limit within the hard limit and macOS's 10,240
  ceiling; the measured inherited shell limit is 256. A busy session costs
  about 10 descriptors. Aggregate admission waits for observed exhaustion;
  descriptor-count assertions are unstable under parallel tests [A1].
- Records cap at 16 MiB; pages hold 4 records, lines 64 MiB + 64 KiB
  (`daemon/transport.rs`). Client delivery is byte-bounded. Sequence-based
  catch-up instead of queues waits for measured client lag [X31].
- Connect including lookup caps at 15 s; HTTP idle at 120 s; cancellation
  ticks every 20 ms. No absolute deadline kills a dripping reply: none was
  found in 105 sessions, and an arbitrary limit also kills long reasoning.
  Filesystem stalls still stall sync; an MCP call waits behind its busy slot.
- Launchers run on the registry thread; a slow one holds mail for its command
  timeout (default 60 s). Keep them print-only; asynchronous opening was
  rejected as machinery unnecessary for the default printing line [X125].
- Configured retry budget is 300 s (0 disables; maximum 1,800 s), from first
  failure to last retry start. Backoff doubles 500 ms to 30 s, adds up to 25%
  jitter; `Retry-After` must fit. The type's 600 s default is not the profile's.
- Retry lookup/connect/transport faults, timeout, incomplete stream, empty
  reply, provider faults, invalid/duplicate/tool-limit calls, HTTP
  408/425/429/5xx. Authorization, malformed data and provider-ended output
  limits fail instead of repeating (`session/retry.rs`).
- Stall/loop detection, whole-task time/token/money budgets and automatic
  continue-until-done belong in user flows, not the harness [D-59].

## When does a provider forget the prefix?

I7 sends unique random-English prefixes, then `Say ok.` in the same session.
Six models × two sessions: 60 one-request probes, gaps A=0/4/9/20/45 and
B=0/6/14/30/60 min, from the previous probe's end. Total prompts: about 41k
tokens, Claude about 43k, Fable 18k. All hit (99.384–99.965% cached), across
four daemon restarts. Cost $3.01430623 includes preflight/fills; selfhost
cannot answer preflight (`RequestTimeout`). I7's measured prices:
| Model | Mean hit USD | Mean cold fill USD |
|---|---:|---:|
| GPT-6 Luna | 0.000433454 | 0.00411815 |
| GPT-6.1 Sol | 0.00457536 | 0.082364 |
| GPT-6 Astra | 0.04336960 | 0.411820 |
| Claude Opus 5.5 | 0.00874540 | 0.342376 |
| Claude Haiku 5.5 | 0.000434119 | 0.00857225 |
| Claude Fable 5.2 | 0.00423514 | 0.290824 |
Long I7: three fresh sessions per Luna/Sol/Haiku/Opus, 12 fills, 8 one-request
probes at 90/120 min; $2.10943430 including fills. The owner ends it before
planned 180/240/360 min probes; those gaps are untested.
| Model | Gap min | Prompt | Cached | Written | USD |
|---|---:|---:|---:|---:|---:|
| Luna | 90 | 41171 | 0 | 0 | 0.00411960 |
| Luna | 120 | 41173 | 0 | 0 | 0.00411980 |
| Sol | 90 | 41170 | 40960 | 0 | 0.00456600 |
| Sol | 120 | 41170 | 0 | 0 | 0.08239000 |
| Haiku | 90 | 42803 | 0 | 42799 | 0.00856220 |
| Haiku | 120 | 42802 | 0 | 42798 | 0.00856200 |
| Opus | 90 | 42799 | 0 | 42795 | 0.34245600 |
| Opus | 120 | 42798 | 0 | 42794 | 0.34244800 |
- Observed full-hit/miss bounds: Luna/Haiku/Opus 60/90 min; Sol 90/120 min.
  Astra/Fable hit 60 min; longer gaps untested. These are sparse endpoint
  observations, not provider-wide guarantees. Mean hits cost 1.5–10.5% of cold.
- Responses sends session-stable `prompt_cache_key`, no built-in retention
  field (`wire/lib.rs`). ChatGPT also uses session affinity. Claude sends
  `cache_control:{type:ephemeral,ttl:1h}` at system and conversation ends;
  5 min omits ttl (`wire/anthropic.rs`). All measured Claude writes are 1h.
- Cache keys matter: identical prefixes under another key can miss. Sol
  mining finds 3,866/24,045 pairs >5% short; shortfalls fall 71% to 3.5%
  alongside affinity, not proof of causation; estimated missed reuse 166M
  tokens. Residual 3.5% and Luna's historical zero median reuse are unexplained.
- Display is an estimate from when the last measured request began on the
  wall and the configured lifetime, not a provider query: a provider counts
  its cache from when it got the prefix, not from when it answered. Cold
  cost counts input, or cache writes when reported.
  X120 Sol/Luna/Haiku live checks cost $0.007: timestamps within 1 s of wall;
  glance matches last attempt. Claude over another wire uses input pricing
  until a write is reported. No cold-request approval threshold is built.
- No warmer is built, and nothing warms a session on its own: `lh warm` and
  `/warm` are the whole of it. A TTL simulation over the owner's logs, 75
  Anthropic attempts, leaves gaps of at most an hour, so an automatic warm
  inside Claude's 1h TTL would have fired zero times; a warm pays a full
  prefix read to keep a cache the TTL usually keeps anyway. The hour is kept
  rather than split, automatic warming stays out, and one built later is
  opt-in and off by default [D-59, X127].
## Where do programs run, and who confines them?
- Named shells are launchers, not necessarily UNIX or local. Stored bytes
  arrive as stdin, not shared files. Children resolve their own profile's
  launchers in the root's directory, not the parent's later working directory
  (`daemon/sessions.rs`). Remote clients carry the same protocol through a
  user command: measured 46 ms through a local pipe versus 19 ms at a socket.
  Reach/admission belong to the carrier; client directory names must exist there.
- Rules are not a sandbox. The owner's words: "isn't it's a responsibility
  of the user to run agent in the sandbox?" Keep daemon sockets, credentials
  and private state outside it; model obedience is not confinement [D-59].
- No embedded runtime makes arbitrary programs safe or durable: imports and
  native callbacks retain authority; fuel cannot bound a hung callback.
  Require a measured gap before adding a second executor.
## Which hard facts must a maintainer not relearn?
- macOS Unix-socket paths must be shorter than 104 bytes; use short test roots.
- macOS shutdown/read race: 21/640,000 hangs; poll-before-read: 0/640,000 [X77].
- Both socket readers poll first; a second local shutdown cannot wake the race.
- Readiness can precede an empty accept; use nonblocking accept, handle EAGAIN.
- macOS fork/spawn copies descriptors before exec, even CLOEXEC ones; unlock explicitly.
- Serialize pipe creation/spawn before diagnosing escaped children holding output.
- Remaining macOS socket/accept CLOEXEC race: ~5e-5/event; fork plus FD scan costs too much.
- SIGKILL cannot reap descendants; test fixtures must clean their process groups.
- PTY tests must drain output while waiting: full terminals are not provider hangs.
- Terminal fix: 72/72 and 24/24 passes under 12/8 parallel runs; before, 4/48 fail [X66].
- Load-only failures are races until disproved; keep the failed run's directory.
- Tests use injected clocks/barriers, not real sleeps/providers; frozen clocks have no due timer.
- macOS Instant excludes sleep; Darwin rejects soft FD limits above 10,240 even with infinite hard limit.
- Install macOS executables by rename; overwriting running images produces Killed: 9.
- Case-insensitive filesystems collide on names differing only by case.
- Private files require one link: no session hard links; settings change between turns; YAML scalars are text.
- Deferred name/effort wishes are lost on crash; the border shows settings in force [X96].
- Checkpoint store reminder: listing succeeds 10/10 versus 5/10; summaries alone lose IDs.
- Default AGENTS.md line: rule retention 6/6 versus 0/6 without; other rules are personal.
