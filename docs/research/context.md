This file preserves the evidence behind bounded context and recoverable data.
It covers checkpoints, rewind, values, streams and limits; USD are estimates.

## Why is history separate from context?

The log is evidence; requests are working memory. `session::History` keeps
what happened; `session::State` selects sendable context by stable sources.
Requests combine frame instructions/tools with projected messages, not the
whole log or stored bytes: reading a value is an explicit context expense.
Rewind restores context, not effects; unfinished batches are invalid targets.
Historical usage: 80 inferred rewinds in 32/100 roots, median four records back;
76 within a turn, 48 before a similar prompt, 31 reusing abandoned text at once,
none returning later: no measured case for tree widgets or branch summaries. [D-23]

## Why these checkpoint and tail rules?

`core::compaction` budgets whole protocol atoms rather than message counts:
a single turn can be enormous, and cutting a batch can orphan its results.
It prefers a user-turn boundary inside the token budget. Even `tail_tokens: 0`
retains the latest real user request; older-user keeping is separately bounded.
A custom prompt saying only its summary survives is therefore inaccurate.

`session/machine/compact.rs` drops the summary's reasoning/provider state.
Only the wire frames checkpoints; double framing broke prefix extension.
Instructions stay files: "no custom logic, but still custom instructions ...
Sounds good". [D-21] excludes plug-ins rewriting context or compaction.
A cheaper `summary_model` is opt-in: no quality result justifies it as default.

Admission adds byte-based estimates to measured input and reserves output.
Overflow gets one reduced input; failure preserves context but pauses if full.
Native/background compaction is unbuilt; require measured gains first.

## What does the compaction comparison establish?

Matched synthetic tasks use GPT-6 Luna for work and summaries: eight fixture
seeds each for checklist/investigation/conventions, not provider RNG control.
Each arm has 24 outcomes; window/threshold/reserve are 64000/10000/4000 tokens.
Medium tail=3000; users adds 6000 older-user tokens; small/large are users with
tails 0/9000. Masking changes summary input, not the tail. Pass tuples follow
task order; tokens, requests and wall seconds are medians. [E1]

| Arm | Passes /8 | Artifact /24 | Requests | Input/output | Wall s | USD |
|---|---|---:|---:|---:|---:|---:|
| baseline | 6/4/2 | 18 | 18 | 124193/3940.5 | 113.85 | .30113930 |
| users | 6/6/2 | 22 | 19 | 125445/3985.5 | 103.26 | .32204902 |
| mask | 5/0/0 | 9 | 18 | 74054/4390 | 105.99 | .25429726 |
| users+mask | 7/0/0 | 11 | 18.5 | 69257/4362 | 108.15 | .22433544 |
| small | 6/3/1 | 19 | 20.5 | 125136.5/4054.5 | 105.27 | .30149732 |
| large | 8/1/6 | 17 | 23.5 | 251286.5/6001.5 | 147.14 | .56474590 |

126/144 trials reach three compactions; shortfalls 2/2/3/6/4/1 count as failures.
Eight external interruptions are excluded. Calibration→selected passes /8 are
8/2/2→6/4/2 after request-limit changes. One summary streams 6.76 MB until
480 s; another calls a tool. Masking loses FACT values: 1 paired
win/8 losses (p=.01953); with users, 2/9 against users (p=.03271). Reject it as
default. Keeping alone is inconclusive (5/3); small/large against users are
4/8 and 6/5. Large improves conventions 2/8→6/8 but investigation falls 6/8→1/8
and input doubles. No default follows. P-values are uncorrected; pressure gaps
and single-user tasks confounding extra keeping limit this comparison.

[Observation masking](https://arxiv.org/abs/2508.21433) roughly halves raw-agent
cost at similar solve rates; hybrid saves another 7%/11% versus masking/summary.

## Why teach selective reads instead of shrinking every preview?

A 14-task GPT-6 Luna baseline costs $0.01350676, 69 requests: artifact 13/14,
combined 12/14→13/14 after an offline checker correction; no compaction.
Large-output fails in six requests ($0.00404702); store/load passes in five
($0.00375684). They expose 131384/139033 shown bytes; bare loads repeat cuts.

GPT-6 Luna: three seeded 40,000-line retrieval tasks [E2], four editing tasks
[E3], batching [E4]; tokens/requests/walls are medians, costs are arm totals.

| Trial/arm | Pass | Requests | Input/output tokens | Wall s | USD |
|---|---:|---:|---:|---:|---:|
| E2 baseline | 9/24 | 3.5 | 45612.5/314 | 11.50 | .07803474 |
| E2 examples | 24/24 | 3 | 31201.5/167 | 9.08 | .04714642 |
| E2 half preview | 22/24 | 4 | 24845.5/172.5 | 9.44 | .03177430 |
| E3 baseline | 17/32 | 3 | 2142/391 | 12.46 | .01528514 |
| E3 helper | 1/32 | 4 | 3239/420.5 | 14.04 | .01704262 |
| E4 baseline | 12/24 | 8.5 | 6566.5/243.5 | 15.84 | .01599430 |
| E4 batching | 22/24 | 3 | 2646.5/242 | 9.94 | .01063150 |
| E4 rationale | 21/24 | 3 | 2678.5/237 | 9.55 | .01169270 |

E2 examples win 15 pairs/lose zero; half wins 13/zero, two successes below full.
Calibration→selected predicate/line/count passes /8: 1/2/5→2/2/5; including
calibration costs $0.21436164. E3 helper loses 16/wins zero; artifact-only
31/32→11/32, CRLF/create untested. E4 wins 11/one, rationale 11/two; calls/reply
1→2.67. Keep full-preview examples, not the helper or extra rationale. Total:
$2.61113668 known + $1.038624 unmetered (24 attempts) = $3.64976068 bounded.

Six product cut-output trials (four GPT-6 Luna, two GPT-6.1 Sol medium) all
select the missing random-data row next, no bare load or rerun; $0.085.
Luna initially loads bare 5/10, Sol 0/2, costing 3–5× more; the added stdin
example gives Luna 0/10 versus concurrent control 2/4, three requests each,
mean cost one third. A filename mistake does not recur in 22 later trials;
no extra "not a file" wording follows. [X5, X108, X112]

## Why does the checkpoint mention the output list?

Three trials/cell compare no lists→lists→lists+description. Mount-fact success:
Luna 0/3→3/3→3/3; Sol 3/3 throughout, without lists using a leaked host path.
Description saves requests: Luna 11.3→10.0, Sol 8.0→7.0. After zero-tail
compaction, lists→description gives Sol 0/3→2/3, Luna 1/3→1/3; Luna only uses
summary-kept names. Initial checkpoints keep numbers 0/12 times. The sentence
then gives Luna 5/5 versus 1/5, Sol 5/5 versus 4/5: **10/10 versus 5/10**,
nine via the list, $0.40; none of 26 summaries keeps an output number.
`CHECKPOINT` therefore ends with:
"Outputs of earlier calls remain stored: `load` of `/` lists them." [X113]

## Why put environment changes in context?

A shell-move task on GPT-6 Luna starts correctly 0/8 without a note, 6/8 with
one inserted by hand, then 5/10 immediately and 4/10 after one call on product;
one stray file, requests 4.1→2.5. Baseline appends: 4/5 wrong-place files,
three silent. Sol refuses the setup:
"not a Git repository, so I can't create the required worktree". [X100]
The replacement conversation-note design preserves environment/tool awareness
8/8 under either design on Luna/Sol; moved-shell final files improve on Luna
6/10→10/10 (requests 2.7→2.6), Sol stays 5/5 (3.0→2.4), $0.26. Notes now derive
from retained context; restatement after a checkpoint is not measured. [X124]
Default-instruction ablation, Luna/Sol, three runs/cell, $1.31: repository-rule
retention is 6/6 with the full prompt or AGENTS.md line, 0/6 without that line.
Sol asks 3/3 on ambiguous work with the full prompt, otherwise fixes both
readings; Luna never asks. Brevity, retrieval, science and batching show no
measurable gain here. Removing false child-location wording preserves brief
file naming: Luna 3/3→3/3, Sol 2/3→3/3. Only AGENTS.md stays in the default,
about one request/session; behavioural opinions stay personal. [X126]

## Why preserve values separately from their views?

`docs/contract.md` defines transport; these are its reasons, not another API.
A 621-log census finds loads in 1003/46264 shell, 118/3142 agent, 0/607 MCP
calls; chains: 848 shell→shell, 155 MCP→shell, 118 shell→agent. Of 1397 named
stores, 712 are never loaded: suppression can be intentional. Exact ≥200-byte
copies total 2054224 bytes in 1553/50013 calls: about 513556 output tokens,
1.34% of completions (1.07–1.79% at 3–5 bytes/token), mostly shell heredocs.
Only 1/463 MCP invocations copies a large tool-output field. These counts
neither measure achievable savings nor rank reference syntaxes.

Handles, not payloads, enter context when `load` fills a consumer's data slot.
Agent evidence still enters the child's context; host paths are not remote paths.
Require matched trials before field binding/selectors. No lh trial justifies
an embedded interpreter or string interpolation.
MCP text and structured values can disagree; 7/12 inspected servers have
structured/schema paths, not 7/12 calls. Do not coerce data to fit its view.

[Code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp)
reports 150K→2K tokens (98.7%) by combining discovery and filtering, not merely
naming values. No isolated reference-syntax or shell/Python/JS comparison follows.

Stdout purity and diagnostic visibility are separate requirements. Build tools
put useful results on stderr, so it gets an equal preview budget, not leftovers;
that can double context for a command flooding both. Cross-stream chronology is
lost deliberately. In 46264 shell calls, 5183 contain `2>&1`, 1403 `2>/dev/null`;
two of 86 saved-output JSON-parser loads fail, neither proven stderr-caused.
No controlled stream-layout comparison exists. Unlike a cut view, a partial
capture loses bytes: a reference cannot recover them.

## Why does a copy keep its cache identity?

On Luna/Sol, identical prefixes under different cache keys and session headers
hit 1/12 versus 6/6 same-key controls, $0.60. With the first-log-record-derived
key, 30 product requests across both models all complete; all 24 after cold
first requests hit (99.2–99.3%), including six concurrent origin/copy pairs,
$0.25. Copies begin with the origin's exact log bytes. This tests the ChatGPT
Responses backend, not the body key independently of its header. [X119]
Sol/Luna/Haiku verification ($0.007) finds timestamps within 1 s of the wall,
cold estimates at input rates or Haiku's 1h write rate, final glance matching
the last attempt. Warmth is age-based, not provider confirmation. [X120]
