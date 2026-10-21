# lh

Lever Harness: an agent in one Unix executable, for people and scripts. It
streams a model's replies, runs the commands it asks for after checking your
rules, and keeps each conversation in a private log. Experimental; Linux and
macOS.

See [CONVENTIONS](CONVENTIONS.md) and [DEPENDENCIES](DEPENDENCIES.md).

## Develop

```text
nix develop --no-update-lock-file   # add --offline after fetching
mk fetch          # download dependencies once
mk                # fmt-check, clippy, Rust and client tests
mk ci             # nix flake check: the same, as hermetic builds
mk build          # release build, at target/release/lh
mk test-client    # the browser event renderer, in Node with a fake DOM
mk test-bin       # the binary tests; LH_BIN=PATH tests another build
mk fuzz           # the seeded tests, 20 times over on new seeds
mk run -- ARGS    # run lh
nix build         # the binary, at result/bin/lh
```

Copy the binary onto your `PATH`. A failing seeded test prints the
`LH_SEED=N` that replays it.

## Quick start

```text
lh init                  # writes ~/.config/lh/config.json
lh auth login            # optional: log in with a ChatGPT subscription
lh                       # open the terminal UI
```

`lh init` writes the commented default config, with no policy rules, so
every call asks first; `--force` moves a differing file to `NAME.old`. Edit
its profiles: each names an endpoint, a model, and an `api_key_command` that
prints the key, such as `printenv ANTHROPIC_API_KEY` or `lh auth token` for
a ChatGPT login.

## Providers

- **Anthropic**: `https://api.anthropic.com/v1/messages`, `"wire":
  "anthropic_messages"`; `max_tokens` is required.
- **OpenRouter**, or any OpenAI-compatible Chat Completions server (such as
  llama.cpp): the default wire. Set extra request fields in `extra_body`.
- **OpenCode Go**: `https://opencode.ai/zen/go/v1/chat/completions`; some
  models need `"wire": "openai_responses"`. On the chat wire its thinking
  mode checks every replayed reply for `reasoning_content`, so lh sends that
  field there, empty when a reply had no thinking, instead of `reasoning`.
- **ChatGPT** subscription: `lh auth login`, then the `chatgpt` profile of
  the default config.

Tested live: OpenCode Go on both wires, and the ChatGPT login. Tested offline
only: the Anthropic wire, and Claude through OpenRouter.

## Terminal UI

```text
lh [--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT]
```

Output goes to the terminal's own scrollback. Each call shows as one dimmed
line: `$ git status · 1.2s` for the shell, `$ mcp SERVER TOOL …` and
`$ agent NAME …` for the others; only a failure such as `exit 1` stands out.
A call wider than the terminal wraps, its later rows indented under it.
One blank line sets user messages, calls, and reply text apart from one
another; calls in a batch stay together.
Its output stays in `tool-N.bin` in the session directory. While the model
works, the last line says so (`thinking 4s`) until its reply or calls replace
it. Thinking itself is never shown; Ctrl-G shows it in the editor.

| Key | Action |
| --- | --- |
| Enter | Send; while a turn runs, queue for the turn's next pause |
| Shift-Enter, Alt-Enter, Ctrl-J | New line (Shift-Enter needs the kitty keyboard protocol) |
| Esc | Close a list. Esc twice, soon after: cancel a running turn; again, clear the prompt |
| Ctrl-G | Edit the whole conversation in `$VISUAL` or `$EDITOR` |
| Up, Down | Move between lines, then through sent prompts |
| `/` | Open the command list at once; each letter filters it |
| Tab | Complete a `/` command or `$name` snippet; several open a list |
| Ctrl-W, Ctrl-U | Delete a word, or to the start of the line |
| Ctrl-C | Cancel the turn; else clear the prompt, which Up brings back; else exit |
| Ctrl-D | Exit, on an empty prompt |

The `keys` section of the config binds each key to actions, tried in order: the
first whose condition holds runs, and a key none applies to types as usual.
A key listed there replaces its built-in actions; `[]` leaves it unbound.
`twice:NAME` acts only when the key is pressed a second time within a second,
the first press having done nothing. Typing,
editing, Shift-Enter, and the keys of confirmations and approvals are fixed.

| Command | Action |
| --- | --- |
| `/new [TEXT]` | Start a new session, named TEXT |
| `/name [TEXT]` | Name this session, or clear the name |
| `/profile [TEXT]` | Switch profile and apply the config, or pick one |
| `/effort [VALUE]` | Set reasoning effort, or pick one |
| `/session [TEXT]` | Open a session by id, name, directory, or profile, or pick one |
| `/rewind [N]` | Drop the last N prompts and their replies, or pick N |
| `/compact [TEXT]` | Summarize and drop the work so far |
| `/help`, `/q` | Help, quit |

In a list, typing filters it, Up and Down move, Enter picks, Tab fills the
choice into the prompt, and Esc closes it. Text that matches one choice acts
at once. A profile switch that re-reads the conversation shows its cost and
waits for **y**.

In the editor each message is a `::: kind` block; change, delete, or add
blocks.

An approval shows the exact command and the rule that asked, wrapped to the
terminal with its own lines kept. An approval, and the end of a turn, ring the
bell and post a desktop notification naming the session
(`"notify": false` turns both off). **y** runs the call once, **n** declines
it, Esc cancels the turn. Nothing is remembered.

## Web client

```text
lh serve [--config FILE] [--session ID|DIR] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--bind ADDR] [--port N]
```

`lh serve` answers one session over HTTP for a browser on the same network:
the same turn, the same log, and the same `/` commands as the terminal UI,
with each event streamed as the JSON line `lh run --json` already prints. It
listens on `127.0.0.1` unless `--bind` says otherwise, and on port 8790 unless
`--port` does. Bind the LAN address, never `0.0.0.0`, which would answer on
every interface, a VPN among them. There is no TLS and no password: the
network is the boundary. Open it by IP address or `localhost`, not a DNS
name. Other origins cannot submit actions or embed the page. Run it in your
own session — a terminal, or a user service — since the configured
`environment` may need `systemd-run --user`.

The page it serves shows the transcript, an input line, a palette built from
`/help`, and buttons for a call that asks; `POST /answer` answers it and
`POST /cancel` stops the turn. A call nobody answers is cancelled after five
minutes, so a closed browser cannot hold a turn forever. A prompt sent while a
turn runs waits for the turn's next pause, as one typed in the terminal does,
and a turn another view of the session runs shows as running here, with its
records arriving as they land.
A call's output is at `/artifact/tool-N.bin`. One session is served at a time,
and the profile cannot be chosen from the browser: `/profile` is refused,
and `/session` only opens sessions with the current profile. Choose a different
profile by restarting `lh serve --profile NAME`. Profile changes made in
another local view are followed. To apply config edits to an existing
session, restart with `--session ID --profile NAME`.

## Scripted use

```text
lh run --session ./s1 --prompt "Show the working directory." --json
lh run --session ./s1 --prompt-file - < task.txt
lh policy check shell "git status"
```

`lh run` runs one turn, until the model stops calling tools, a call needs
approval, or it fails. A `--session` path is created if missing. stdout gets
the final reply; with `--json`, every log record and event as JSON lines,
ending with `done`.

| Exit | Meaning |
| --- | --- |
| 0 | Done, or the rules allow |
| 1 | Failure |
| 2 | Invalid invocation |
| 3 | The rules deny |
| 4 | Approval required |
| 130 | Cancelled |

## Sub-agents

A profile that lists `agents`, the profiles it may start, gets an `agent`
tool. A child is a session in `SESSION/agents/NAME` with its own profile's
model, policy, and environment. The policy's `agent` rules decide each
message by the child's profile name. Its approvals come to the parent's
window. Mark child-only profiles `"hidden": true`. Treat a child's answer as
data: it can carry instructions from what it read.

## MCP

lh is an MCP client for tools over stdio, with servers on this machine.
Name each in `mcp_servers` (`command`, and the variable names it gets in
`env`), and list in a profile's `mcp` what it may use: `SERVER` or `SERVER
get_*`. The policy's `mcp` rules decide each call on the text `SERVER TOOL`.
`lh mcp tools` shows what each profile does with each tool. For a hosted
server, run a local stdio bridge.

## Configuration

JSON with `//` line comments. Each field comes from the profile, else the
file, else the [default config](src/config.json), which explains its fields.
`lh config show` prints what applies and where each value comes from.
`--profile` picks a profile, else `default`, else the only one not hidden.

| Field | Meaning |
| --- | --- |
| `endpoint`, `model` | Required, per profile |
| `wire` | `chat_completions` (default), `openai_responses`, `anthropic_messages` |
| `api_key_command` | Command that prints the key |
| `max_tokens`, `reasoning_effort` | Output cap; effort, `none` to `max` |
| `cost` | USD per million tokens, for the cost shown |
| `context_tokens`, `compact_threshold` | Context window; when to compact, and what the status line measures against |
| `policy` | Rules for each tool call (see below) |
| `environment` | What commands run through; default `["bash", "-c"]`, found on `PATH` |
| `media` | File types the model may read with `view`, such as `image/png` |
| `agents`, `mcp` | Profiles it may start; MCP servers it may use |
| `instructions`, `compact`, `resume`, `tool_descriptions` | Files that replace a built-in prompt |
| `snippets` | Where Tab finds `$name` |
| `allow_http`, `ca_file`, `proxy_env` | Network: plain HTTP beyond loopback, CA roots, proxies |
| `extra_body` | Fields merged into each request |
| `tracing` | Additional local execution metadata; off by default, nothing uploaded |
| `colors` | Four UI colors; `NO_COLOR` turns them off |

The session name uses `accent` as its badge background, with text in the
UI background color (including the terminal default). A `default` accent
leaves the name plain.

A session keeps its model, instructions, and tools until `/profile` (or
`lh run --profile`) applies a changed config; each turn warns until then.
Rules, environment, and limits apply at once.

## Policy and execution

```json
"policy": {
  "shell": {
    "(git (status|diff)|ls|cat)( [^;&|<>$`()\\n]*)?": "allow",
    "git push.*": "deny"
  },
  "mcp": {"github (get_issue|list_issues)": "allow"}
}
```

- Each key is a regex ([regex-lite](https://docs.rs/regex-lite)) that must
  match the call's whole text: the command, `SERVER TOOL`, or the child's
  profile. A command that reads a saved output is checked as
  `COMMAND < "NAME"`.
- The last rule that matches wins. A call no rule matches asks. Headless, a
  call that asks stops with exit 4.
- An action is `allow`, `ask`, `deny`, or a program that decides (exit 0
  allows, 2 denies, anything else asks). `"shell": "allow"` allows every
  call.
- A profile's `policy` replaces the file's whole.
- `( [^;&|<>$`()\n]*)?` after a command allows arguments but no second
  command, redirect, or substitution. `.*` does not: `git status.*` allows
  `git status; rm -rf ~`.

**Rules are not a sandbox.** They see only the text: allowing `find` allows
`find -exec`, `rg` allows `rg --pre=PROG`, and `git log` allows
`git log --output=FILE`. The boundary is the `environment` each command runs through,
such as `["ssh", "-T", "host"]` or a sandbox wrapper (`sandbox-exec`,
`bwrap`). For unattended runs, use a sandbox with `"shell": "allow"`.

## Privacy and safety

- Keys come only from `api_key_command`, which runs on this machine in the
  config's directory, never through `environment`. A key is never written to the config, sessions, or
  logs. Commands never see `*_API_KEY` variables or a key lh fetched. An MCP
  server gets the same variables plus the ones its `env` names, but never a
  key lh fetched.
- The ChatGPT login is kept unencrypted, by default in
  `$XDG_STATE_HOME/lh/chatgpt`; keep it outside projects.
- Switching to a profile at another provider sends the whole conversation,
  reasoning and tool output included, to that provider. `/compact` first
  sends less. Earlier MCP results go too; to keep them from the new
  provider, start a new session with `/new`.
- An MCP server's stderr and any command's output can reach the model.

## Sessions

A session is a private directory, by default under
`$XDG_STATE_HOME/lh/sessions/`, with an append-only log,
`conversation.jsonl`, and the calls' output files. Each line is a JSON
record, so `jq` reads it:

```sh
jq -c 'select(.type=="attempt") | [.http_status, .usage.completion_tokens, .error]' DIR/conversation.jsonl
```

On exit the UI prints the command that resumes the session; `/session` and
`lh --session ID` open one. Several windows may open one session: each shows
what the others write, and one turn runs at a time. Nothing is deleted
automatically.

## Local tracing

Set `"tracing": true` in the file or a profile for additional local metadata:
build provenance, effective rates/limits, child dispatch origin and completion
wall time. It is **off by default**; omitted, `null` (unset), or `false` uses
normal config precedence. Each child resolves its own setting. Changes apply
on the next turn; turning it off never deletes earlier data.

No provider requests, prompts or caches change. Nothing is uploaded. Ordinary
conversation/usage/tool logs continue with tracing off. Trace records stay
hidden in both UIs and appear in `lh run --json`. Existing logs remain
readable without conversion; older binaries cannot read traced logs.
See the [runbook](examples/session_audit/README.md#tracing-records) for metadata,
privacy, build-identity limits and format details.

## Offline session audits

Run the separate, read-only auditor manually; tracing need not be enabled:

```text
mk audit -- snapshot --output /absolute/new-audit-dir SESSION_ID OTHER_ID
mk audit -- report --manifest /absolute/new-audit-dir/manifest.json
mk test-audit
```

It writes a private manifest and compact text/JSON reports: cost coverage,
usage, turns, requests, tools, delegation, repeated-call candidates, and
recorded tracing provenance. Counts do not establish that work was wasteful
or that quality was preserved. Reports omit transcript text, commands,
outputs, provider state, and model/profile labels; the manifest contains
private source paths. Nothing is uploaded, executed, repaired, or repriced.

For historical work, pin **every** participating log with `--lines ID=N`;
a parent's cutoff never clips its children. Reports revalidate the frozen
complete-line prefixes and pinned recipe/options; changed prefixes fail,
while later append-only work stays excluded. Discovery is not an atomic
snapshot, and an unterminated turn is not assumed to be running or crashed.

Use new output directories outside session trees. Source paths must have no
symlink components (on macOS use `/private/tmp`, not `/tmp`), and logs must
retain their private permissions. Keep the manifest and matching auditor
sources/binary to reproduce an audit. See the [runbook](examples/session_audit/README.md)
and `mk audit -- --help` for limits, accounting rules, and copying a dataset.

## Compaction

When the context passes `compact_threshold` (by default four fifths of what
`context_tokens` leaves beside `max_tokens`), lh asks the model for a summary
and drops everything before it; the log keeps the full history. The status
line shows the last response's tokens against that threshold. `/compact`
does it now. `compact` and `resume` replace its built-in prompts.
