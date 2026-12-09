This file explains lh's ownership, data and library boundaries.
It preserves the reasons for them, rejected alternatives and useful open ideas.

## Why is a session a machine rather than a conversation loop?

- Prompts, provider output, approvals, children and stop requests arrive
  independently. A blocking conversation stack makes unrelated inputs wait
  for its current operation. `lh-session::machine::Machine` instead takes an
  input and supplied time, then returns effects for its owner to perform.
- The machine owns agent semantics, not platform services. This makes the
  same transition usable by a native owner or an in-process test. An
  embedded workflow runtime loses because program counters, replay,
  language versions and suspended effects need another execution contract.
- The owner rejects that expansion: "I feel like it becomes unjustifiably
  complicated too quickly though." [D-15] Typed plans and capability graphs
  remain alternatives for durable workflows, not proof that shell-shaped
  interaction is inferior. No matched weak/strong-model trial establishes
  shell as the cheapest orchestration language.

## Why does the log outlive the context?

- Compaction changes what the model reads, not what happened. The fold keeps
  past contexts and source-addressed messages; history is a separate
  projection. Otherwise summarising would also destroy evidence and rewind
  destinations (`session/src/{fold,history}.rs`).
- Rewind restores a past context and its stored-name bindings. It does not
  roll back files or external effects. A second mutable conversation store
  loses because recovery and live execution could disagree about the past.
- Durable records precede dispatched effects. Recovery closes an unfinished
  turn and marks its unresolved allowed call as possibly run; it does not
  replay that effect. Transparent restart loses because a remote service
  may commit before its reply reaches the log (`machine::recover`).
- Calls are frozen and decided when reached, one at a time. A later call can
  consume an earlier result; at most one decided call lacks its result.
  Pre-authorising the whole reply loses these properties (`machine/call.rs`).

## Why must every entry point use the daemon?

- Interactive and headless clients share the same owner. Otherwise two
  entry points could disagree about approvals, running descendants or the
  session's next record. `lh run` follows the turn that accepts its prompt,
  rather than owning a second execution loop. [D-36]
- One actor owns each live machine and log. Workers own effects and send
  results back through its mailbox. Shared mutable session state loses
  because it makes input ordering and failure recovery a coordination task
  at every caller (`daemon/src/{actor,sessions,workers/mod}.rs`).
- The registry owns actor lifetime, child routing and the roster. Idle
  actors may retire without deleting their sessions. A permanent process
  per stored conversation would confuse durable identity with live cost.
- A refused submission returns to its sender, not all viewers. Otherwise a
  parent can mistake mailbox delivery for child acceptance, and unrelated
  clients receive faults they did not cause. Refusals do not become session
  history (`actor::Mail::Submit`, `registry/agents.rs`). [D-58]

## Why are terminal and browser clients, not separate harnesses?

- A client may disappear while accepted work continues. Separating its
  lifetime from execution supports many windows and remote supervision
  without transferring ownership of the session.
- `lh-view::app::App` holds terminal interaction state. A native browser
  client in `lh-web` shares the session mirror, roster, transcript block
  structure and seen timer. Its small Wasm boundary carries semantic data
  and protocol lines. The browser edits and renders in the DOM; no code
  calls the terminal screen painter. The `lh-page` grid adapter was removed.
- The host connection can travel through a command; `lh pipe` and the HTTP
  page carrier forward it rather than interpret agent operations. Transport
  frameworks do not remove the need to define lh's own messages.
- Reach and accounts belong outside the harness. The page carrier protects
  its local endpoint; a proxy or tunnel supplies remote access. Building an
  identity service into the agent owner loses composability. [D-59]

## Why are shells launchers rather than a working-directory abstraction?

- A shell can mean SSH, a container or SQL, not necessarily a Unix prompt.
  Its profile line produces the argv through which commands run. A built-in
  directory operation would privilege one target's vocabulary over others
  (`host/src/config.rs`, `core/src/argv.rs`).
- The owner's ruling is "no `cd`. If user want to change dir, they should
  manually update the shell of the session". [D-56] The current shell action
  reruns its profile line with the person's argument; the line decides what
  that argument means. It is not a harness-owned directory change.
- Children resolve their own profiles' shells. The owner rejects inheriting
  a moved parent shell: "Child has no guarantees to have the same shells as
  parent. These are heuristics that bload code and introduce debt." [D-62]
- Conversation-local selections do not rewrite configuration. The owner
  rejects learned policy edits because config should be "deterministic,
  reproducible, and hard to drift". [D-51] Runtime changes belong in the log,
  not a second, implicitly modified profile.

## Why separate mounts, stored values and displayed output?

- Mounts bridge host data to any target. Requiring the target to open host
  paths fails over SSH and in database shells. The same mounted instruction
  file can serve model discovery or manual prompt composition; separate
  snippet and skill storage systems lose that reuse. [D-55, D-57]
- The host expands manually attached files. Client-side expansion loses
  because every client would need host filesystem access. The prompt keeps
  the mention and records the person's original portion so rewind does not
  attach the expansion twice (`daemon/workers/load.rs`).
- A stored value is data, not its preview. Parsing the preview would confuse
  truncation or MCP presentation with the server's actual result. Immutable
  objects separate retained bytes from names and rendering; rebinding a name
  does not mutate the object (`host/src/objects.rs`, `session/fold/names.rs`).
- Freezing external inputs before the gate makes approval and execution use
  the same value. Resolving a mutable name after approval loses that link
  (`daemon/workers/freeze.rs`, `session/machine/call.rs`). Capture limits
  still exist; a partial capture is not an unlimited exact-value promise.

## Why are agents sessions rather than another kind of worker?

- A child needs the same history, queue, approval and recovery semantics as
  a root. Reusing the session avoids another lifecycle and lets the registry
  supervise the tree through the same machinery (`registry/agents.rs`).
- Authority is the child's own profile layer taken whole, rather than a
  policy merged with its parent's: no regex is ever intersected, and a person
  may permit a wider specialist than the session that starts it. What a
  parent keeps is the power to start it at all and the tree's shared values
  (`core/src/grant.rs`). [D-21, D-30]
- This is mediation, not process confinement. A permitted shell has its
  account's ambient authority. Giving a script the whole lh binary is not a
  safe orchestration channel: it can reach other sessions and permissions.
  Target talk-back also loses on remote and exotic environments. [D-16–17]

## Why these crate boundaries?

- The library boundary is knowledge, not size: agent semantics stay reusable;
  the embedder supplies the platform. The daemon is an embedder, not the
  definition of an agent. A universal plug-in runtime loses that small seam.
  Rust APIs are not a promised stable cross-language ABI. [D-33]
- `lh-core` holds shared values and rules. `lh-session` and `lh-wire` each
  depend on core, not each other: the session names model settings without
  learning provider codecs. The daemon joins them. A separate view-vocabulary
  crate loses because the remaining pieces have too few users. [D-38]
- `lh-front` depends on core and holds text/display primitives. `lh-view`
  depends on core, session and front. `lh-terminal` depends on core and front.
  `lh-web` depends on core, session and view, without terminal I/O.
- `lh-yaml` owns parsing policy over `saphyr-parser`. `lh-config` depends on
  yaml, core, wire and front. The wire edge checks reserved request fields;
  it is not permission for the session or view to depend on provider code.
- `lh-host` depends on config, core, wire and front. It supplies native I/O.
  `lh-daemon` depends on host, core, session, wire and optional config. `lh`
  composes config, core, front, host, daemon, session, terminal and view.
  `lh-testkit` is test support, not a production execution layer.
- The browser-target check covers core, wire, yaml, config, front, session,
  view and web (`flake.nix`). Host, daemon and terminal use native Unix
  facilities; the browser is a client, not a phone host.
- The native owner uses blocking workers, not Tokio. Changing the executor
  would not remove admission, descriptor or ownership limits. Dependency
  seams stay replaceable; importing a networking stack is not a structural
  simplification by itself. Remote MCP nevertheless stays built in: "No,
  remote MCP must work out of the box without any additional ackages." [D-28]

## Which unbuilt extensions remain worth considering?

- Observers receive events and may produce person-only blocks, never policy
  decisions. The owner says: "Facinating. Definetely explore this one. It
  would probably allow to cerate custom GUIs using something like quickshell,
  right?" [D-51] Build when a real notification or custom-GUI consumer shows
  whether an event-stream client suffices; only then consider daemon hooks.
- `lh show ID` is the retained proposal to reuse session rendering for plain
  or Markdown output, rather than add an export renderer. Build for a real
  sharing or inspection need. It has no specific owner answer recorded;
  his instruction is "please do not throw them away, but rahter let's
  discuss". [D-50; amplify]
- A scoped host-side workflow driver remains unbuilt. A shell script's
  ability to compute is not a broker for mediated MCP and agent calls.
  Require a paired model trial and an authority/cancellation contract before
  adding the channel; do not install helpers in arbitrary targets. [D-21]
