This file preserves the trials behind text the model reads: instructions,
tools, conversation notes, checkpoints, output notices and recovery errors.

## Why is the default instruction only about AGENTS.md?

The owner wants defaults "as lean and un-oppinionated as possible in terms of
rules and prompts passed to LLM by default" [D-59]. The retained line is
"When entering a working directory, read and follow AGENTS.md."
It lives in `crates/config/src/prompts/instructions.md`, without a heading.

- Ablation [X126]: A six rules; B none; C batching only; D AGENTS only.
  GPT-6 Luna and GPT-6.1 Sol, medium effort, three runs per task/arm/model.
  Repository-header compliance is A/D 6/6 each, B/C 0/6 each. All D runs read
  AGENTS.md. Adopt D; `rules: []` also verifies as empty instructions.
- The six-file sum passes 3/3 in every A/B/C cell. Local descending-sort
  correctness is Luna A/B 2/3, C 3/3; Sol 3/3 throughout; all 18 runs retrieve.
  Release-codename answers pass 3/3 throughout. A saves only 3.3 Luna / 6.7 Sol
  characters versus B. These tasks do not establish broad benefits or harms.
- On ambiguous "Fix it.", Sol asks 3/3 with A and fixes both defects 3/3 with
  B/C/D; Luna fixes both throughout. Clarification is deliberately personal
  policy, not a default. Scientific/curious wording has no dedicated test.
- Sources: `../kit/ab/x126/summary.md` and `../kit/ab/follow/summary.md`. A/B/C cost $0.227155;
  scored D runs cost $0.064955. D's extra AGENTS checks also cost requests.

## Why state the working environment in the conversation?

- Moved-shell trial [X100]: Luna creates notes in A, shell moves to B, then
  must use the earlier file. No note: 0/8 right on the first call; 3/5 append
  runs leave a stray file; mean 4.1 requests. Hand-added note: 6/8 right first.
  Product note: 5/10 right first, 1/10 stray, mean 2.5 requests. Cost is not
  recorded; Sol setup is refused, not a measured Sol failure.
- Replacement trial [X124]: A puts launchers/server/profile lists in tool
  descriptions; B puts them in a user-role harness note. Luna high effort,
  Sol medium; eight runs per arm/model/task. Directory, named-tool selection,
  MCP names and agent-profile names each pass 8/8 in every cell.
  After a move, exact final file: Luna A 6/10, B 10/10; Sol 5/5 both.
  Mean turn-2 requests: Luna 2.7/2.6, Sol 3.0/2.4. Total cost $0.26.
- Adopt B. `conversation/messages.rs::told` says each shell's launcher,
  MCP servers and agent profiles at context start; changes say "until now"
  and "from now on". These lists no longer change tool descriptions.
  A checkpoint re-establishes the note, but that placement has no separate
  equivalence trial. The original single-shell note is superseded. [X124]

## Why give concrete output-reduction examples?

- Large-output notice trial: GPT-6 Luna, eight seeded runs per each of three
  tasks: exact line, predicate and count in 40,000 lines. Baseline 9/24;
  named-path sed/grep/wc examples 24/24; examples with half preview 22/24.
  Selected costs $0.078035/$0.047146/$0.031774; $0.214362 with calibration.
  Keep the examples and full preview: cutting it loses two successes.
- Stored-output follow-up [X112]: Luna bare-loads a large stored value 5/10;
  Sol 0/2. Adding an stdin-reduction hint gives Luna 0/10 bare loads against
  2/4 beside it; all runs take three requests, mean cost falls to a third.
  Absolute cost is not recorded. Counts measure wasteful loads, not accuracy.
- Adopt the hint only when loading would itself be cut. The shared wording
  in `crates/host/src/executor/separate.rs::parts` says "read parts as stdin"
  and gives command-plus-load examples. Small stored results stay terse.

## Does explaining load listings earn its tokens?

- Mount trial [X113]: O has no lists; P has lists and error hints; Q also
  adds "a directory is its list, and `/` the list of all of these" to load.
  Luna/Sol medium, three runs per cell, one hidden fact in a nested mount.
  Luna O/P/Q: 0/3, 3/3, 3/3; Sol: 3/3 each. Sol's O passes search the host
  directory exposed by a missing-file error: passes by another road.
  P/Q mean requests: Luna 11.33/10.00; Sol 8.00/7.00. Scored cost $0.135101.
- Adopt Q in `conversation/messages.rs`'s load parameter. Unknown-name
  errors end "; / lists them" (`session/src/machine/call.rs`). This is not
  an independently tested error-only treatment. MCP prose is not trialled.

## Why remind the model about outputs after compaction?

- One-shot random output, two noisy commands, no retained tail; then ask
  for an unannounced earlier key. Initial P/Q: Luna 1/3 each; Sol 0/3, 2/3.
  Scored cost $0.230040. Luna passes only when a stored name survives.
- R adds "Outputs of earlier calls remain stored: `load` of `/` lists them."
  to `crates/core/src/compaction.rs::CHECKPOINT`; Q otherwise stays identical.
  Luna/Sol medium: extend Q to five runs/model and run R five/model.
  Luna Q/R 1/5, 5/5; Sol 4/5, 5/5. R uses `/` in 9/10; the other pass uses
  a stored name. No checkpoint in all 26 P/Q/R runs keeps an output number.
  Adopt R. Follow-up cost $0.400521 including invalid setup; scored $0.279133.
- The sentence is provider framing, not part of the persisted summary.
  The summary-generation instruction is separate and has no wording trial.
  Sources: `../kit/ab/follow/summary.md` and `e4-summary.txt`.

## Can the agent description promise the parent's directory?

G retains "running commands where you do"; H removes it. Luna/Sol medium,
three runs per cell; delegate a 29-word count without parent counting.
Luna G/H pass 3/3 each; Sol 2/3, 3/3. All briefs name the file. G's failure
is further delegation and failed external authentication, not a path error.
Scored cost $0.101034 (`kit/ab/follow/scored.json`). Adopt H: the promise is
false when shells differ. `prompts/agent.md` omits it; no trial tests differing
parent/child launchers here. D, agent-clause and initial O/P/Q trials together
cost $1.080890 including pilots, $0.531130 scored; do not add that total again.

## Why not keep a blanket batching instruction?

Luna, eight runs per each of three forced-separate-read tasks: no sentence
12/24; "Send independent calls together in one reply." 22/24; add a round-trip
reason 21/24. Median requests 8.5/3/3; selected costs $0.015994/$0.010632/
$0.011693. The shorter sentence is recommended, not automatically installed.
`experiments.md` reports $0.403796 bounded cumulative round spend at this point,
not this trial alone. No permanent batching rule survives the default ablation;
its single-shell-call six-file task cannot test batching across tool calls.

## Which other controls and changes lack a text comparison?

- Edit-helper overlay with two prompt lines: Luna baseline 17/32, helper
  1/32; eight runs/task/arm on four tasks under a three-request cap. Selected
  cost $0.032328; reject the overlay. [experiments.md, helper comparison]
- Default `shell` versus `bash` and general error wording lack a trial.
- Cache check [X120], not A/B: Sol/Luna/Haiku, one two-turn session each,
  10/10 attempts match cold-cost arithmetic; three final glances match the
  last attempt; all state 1h. Cost $0.006910 (`kit/ab/x120/results.json`).
  This supports person-facing cache information, not a new model instruction.
  `sessions --json` returns Brief, not Glance; its four cache fields are absent.
- Before changing "Default: until idle" [X121], trial staggered children:
  `registry/agents.rs` answers when the first waited-for child becomes idle.
  Existing agent-surface observations prove a mismatch, not a measured harm.
- Before adding an agent parameter that copies its parent, trial the brief,
  inherited context, correctness and spend against a fresh child [X119].
  Copying a session exists; copying on agent dispatch is not built.

## How is another trial run and scored?

The recipes are under `../kit/ab/`; they are not turnkey installers.
- `x126/setup.py` and `run.py` build fixtures and run instruction ablations;
  `setup-follow.py` and `follow/run.py` cover delegation, mounts and compaction.
  `follow/setup-e4.py`, `run-e4.py`, `verify-e4.py` cover checkpoint framing.
- Rebase hard-coded paths; rebuild immutable arm binaries and fresh isolated
  state directories. Regenerate manifests, fixtures, prompts and the missing
  compact helper (subscribe, send Up::Compact, wait for completion).
  Historical setup scripts predate fixes: avoid ancestor agents.md on a
  case-insensitive filesystem; remove automatic compaction thresholds and
  require unsuppressed stdout. Their pilot-cost inputs are not retained.
- Trial configs omit `rules` unless instructions are the variable. Pin the
  historical texts for ablations: omission now selects only the AGENTS line.
  Keep model, effort, policy and data fixed; interleave arms in fresh repos.
- A task must require the tested behavior: hidden random data, an exact file
  rule, or output that cannot be regenerated. For batching, require separate
  calls. For retrieval, rule out training-data guesses and host-path leaks.
- Declare byte-exact checkers, first-call criteria, request caps and budget
  before running. Verify actual frame/tool text and checkpoint wire framing.
  Count successful attempts and all tool calls; score files and exact values,
  not claims of success. Classify clarification separately from correctness.
- Read checkpoints for surviving answers, numbers and stored names. Retain
  invalid runs and charge their cost; sum child attempts once, not just roots.
