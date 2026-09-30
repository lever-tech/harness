# Continuation, limits, and reasoning replay

Status: agreed 2026-09-30. Slice 1 is implemented in the working tree; Slices 2–4
are next. Read `CONVENTIONS.md` and `PLAN.md` first.

## 1. Problem and evidence

- Session `yfFc…` (2026-09-29): 7 `partial` records, all `IncompleteResponse`,
  all with zero content bytes. The profile sets no `max_tokens`, so the chat
  codec sent `max_tokens: 4096`; OpenRouter applies that budget to reasoning and
  visible output together, so a thinking-heavy turn ends `finish_reason:"length"`
  with empty `content` and reasoning still billed. The user then typed
  "continue" by hand and re-sent the whole context.
  (<https://openrouter.ai/docs/use-cases/reasoning-tokens>)
- Partial text was recorded but never replayed (`session::scan`,
  `README`, pty test `failed_stream_remains_visible_but_is_not_replayed…`).
- `retry_max` default 0; `max_steps` 16; the request timeout is a total deadline,
  so a long but healthy stream can be killed while data is still arriving.
- OpenRouter accepts reasoning back on assistant messages as `reasoning`,
  `reasoning_details`, or the `reasoning_content` alias. Blocks must be passed
  back unmodified and in order; the string form is enough for text traces.

## 2. Decisions (review 2026-09-29/30)

1. Continue as much as possible. Only fatal errors stop: the received text
   cannot be trusted (framing/validation failure) or nothing usable arrived.
2. Cancellation is not fatal. Save the text and stop; do not auto-continue. The
   next user message continues from the saved text.
3. Refusals, length truncation, drops, timeouts, and provider errors are
   continuable when a prefix exists.
4. One attempt loop per model call: 5 attempts total (`retry_max` = 4 additional
   by default), growing backoff, shared by transport retries and continuations.
5. Tool calls from a failed stream — complete or not — are never executed and
   never sent back. Text and reasoning received with them stay in the
   conversation.
6. No default output cap and no turn cap. Keep memory/parse guards. The request
   timeout counts idle time and is reset by every received chunk.
7. The provider sees exactly what the user saw: partial text and reasoning are
   stored and replayed verbatim, appended in order, as one growing assistant
   message per model call. No trimming, re-wrapping, re-ordering, or harness
   markers on the wire.
8. Session data holds only what is reusable in later conversations plus the
   minimum accounting fields. Reasoning is stored and replayed on the chat wire
   only.

## 3. Design

### Reasoning replay (Slice 1)

- `Message` gains `reasoning: Option<String>`, assistant-only, chat wire.
- The chat codec sets it from the streamed trace; serialization puts it back on
  the assistant message on later requests.
- The Responses wire rejects it; Responses reasoning stays inside the opaque
  replay item and is not duplicated in the normalized message.

### Attempt loop (Slice 2)

- `inference::perform` becomes single-attempt: it returns content, reasoning,
  provider usage when reported, HTTP status, and the error. `app` owns the loop
  and the inter-attempt backoff; `inference` keeps only retryability inputs.
- After a continuable failure with a usable prefix: append the prefix to the
  in-progress assistant message, persist a replayable `partial` record, then
  re-request the same step with the grown history. A successful attempt persists
  its own new text as a `message` record; `scan` merges replayable `partial`
  records with the following `message`, or exposes them as the assistant message
  when the turn ends without one (cancel, exhausted attempts).
- `partial` gains `reasoning`, `usage`, and `replayable` (default false, so old
  logs keep today's diagnostic-only behavior and never enter history).
- Canceled: merge prefix, persist, stop; final `Canceled` failure as today.
- Fatal: persist the non-replayable diagnostic partial as today; the displayed
  text stays out of history.

### Limits (Slice 3)

- Chat omits `max_tokens` when the profile does not set one (no 4096 default).
- Remove `max_steps` and the `step_limit` outcome path; old logs still parse the
  outcome, and the config field is gone.
- `retry_max` default 4 (5 attempts total); drop the `> 8` validation cap.
- `http::transfer` uses an idle deadline: connect/send and every chunk wait are
  bounded, but a healthy long stream is not killed by total elapsed time.

### UI and docs (Slice 4)

- Failure notes only for fatal errors; partial text stays visible and becomes
  history. Cancel wording: text kept, no auto-continue.
- README: streams/retry/limits/reasoning sections, JSONL `assistant` event now
  carries chat reasoning, table rows for removed caps.

## 4. Non-goals

- Responses-wire partial continuation.
- `reasoning_details` passthrough for encrypted/summary blocks (needs fixtures
  and merge rules; documented gap, string form only for now).
- Rendering stored reasoning in refreshed history; the provider sees it, the
  view does not after the turn. Revisit if it matters.
- Compaction, spend caps, provider prefill qualification.

## 5. Slices and acceptance

| Slice | Change | Acceptance |
| --- | --- | --- |
| 1 | Chat reasoning stored and replayed | `mk check`; chat unit test; agent test replays reasoning from the session into the next request body; README updated |
| 2 | Continuation loop, replayable partials, scan merge | truncation and drop recover in one turn; 5-attempt bound; fatal stays diagnostic; cancel keeps text and the next run replays it; old logs load unchanged |
| 3 | Limits and idle timeout | no `max_tokens` in the default chat body; no turn cap; idle reset test |
| 4 | Docs and UI wording | README matches behavior; pty tests updated |

## 6. Tests

- Truncation after text: peer sends a stream without `[DONE]`, next request body
  ends with that text as the assistant message, second stream completes; final
  `assistant` event and session log hold the concatenation.
- Reasoning-only truncation (`finish_reason:"length"`, empty content): the
  continuation request replays reasoning and completes.
- Five-attempt bound: always-truncating peer receives exactly 5 requests.
- Fatal: invalid JSON after text, one request, no history, diagnostic partial.
- Cancel: pty cancel mid-stream leaves the text visible; the next prompt request
  contains it.
- Old log: `partial` without `replayable` stays diagnostic.
- Idle timeout: total wall time above the bound with gaps below it succeeds.

## 7. Risks

- Providers that reject assistant reasoning or assistant-last prefill fail
  visibly, consuming attempts. That is the honest behavior; no silent restart.
- Unbounded steps can spend tokens indefinitely; the context window is the only
  backstop (explicit user decision).
- The scan merge adds session rules; it must keep rejecting corrupt interiors and
  never infer execution from replayed text.
- WYSIWYG vs fatal streams: provisional text shown before a fatal error is not
  history; this is the one documented divergence.
