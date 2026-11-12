# History compaction: offline policy measurement

No provider, credentials, sleeps, or wall clock. This is a structural/cost experiment,
not evidence of model task quality. Variants remain opt-in; the design's starting tail
budget stays 20,000 tokens. No inference-quality default was changed.

## Fixture

30 scripted turns. Each user names a distinct `file-N.rs` and a preservation rule.
Each assistant calls shell once, receives 10,016 bytes of stored output with a load
handle and exact result envelope, then replies. The supplied synthetic checkpoint
is fixed across variants. Input: 121 messages. Estimator: serialized UTF-8 bytes / 3
plus framing; these counts are estimates, not provider usage.

## Results

| Policy | Input estimate | Context estimate | Verbatim user messages | Context messages | Summary-input JSON bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| baseline | 105872 | 17777 | 5 | 22 | 314732 |
| users | 105872 | 18792 | 30 | 47 | 314732 |
| mask | 105872 | 17777 | 5 | 22 | 68012 |
| users+mask | 105872 | 18792 | 30 | 47 | 68012 |

## Findings and limits

- Every projection retained the latest user request, all retained source messages
  stayed byte-for-byte equal, and no call/result pair was split.
- User preservation retains authoritative older text at a separately bounded cost.
- Masking cuts summary input, not the verbatim retained tail. It keeps status/exit/
  artifact facts and the load handle; a missing handle leaves the output unchanged.
- This scripted fixture cannot measure factual loss, next-step success, or summary
  model quality. Live comparison remains deferred to the coordinator's experiment
  ledger; no provider experiment ran here.

## Reproduce / apply to recorded context

`nix develop -c cargo run --offline -p lh-host --example compact-context`

Pass one bounded JSON object on stdin: `{"policy":{},"messages":[...],"summary":"..."}`.
The output contains before/after estimates, kept input indices, the projected context,
and the summary input after the chosen masking policy. Messages are normal canonical
message objects. The entry point never opens a session or contacts a provider.
