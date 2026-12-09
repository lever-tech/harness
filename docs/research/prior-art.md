This file keeps outside evidence that changes a harness design choice.
It records what lh borrows, refuses, and still needs to test.

## Why borrow UNIX and Plan 9, rather than copy another harness?

- UNIX contributes composition across process boundaries. Plan 9 contributes
  names bound to resources in a private view. Neither requires one text
  grammar, one model-visible tool, or an actual mounted filesystem. lh keeps
  named shells, MCP and agents, not a 9P or FUSE implementation. [unix][names]
- A shell can lead to SSH, a sandbox or SQL. Installing lh on the far side,
  or making that target call back into lh, fails on remote and exotic
  targets. Orchestration belongs on the controlling side [D-16–D-17].
  A file containing a flow is not an executor; flows remain unbuilt.
- The factory proposals lose to the owner's demand for "extreme flexibility,
  modularity and portability" [D-20]. Keep generic calls and evidence, not
  factory stages, a workflow language, manager hierarchies or a memory
  database. A review loop is a use case, not the architecture [D-19].

## Why not an embedded language or a large extension API?

- Code mode has three separable gains: definitions on demand, intermediates
  outside context, and branches or loops without another model request.
  The first two do not require an interpreter; lh already has catalogue
  lookup and stored values. Only the third motivates new control machinery.
- Anthropic reports 43,588 to 27,297 tokens on internal programmatic-calling
  research tasks, a 37% reduction. Its separate 150,000 to 2,000 token MCP
  example concerns discovery and filtering. Neither compares against lh's
  stored-value wiring or establishes weak-model reliability. [advanced][mcp-code]
- CodeAct compares Python actions with text/JSON actions across 17 models
  and reports gains up to 20 percentage points. It does not compare sh,
  Python and JS for nested-agent orchestration. There is no such matched
  comparison in this research; sh flows are a convention, not a proven
  best language. [codeact]
- The owner rejects the interpreter/replay/program-session bundle: "I feel
  like it becomes unjustifiably complicated too quickly though. I want to do
  more with less and find the most optimal possible set of generic
  functionality that will be ever needed for agent and would unlock powerful
  workflows." [D-15] lh embeds no interpreter.
- Pi demonstrates useful integrations, not just UI toys. A November 2026
  source census finds 41 subscription events and 5,147 physical lines in its
  extension machinery, including types, comments and blanks, excluding tests.
  Those counts are not runtime overhead. lh refuses context/compaction
  callbacks; custom instructions remain files [D-21]. [pi]
- Reconsider a caller runtime only after matched weak/strong-model trials
  show adaptive bulk work wins over plain calls. Include denied effects,
  delayed approvals, crash ambiguity, cancellation and no-process hosts;
  a token-footprint headline alone does not justify it.

## Does a small tool surface mean MCP must become shell commands?

- No. Anthropic's internal Tool Search evaluation reports Opus 4 accuracy
  rising from 49% to 74%, and Opus 4.5 from 79.5% to 88.1%. This supports
  deferred discovery as an alternative to code, not a universal catalogue
  threshold or an independent replication. [advanced]
- CLI wrappers move schema and teaching costs; they do not remove them.
  With an unrestricted shell, policy sees the command, not every API effect
  hidden inside it. Keep native, individually mediated MCP calls; wrappers
  are only an explicitly broad-trust option. [mcporter]
- The proposed separate remote-MCP bridge is not the outcome. The owner
  requires "remote MCP must work out of the box without any additional
  ackages." [D-28] Native stdio, HTTP and OAuth share the host MCP boundary
  in `crates/host/src/mcp/`; no bridge installation is required.
- `rmcp` plus a confined async runtime is considered, then refused for
  dependency and binary cost [D-26–D-27]. A list/call/cancel spike measures
  145 packages and a 6.2 MB stripped binary, versus 44 packages and 0.7 MB
  for the stdio client. This measures the slice, not lh's whole binary.

## What does a durable workflow engine teach without becoming one?

- Temporal separates deterministic orchestration from activities. Activity
  retries can repeat effects; its history is not a transaction with an
  arbitrary remote service. Restoring a conversation, keeping a process
  alive and executing an effect exactly once are different promises.
  lh takes recorded effect boundaries, not a durable script VM. [temporal]
- A remote commit followed by a lost response remains unknown without
  recipient deduplication or reconciliation. lh syncs a decision before
  dispatch and never retries the resulting ambiguous call on recovery.
  This boundary lives in `session/src/machine/call.rs` and recovery in
  `session/src/machine.rs`; the log cannot prove external reality.
- UNIX separates payload, diagnostics and exit status. lh keeps exact
  values apart from their rendered previews, and freezes loaded values
  before policy sees them. This prevents approval of one value followed by
  execution with another. Separate stdout/stderr sacrifices their relative
  ordering; labelled versus merged presentation still needs a trial [D-24].
- Days-long resumable flows would justify revisiting an external executor.
  Count its service, storage, versioning and idempotency costs.

## Can namespace discipline replace a sandbox or make undo safe?

- No. Plan 9 namespaces describe a resource view; open descriptors, network
  access and credentials remain separate authority. lh checks grants at
  dispatch, but an allowed general shell still has its execution account's
  reach. Hidden tool names and read-only MCP annotations are not confinement.
  `crates/core/src/grant.rs`: a session's own layer decides its capabilities
  and its policy whole, and a parent keeps only the power to start it, the
  values of its tree, and the 16-layer bound on how deep carving goes. No
  rule is intersected with a parent's, so this is delegation by whole
  profiles, not a sandbox. [names][security]
- APFS clones, Git worktrees and CRIU cover different state. None makes an
  email unread or rolls back a remote service. Compensation is another
  effect, not erasure. The "undo over ask" idea cannot justify removing
  policy for effects outside a real rollback boundary. [worktrees][sagas]
- Pi's branching transcript inspires cheap navigation, not world rollback
  [D-23–D-24]. lh rewinds context and bindings while retaining abandoned
  history; it does not undo outside effects (`session/src/machine/rewind.rs`).

## Why do build systems teach more than software assembly lines?

- Build systems separate scheduling from deciding what must run again.
  Reusing a check requires the same subject and relevant dependencies, not
  merely the same command text. An LLM judgement or network observation is
  not a hermetic build output. [builds]
- Evidence tied to an exact revision is still worth building: it could
  reject stale reviews, avoid unchanged checks and identify superseded
  observations. Add it when one trustworthy subject identity serves those
  jobs; stored-byte identity alone is not the checked artifact's identity.
- Agreement is not correctness. The stopping rule is "named checks pass and
  the reviewer finds nothing on this revision", or a round limit or
  stagnation [D-19]. Not "perfect". A round cap proves termination, not
  correctness. A structured verdict validates shape, not truth.
- Manufacturing and queueing contribute bounded work in progress, not an
  agent org chart. Little's law, L = arrival rate × mean time in system,
  assumes a stable long-run system, not an optimal worker count. [little]

## Can storage and OS analogies decide context or delegation policy?

- Garbage collection knows roots; a harness does not know all future
  relevance. Working-set locality motivates measuring reuse, not deleting
  observations merely because they are old. Keeping a reload handle does
  not establish that a model knows when to use it. [working-set]
- Prefix caches price position and reuse, not just token count. Rewriting
  an early block can invalidate its suffix. Compare bill and solve rate
  before replacing a warm transcript with a shorter view. This is a reason
  to test folding, not evidence that lh implements semantic collection.
  [cache]
- OS fork shares an initial value, not an unchanged outside world. Shared
  cached prefixes still incur reads. Anthropic's Opus 4/Sonnet 4 research
  system reports 90.2% improvement over one Opus 4 on its internal eval,
  but is not a matched inheritance-versus-brief experiment. No such causal
  comparison is established here; automatic context inheritance remains a
  hypothesis, not a consequence of copy-on-write. [fork][multiagent]

## What must travel when someone shares a configured crew?

- Agent Skills standardizes portable instructions and progressive loading,
  not credentials, child authority or orchestration. Agent Plugins 1.0.0
  carries skills and MCP wiring but no portable multi-agent permission
  graph. Do not infer a complete crew contract from either. [skills][plugins]
- Terraform's explicit receiver inputs and Compose's origin-relative
  includes are better precedents than copying an author's accounts. lh
  uses closed files with declared inputs and whole-entry replacement;
  paths retain their origin (`crates/config/src/tree.rs`). [terraform][compose]
- The owner says "I don't like the idea of inheritence. I like the idea of
  including though" [D-27]. No profile inheritance or cross-file field
  patching follows. Local YAML aliases and `<<` are supported now; the
  earlier blanket rejection of merge keys does not describe the code.
- direnv hashes its approved root file, but `source_env` dependencies escape
  that check. A pinned package or approved folder is not approval of changed
  executable dependencies. Content-bound include approval and update diffs
  remain unbuilt in lh; includes are currently trusted by naming them.
  Revisit before offering automatic installation or updates. [direnv]

## What should multitasking preserve besides execution state?

- Rex separates running/blocked state from persistent done/error results;
  Claude's agent overview allows inspection and reply without full attach.
  The useful transfer is attention routing, not a second terminal
  multiplexer. The owner declines an interactive shell/editor in the web
  tab: "agree, let's keep it simple for now. do more with less." [D-27]
  [rex][overview]
- lh separates phase, last outcome and seen watermark in
  `crates/session/src/roster.rs`. Seen is not verified. Neither quick focus
  nor a notification proves deliberate review; the best acknowledgement
  rule and attention order have no comparative usability evidence here.

[unix]: https://archive.org/download/bstj57-6-1899/bstj57-6-1899_djvu.txt
[names]: https://9p.io/sys/doc/names.html
[advanced]: https://www.anthropic.com/engineering/advanced-tool-use
[mcp-code]: https://www.anthropic.com/engineering/code-execution-with-mcp
[codeact]: https://arxiv.org/html/2402.01030v4
[pi]: https://github.com/earendil-works/pi/tree/main/packages/coding-agent/src/core/extensions
[mcporter]: https://github.com/steipete/mcporter
[temporal]: https://docs.temporal.io/activity-execution
[security]: https://9p.io/sys/doc/auth.html
[worktrees]: https://git-scm.com/docs/git-worktree
[sagas]: https://microservices.io/patterns/data/saga.html
[builds]: https://www.microsoft.com/en-us/research/publication/build-systems-a-la-carte/
[little]: https://api.crossref.org/works/10.1287/opre.9.3.383
[working-set]: https://denninginstitute.com/pjd/PUBS/WSModel_1968.pdf
[cache]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
[fork]: https://man7.org/linux/man-pages/man2/fork.2.html
[multiagent]: https://www.anthropic.com/engineering/multi-agent-research-system
[skills]: https://agentskills.io/specification
[plugins]: https://github.com/agentplugins/agent-plugins-spec/blob/main/spec/1.0.0.md
[terraform]: https://developer.hashicorp.com/terraform/language/modules/develop/providers
[compose]: https://docs.docker.com/reference/compose-file/include/
[direnv]: https://direnv.net/man/direnv-stdlib.1.html
[rex]: https://www.superlogical.com/rex/docs/build/program-status.md
[overview]: https://code.claude.com/docs/en/agent-view
