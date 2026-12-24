# `lh run --json`, version 1

`lh run --json` prints what a run does as it happens: one JSON object a line,
each with a `type`. Programs may rely on it.

```sh
lh run --session new --prompt "Run the tests" --json |
  jq -r 'select(.type == "end").reply'
```

## The promise

The first line of a run that reaches its session says `version`. Within a
version, events and fields may be added; none is renamed, removed or given
another meaning. **Ignore a `type` or a field you do not know.** A field with
nothing to say is left out.

`end` is always the last line, whatever ended the run, unless `lh` itself was
killed or its reader left. A run that fails before it reaches a session prints
`end` alone. An invocation `lh` cannot read is an error on stderr, exit code 2,
and prints no event.

## The events

### `session`

The session the prompt goes to. `new` says whether this run made it.

```json
{"type":"session","version":1,"id":"0198c2d4","new":true}
```

### `started`

A turn has the prompt. Until then the prompt waits in the session's queue, so
what comes before this line is not about it.

```json
{"type":"started"}
```

### `reasoning_delta`, `text_delta`

The reply that is arriving grew by `text`. They are for showing progress: the
`reply` that follows says the same, whole. A run that loses its connection may
print a `reply` without them.

```json
{"type":"reasoning_delta","text":"The tests"}
{"type":"text_delta","text":"I'll run"}
```

### `discarded`

Forget the deltas since the last `reply`: the model begins again, or the
connection was lost and they are sent anew.

```json
{"type":"discarded"}
```

### `request`

One request to the model ended. `attempt` counts the tries of one request from
1. `cached_tokens` and `cache_write_tokens` are part of `input_tokens`, and
`reasoning_tokens` of `output_tokens`. `cost_usd` is what the provider said, or
an estimate from the rates in your configuration.

A request that failed has an `error`, and `retry_ms` when it is tried again.
`http_status` is missing when no answer came.

```json
{"type":"request","attempt":1,"elapsed_ms":2140,"http_status":200,"usage":{"input_tokens":5210,"output_tokens":84,"cached_tokens":4096,"cache_write_tokens":1114,"reasoning_tokens":31},"cost_usd":0.0125}
{"type":"request","attempt":1,"elapsed_ms":95,"http_status":429,"error":{"name":"HttpStatus","message":"status 429"},"retry_ms":3000}
```

### `reply`

One message of the model, whole. With `calls`, the turn goes on once they
ended. `arguments` is text as the model wrote it, which may not be valid JSON.

```json
{"type":"reply","text":"I'll run the tests.","reasoning":"The tests come first.","calls":[{"id":"call_1","tool":"shell","arguments":"{\"command\":\"cargo test\"}"}]}
```

### `call_ended`

The call with this `id` ended. `output` is what the model reads of it, which
may be cut. `status` is one of:

- `exited`: it ran to its end; `exit_code` says how.
- `signaled`, `timeout`, `cancelled`, `limit`, `interrupted`: it was cut short.
- `failed`: it could not be run.
- `skipped`: it was not run, by policy or because the turn stopped.
- `edited`: a person replaced its output.

```json
{"type":"call_ended","id":"call_1","status":"exited","exit_code":0,"elapsed_ms":812,"output":"exit 0\n\nok"}
```

### `refreshed`

The context was full and was begun again with the newest messages.

```json
{"type":"refreshed"}
```

### `approval`

The call with this `id` waits for a person. The run ends here and leaves the
question open in the session.

```json
{"type":"approval","id":"call_2","why":"no shell rule matches"}
```

### `end`

Nothing more comes. `reply` is what a run without `--json` prints, and
`exit_code` is what the process exits with.

```json
{"type":"end","outcome":"completed","exit_code":0,"reply":"All tests pass."}
{"type":"end","outcome":"failed","exit_code":1,"reply":"","error":{"name":"HttpStatus","message":"status 429"}}
```

| `outcome` | `exit_code` | Meaning |
| --- | --- | --- |
| `completed` | 0 | The turn ended, and `reply` is its answer. |
| `failed` | 1, or the error's own | `error` says why. Match on `name`; `message` is for a person. |
| `approval_required` | 4 | A call waits for a person. |
| `cancelled` | 130 | The run was asked to stop, and the turn with it. |
| `detached` | 130 | The run was hung up on. The turn goes on without it. |
