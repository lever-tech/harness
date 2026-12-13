# Decisions

Why lh is built the way it is: standing design decisions and their reasons.

### Why keep configuration files closed?

- Includes are closed units with declared inputs; replacement takes a whole
  entry. This makes a shared crew portable without hidden fallback fields.
  Includes stand only at root keys, so tool data is not mistaken for loader
  syntax.
- YAML merge keys replace the earlier ban: the parser repeats fields inside
  one file before lh reads them. This removes repeated profile fields without
  cross-file inheritance or root defaults. 
 
- Foreign trees are confined, but digest approval of their contents is not
  built. An include is trusted as the person’s own line until sharing has real
  use; confinement is not consent to changed code.
- Configuration errors do not quote source lines: those can hold secrets and
  errors can reach a model.

### Why keep platform work outside agent semantics?

- Agent semantics belong in portable libraries; the embedder joins them to
  platform I/O. Provider codecs stay separate from the session machine, so
  embedding the machine does not require codecs. Host modules become crates
  only when a second consumer exists.

### Why distinguish stored values from what the model reads?

- Each call is frozen and decided when reached, not before the whole reply.
  Later calls can load earlier results, and a crash leaves at most one call
  whose effect may have run.
- The fold checks call/decision/result order and frozen loads on reading as
  well as writing. Reproducibility must not depend on a well-behaved writer.
 
- Stdout and stderr get separate, equal display budgets: build tools often
  write everything to stderr. Cross-stream order is sacrificed; a command
  that needs it merges its own streams.
- MCP text is the model’s view even when the stored value is structured JSON:
  servers write text for models and structured values for programs. Raw JSON
  bytes preserve identifiers that re-serialization could change.
- File expansion belongs at the host, not in clients or protocol text parsing.
  Only listed names are mentions, so ordinary @words remain prose; the log
  keeps the sender’s portion so edit-and-resend does not append files twice.
 

### Why keep authority in layers?

- A session’s own layer answers alone: its profile is the whole statement of
  what it may do, and no ancestor’s profile can narrow or widen it. This
  avoids regex algebra and keeps every session readable on its own terms; a
  parent decides only whether it may be started at all, and the tree’s
  `auto`, `running` and `attended` cross every edge. [
  crates/core/src/grant.rs]
- Stop reaches the whole tree on its first use. Turn-specific ownership and
  a second escalation stage add distinctions nobody requested; the accepted
  cost is also stopping a person’s work in a child.

### Why preserve uncertainty after a failure?

- A torn final log line is cut only after validating the header. Effects begin
  after their record is flushed, so that fragment was never acted on; an
  unreadable version must never be repaired by this build. [
  crates/daemon/src/log.rs]
- An unreduced automatic-summary failure may continue with fitting context;
  manual or reduced-summary failures end the turn. Work that can go on should
  not halt, but a context that cannot fit must not be hidden. [qualified
  by current crates/session/src/machine/compact.rs]
- Refusals go to the sender, not watchers, and stay out of the session log:
  they are not work the session went through. The person’s journal records
  what clients hear instead.

### Why is the inbox a walk rather than another screen?

- The terminal keeps the session view as its main screen. Visiting the session
  is the approval preview: it preserves context without a second preview or
  row-level approval rule, and avoids an extra key for one-session users.
 
- A question discards pending input when it takes focus: keys meant for the
  previous view must not grant consent. One controller gives terminal and
  page the same meaning for a key.

### Why one host and no public connect protocol yet?

- Every entry point, headless included, uses one daemon. One log owner and
  roster keep tree limits and the session’s truth shared.
- Keep the client protocol private until an outside client establishes its
  needs. A pipe bridge would freeze the vocabulary; JSON-RPC, WebSocket,
  gRPC, varlink and 9P replace framing, not that vocabulary. This does not
  replace the owner’s web/app remote requirement.

### Why do child answers remain tool results?

- A running child keeps its parent’s turn open. Completion tells the parent
  which wait to call, rather than forging an implicit tool call or giving
  the child’s words user authority. No idle parent is woken into a turn
  nobody requested.

### Why refresh a resting session’s profile?

- Reopening takes the profile’s current frame instead of refusing changed
  prompts. Otherwise a prompt-file edit makes existing sessions dead ends;
  the accepted cost is a cache write.
