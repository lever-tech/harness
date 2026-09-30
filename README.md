# harness

A small native agent: streaming inference, policy-checked shell commands, and
private conversation logs. One Unix executable for people and scripts.
Experimental; Linux and macOS.

See [CONVENTIONS](CONVENTIONS.md) and [DEPENDENCIES](DEPENDENCIES.md).

## Develop

```text
CARGO_HOME="$PWD/.cargo-home" nix develop --no-update-lock-file   # add --offline after fetching
mk fetch          # download dependencies once
mk                # fmt-check, clippy, test
mk build          # release build
mk run -- ARGS    # run the harness
```

`mk` (`axseem.task`) runs `Taskfile.lua`. A missing tool is a setup gap, not a
reason to update locks or install globally. Keep flake files tracked by Git. The
macOS build links Nix-store libiconv, so it is not a standalone release.

## Setup

```text
harness init                          # starter config.json and ask-only policy.json
harness auth add NAME --endpoint URL  # store an API key
harness auth login --auth-dir DIR     # or: ChatGPT subscription (experimental)
```

- `init` writes `$XDG_CONFIG_HOME/harness/config.json` (or `--config FILE`)
  with comments and a `policy.json` beside it that asks before every command.
  It never replaces a file. Edit the model, then store the key.
- `auth add` reads the key from the terminal (never stdin) and stores it,
  unvalidated, in `$XDG_STATE_HOME/harness/credentials/`, bound to the URL's
  origin. The key is never sent to another origin or written to config,
  sessions, or logs. `URL` is the full request URL; HTTPS or loopback HTTP only.
  Rerun to replace a key; delete the store file to remove it.
- `auth login` prints a code to enter at the ChatGPT device page; the starter
  config shows the matching profile. Credentials
  are unencrypted files; keep `DIR` outside projects. Refresh is locked and
  saves a marker first: if a refresh ends unclear, log in again. No logout.

Providers:

- **OpenRouter**: `https://openrouter.ai/api/v1/chat/completions`. Model IDs
  are sent as written (`:nitro`, `@preset/NAME`). Pin providers with the
  profile field `"extra_body": {"provider": {"only": ["inference-net"], "allow_fallbacks": false}}`.
- **OpenCode Go**: `https://opencode.ai/zen/go/v1/chat/completions`. Requests
  to `opencode.ai` add `x-opencode-session`, a hash of the session path.
  Responses-wire models are untested; Anthropic-wire models are unsupported.
- Every request sends the user agent `harness/VERSION`.

## Terminal UI

```text
harness [--config FILE] [--profile NAME] [--model ID] [--effort VALUE] [--session DIR | --session-id ID]
```

The UI runs inline, like a shell: finished output goes to the terminal's own
scrollback and only the prompt and one status line are redrawn. Each command
shows as `$ COMMAND` with its exit status, line count, and last 3 lines. Each
turn ends with one line: time taken, tokens in and out, and cost. The status
line shows mode, messages, profile and model, context used, total cost, and
activity; on a narrow terminal it drops profile, then cost, then context. On
exit the UI prints the command that resumes the session.

| Key | Action |
| --- | --- |
| Enter / Alt-Enter | Send / newline |
| Esc | Normal mode: vim keys with counts (below); Enter sends |
| Up, Down (`k`, `j`) | Move a line, or step through sent prompts |
| `/TEXT`, `n`, `N` | Find the newest sent prompt holding TEXT; older, newer |
| `v` | Edit the prompt in `$VISUAL` or `$EDITOR` |
| Ctrl-C | Cancel the turn; else clear the prompt; else exit |
| Ctrl-D on an empty prompt | Exit |
| `:` (or a prompt starting with `:`) | Command; Tab completes |

Normal mode keeps vim's grammar: motions `h l w b e W B E 0 ^ $ f t F T ; ,
gg G j k`; operators `d c y` with a motion, a text object (`iw aw iW aW`,
quotes, brackets: `i( a" iB ...`), or doubled for whole lines; `x X s S D C Y
r J ~ p P`; `u`, Ctrl-R redo, `.` repeat; `i a I A o O`. Deleted and yanked
text stays in one register for the whole session. Undo keeps 32 steps.

| Command | Action |
| --- | --- |
| `:new` | New session in the current directory |
| `:profile [NAME]` | Switch profile, or list them |
| `:effort [VALUE]` | Set reasoning effort, or list the allowed ones |
| `:sessions`, `:resume N` | List the 64 newest sessions; open one |
| `:rewind [N]` | Drop the last N prompts (default 1) and their replies; the first returns to the prompt for editing |
| `:out [N]` | Show all of command output N (default: the last) in `$PAGER` |
| `:set [no]reasoning` | Show or hide reasoning (hidden by default) |
| `:help`, `:q` | Help, quit |

Switching profiles rereads the config. A change of endpoint, model, wire,
instructions, or shell starts a new session; other changes continue the current
one. Resuming a session adopts its recorded working directory. Old sessions stay
on disk.

A policy `ask` shows the exact command, cwd, shell, and timeout. **y** runs that
one call; **n** denies it and tells the model; Esc cancels the turn. Keys count
only after 0.4 s without other input, and paste never answers, so typing meant
for the prompt cannot approve. Nothing is remembered: an identical later call
asks again, and reopened sessions grant nothing.

The status line shows the mode, profile, context use (last response's tokens
against the profile's `context_tokens`), cost (provider-reported, or `~` an
estimate from the profile's `cost` rates), and activity.

## Scripted use

```text
harness policy check --policy examples/policy.json --command pwd
harness run --config examples/config.json --session ./s1 --prompt "Show the working directory." --json
harness session inspect ./s1
```

- `run` sends one user message (`--prompt`, `--prompt-file`, or `--stdin`). A
  missing session is created; an existing one is continued. The turn runs until
  the model stops calling tools, a call needs approval, or it fails.
- Continuing requires matching endpoint, model, wire, auth mode, cwd, shell, and
  instructions. Otherwise it fails without writing. Policy and credentials come
  from the current config. Recorded tools never rerun: a call left without a
  result by a stopped process is recorded as `interrupted` and the turn goes on.
- `session inspect` checks a session without running anything and reports turns,
  responses, interrupted calls, missing files, and token and cost totals.
- `--profile`, `--model`, and `--effort` override the config for one call.

Messages: `role` (`system`, `user`, `assistant`, `tool`), `content`, and
optional `tool_calls`, `tool_call_id`, `provider_state`. The only tool is
`shell` with `command`, `cwd`, and optional `timeout_ms`. Every call needs a
result, in order. Unknown fields and duplicate keys fail.

`--json` prints one JSON object per line, keyed by `type`:

| Event | Fields |
| --- | --- |
| `started` | `session`, `continued`, `cwd`, `shell` |
| `text`, `reasoning`, `warning` | `content` |
| `attempt` | `attempt`, `http_status`, `error`, `bytes`, `ms`, `retry_ms` |
| `assistant`, `tool` | `message` (and `usage`), as recorded |
| `approval_required` | `tool_call_id`, `command`, `cwd`, `shell`, `decision` |
| `done` | `outcome` (`completed`, `approval_required`, or null), `error` |

Every run ends with one `done`, even one that fails before it starts. Without
`--json`, the answer goes to stdout and `started`, `attempt` errors, warnings,
and `approval_required` go to stderr as JSON.

| Exit | Meaning |
| --- | --- |
| 0 | Done, or policy allows |
| 1 | Failure |
| 2 | Invalid invocation |
| 3 | Policy denies |
| 4 | Approval required |
| 130 | Cancelled |

## Configuration

Strict JSON plus whole-line `//` comments; unknown fields fail. Paths are
relative to the file. `--profile` picks a profile, else `default`, else the
only one.

```json
{
  "default": "local",
  "profiles": {
    "local": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "MODEL"}
  },
  "allow_http": true,
  "policy": "policy.json",
  "cwd": ".."
}
```

| Profile field | Meaning |
| --- | --- |
| `endpoint`, `model` | Required |
| `wire` | `chat_completions` (default) or `openai_responses` |
| `credential` / `api_key_env` / `auth_dir` | Key from the store / environment variable / ChatGPT login (exactly one or none) |
| `max_tokens` | 1–65536; unset sends nothing |
| `reasoning_effort` | `default` (sends nothing), `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `reasoning_efforts` | Allowed efforts, in picker order |
| `cost` | USD per million: `input_`, `output_`, optional `cache_read_`, `cache_write_usd_per_million` |
| `context_tokens` | Context window for the status line, 1–10⁹ |
| `extra_body` | Object (≤ 4 KiB) merged into the request; may not set fields the harness sets |

| Shared field | Default |
| --- | --- |
| `policy` | Required by `run` |
| `cwd`, `shell`, `instructions` | Where harness starts, `/bin/bash` or `/bin/sh`, none |
| `ca_file` | System roots |
| `allow_http`, `allow_http_credentials` | Off; the second is needed to send a key over non-loopback HTTP |
| `proxy_env` | Off |
| `idle_timeout_ms` | 120000 (max 600000): longest silence within a response |
| `command_timeout_ms` | 60000 (max 300000) |
| `retry_max`, `retry_base_ms`, `retry_max_ms` | 4 (max 16), 500, 8000 |

Retries cover transport errors, silence, streams cut before their end, provider
errors, and HTTP 408/425/429/5xx, with doubling delays. Text already shown is
kept as an assistant message, so the retry continues it instead of starting
over; the model sees exactly what the user saw. Malformed streams are not
retried. Each attempt is billed; failed attempts report no usage, so recorded
cost is then a lower bound. No redirects, fallbacks, or model guessing.

## Policy and execution

```json
{"version": 1, "fallback": "ask",
 "fragments": [{"name": "read", "rules": [{"pattern": "\\A(pwd|ls)\\z", "action": "allow"}]}]}
```

The first matching rule wins: `allow`, `ask`, or `deny`. Patterns use
[regex-lite](https://docs.rs/regex-lite/0.1.9/regex_lite/#syntax) (no
backreferences or lookaround). One invalid pattern rejects the whole policy.
Headless `ask` stops with exit 4. `deny` goes back to the model. Policy only sees
the command text. **It is not a sandbox.**

Commands run one at a time in a fresh shell (`-c`, empty stdin, merged output).
Credential and proxy variables, `BASH_ENV`, and `ENV` are removed from its
environment. `HARNESS_SESSION_DIR` and `HARNESS_ARTIFACT_DIR` are set. When a
command ends or is stopped, its process group gets TERM, then KILL after 200 ms.

Output goes to private `tool-N.bin` files; the model sees the tail (64 KiB). A
nonzero exit is data for the model; timeouts and capture failures stop the run.

## Sessions

A session is a private directory (`$XDG_STATE_HOME/harness/sessions/` in the UI)
with a log, `conversation.jsonl`, and output files, locked to one writer. The log
starts with `{"type":"session","version":2,...}`, then holds `message`,
`policy`, and `rewind` records. `{"type":"rewind","turns":N}` keeps the first N
prompts and what followed them; nothing is erased, and output files keep their
numbers. Other versions are rejected, not migrated. A failed write
blocks further writes. Logs are not fsynced, so an `interrupted` result does not
prove a command did not run. Chat reasoning is stored and sent back; Responses
items are kept unchanged for replay. Sessions are never deleted automatically.

`debug.jsonl` records each attempt, policy decision, and command with
timestamps; of messages it keeps only sizes and statuses. When it reaches 2 MiB it becomes
`debug.1.jsonl` and a new one starts. One command per question:

```sh
harness session inspect DIR                                   # sound? totals?
jq -c 'select(.usage) | .usage' DIR/conversation.jsonl        # each response's tokens and cost
jq -c '.event | select(.type == "attempt" and .error)' DIR/debug.jsonl  # failed requests
jq -c '[.turn_ms, .event.type, .event.error]' DIR/debug.jsonl # what happened when
```

## Limits

| Limit | Value |
| --- | --- |
| Prompt, instructions | 256 KiB |
| Request / response | 4 MiB / 16 MiB |
| Assistant text | 1 MiB |
| Calls per response / arguments / command | 16 / 64 KiB / 8 KiB |
| Policy / fragments / rules / pattern | 1 MiB / 64 / 256 / 8 KiB |
| Command output file | 16 MiB (stops the run) |
| Session record / history | 16 MiB / 64 MiB, 16384 records |
| Debug log line / file | 64 KiB / 2 MiB, two files |
| UI prompt / sent prompts kept | 256 KiB / 1 MiB |

Limits bound work; they are not exact memory or time guarantees.
