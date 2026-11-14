Measured use of lh: prompt reuse, delegation, attention and model tool use.
Historical samples describe people and models, not the rewrite's limits.

## Which sessions do the numbers describe?

- **Usage survey** (`evidence.md`): 620 logs (100 roots, 520 children),
  2026-10-19 to 2026-11-12 08:29 UTC; removed logs and a smoke test included.
- **Surface replay** (`agent-surface.md`): 618 logs, 99 roots and 519 children,
  snapshot 2026-11-12 09:13 UTC. Replays active context before each request;
  excludes the separate smoke directory. Counts include model-written briefs.
- **Flow study** (`flows-evidence.md`): 621 logs, 100 roots and 521 children,
  2026-10-19 to 2026-11-12 16:49 UTC; 2,272 turns, 832 non-parent inputs and
  1,499 admitted parent-to-child inputs. Submission/delivery IDs are joined.
- **Prompt study** [D-53, X82]: 919 inferred person prompts in 105 sessions,
  2026-10-19 to 2026-11-14. Excludes child briefs, generated compact/resume
  prompts and an explicit smoke test; submission and delivery are not doubled.
- **Controlled trials** (`round1/report.md`): GPT-6 Luna, 2026-11-12/13,
  eight matched fixture seeds per task, not controlled provider randomness.
  Trial counts below are fresh task sessions per arm, not owner sessions.

## How large is an ordinary interaction?

- In the usage survey, root sessions have median 3 turns, p90 20, maximum
  79; children have median 2, p90 4, maximum 87. Short sessions coexist with
  long-running parent work and repeated use of the same child.
- In the prompt study, median prompt length is 83 characters and p90 is
  500; total person text is 310,095 characters.
- In the surface replay, 980 of 1,519 child sends address an existing name;
  they are communication, not necessarily a failed worker's redo.

## What does the person write again?

- The prompt study finds 43 exact-duplicate groups: 155 occurrences,
  112 copies beyond the first. Literal `continue` occurs 32 times.
- One session has ten near-duplicate plan-completion instructions.
  A roughly 21,500-character review skill is pasted three times in another.
  This is both short steering and reusable task guidance, not just rules.
- No prompt matches any whole current snippet file or a verbatim chunk of
  at least 200 characters from the 33 files. No known unexpanded `$name`
  occurs. Current files cannot establish whether historical expansion ran.
- No normalized line/sentence of at least 40 characters occurs in at least
  five prompts across at least three sessions.
- The same sample contains 67 selected keep-going nudges. The preceding turn
  ends in failure for 20, cancellation for 9, compaction for 4, an offer or
  permission request for 18, and a report with work left for 5; 11 are other
  cases. Requested status reports and refreshed counts are not unwanted stops.
- Recall fits earlier wording; profile rules fit standing instructions;
  skills fit procedures. But absence of snippet matches does not remove the
  need for manual composition. The owner overturns that inference: "there
  must be a way to manually invoke snipet or skill" [D-54]. The rewrite keeps
  manual mounted-file composition as well as recall [D-57].

## How are agents delegated to and waited for?

- In the flow study, 36 of 100 roots use children. Median lifetime child
  degree is 0, p90 10, maximum 112; these are not simultaneous workers.
  Explicitly timed active child turns reach 16 in one family.
- Same-reply sibling briefs have normalized trigram Jaccard similarity of
  at least 0.5 in 149 of 781 pairs (19.1%). Repeated framing exists, but most
  sibling briefs are not interchangeable broadcasts.
- In 1,499 admitted briefs, prior-context overlap has median 4.5%, p90
  17.6% of distinct five-word shingles. External files and system instructions
  are outside that denominator; overlap is not waste.
- Child final answers in that sample have median 1,860 UTF-8 bytes, p90
  7,082. Verbatim reuse cannot measure semantic use or file edits.
- The flow study records 1,510 waits, including 337 zero-timeout polls and
  519 requests for 1,800 seconds. Requested timeout is not elapsed waiting.
- In the surface replay, children account for 67.4% of recorded estimated
  cost. Historical rates are not invoices, especially subscription endpoints.
- The flow detector finds 93 review/action episodes in 20 parents: median
  3 rounds, p90 10, maximum 26. Only 7 end in detected stated agreement;
  75 have no recorded closure. Missing closure does not establish failure.
- In 89 of 93 episodes, no intervening steering/review request is detected.
  The model holds the loop; a program must earn bounds, closure or cost, not
  presumed typing saved. Reviewer agreement is not correctness [D-19].

## Where does attention go?

- In the flow sample, 476 explicit completion-to-next-input gaps have median
  151.12 seconds and p90 1,764.04 seconds. Lunch, suspension and other work
  are indistinguishable from reading, deciding or being blocked on the owner.
- Root child-wait counters total 34.00 hours. Parallel session lanes overlap;
  adding child computation does not yield a person's elapsed waiting time.
- In the same accounting, 42.4% of root-lane time plus interturn gaps of at
  most 30 minutes is unallocated. No claim that human attention dominates
  elapsed time follows. Approval counts also lack resolution timestamps.

## What fails in practice?

- The usage survey records 265 non-cancellation failed attempts out of
  42,700 HTTP attempts. Retry/terminal echoes must not be counted as separate
  incidents; a later turn proves reuse, not who pressed a retry control.
- In that survey, many provider errors occur in HTTP 200 streams without
  saved provider words. The evidence cannot establish malformed replay or
  summary corruption as their cause.
- One recorded "Too many open files" follows dispatch to 112 distinct
  children and a compaction. The sequence identifies a resource-stressed
  workload, not proof that the summary causes the failure.
- In the surface replay, scanning the first 400 result bytes finds 378
  missing-command/environment matches and 99 quoting/syntax matches. These
  are lexical lower bounds, not causal diagnoses. Nonzero exits include
  intentional searches and negative tests, not just broken edits.
- Continue now resumes a failed/stopped turn without adding a prompt
  (`crates/session/src/machine/go_on.rs`); offers after a finished answer are
  a model-policy issue, not the same recovery problem [X82].

## What costs context, and how do models use the surface?

- Surface replay attributes 82.6% of Sol's and 72.3% of Opus's repeated
  logical input bytes to tool output; fixed prefixes are 1.7% and 2.0%.
  These are historical byte exposures, not token shares or a current budget.
  Replayed outputs can be cached; bytes are not uncached cash cost.
- That replay counts 974 stores and 867 loads in 47,129 tool calls; only
  7 replies wire a same-reply store to a load. The detector misses equivalent
  file/shell pipelines; low explicit use is not incapability.
- Of 40,404 tool-bearing replies, 36,627 have one call (90.7%). Yet 40,402
  shell commands contain `&&`, a semicolon or a newline. One call does not
  mean one action, or an opportunity to batch without observing its result.
- Per-component token use is unrecorded. Byte/4 estimates omit opaque replay,
  media and wire framing; old prefix sizes are not the rewrite's token cost.

## Which changes earn their prompt and request cost?

- In the controlled retrieval trial, full-preview path/filter examples pass
  24/24 sessions versus 9/24 without them; half preview passes 22/24.
  Keep the actionable part-reading example, not just a bare load suggestion.
  The rewrite uses it for cut and large stored outputs in
  `crates/host/src/executor/separate.rs`.
- In the batching trial, a short recommendation passes 22/24 versus 12/24;
  median requests fall from 8.5 to 3 and calls/reply rise from 1 to 2.67.
  Median reported input falls from 6,566.5 to 2,646.5 tokens per session.
  Added rationale has no demonstrated advantage.
- The tested editing-helper overlay passes 1/32 versus 17/32 under a
  three-request allowance. Reject that overlay, not all editing helpers:
  parent-repository discovery contaminates the comparison, and CRLF/create
  tasks are not evaluated in that scope.
- Output masking passes 5/24 versus 12/24 in the compaction trial despite
  lower input tokens. Extra user preservation and tail sizes are inconclusive.
  Token savings alone do not justify deleting evidence a task needs.

## How is this study run again?

The rewrite writes `log.jsonl` (`crates/daemon/src/log.rs`), not the old
`conversation.jsonl`. Its version is independent of the client protocol.

1. Freeze `~/.local/state/lh` logs: "not private data", "a gold mine", per owner.
2. Read `crates/session/src/record.rs` (version 29) and daemon `log.rs` (name).
3. Bound reads; exclude credentials; separate input origins and log versions.
4. Replay edits/rewinds; join IDs and calls/results; use explicit endpoints.
5. Report sample periods, denominators and unknowns; test gains on held tasks.
