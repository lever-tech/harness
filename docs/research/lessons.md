Non-obvious failure modes and rejected designs from completed overhaul work.
Paths point to the surviving code, not to the removed implementation.

## Daemon and sockets: why can shutdown still hang?

- On macOS 26.3 arm64, a std-only socket-pair probe finds 21 stuck reads
  in 640,000 races with local shutdown; polling first finds 0 in 640,000.
  Changing tests hang in `Connection::drop`, exposing this OS race. [X77]
- A forked child holds copied descriptors until exec, even close-on-exec
  ones. Parallel process starts expose a reopened log as `SessionBusy`;
  closing a descriptor alone cannot establish that its lock is released.
  `crates/host/src/file.rs::Locked` explicitly unlocks on drop. [X53]
- A sibling being spawned can hold an output pipe without any command
  escaping its group. A loaded gate exposes the false escape diagnosis;
  check only with no spawn in flight (`host/src/executor.rs`). [X55]
- Marking every child descriptor close-on-exec is rejected: on macOS it
  replaces posix_spawn with fork plus a descriptor-table pass on every call.
  The remaining socket/accept inheritance window is accepted; the hangs
  attributed to it turn out to be the shutdown/read race. [X72, X77]
- A readiness result is not a promise that accept will succeed. The wait
  audit finds a blocking accept after poll; nonblocking accept must treat
  EAGAIN as nobody there, not an owner failure. [X111]
- Sleep is not proof a paid response is dead. Reject wall/monotonic jump
  detection as a request-cancellation heuristic; TCP keepalive asks whether
  the peer survives. Real lid-close/network-change behavior is untested.
  macOS monotonic time excludes sleep, so displayed ages need wall time.
  See `crates/host/src/http` and `crates/lh/src/cli/attach.rs`. [X114, X120]

## Session log: what must survive recovery and copying?

- Version validation must precede recovery writes. A foreign-version log
  with a torn tail once gets truncated before refusal; the binary regression
  keeps every byte unchanged (`crates/lh/tests/binary/daemon.rs`). [X39]
- A checkpoint once gets framed by both machine and wire. The threshold
  compaction process test exposes a changed request prefix; wire framing
  alone owns this boundary (`crates/wire/src/request.rs`). [X45]
- An archive is not a second database. Keeping archive bookkeeping outside
  the session would make a filesystem move cease to mean the same thing;
  preserve the self-contained session directory. [X60]
- A delete is a rename out of `sessions/` to a random `.delete-<name>` beside
  it, then `remove_dir_all`; the rename is what takes it out of the list,
  and a startup sweep finishes what the removal left. The random name keeps
  a leftover from making a later delete of the same session fail. [X60]

## Config: why not add convenience forms?

- The owner rejects launcher shorthand: "Let's not do these needless
  optimizations for something that user needs to do only ones and then
  never bothers." A second form costs vocabulary for a one-time edit. [X117]
- `snippets` is rejected as the name for private mounts: it names one use,
  but private mounts can hold whole skills. `model: none` is ambiguous with
  a profile's provider model. Keep one noun and a visibility adjective.
  `crates/config/src/layer.rs` resolves the two maps. [X116]
- `lh init` and its replace-and-backup machinery are removed because the
  configuration belongs to the person, including read-only Nix files.
  Generating text does not authorize writing their configuration. [X70]
- Updating the owner's real profile exposes `FrameChanged` on reopen.
  Treating current prompt/config text as immutable session identity makes
  every resting session unusable after an edit. Reframing is silent and
  can invalidate provider cache (`Machine::reframe`). [X57]
- A credential command can itself contain a key. A provider-401 diagnostic
  must name the profile and field, never quote the command. [X37]

## Terminal client: which tests reveal real failures?

- A pty test writes input without draining output and exposes a one-second
  terminal-write timeout. The same unread output makes teardown hang;
  kill-and-wait is not enough for a pty fixture. Treat load-only failures
  as possible races, not permission to stretch the deadline. [X66]
- Tiny-screen screenshots at 20×6 expose an approval's command cut off,
  dangling key separators and three wasted rows. Check consequences, not
  just attractive normal-size screens; audit reaches down to 12×3.
  See `crates/view/src/app` and `crates/lh/tests/binary/terminal_frames.rs`.
  [X89, X106]
- Approving directly from a sessions row is rejected: that row cannot show
  the whole command, the reason and loaded input. Two keys are preferable
  to approving unread work. [X74]

## Tools and MCP: which assumptions fail at boundaries?

- An agent send acknowledged on forwarding can hide the session's refusal.
  A malformed parent client ID finds it; acknowledgment must follow queue
  admission, not mailbox delivery (`daemon/src/registry/agents.rs`). [X19]
- A wait can miss a child that ends before registration, then wait forever
  on a sibling. Test completion before wait as well as after wait. [X124]
- Final Responses output can contain encrypted reasoning absent from the
  deltas. Streaming alone is not the complete response; reconcile the final
  items (`crates/wire/src/responses.rs`, `tests_0.rs`). [X9]
- Real bridged servers reject the stdio initialize dialect as an invalid
  bridge request. Direct remote MCP works without the bridge; do not build
  an unused stdio dialect just to retain that adapter. [X58]
- Foreign skill symlinks can name a private file outside their mount.
  Check resolved containment, not lexical path spelling; the mount is an
  authority boundary (`crates/host/src/file.rs::within`). [X91]

## Tests and the gate: what makes a failure diagnosable?

- A stopped test clock can leave a repaint permanently due and spin the
  terminal loop. Frozen-clock tests must cover scheduling, not merely
  duration arithmetic (`crates/host/src/clock.rs`). [X34]
- A full binary suite's timeout once hides a real socket hang as load.
  Report tests that never finish, not just the step duration; distinguish
  missing completion from a failed assertion (`scripts/budget`). [X110]
- Recovery tests should cut a log at every byte, then ask whether the
  recovered context can actually be sent to a provider. Parsing alone
  misses dangling tool pairs (`crates/session/tests/integration`). [K1]

## Working with models: what should not become a harness rule?

- The owner's delegation assessment: precise briefs produce thorough work;
  open-ended creative work needs the maintainer's direction and review.
  Do not infer architectural judgment from a child's successful tests. [I4]
- A model-facing instruction about a child sharing the parent's working
  location becomes false once launchers are conversation-scoped. Remove
  that promise rather than forcing child inheritance to make it true.
  `crates/config/src/prompts/agent.md`. [X126]
