# lh

Lever Harness: a small native agent — streaming inference, rule-checked
shell commands, and private conversation logs. One Unix executable for people
and scripts. Experimental; Linux and macOS.

See [CONVENTIONS](CONVENTIONS.md) and [DEPENDENCIES](DEPENDENCIES.md).

## Develop

```text
CARGO_HOME="$PWD/.cargo-home" nix develop --no-update-lock-file   # add --offline after fetching
mk fetch          # download dependencies once
mk                # fmt-check, clippy, test
mk build          # release build
mk test-bin       # the binary tests, against target/debug/lh
mk fuzz           # the seeded tests, 20 times over on new seeds
mk run -- ARGS    # run lh
nix build         # the binary, at result/bin/lh
nix run -- ARGS   # run it without installing
nix build .#tests # the same build, running the suite with it
```

`mk test-bin` runs the binary tests against `target/debug/lh`, and
`LH_BIN=PATH mk test-bin` or
`LH_BIN=PATH cargo test --offline --test agent --test faults --test setup --test tui`
against another build of lh.

Parsers, buffers, the session log, and the prompt are tested with random
input from a seed, checked against a plain model of what should happen;
`tests/faults.rs` does the same with a provider that fails at random. A test
tries the same seeds each run. A failure prints `replay: LH_SEED=N cargo test
NAME`, which runs that case alone; `LH_RUNS=N` tries N times as many new
seeds.

Tests never wait on real time. `LH_CLOCK=FILE` runs lh on a test clock that
starts at 2023-11-14 and stands still. It moves only when lh sleeps, which then
takes no time, or when the number of milliseconds in FILE grows. Shell commands
inherit the variable, so a test command can move the clock too. Never set it
outside tests: time limits stop working.

`mk` (`axseem.task`) runs `Taskfile.lua`. A missing tool is a setup gap, not a
reason to update locks or install globally. Keep flake files tracked by Git. The
macOS build links Nix-store libiconv, so it is not a standalone release.

## Setup

```text
lh init                            # starter config.json
lh auth login --auth-dir DIR       # optional: ChatGPT subscription (experimental)
lh auth token --auth-dir DIR       # print its access token, refreshed if needed
```

- `init` writes `$XDG_CONFIG_HOME/lh/config.json` (or `--config FILE`)
  with comments and no command rules, so every command asks. It never
  replaces a file. Edit the model and `api_key_command`.
- The XDG directories are named `lh`. A config or session directory still
  under the old `harness` name is read as before, so an upgrade keeps them.
- `api_key_command` is a shell command that prints the API key, such as
  `printenv OPENROUTER_API_KEY`, `pass show openrouter`, or `security
  find-generic-password -s openrouter -w`. It runs once per turn, and once more
  when the provider answers 401, so short-lived tokens work. It runs in `shell`
  and the session's directory, in its own process group with no input and
  without `BASH_ENV` or `ENV`, and must exit 0 within `command_timeout_s`; its
  error output is discarded and one trailing newline is dropped. The key is
  never written to config, sessions, or logs. Commands never see `*_API_KEY`
  variables, so a sub-agent (lh run by a command) needs a key command that does
  not read one: `pass`, `security`, or `lh auth token`.
- `auth login` prints a code to enter at the ChatGPT device page. The login is
  then one more key command: `"api_key_command": "lh auth token --auth-dir
  DIR"`; the starter config shows the matching profile. Requests to
  `https://chatgpt.com` add the account ID header, read from the token's
  claims. With `--config FILE`, its `ca_file` and `proxy_env` apply to both
  commands. Credentials are unencrypted files; keep `DIR` outside projects.
  Refresh is locked and saves a marker once connected, before the request: if
  a refresh ends unclear, log in again. No logout.

Providers:

- **OpenRouter**: `https://openrouter.ai/api/v1/chat/completions`. Model IDs
  are sent as written (`:nitro`, `@preset/NAME`). Pin providers with the
  profile field `"extra_body": {"provider": {"only": ["inference-net"], "allow_fallbacks": false}}`.
- **OpenCode Go**: `https://opencode.ai/zen/go/v1/chat/completions`. Requests
  to `opencode.ai` add `x-opencode-session`, a hash of the session path, which
  the endpoint requires: without it, it answers 400 `MissingSessionID`. Go
  reports a reply's accounting twice, on the frame that ends it and again after
  it; the repeat may fill in a breakdown the first frame left out (the cache
  counts), but a count it changes is `InvalidStream`. Models on
  the Responses wire (Grok 4.6 and 4.7, the two Luna models, and the two Muse
  Spark Contributor models) need `"wire": "openai_responses"`; the rest answer
  on Chat Completions.
  Anthropic-wire models are unsupported.
- Every request sends the user agent `lh/VERSION`.

Prompt caching: each request repeats the one before it byte for byte and adds
to the end, so providers that cache by prefix reuse it. Only your own changes
(`:profile`, `:effort`, `:rewind`, edits) change it. Responses requests
also send `prompt_cache_key`, the same hash of the session path.

## Terminal UI

```text
lh [--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT]
```

`--session` takes a directory when the value has a `/` (write `./s1`, not
`s1`), else the id of a session under the sessions root: the whole id, as the
`Resume:` line on exit prints it, not the short one on the startup line.
`--prompt` or `--prompt-file` sends a first prompt as the UI starts, as if
typed. `--profile` and `--effort` apply to the session opened; `--model` only
to a new one, as a session keeps its model.

The UI runs inline, like a shell: finished output goes to the terminal's own
scrollback and only the prompt and one status line are redrawn. Replies are
printed a whole line at a time and the terminal wraps them. On resize, the
redraw assumes the terminal rewraps lines, as most do. Wide characters take
two columns, by Unicode 16; emoji sequences are counted one character at a time. Two blank lines go
before each turn; a reply keeps at most one in a row. A turn shows the prompt
after `›`, the reply, and each call. With `command_descriptions` on, the model
describes a call in one short sentence, shown in place of the command: `:tool 3
rename the plan file · 1.2s · exit 1`; off, the command's first line is shown,
with ` …` when the command goes on. `:tool N` leads, so the record is the first
thing to open; then what happened: the exit code or status, and how long it
took. A call under a tenth of a second shows no time, and its full time lives
in the `:tool` record. A command's output itself is never printed to the chat;
`:tool` opens it. A status other than success, and a nonzero exit, need
attention. A running call shows its text and time so far. A `view` call adds
its file in gray, `image/png 1600x900, 812 KiB`, or in the accent why none was
attached; its `:tool` record names the file in `$LH_SESSION_DIR`.

Thinking is hidden by default (`:thinking`): a reply that thought still shows
one gray line where it happened, `thoughts · 2m34s`, timing its streamed
deltas from first to last; a reply replayed from the log shows `thoughts`
alone, with no time a log keeps. Shown thinking streams the trace in gray, as
it arrives, and then no extra line goes out.

It ends with a line in
accent that gives how it ended if not well (`cancelled`, `failed: NAME`), time
taken, tokens in and out, encode and decode speed, and cost: `3.2s · 850 in,
136 out, 700 cached · 800/s enc, ~45/s dec · $0.00583`. A speed shows when
known, a measured one only after a second of output. Cached input is the part
of the prompt the provider reported reading from its cache, and shows only once
a reply reported one; it makes the byte-for-byte prefix promise visible.
Tokens count in thousands, even past a million (`1200k`). A cost shows in cents
from one cent (`$0.12`), else to three digits.

A session opens with a line on stdout, so the terminal's own scrollback keeps
it: `🭊🭊 lever harness v0.0.0 · 3f9c1a20`, the program, its version, and this
session's id, the name in the accent and the session in gray. Every value is
real; nothing is a placeholder.

The status line shows messages, then the session's own name when it has one
(` parser ` in the foreground color on the accent background, before the
profile), then the profile and effort, context use (`1.1k/10k ctx`: the last
response's tokens against the profile's `context_tokens`), total cost, activity
with its time, and `HTTP allowed` when `allow_http` is on. The name is dropped
last, so a narrow terminal still shows it: after that go the Ctrl-C hint, the
profile, cost, and context, in that order. `~` marks a number the harness
worked out itself: a cost estimated from the profile's `cost` rates, or a rate
measured from the stream. The name is also the window title, `🭊🭊 lever
harness v0.0.0 · name`, which names a pane even where the status line is
scrolled away. On exit the title before it comes back, on terminals that
keep a stack of titles.
The `›` is gray while a turn runs. On exit the UI prints the command that
resumes the session.

The UI uses four colors (`colors` in the config): the background; foreground
for replies, prompts, each call's description or command, and the name badge's
text; gray for output, thinking, notes, the status line, and the startup
line's session; and accent for the `›`, `$`, and `:tool` markers, the line
that ends a turn, the name badge's background, the name on the startup line,
and whatever needs attention: a failed command or turn, an approval question,
errors, activity. A `default` accent has no color to fill with, so the badge
reads as foreground text instead; the startup line's name takes the accent
the harness itself defaults to (palette 3, yellow), so it still stands out.

| Key | Action |
| --- | --- |
| Enter / Shift-Enter, Alt-Enter, Ctrl-J | Send, or queue while a turn runs / newline |
| Esc | Edit the conversation and the prompt in `$VISUAL` or `$EDITOR` |
| Left, Right / Home, End | Move by a character or to the line's start and end |
| Up, Down | Move between lines, then step through sent prompts at the edges |
| Backspace, Delete | Delete before, or after, the cursor |
| Ctrl-W, Ctrl-U | Delete a word, or to the start of the line |
| Ctrl-Z / Ctrl-Shift-Z | Take back the last change to the prompt / put it back |
| Ctrl-C | Cancel the turn; else clear the prompt; else exit |
| Ctrl-D on an empty prompt | Exit |

The prompt is plain text; for anything more than typing, Esc opens it in your
editor. Shift-Enter needs a terminal with the kitty keyboard protocol (Ghostty,
kitty, WezTerm, foot); elsewhere it is plain Enter, and Alt-Enter or Ctrl-J
gives the newline. A prompt that starts with
`:` is a command; Tab completes it. Commands are not echoed: one that changes
a setting confirms it in a note, such as `effort high`. A failure shows its
name in the status line and, when lh knows where it came from, a note with the
detail: `InvalidDirectory: No such file or directory (os error 2) · path ~/gone`.

Ctrl-Z takes back the last change to the prompt; Ctrl-Shift-Z puts it back.
Redo needs the kitty protocol, since most terminals send Ctrl-Shift-Z as
Ctrl-Z. A change is one step whatever made it: typing or erasing since the
last step, a paste, a snippet Tab, a word deletion, a recalled prompt, or the
text an editor returned. A new change forgets what was taken back, and a sent
prompt is not taken back at all.

Tab also inserts a snippet: a word ending at the cursor and starting with `$`
is replaced by a file's text. A path starts with `/`, `~/`, or `./` (the last
two from `$HOME` and the working directory); any other `$` word is a name
looked up in the config's `snippets` paths, in order. One match inserts the
file, trailing newlines dropped; several extend the word to their common
prefix and list themselves. No match leaves the word, so a snippet name you
never defined stays literal. In prose, `$x` is inert unless you press Tab.
An executable snippet inserts what it prints instead, such as a script that
runs `git diff`. It runs only on your Tab, never on send, as a shell call
does: in the working directory, with the same environment and time limit,
its error output discarded. It must exit 0 and print what fits in the
prompt. Ctrl-C stops it; a running turn goes on meanwhile.

While a turn runs, Enter queues the prompt instead of sending it: it waits
above the prompt as `» text`, and the turn takes it at its next pause — after
the reply being written and the commands it ran, before the next request — so
the model answers it in the same turn. A turn that ends before taking it — it
finished, was cancelled, or failed — puts it back into the prompt, ready to
edit or send. A compaction takes none of them: they go in after it. The queue
holds 64 prompts, 256 KiB in all.

| Command | Action |
| --- | --- |
| `:new [TEXT]` | Start a new session in the current directory, optionally named TEXT |
| `:name [TEXT]` | Name this session (the whole rest of the line), or clear the name |
| `:profile [TEXT]` | Switch profile, or list them |
| `:effort [VALUE]` | Set reasoning effort, or list the allowed ones |
| `:cd DIR` | Move the working directory in place, for later commands and `$./` paths; a path (`/`, `~/`, `./`), folded |
| `:resume [N]` | Open session N, as it began and with the profile it used last, or list the 64 newest (`N name id date cwd model`) |
| `:rewind [N]` | Drop the last N prompts (default 1) and their replies; the first returns to the prompt for editing |
| `:compact [TEXT]` | Compact now, with TEXT as the prompt, else the compaction prompt (see Compaction) |
| `:tool [N]` | Show tool call N's record (default: the last) in `$PAGER` |
| `:thinking` | Show or hide thinking (hidden by default) |
| `:help`, `:q` | Help, quit |

Esc opens the whole conversation, prompt last, as blocks. Each block starts
with a line `::: kind [N] [{arguments}] [-- note]`:

```text
::: user 1
list the files

::: assistant 2
Looking.

::: shell {"timeout_s":30}
ls

::: result 3 -- :tool 0
exit 0

notes.txt

::: prompt
```

`N` ties a block to the message it came from; blocks you add have none. The
kinds are `system` (read-only), `user`, `compact` (a compaction prompt),
`resume` (the prompt that goes on after one), `thinking`, `assistant`,
`shell`, `result`, `file`, and `prompt`. Thinking, text, and shell blocks in that order
form one reply, numbered on its first block; a block with another number starts
a new one. Each result answers the oldest shell block without one. A shell
block's arguments are its call's as a JSON object, without the command.
Change, delete, or add blocks; the prompt block comes back to the prompt.
Notes after `--` are ignored. If a line of text could pass for a marker, markers
get more colons.

A file follows its user or result block as `::: file {"sha256":"…"} -- x.png,
image/png 1600x900, 812 KiB`. Delete the block to remove the file: the result
stays, and its `attached:` line becomes `removed by the user:`. Under a user
block, `::: file` with a path as its text adds that file. lh reads it on this
machine, not through the shell, relative to the directory commands run in, and
checks it like a `view` file. A user block may hold only files. Files do not
move between messages, and a message holds a file once.

Unchanged messages are kept exactly, so the provider's cache still matches up
to the first change; a changed result is marked `edited`. Responses thinking
is shown as its summary, or empty when hidden: keep or delete it, but it cannot
be changed. A mistake reopens the text with the problem on top; text without
blocks, or saved again unchanged, is discarded. During a turn, or before the
first, Esc opens only the prompt; a turn goes on while the editor or pager is
open, and what it did shows once it closes.

A session continues as it began: its endpoint, model, wire, shell, and
instructions come from its first line, never from today's config, so a changed
config or new built-in instructions still continue it. The config gives the
key, command rules, and limits, from the profile the session used last, or
`--profile`; its endpoint must still match (`SessionConfigMismatch`). Switching
profiles rereads the config. A change of endpoint, model, or wire starts a new
session; other changes continue the current one. `:new` keeps the model and
takes today's instructions and shell. The log records the profile and effort of
each turn, and `:profile` and `:effort` record them at once. The next start
remembers them from the newest of the 16 most recently written sessions that
has any; none means no memory. `default` in the config always wins over it. A
remembered profile only takes effect where a config is ambiguous — no default
and several profiles — and one the config no longer has is ignored. A new
session starts where lh was launched, or in the config's `cwd`. Resuming a
session continues in the directory it was last in, and shows a call a stopped
process left without a result as `no result`; the next turn records it as
`interrupted`. Old sessions stay on disk. The working directory is not part of
the conversation: `:cd DIR` moves it in place, so later commands and `$./`
paths follow, and the conversation and the provider's cache go on unchanged;
the log records the new directory for its next resume. It takes a path -- `/`,
`~/`, or `./`, folded like a `$` path -- and must be an existing directory; the
current one is a quiet no-op. A `$HOME` or system fact the model needs is a
snippet or the `system` file in the config, never injected.

A command that asks shows the exact command, cwd, shell, and timeout above the
prompt, and removes them once answered; one taller than half the terminal goes
to the scrollback instead, so all of it stays visible. **y** runs that one
call; **n** declines it, and the model reads that the user declined; Esc
cancels the turn. The model never learns that a call needed approval. Keys count
only after 0.4 s without other input, and paste never answers, so typing meant
for the prompt cannot approve. Nothing is remembered: an identical later call
asks again, and reopened sessions grant nothing.

## Scripted use

```text
lh policy check --config examples/config.json --command pwd
lh run --config examples/config.json --session ./s1 --prompt "Show the working directory." --json
lh run --config examples/config.json --session ./s1 --prompt "And now?" --json
```

- `run` sends one user message: `--prompt TEXT`, or `--prompt-file FILE`, where
  `-` reads stdin. A missing session is created; an existing one is continued.
  The turn runs until the model stops calling tools, a call needs approval, or
  it fails. `--session` names the session as in the UI: a directory when the
  value has a `/`, else an id under the sessions root, which must exist.
- A session continues as it began, as in the UI: only a changed endpoint, or a
  `--model` other than the session's, fails (`SessionConfigMismatch`), without
  writing. Command rules and credentials come from the current config, under
  the profile the session used last; if the config no longer has it, `run`
  fails (`UnknownProfile`) until `--profile` names one. Recorded tools never
  rerun: a call left without a result by a stopped process is recorded as
  `interrupted` and the turn goes on.
- Without `--config`, `run` and `policy check` use the UI's config.
- `--profile` and `--effort` override the config for one call, and `--model`
  for a new session; a continued one keeps its model.
- `--name TEXT` names the session, renaming one that already exists. The name
  is only ever shown: it is not sent to the provider, and a script sets it the
  same way the UI's `:name` does.
- A process that dies while writing can leave the log's last line cut short.
  The log loads without it, and the next turn warns, copies the log to
  `damaged-N.jsonl`, and drops the cut line before it writes. Any other damage
  fails by name, such as `InvalidJson`, and changes nothing.

Messages: `role` (`system`, `user`, `assistant`, `tool`), `content`, and
optional `tool_calls`, `tool_call_id`, `reasoning`, `provider_state`, `result`,
and `prompt` (`compact` or `resume` on a prompt lh sent for you; never sent).
The system message is the user's instructions alone; Responses requests send
it as `instructions`. The harness injects
nothing about the session, the working directory, the shell, or the OS: what
the model needs is a snippet, or the file the config's `system` names. It is built
from the session header when the session loads, so it is not stored and
continuing still matches.

The only tool is `shell`: `command`, optional `timeout_s` in whole
seconds, and, while `command_descriptions` is on, a required `description`. Its
description tells the model how calls run, names the default timeout, and asks
it to send many calls in one reply and to give each independent step its own
call rather than merging steps into one long `&&` command: separate calls are
easier for the user to read and approve, since each is shown and approved on
its own.
`description` is one short sentence the user reads in place of the command, so
the model writes it for the user; off, the field is neither offered nor
mentioned, since that work would be invisible, and the command itself is shown.
A call that still carries one, as an older log may, is accepted. Every call
runs in the working directory, so a command that needs another directory
starts with `cd`. A `null` `timeout_s` is the default. Every call needs a
result, in order. Unknown fields and duplicate keys fail.

A call that cannot run (another tool or bad arguments) gets an `invalid` result that says why, naming the argument and the bad
value, and the turn goes on. Arguments
that are not a JSON object within 64 KiB are stored and sent back as `{}`:
providers that parse them would reject every later request. The result quotes
the start of what the model sent.

A tool message's `content` is what the model reads; `result` records what
happened and is never sent: `status` (`exited`, `signaled`, `timeout`,
`cancelled`, `limit`, `failed`, `interrupted`, `skipped`, `edited`); for
`skipped`, `reason` (`denied`, `declined`, `approval_required`, `not_run`,
`invalid`); and when known `exit_code`, `signal`, `output_bytes`,
`elapsed_ms`, `artifact`, `error`. `error` names what stopped a `limit`
(`OutputLimit`, `FileLimit`) or a `failed` call (`SpawnFailed`,
`CaptureFailed`, `CleanupFailed`, or the harness error), or says why an
`invalid` call cannot run. A tool or user message's `files` lists its files, each
`type`, `bytes`, `width`, `height`, `sha256`, and `name` for one the user
added.

`--json` prints each log record as it is written (see Sessions), and these
events, one JSON object per line keyed by `type`:

| Event | Fields |
| --- | --- |
| `text`, `reasoning`, `warning` | `content`; `reasoning` has `elapsed_ms` since the attempt began |
| `compacting`, `compacted` | A compaction starts / ends: `removed` messages, or the `error` that undid it |

Beside `error`, an `attempt`, `compacted`, or `done` has `at`, the line of
lh's source that failed, and `detail`, the cause on one line, when lh knows it.

An `attempt`'s `output_ms` and `answer_ms` are when the output, and the answer
alone, first and last grew, in milliseconds since the attempt began.
`timings` is llama.cpp's own: `encode` (reading the prompt) and `decode`
(writing the reply), each `tokens`, `ms`, and `measured`, or null; its encode
count leaves out tokens reused from its cache. Without it, decode speed is
measured from the stream: output tokens over the time from the first streamed
output to the last. When the reply's reasoning tokens are reported apart, they
may be hidden and generated before the answer streams, so only the answer and
its tokens are timed. A measured span shorter than a second, or with no
countable token, is not a measurement, so it gives no rate instead of an
absurd one. Encode is not measured: the wait for the first output also holds
the network and the queue.

`body_sha256` is the first 8 bytes of the request body's SHA-256 as 16 hex
characters, never its text: two requests that share a prefix share it, so a
cache hit or a broken prefix is visible in the log without recording a prompt.
It is the same on every attempt of one prepared request.

Every run ends with one `done`, even one that fails before it starts. Without
`--json`, stdout gets the final reply once the turn ends: the replies after the
last call. Failed `attempt`s, warnings, the `policy` record of a call that
needs approval, and failed compactions go to stderr as JSON. Replies that call
tools, command output, and a summary are progress, not the answer, and are not
printed; the log has them. A configuration warning is one stderr line,
`lh: warning: NAME`, before the run: `ContextWindowWithoutCompaction` when
`context_tokens` is set with no `compact_threshold`.

| Exit | Meaning |
| --- | --- |
| 0 | Done, or the rules allow |
| 1 | Failure |
| 2 | Invalid invocation |
| 3 | The rules deny |
| 4 | Approval required |
| 130 | Cancelled |

Ctrl-C, SIGTERM, and SIGHUP (a closed terminal or a killed tmux pane) cancel
the turn: its command is stopped and its log gets its `done`.

A failure prints its name, then what lh knows about the cause: the system's
reason, the file, the configuration field that named it, the host, the HTTP
status, or the exit code. A mistake in a file you wrote quotes its line:

```text
lh: FileNotFound: No such file or directory (os error 2)
  path: ~/certs/ca.pem
  in: field `ca_file` of ~/.config/lh/config.json
lh: InvalidJson: key must be a string
  path: ~/.config/lh/config.json
  line: 3, column 16
  3 |   "model": "x",,
    |                ^
```

With `LH_DEBUG=1` it also prints `at:`, the line of lh's source that failed.
Only paths, field names, numbers, hosts, the parser's reason, and the
provider's own message are shown: never a key or a reply body.

## Sub-agents

lh has no sub-agent feature: a sub-agent is lh run by the shell tool. The
default instructions teach the model two forms, each with the child's session
inside the parent's (`$LH_SESSION_DIR/NAME`), so children never clash and stay
out of `:resume`:

```text
lh run --config "$LH_CONFIG" --session "$LH_SESSION_DIR/NAME" --prompt-file FILE
tmux -L lh new-session -d -s NAME lh --config "$LH_CONFIG" --session "$LH_SESSION_DIR/NAME" --prompt-file FILE
```

- **Foreground**, always: the call prints the child's final answer. It stops
  with exit 4 where it would ask; open it with `lh --session PATH` to approve.
  Ctrl-C reaches the child and its command too, but a command that ignores
  TERM can outlive a cancelled child.
- **Background**, only when tmux is installed: the UI in a pane of a private
  tmux server (`-L lh`), for parallel work. It is done when its log's last
  line is a `done` record. `tmux -L lh attach -t NAME` watches it and answers
  its approvals; `tmux -L lh kill-session -t NAME` ends it. Without tmux,
  sub-agents run one at a time in the foreground.

A child uses its parent's config and rules, and approvals are never
remembered, so it can do nothing its parent could not do without asking. Each
spawn names variables, which lh cannot read, so it asks; only `"allow": ["*"]`
lets it run. Keep it asking rather than writing a rule for `lh`:

- A broad `lh` rule also allows `lh auth token`, which prints a live key, and
  `lh run --config FILE` with a config the model wrote.
- `tmux`, like `sh`, runs anything; and a parent could answer its child's
  approval with `send-keys`. Keep it asking.
- The user's own tmux server gives panes the user's full environment. The
  private `-L lh` server, started by a command, inherits the scrubbed one.
- Rules do not limit cost or machine load: each child pays for its own
  requests, outside the parent's totals.
- A child's answer can carry instructions from what it read. Treat it as
  data.

For unattended sub-agents, put the box around lh, not inside it: a sandbox
for the whole tree (macOS `sandbox-exec`, Linux `bwrap`) with
`"allow": ["*"]` inside, a clone of the repository, and the key kept out by a
loopback proxy that adds it and limits spend (`allow_http`, no
`api_key_command`). macOS sandboxes do not nest, so a boxed lh cannot box its
commands again.

## Configuration

Strict JSON plus whole-line `//` comments. An unknown field, a repeated key, or
a number out of range fails, quoting its line. Paths are relative to the file.
`--profile` picks a profile, else `default`, else the only one. The UI, with
no default and several profiles, takes the profile used last
(from the newest sessions, as above), else the first by name; its effort is
`--effort`, else the effort used last when the profile offers it, else the
profile's own. Scripts (`run`) use `load` and keep to `--profile` and
`default`. A profile name is a label shown as written: at most 64 characters,
no control characters, no leading or trailing space, and never starting with a
dot.

```json
{
  "default": "local",
  "profiles": {
    "local": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "MODEL"}
  },
  "allow_http": true,
  "allow": ["git status", "ls"],
  "deny": ["git push"],
  "cwd": ".."
}
```

| Profile field | Meaning |
| --- | --- |
| `endpoint`, `model` | Required |
| `wire` | `chat_completions` (default) or `openai_responses` |
| `api_key_command` | Command that prints the key, such as `lh auth token --auth-dir DIR` for a ChatGPT login |
| `max_tokens` | Output cap, 1 or more; unset sends nothing, and a provider rejects a value above its own ceiling |
| `reasoning_effort` | `default` (sends nothing), `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` |
| `reasoning_efforts` | Allowed efforts, in picker order; `[]` offers none, for a model with no effort setting |
| `cost` | USD per million: `input_usd_per_million`, `output_usd_per_million`, optional `cache_read_usd_per_million`, `cache_write_usd_per_million` |
| `context_tokens` | Context window for the status line, 1–10⁹ |
| `compact_threshold` | Compact once the last response's tokens reach this, 1–10⁹; unset never compacts on its own, and with `context_tokens` set it warns |
| `command_output_bytes` | Bytes of each command's output the model reads, 1024–1048576; default 32768 |
| `media` | File types the model takes: `image/png`, `image/jpeg`, `image/webp`, `image/gif` (one frame), `application/pdf`; with any, `shell` offers `view` (default none) |
| `extra_body` | Object (≤ 4 KiB) merged into the request; may not set fields the harness sets |

| Shared field | Default |
| --- | --- |
| `allow`, `deny` | None: every command asks; up to 256 rules each (see below) |
| `cwd`, `shell` | Where lh starts, `/bin/bash` or `/bin/sh` |
| `snippets` | Dirs and files Tab reads a `$name` from, in order; a dir lists its children (files only); relative paths resolve against the config file |
| `system`, `compact`, `resume` | Files, relative to the config file, that replace the built-in prompts: `system` is the session's first message, the user's own text, whatever it says; `compact` the compaction prompt; `resume` the prompt after a mid-turn compaction. Built in: [instructions](src/prompts/instructions.md), [compact](src/prompts/compact.md), [resume](src/prompts/resume.md). The file's text is the prompt, whatever its name or format; unset uses the built-in one. Empty is `InvalidPrompt`, missing `FileNotFound`, both naming the path |
| `ca_file` | System roots |
| `allow_http`, `allow_http_credentials` | Off; the second is needed to send a key over non-loopback HTTP |
| `proxy_env` | Off; on, `http_proxy`, `https_proxy`, `all_proxy`, and `no_proxy` apply |
| `idle_timeout_ms` | 120000 (max 600000): longest silence within a response |
| `command_timeout_s` | 60 (max 1800): default time limit for a shell call and for `api_key_command` |
| `command_descriptions` | On: the model must describe each call in one short sentence, shown in place of the command; off: the command's first line is shown and the field is dropped from the tool schema |
| `retry_max`, `retry_base_ms`, `retry_max_ms` | 4 (max 16), 500, 8000 |
| `colors` | `{"background": "default", "foreground": "default", "gray": 8, "accent": 3}`: `"default"` is the terminal's own, a number 0–255 is a palette entry (it follows the terminal's theme), or `"#rrggbb"` |

An endpoint is an ASCII URL without a user name or fragment, sent as written.
With `proxy_env`, each variable is read in lowercase, then uppercase. A proxy
is plain `http://host:port` without credentials (else `InvalidProxy`); HTTPS
goes through a `CONNECT` tunnel, so the proxy sees the host but not the
request, and a refused tunnel is `ProxyRefused`. Commands never see `*_PROXY`
variables, so a sub-agent with `proxy_env` connects directly. `no_proxy` lists
hosts, their subdomains, or `*`; a port on an entry is ignored. A host name that does
not resolve is `LookupFailed`, a host that does not answer `ConnectFailed`, and
a certificate the roots (or `ca_file`) do not trust for the host
`UntrustedCertificate`, which is not retried.

A retry covers a fault that left no reply: a transport error, silence, a
stream cut before its end, an empty reply, a provider error, HTTP
408/425/429/5xx, or a reply whose calls cannot be answered (a missing, bad, or
reused call ID, or more than 16 calls). Delays double. A 401 gets one more
try at once with a new key from `api_key_command`, which uses no retry.
Malformed streams, authorization, and a reply the provider ended itself — a cap, a content filter,
or a refusal — are final: the same request gets the same bytes. Text already
shown is kept as an assistant message, so a retry continues it instead of
starting over; the model sees exactly what the user saw. Stream lines must end
with LF or CRLF. Each attempt is billed; failed attempts report no usage, so
recorded cost is then a lower bound.
No redirects, fallbacks, or model guessing. A failed request's own
`error.message`, from its JSON body or from an error event in the stream, is
shown on one bounded line and never recorded: it may echo the request, so it
reaches the terminal only.

## Policy and execution

lh decides only what it can read; anything it cannot read asks you. A rule in
the config's `allow` or `deny` is a list of words, such as `git status`, and
matches a command part that starts with those words. lh splits a command at
`&&`, `||`, `;`, `|` and newlines. It reads words, single quotes, and double
quotes without `$`, backtick or backslash; it stops reading at anything else
(`$`, backticks, redirects, `&`, brackets, comments, a `VAR=` prefix).

- `deny` wins: a command is denied when any part lh read starts with a deny
  rule. Approval cannot override it; the denial goes back to the model.
- `allow` needs the whole command read and every part allowed.
- Everything else asks. Headless, a call that asks stops with exit 4.
- The rule `*` matches every command, read or not: `"allow": ["*"]` runs
  everything not denied (for a sandbox or an unattended run); `"deny": ["*"]`
  runs nothing.

Every decision is logged in a `policy` record. Rules only see the command
text. **It is not a sandbox**: allowing `find` allows `find -exec`.

Commands run one at a time in a fresh shell (`-c`, empty stdin, stdout and
stderr merged unless `view`).
Variables named `*_API_KEY` or `*_PROXY` (any case), any variable holding the
turn's key, and the shell startup files, credential-agent sockets and stores a
command could otherwise join (`BASH_ENV`, `ENV`, `SSH_AUTH_SOCK`,
`SSH_AGENT_PID`, `GPG_AGENT_INFO`, `KRB5CCNAME`, `KRB5_CONFIG`, `NETRC`,
`GNUPGHOME`) are removed from its environment. `LH_SESSION_DIR` names the
session directory, which holds the output files, and `LH_CONFIG` the config
file.
When a command ends or is stopped, its process group gets TERM, then KILL after
200 ms, or as soon as the shell has exited and the output has closed.

Output goes to private `tool-N.bin` files. The model reads plain text: a line
that says what happened (`exit 1`, `killed by signal 9`, `not run: denied by
policy`, ...), notes, a blank line, and the output. Notes say what to do next:
the time limit after a timeout, a `cwd` that is not a directory or the
system's reason when the shell did not start, not to work
around a denial or a declined call, that the turn stopped before a call ran, and
when the output was not UTF-8 (then shown with U+FFFD). Output longer than the
profile's `command_output_bytes` keeps its first quarter and the rest from its
end, cut at line ends when one is within 1 KiB, with a line between them like
`[1118 lines omitted; full output in $LH_SESSION_DIR/tool-3.bin]`. The text is made
once and stored, so later requests repeat it byte for byte. A nonzero exit, a
timeout, the output limit, and a shell that fails to start are data for the
model. A cancel, or failing to capture the output or stop the process group,
stops the run.

With `view: true`, stdout is one file for the model and stderr is the text.
After an exit 0, lh checks the file's structure (no decoding) and stores it as
`media-SHA256.EXT` in the session directory; the record keeps only its type,
size, and hash. The model reads `attached: image/png 1600x900, 812 KiB`, or
`no file attached:` with why and how stdout starts; the record keeps why. A PDF
has no pixel size (`application/pdf, 3 KiB`) and is sent with a file name: the
attached file's own name, else `media-SHA256.pdf`. An animated GIF is refused:
the model would see only its first frame. A wrapping `shell` must
keep stdout raw and apart from stderr: a tty (`ssh -t`, `docker exec -t`)
breaks the file. Rules see only the command, so a rule that allows `cat` now
lets the model see photos too.

Each request reads the files back and sends them: in the call's output on
Responses, and on Chat in one user message after the batch of results, each
after its label, such as `call ID: image/png 1600x900, 812 KiB`. A file
that is gone or changed (`MissingMedia`, `MediaChanged`), or of a type the
profile no longer takes (`UnsupportedMedia`), stops the request before it is
sent. lh keeps no image budget. After one of these, or a 400 or 413 from the
provider, in a conversation that holds files, the failure says Esc removes
them; `lh run` says to open the session with `lh --session DIR` and remove them
with Esc.

## Compaction

A compaction is a turn whose prompt is the config's `compact` file, else the
built-in one. The request is the one before plus that prompt, with the same
instructions, tools, and settings, so the provider's cache still matches; the
model may use the shell. Its last reply, the assistant messages without calls
that end the turn, is the summary. Then an edit deletes everything but the
system prompt, the compaction prompt, and the summary: your messages and
earlier summaries go too, so each summary must stand alone. The harness adds
no text of its own. Nothing is erased from the log, so the prompt can point
the model to it. With no user message or command result since the last
compaction prompt, there is nothing to compact.

One bound starts one, on the last response's tokens. Past `compact_threshold`
a turn compacts once the response that reached it is on record. After a batch
of results it compacts and sends the config's `resume` file, else the built-in
prompt, then goes on. A reply
that called no tool ends its turn, so it compacts before the next prompt is
recorded, and that prompt carries the turn on without a `resume` prompt to
repeat it: a chat-only session compacts like any other. A prompt already
queued for the previous turn still goes in first, so its compaction follows
one turn later. A reply that is streaming is never cut. Set the threshold below
the model's context minus `max_tokens`, with room for one batch of output; a
`context_tokens` with no `compact_threshold` is shown but never acted on, so
it earns a warning. A compaction that fails changes nothing and reports why.
If its request, or its reply, failed, the turn goes on, and it is not retried
until the next response; a cancel or a log that cannot be written stops the
turn. One that a
crash cut short stays in the conversation as it was; Esc can delete it.
`:compact` compacts now, and `:rewind` skips compaction prompts.

## Sessions

A session is a private directory (`$XDG_STATE_HOME/lh/sessions/` in the UI)
with one append-only log, `conversation.jsonl`, and output files, locked to one
writer. The log's first line is `{"type":"session","version":7,...}`: the
`endpoint`, `model`, `wire`, `cwd`, `shell`, `instructions`, and
`created_ms`. Every later line is a record:

| Record | Fields |
| --- | --- |
| `message` | `message`, as above |
| `policy` | `tool_call_id`, `command`, `cwd`, `decision`, `approval`: written before the call runs or is skipped |
| `edit` | `messages`: the conversation as the user rewrote it |
| `settings` | `name`, `cwd`, `profile`, `effort`: what `:name`, `:cd`, `:profile`, or `:effort` changed |
| `started` | `turn` (from 1, counted across runs), `at_ms` (Unix milliseconds), `settings` |
| `attempt` | `attempt`, `http_status`, `error`, `bytes`, `ms`, `retry_ms`, `output_ms`, `answer_ms`, `usage`, `timings`, `body_sha256` |
| `done` | `outcome` (`completed`, `approval_required`, or null), `error`, `ms` since the turn began |

`effort` is the one chosen with `--effort` or `:effort`; null means the
profile's own. The name, the directory, and the profile are only ever shown,
never sent. `{"type":"edit","messages":[0,1,{...}]}` replaces the
conversation: a number keeps that message, in order; an object is a new
message. A rewind is an edit that keeps the messages before the dropped
prompt. Nothing is erased, and output files keep their numbers. Totals, such
as tokens and cost, are sums of the `attempt` records. A record is checked
before it is written, so a log that was written always loads, and a record
that fails changes nothing. A `started` must number the next turn, and an
`attempt` or `done` must fall inside one. Other versions are rejected, not
migrated. A failed write blocks further writes. Logs are not fsynced, so an
`interrupted` result does not prove a command did not run. A record never holds
a key, a header, or a provider's error body. Chat reasoning is stored and sent
back as text. Responses items, hidden reasoning included, are stored and sent
back unchanged; an edited reply keeps only its reasoning items. Sessions are
never deleted automatically. The `:resume` list reads only the first line and
the end of each log.

The log answers questions with `jq`:

```sh
# Each turn's profile, effort, and directory.
jq -c 'select(.type=="started") | [.turn,.settings.profile,.settings.effort,.settings.cwd]' DIR/conversation.jsonl
# Each request under its turn: status, error, output tokens, milliseconds.
jq -c 'if .type=="started" then "turn \(.turn)" elif .type=="attempt"
  then [.attempt,.http_status,.error,.usage.completion_tokens,.ms] else empty end' DIR/conversation.jsonl
# Every call's result: its ID, how it ended, and how long it took.
jq -c 'select(.type=="message" and .message.role=="tool") | .message
  | [.tool_call_id,.result.status,.result.reason,.result.exit_code,.result.elapsed_ms]' DIR/conversation.jsonl
# Total tokens and cost.
jq -s '[.[] | select(.type=="attempt") | .usage // empty]
  | {prompt: (map(.prompt_tokens) | add), completion: (map(.completion_tokens) | add), cost: (map(.cost // 0) | add)}' DIR/conversation.jsonl
# Failed requests and turns, with their cause.
jq -c 'select(.error) | [.type,.error,.detail]' DIR/conversation.jsonl
```

## Limits

| Limit | Value |
| --- | --- |
| Prompt and the `system`, `compact`, `resume` files | 256 KiB |
| Request / response | 512 MiB / 16 MiB |
| Response head / line in a chunked body | 64 KiB, 64 headers / 4 KiB |
| Assistant text | 1 MiB |
| Calls per response | 16 |
| Call arguments / command | 64 KiB / 60 KiB |
| `allow` / `deny` rules | 256 / 256 |
| Command output file / `view` file | 16 MiB / 384 MiB (stops the command) |
| Session record / history | 16 MiB / 64 MiB, 16384 records |
| UI prompt / sent prompts kept | 256 KiB / 1 MiB |
| Prompt undo: steps / remembered | 128 / 1 MiB |
| Snippet Tab: children scanned / names listed | 256 / 64 |
| Queued prompts | 64 / 256 KiB |

Limits bound work; they are not exact memory or time guarantees.
