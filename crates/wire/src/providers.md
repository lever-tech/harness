# Provider Communication Specification

This file is the living specification of `lh`'s provider wires, dialects,
retry/error policy, and transport bounds. Every table inside
`<!-- BEGIN:... -->` / `<!-- END:... -->` markers is verified byte-for-byte
against the Rust source by `crates/daemon/tests/integration/providers_doc.rs`
during `cargo test`.

## Wires

<!-- BEGIN:wires -->
| Wire | Auth header | Efforts | Reserved body keys |
| --- | --- | --- | --- |
| `chat_completions` | `authorization: Bearer <key>` | `default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | `extra_body`, `max_tokens`, `messages`, `model`, `reasoning_effort`, `stream`, `stream_options`, `tools` |
| `openai_responses` | `authorization: Bearer <key>` | `default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | `include`, `input`, `instructions`, `max_output_tokens`, `model`, `parallel_tool_calls`, `prompt_cache_key`, `reasoning`, `store`, `stream`, `tools` |
| `anthropic_messages` | `x-api-key` + `anthropic-version: 2023-06-01` | `default`, `low`, `medium`, `high`, `xhigh`, `max` | `cache_control`, `max_tokens`, `messages`, `model`, `output_config`, `stream`, `system`, `tools` |
| `gemini_interactions` | `x-goog-api-key` | `default`, `minimal`, `low`, `medium`, `high`, `xhigh` | `generation_config`, `input`, `model`, `store`, `stream`, `system_instruction`, `tools` |
<!-- END:wires -->

## Dialects

Dialects capture vendor-specific behavior layered on top of a base `Wire`.
When `provider.dialect` is omitted in config, `Dialect::detect(wire, endpoint)`
infers it only from known HTTPS hosts (plaintext `http://` endpoints stay
`standard` unless `dialect` is configured explicitly, so reverse proxies and
offline tests can opt into any dialect cleanly).

<!-- BEGIN:dialects -->
| Dialect | Valid wires | Auto-detected HTTPS host | Behavior |
| --- | --- | --- | --- |
| `standard` | `chat_completions`, `openai_responses`, `anthropic_messages`, `gemini_interactions` | default / any | Standard wire encoding; Chat replays `reasoning` text. |
| `gemini` | `chat_completions` | `generativelanguage.googleapis.com` | Chat shim: sends `extra_body.google.thinking_config`, strips `<thought>` tags, replays `extra_content` thought signatures. |
| `opencode` | `chat_completions` | `opencode.ai` | Chat gateway: sends `x-opencode-session` header and replays `reasoning_content` (even empty). |
| `chatgpt` | `openai_responses` | `chatgpt.com` | Responses backend: sends ChatGPT account header, `session-id`, and transient `x-codex-turn-state` affinity. |
<!-- END:dialects -->

## Transport & Retry Bounds

Dead peers, broken routes, and machine sleep fail within 10–30 s via
`lh-host/src/http/stream.rs` (`CONNECT = 15 s`, `SLEPT_MS = 10 s`, TCP
keepalive `PROBE = [15, 5, 3]`, `UNACKED = 30 s`). `IDLE_TIMEOUT_S` governs
only a live TCP peer that is silently prefilling, thinking, or buffering a
large tool call.

<!-- BEGIN:bounds -->
| Constant | Value |
| --- | --- |
| Session log version | `33` |
| Provider idle timeout (`IDLE_TIMEOUT_S`) | `300 s` |
| Default retry budget (`RETRY_BUDGET_S_DEFAULT`) | `300 s` |
| Max retry budget (`RETRY_BUDGET_S_LIMIT`) | `1800 s` |
| API key command timeout (`API_KEY_TIMEOUT_S`) | `60 s` |
| Request body limit (`BODY_LIMIT`) | `512 MiB` |
| Extra body limit (`EXTRA_BODY_LIMIT`) | `4096 B` |
| Model ID limit (`MODEL_ID_LIMIT`) | `256 B` |
<!-- END:bounds -->

## Retry & Error Disposition

Both HTTP error bodies and streamed SSE error frames pass through
`lh_core::diagnostic::Provider::kind(status)` in `lh_wire::stream::decode`:

- **Overflow (`ContextTooLarge`)**: final to retry; triggers automatic
  compaction when the turn has compactable history (`compact::overflow`).
- **Quota (`QuotaExceeded`)**: final (HTTP 402, `insufficient_quota`,
  `quota_exceeded`, billing/spend limits). Never retried.
- **Rejected (`ProviderRejected`)**: final (`invalid_request`, `invalid_argument`,
  `missing_thought_signature`, `model_not_found`, auth/permission errors).
  Never retried even if delivered inside an HTTP 200 SSE stream.
- **Transient (`ProviderError`, `HttpStatus` on retryable statuses, network &
  empty/truncated stream faults)**: retried within `retry_budget_s`, dropping
  any partial streamed output so retries always send the identical request body
  and preserve prompt caches. `Retry-After` is honored only on `429` and `5xx`.

<!-- BEGIN:retry -->
| Class | Members |
| --- | --- |
| Network faults | `LookupFailed`, `ConnectFailed`, `ConnectLimit`, `TransportFailed`, `RequestTimeout`, `IncompleteStream`, `Suspended` |
| Provider transient faults | `EmptyResponse`, `ProviderError`, `InvalidToolCall`, `DuplicateToolCall`, `ToolLimit` |
| Retryable HTTP statuses | `408`, `425`, `429`, `500..=599` |
| Server-error range (`SERVER`) | `500..=599` |
<!-- END:retry -->

## Observed Provider Quirks

- **Gemini Interactions (`gemini_interactions`, verified 2026-11-24):**
  - Endpoint: `POST https://generativelanguage.googleapis.com/v1/interactions`
    with `store: false`, `stream: true`, `x-goog-api-key`.
  - `usage.total_output_tokens` excludes `total_thought_tokens`; `lh` sums both
    into `completion_tokens` and records `total_thought_tokens` in
    `reasoning_tokens`.
  - Tool call `arguments_delta` may arrive as one buffered chunk after a quiet
    window, so `IDLE_TIMEOUT_S = 300 s` remains essential.
  - A completed interaction containing only a `thought` step (no `model_output`
    or `function_call`) is decoded as `EmptyResponse` and retried cleanly.
  - Error envelopes may arrive as either `{"error": {"code": "...", ...}}` or
    a 1-element Google RPC array `[{"error": {"code": 400, "status": "..."}}]`.
- **Gemini Chat Completions shim (`chat_completions` + `dialect: gemini`, observed 2026-11):**
  - Buffers tool calls up to 60–110 s without emitting SSE bytes, wraps errors
    in JSON arrays, omits `tool_calls[].index`, streams `<thought>…</thought>`
    in `content`, and requires `extra_content.google.thought_signature` on
    replayed tool calls. Prefer `gemini_interactions` for Gemini models.
- **Anthropic Messages (`anthropic_messages`, verified 2026-11):**
  - Requires `max_tokens` and `anthropic-version: 2023-06-01`; `thinking` is
    intentionally unreserved so profiles can configure adaptive thinking via
    `extra_body`.
  - May emit multiple `message_delta` events and nullable `delta.stop_reason`.
  - `stop_reason: "model_context_window_exceeded"` maps to `ContextTooLarge`.
- **OpenAI Responses & ChatGPT (`openai_responses`, verified 2026-11):**
  - `response.completed` and `response.failed` may carry top-level `request_id`
    and nested `response.error`; benign metadata enrichments between
    `output_item.done` and `response.completed` and unknown auxiliary output
    items are tolerated without `ConflictingResponse`.
  - Warm requests enforce a minimum `max_output_tokens` of `16` (vs `1` on
    all other wires).
- **OpenAI-compatible gateways (OpenRouter, OpenCode, Groq, vLLM, verified 2026-11):**
  - Gateways may emit empty `"refusal": ""` on normal chunks, empty
    `"reasoning": ""` alongside `"reasoning_content"` / `"reasoning_details"`,
    numeric JSON `"code"` (e.g. `402`), or a trailing finish-repeating usage
    accounting chunk.
