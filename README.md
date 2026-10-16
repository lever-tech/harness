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
lh init [--force]                  # starter config.json and its prompts
lh config show [--profile NAME]    # the settings that apply, and from where
lh auth login [--auth-dir DIR]     # optional: ChatGPT subscription (experimental)
lh auth token [--auth-dir DIR]     # print its access token, refreshed if needed
```

- `init` writes `$XDG_CONFIG_HOME/lh/config.json` (or `--config FILE`): the
  configuration built into lh, with comments and no policy rules, so every
  call asks, and the prompt files it names, under `prompts/` beside it. It
  checks every file first: one already as written is kept; one that differs
  fails (`PathAlreadyExists`), or with `--force` moves to `NAME.old`, which must
  not exist yet. Then it writes the prompts, and the config last. A file is
  replaced only once its old bytes are on disk in `NAME.old`, so none is lost;
  a write error can stop `init` partway, and running it again after fixing the
  cause finishes. Edit the profiles and their `api_key_command`.
- `config show` prints the settings that apply, each with where it comes from:
  `profile`, `file`, or `default`. It picks the profile as `run` does:
  `--profile`, else `default`, else the only one. A field set to `null` counts
  as unset.
- Upgrading to session version 9: older sessions no longer open
  (`UnsupportedVersion` names the version found and the one expected). Their
  logs stay readable with `jq`; start new sessions. A profile at another
  endpoint or wire now continues a session. `:cd` is gone. A snippet
  named `instructions`, `compact`, or `resume` no longer replaces that prompt:
  until the config names its files in the field of that name, lh fails with
  `PromptSnippet`.
- A config that still sets `shell` fails with `RemovedField`: `environment`
  replaces it (see [Environment](#environment)). So does one that sets
  `allow` or `deny`: `policy` replaces them (see
  [Policy and execution](#policy-and-execution)). A server's `allow` fails
  too, and `policy.mcp` replaces it. Rewrite a word rule such as `git status`
  with the safe argument class, not `.*`.
- The XDG directories are named `lh`. A config or session directory still
  under the old `harness` name is read as before, so an upgrade keeps them.
- `api_key_command` is a shell command that prints the API key, such as
  `printenv OPENROUTER_API_KEY`, `pass show openrouter`, or `security
  find-generic-password -s openrouter -w`. It runs once per turn, and once more
  when the provider answers 401, so short-lived tokens work. It runs in
  `/bin/sh` on this machine, never through `environment`, so the key never
  leaves it. It runs in the session's directory, in its own process group with
  no input and without `BASH_ENV` or `ENV`, and must exit 0 within
  `command_timeout_s`; its error output is discarded and one trailing newline
  is dropped. It is your own command, so it gets lh's whole environment, keys
  included. The key is never written to config, sessions, or logs. Commands
  never see `*_API_KEY` variables, nor any key lh has fetched.
- `auth login` prints a code to enter at the ChatGPT device page. The login is
  then one more key command: `"api_key_command": "lh auth token"`; the starter
  config shows the matching profile. Requests to `https://chatgpt.com` add the
  account ID header, read from the token's claims. Both commands keep the login
  in `--auth-dir DIR`, else `$XDG_STATE_HOME/lh/chatgpt` (or
  `~/.local/state/lh/chatgpt` when that variable is unset or relative). They use
  the `ca_file` and `proxy_env` of `--config FILE`, else of the default config
  when that file exists, so login works before `lh init`.
  Credentials are unencrypted files; keep `DIR` outside projects.
  Refresh is locked and saves a marker once connected, before the request: if
  a refresh ends unclear, log in again. No logout.

Providers:

- **OpenRouter**: `https://openrouter.ai/api/v1/chat/completions`. Model IDs
  are sent as written (`:nitro`, `@preset/NAME`). Pin providers with the
  profile field `"extra_body": {"provider": {"only": ["inference-net"], "allow_fallbacks": false}}`.
  Claude caches only when asked: `"extra_body": {"cache_control": {"type":
  "ephemeral"}}` keeps the prompt cached for 5 minutes, and `"ttl": "1h"` in
  `cache_control` for an hour. A cache write costs 1.25 times the input price
  for 5 minutes and 2 times for an hour: set `cache_write_usd_per_million` to
  match. Cache reads and writes are logged from `prompt_tokens_details`.
  Claude's thinking comes back signed in `reasoning_details` and is sent back
  as it came, until an edit, a compaction, or new tools or instructions
  change what came before it; from then on its text goes as `reasoning`.
- **Anthropic**: `https://api.anthropic.com/v1/messages` with `"wire":
  "anthropic_messages"`, tested offline only: not yet qualified with live
  requests. The key goes in `x-api-key`, beside
  `anthropic-version: 2023-06-01`; no beta headers. `max_tokens` is required.
  lh never turns thinking on: the profile does, in `extra_body`. Efforts are
  `low` to `max`, sent as `output_config.effort`. lh marks the cache itself:
  one marker after the instructions and one that moves with the end of the
  conversation, both kept for `cache_ttl` (`1h`, or `5m`). Rates differ by
  model and change, so check current prices. Example rates for Opus 5.5: $4
  input and $20 output per million tokens, a cache write 1.25 times the input
  for 5 minutes or 2 times for an hour, and a cache read 0.05 times:

  ```json
  "claude": {
    "endpoint": "https://api.anthropic.com/v1/messages",
    "wire": "anthropic_messages",
    "model": "claude-opus-5-5",
    "api_key_command": "printenv ANTHROPIC_API_KEY",
    "max_tokens": 32000,
    "extra_body": {"thinking": {"type": "adaptive", "display": "summarized"}},
    "cost": {"input_usd_per_million": 4, "output_usd_per_million": 20,
             "cache_read_usd_per_million": 0.2, "cache_write_usd_per_million": 8}
  }
  ```

  Each reply's content blocks are stored and sent back as they came, signed
  thinking included, until an edit, a compaction, or new tools or
  instructions change what came before it; from then on its thinking is left
  out, and the UI and the `attempt` record (`unsent_thinking`) say for how
  many replies. An edited reply keeps its leading thinking only while that
  thinking is unchanged and no thinking came after its text. A blank text
  block is not sent, since the API refuses it. Claude takes call IDs of up
  to 64 letters, digits, `_` or `-` (not yet checked live). Any other ID, or
  one starting with `lh_`, goes as `lh_` and the first 16 hex digits of its
  SHA-256. The session keeps the original.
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
(`:profile`, `:effort`, `:rewind`, edits) change it; a changed config waits
until you apply it (see [Sessions](#sessions)). Responses requests
also send `prompt_cache_key`, the same hash of the session path.

## Terminal UI

```text
lh [--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT]
```

`--session` takes a directory when the value starts with `/`, `./`, `../`, or
`~/` (your home directory): write `./s1`, not `s1`. Otherwise it is the id of
a session under the sessions root, as the startup line and the `Resume:` line
on exit print it. A new session's id is 8 characters of lowercase Crockford
base32 (digits and letters but i, l, o, and u), such as `k7m2x9qd`. An id
matches whole, never by a prefix: exactly, else lowercased with i and l read
as 1 and o as 0, so `K7M2X9QD` works too. Older, longer ids still open by
their exact name. `PARENT/NAME` is the child NAME of session PARENT, kept in
`PARENT/agents/NAME` under the sessions root (see [Sub-agents](#sub-agents));
NAME must match exactly, and no two children may differ only in case.
Elsewhere `agents` is an ordinary directory name.
Each part of an id is a directory name, not `.` or `..`, with no `\` or
control character.
`--prompt` or `--prompt-file` sends a first prompt as the UI starts, as if
typed. `--profile`, `--model` and `--effort` apply to the session opened, as a
switch does.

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
its file in secondary, `image/png 1600x900, 812 KiB`, or in the accent why
none was attached; its `:tool` record names the file in the session directory.

Thinking is hidden by default (`:thinking`): a reply that thought still shows
one line in secondary where it happened, `thoughts · 2m34s`, timing its
streamed deltas from first to last; a reply replayed from the log shows
`thoughts` alone, with no time a log keeps. Shown thinking streams the trace in
secondary, as it arrives, and then no extra line goes out.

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
session's id, the name in the foreground and the session in secondary. Every
value is real; nothing is a placeholder.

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
The `›` is in secondary while a turn runs. On exit the UI prints the command
that resumes the session.

The UI uses four colors (`colors` in the config): the background; foreground
for replies, prompts, each call's description or command, and the name badge's
text; secondary for output, thinking, notes, the status line, and the startup
line's session; and accent for the `›`, `$`, and `:tool` markers, the line
that ends a turn, the name badge's background, and whatever needs attention: a
failed command or turn, an approval question, errors, activity. A `default`
accent has no color to fill with, so the badge reads as foreground text instead.
Choose `secondary` and `accent` so they read on `background`.

Two environment variables decide how colors are drawn, read once at start.
`NO_COLOR`, when set and not empty, makes all four colors the terminal's own,
whatever the config says; bold stays. A `#rrggbb` color is drawn as itself only
when `COLORTERM` is `truecolor` or `24bit`. Otherwise it becomes the nearest
of the 256-color palette's entries 16–255, by RGB distance; entries 0–15
follow the terminal's theme, so lh never picks them.

| Key | Action |
| --- | --- |
| Enter / Shift-Enter, Alt-Enter, Ctrl-J | Send, or queue while a turn runs / newline |
| Esc | Edit the conversation and the prompt in `$VISUAL` or `$EDITOR` |
| Left, Right / Home, End, Ctrl-A, Ctrl-E | Move by a character or to the line's start and end |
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
runs `git diff`. It runs only on your Tab, never on send, on this machine
(not through `environment`): in the working directory, with the variables and
time limit commands get, and its error output discarded. It must exit 0 and
print what fits in the prompt. Ctrl-C stops it; a running turn goes on
meanwhile.

While a turn runs, Enter queues the prompt instead of sending it: it waits
above the prompt as `» text`, and the turn takes it at its next pause — after
the reply being written and the commands it ran, before the next request — so
the model answers it in the same turn. A turn that ends before taking it — it
finished, was cancelled, or failed — puts it back into the prompt, ready to
edit or send. A compaction takes none of them: they go in after it. The queue
holds 64 prompts, 256 KiB in all.

| Command | Action |
| --- | --- |
| `:new [TEXT]` | Start a new session in this session's directory, with the config read anew, optionally named TEXT |
| `:name [TEXT]` | Name this session (the whole rest of the line), or clear the name |
| `:profile [TEXT]` | Switch profile, the current one too, applying the config as it is now; or list them with what each does to the cache; hidden ones are left out, except the current one |
| `:effort [VALUE]` | Set reasoning effort, or list the allowed ones |
| `:resume [N\|ID]` | Open session N of the list, or the one with this id, as it began and with the profile it used last; or list the 64 newest (`N name id date cwd profile`) |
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
kinds are `system` (the instructions: a change is a new frame, see below), `user`, `compact` (a compaction prompt),
`resume` (the prompt that goes on after one), `thinking`, `assistant`,
`shell`, `mcp`, `result`, `file`, and `prompt`. Thinking, text, and call blocks in that order
form one reply, numbered on its first block; a block with another number starts
a new one. A reply needs text or a call. Each result answers the oldest call
block without one. A shell block's arguments are its call's as a JSON object,
without the command; an `mcp` block's text is the call's `arguments` object,
and its line holds the rest.
Change, delete, or add blocks; the prompt block comes back to the prompt.
Notes after `--` are ignored. If a line of text could pass for a marker, markers
get more colons.

A file follows its user or result block as `::: file {"sha256":"…"} -- x.png,
image/png 1600x900, 812 KiB`. Delete the block to remove the file: the result
stays, and its `attached:` line becomes `removed by the user:`. Under a user
block, `::: file` with a path as its text adds that file. lh reads it on this
machine, not through `environment`, relative to the directory commands run in,
and checks it like a `view` file. A user block may hold only files. Files do
not move between messages, and a message holds a file once.

Unchanged messages are kept exactly, so the provider's cache still matches up
to the first change; replies after it no longer send the provider's signed
copy of their thinking (see Sessions). A changed result is marked `edited`.
Thinking can be changed on every wire; thinking the provider hid shows as an
empty block, `hidden by the provider`. Changed thinking goes as text on the
chat wire; Responses and Claude take thinking only as the provider's own
copy, so they leave it out until the change is undone. Once saved, a note
says from how many replies thinking is no longer sent. A mistake reopens the
text with the problem on top; text without blocks, or saved again unchanged,
is discarded. During a turn, or before the first, Esc opens only the prompt; a
turn goes on while the editor or pager is open, and what it did shows once it
closes.

A session keeps its frame: where every request goes and what it carries besides
the messages -- the endpoint, wire, model, effort, `max_tokens`, instructions,
tool descriptions, `extra_body`, and `cache_ttl`. It is recorded as the session
starts, and again only when you change it: `:profile` (the current one too)
applies the config whole, while `:effort` and the system block edited with Esc
change only their own field, over the newest frame in the log, so a config edit
still waits and what another view recorded stays. Until applied, a changed
config changes no request, and each turn warns `config changed: :profile P
applies it (changes model, instructions; re-reads ~N tokens, ~$X)`, naming the
frame's fields it changes. Applying it replaces instructions edited with Esc,
and says so. The rest of the config applies at each turn (see the table under
[Configuration](#configuration)). A profile at another endpoint or wire
continues the session: the next request sends the whole conversation, reasoning
and tool output included, to the new provider. `:compact` first sends less. The
key is the profile's, so a turn fails (`EndpointChanged`) while the config's
endpoint differs from the frame's, until applied. Once the session has a turn,
`:profile` lists each profile that is not hidden, and the current one, with what
switching does: `keeps cache`; `changes FIELDS; re-reads ~N tokens, ~$X` when
the endpoint, wire, model, instructions, or tools change; `may re-read` when
only effort or other fields do, as some providers key the cache on them. N is
the last request's prompt tokens and $X their price at the profile's cache-write
rate, else its input rate; rates price only the profile's own model. A change
that leaves more reasoning unsent adds `drops reasoning` to the note: Responses
and Claude take reasoning only in their own copy, from the same endpoint and
wire and, except on Claude, the same model. The log records the profile and
effort, and `:profile` and `:effort` record them at once. A session whose
profile the config no longer has opens unchanged, under the config's pick, with
a note: it keeps its frame until `:profile` applies one. The next start
remembers them from the newest of the 16 most recently written sessions that has
any; none means no memory. `default` in the config always wins over it. A
remembered profile only takes effect where a config is ambiguous — no default
and several profiles — and one the config no longer has, or one hidden, is
ignored. A new session starts where lh was launched, or in the config's `cwd`,
and keeps that directory, even when the config's `cwd` changes later. To work
elsewhere, `cd` in a command, which lasts only that command, or start a new
session. Resuming shows a call a stopped process left without a result as
`no result`; the next turn records it as `interrupted`. Old sessions stay on
disk. A `$HOME` or system fact the model needs is a snippet or an instruction,
never injected.

A command that asks shows the exact command, `environment`, timeout, the
name and size of its `input`, and the rule that asked above the prompt, and
removes them once answered; one taller than half the terminal goes to the
scrollback instead, so all of it stays visible. **y** runs that one call; **n** declines it, and the model reads
that the user declined; Esc cancels the turn. The model never learns that a
call needed approval. Keys count only after 0.4 s without other input, and
paste never answers, so typing meant for the prompt cannot approve. Nothing is
remembered: an identical later call asks again, and reopened sessions grant
nothing.

Each question rings the bell and sends a desktop notification: OSC 777 with
title `lh` and body `approval waiting (SESSION)`, where SESSION is the
session's name, else its id. The command is never sent, since notification
centers keep what they show. Some terminals show OSC 777, for example Ghostty,
WezTerm and foot; others may ignore it. Inside tmux (`TMUX` set) it is wrapped
to pass through, which tmux 3.3 and later allow only with `set -g
allow-passthrough on`. `"notify": false` turns both off. `lh run` never
notifies.

## Scripted use

```text
lh policy check --config examples/config.json shell pwd
lh run --config examples/config.json --session ./s1 --prompt "Show the working directory." --json
lh run --config examples/config.json --session ./s1 --prompt "And now?" --json
```

- `run` sends one user message: `--prompt TEXT`, or `--prompt-file FILE`, where
  `-` reads stdin. A blank prompt is refused. A missing session is created; an
  existing one is continued. The turn runs until the model stops calling tools,
  a call needs approval, or it fails. `--session` names the session as in the
  UI: a directory when the value starts with `/`, `./`, `../`, or `~/`, else an
  id under the sessions root, which must exist.
- A session keeps its frame, as in the UI: a changed config changes no
  request, and each turn warns `config changed: --profile P applies it (...)`.
  `--profile`, `--model`, or `--effort` on an existing session applies the
  config: the session records it, and stderr says what that changes and
  costs, as `lh: profile P: changes model; re-reads ~N tokens, ~$X`. Another
  endpoint or wire applies the same way; until then a changed endpoint fails
  (`EndpointChanged`), without writing. The rest of the config is read
  at each run, under the profile the session used last; if the config no
  longer has it, `run` fails (`UnknownProfile`) until `--profile` names one.
  Recorded tools never rerun: a call left without a result by a stopped
  process is recorded as `interrupted` and the turn goes on.
- `policy check [--profile NAME] TOOL TEXT` says what the profile's policy
  does with a call: `TOOL` is `shell` or `mcp`, `TEXT` the command or
  `SERVER TOOL`. It prints JSON with the `decision` (`allow`, `ask`, `deny`,
  or `program`), and the `rule` number and `regex` that decided, if one did.
  It exits as a turn would: 0 allow, 3 deny, 4 ask; a program, which only a
  turn runs, also gives 4. Put `--` before `TOOL` when `TEXT` starts with
  `--`.
- Without `--config`, `run` and `policy check` use the UI's config.
- `--model` and `--effort` override the profile's; a session keeps them in
  its frame until the next apply.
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
The system message is the frame's instructions alone; Responses requests send
it as `instructions`. The harness injects
nothing about the session, the working directory, the `environment`, or the
OS: what the model needs is a snippet or an instruction the user writes. It is
built from the newest `frame` record when the session loads, so it is not
stored as a message and continuing still matches.

The tools are `shell` and, with MCP servers, `mcp` (see [MCP](#mcp)). `shell`
takes `command`, optional `timeout_s` in whole seconds, optional `input` and
`output`, and, while `command_descriptions` is on, a required `description`.
Its description is the `shell` file of `tool_descriptions` ([built
in](src/prompts/shell.md)), then what the user sees of each call and that at
most 16 calls run in one reply, both added by lh. It tells the model how calls
run and asks it to send many calls in one reply, and to give each
independent step its own call rather than merging steps into one long `&&`
command: separate calls are easier for the user to read and approve, since each
is shown and approved on its own.
`description` is one short sentence the user reads in place of the command, so
the model writes it for the user; off, the field is neither offered nor
mentioned, since that work would be invisible, and the command itself is shown.
A call that still carries one, as an older log may, is accepted. Every call
runs in the working directory, so a command that needs another directory
starts with `cd`. A `null` `timeout_s` is the default. Every call needs a
result, in order. Unknown fields and duplicate keys fail.

Every output has a number, and a call can also name its own with `output`: 1
to 64 of `A-Z a-z 0-9 _ . -`, not only digits. The model then reads the status
line and notes with `output saved as "NAME": 4096 bytes, 120 lines` in place of
the output, which is saved as usual. A later call gives that name or a number
as `input` to get the whole output as stdin, such as `sed -n 100,200p` with
`input: "3"`. Calls in one reply run in order, so one can read what an earlier
one saved. A call with `output` always takes the name: if it does not run, the
name then refers to nothing. An `input` that refers to nothing gets `not run:
no output is named "NAME"`. Names belong to the session and come back from its
log on resume. A file the user attached is `input` by its name too, when that
is a valid output name; a saved output of the same name wins. `output` does
not go with `view`, whose stdout is a file; `input` does.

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
`CaptureFailed`, `CleanupFailed`, `ServerFailed`, or the harness error),
says why an `invalid` call cannot run, or gives a policy program's reason for
a `denied` one. A tool or user message's `files` lists its files, each `type`, `bytes`, `width`, `height`, `sha256`, and `name` for one the user
added.

`--json` prints each log record as it is written (see Sessions), and these
events, one JSON object per line keyed by `type`:

| Event | Fields |
| --- | --- |
| `text`, `reasoning`, `warning` | `content`; `reasoning` has `elapsed_ms` since the attempt began |
| `compacting`, `compacted` | A compaction starts / ends: `removed` messages, or the `error` that undid it |
| `dropped` | A retry starts over: the text shown so far is not kept (`anthropic_messages`) |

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
printed; the log has them.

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

A profile that lists `agents`, the profiles it may start, gets an `agent`
tool. A child is another model run with its own profile: its model,
instructions, environment, policy, and MCP servers, in its parent's
directory. Its key stays in lh, and commands never see another profile's.

```json
{
  "policy": {"agent": {"reviewer": "allow"}},
  "profiles": {
    "main": {"endpoint": "…", "model": "…", "agents": ["reviewer"]},
    "reviewer": {
      "endpoint": "…", "model": "…",
      "policy": {"shell": {"(git diff|git log)( [^;&|<>$`()\\n]*)?": "allow"}}
    }
  }
}
```

A profile cannot start itself, however deep: a cycle in `agents` fails as
the config loads (`AgentCycle`). For a second opinion from the same setup,
copy the profile under another name. Mark child-only profiles `hidden` to
keep them out of the `:profile` list, Tab completion, and the UI's own pick.

| Call | Does |
| --- | --- |
| `{name, profile, prompt, input?}` | Starts the child `name`, or sends it its next message, and returns at once. `profile` may be left out after the first. `input` adds a saved output to the prompt. |
| `{wait: [names], timeout_s?}` | Waits until the children are idle (`[]` is all of them) and gives how each stands, with its last answer. `timeout_s` bounds the wait; `0` only reads. |
| `{name, stop: true}` | Stops the child's current turn. |

- The policy's `agent` rules decide each message by the child's profile
  name: `lh policy check agent reviewer`. `wait` and `stop` always run.
- The parent's `max_running_agents` (default 4) caps how many of its
  children run at once, whatever their profiles; a start over it is
  refused. Idle children are not limited.
- A turn ends only when its children are idle: a final answer while they run
  becomes an `agent` `wait` call lh writes in the log (id `lh-wait-N`), and
  the model answers again with their replies. Ctrl-C stops the parent and
  its children.
- A child is a session in `SESSION/agents/NAME`, id `PARENT/NAME`. The
  picker lists children under their parent; open one to watch, approve,
  send, or stop it. While you drive it, the parent's messages to it are
  refused, and its status says how many you sent.
- A child whose profile now has another endpoint does not start (`could not
  start: EndpointChanged`) until `:profile` or `--profile` applies it.
- A child's approvals reach you in the parent's window, one at a time in
  the order they came, labeled `child NAME`. Without the UI a child stops
  where it would ask, and `lh run` exits 4. A run that stops at its own
  approval lets the children that still run finish first.
- A child's MCP servers keep running between its turns, until its parent's
  turn ends.
- A session's cost includes its children's: `≥ $X` when one had no price.
- A child's answer can carry instructions from what it read. Treat it as
  data.

## MCP

lh is an MCP client for tools over stdio. Name each server's command in the
config, then list what each profile may use:

```json
{
  "mcp_servers": {
    "github": {"command": ["github-mcp-server", "stdio"],
               "env": ["GITHUB_PERSONAL_ACCESS_TOKEN"]}
  },
  "policy": {"mcp": {"github (get_issue|list_issues)": "allow"}},
  "profiles": {
    "work": {"endpoint": "…", "model": "…", "mcp": ["github"]},
    "review": {"endpoint": "…", "model": "…", "mcp": ["github get_*", "github list_*"]}
  }
}
```

A server's name is 1 to 64 of `A-Z a-z 0-9 _ -`. `command` is the program and
its arguments; a program with a `/` is relative to the config file, else found
on `PATH`. A pattern is a tool name, or a start ending in `*` (`get_*`); `*`
alone is every tool. It has no other syntax.

- A profile's `mcp` entry is `SERVER`, every tool, or `SERVER PATTERN`, with
  one space. Entries for one server add up. A profile without `mcp` gets no
  server, so one added later reaches only the profiles that name it.
- A server's `env` lists names of variables it gets even though commands do
  not, such as `LINEAR_API_KEY`. Names only: values stay in your environment.

An unknown field, a bad name, pattern, or variable name, an empty command, a
repeated entry, or a profile naming a server that is not there fails as the
config loads.

A server starts on first use and runs on this machine, directly: not through
`environment`, so commands may run in a box or on another host while servers
stay here. It runs in the directory commands run in, with the variables
commands get (see [Policy and execution](#policy-and-execution)), plus the
variables its `env` names. A variable that holds a key lh has fetched never
reaches it, even if named. lh holds no MCP secrets: give a server its keys
through `env` or its own config. It
runs in its own process group. Its stderr goes to `mcp-NAME.log` in the session
directory, for the user; a failure names that file to the model. Anything a
server prints there, a secret included, can reach the model. When lh exits
or the UI opens another session, every server's stdin closes and its group
gets TERM at once, then all get KILL after one shared 200 ms, or as soon as
all their output has closed. One that exits starts again on next use, and so
does one whose command or variables changed.
Each lh has its own servers, even for the same session.

With servers in the profile, the model gets an `mcp` tool beside `shell`. It
takes `server`, and `tool` and `arguments` (a JSON object), plus `output`,
`timeout_s`, and `description` as `shell` does:

- `server` alone lists the server's tools the profile shows: each name and its
  description's first line.
- With `tool`, it reads that tool's description and input schema.
- With `arguments`, it calls the tool.

A tool the profile does not show is hidden: it is not listed, and reading or
calling it gets the same `invalid` result as a tool that does not exist. A
server the profile does not show gets an `invalid` result that names the ones
it does. To check a tool, lh may start the server before it asks: that counts
toward `timeout_s`, which covers starting, checking, and the call, but not
waiting for approval.

Listing and reading never ask. A call is decided by the `mcp` rules of the
config's `policy` (see [Policy and execution](#policy-and-execution)) on the
text `SERVER TOOL`, such as `github get_issue`; with no rule that matches it
asks, and headless it stops with exit 4. A program rule also gets the
arguments. Shell rules never apply: `"shell": "allow"` does not allow an MCP
call. Hints a server gives about its tools never decide. The approval shows
the server, the tool, the arguments, and the rule, and the `policy` record
the decision.

`lh mcp tools [--config FILE] [SERVER]` starts each server some profile
offers, hidden profiles too, or only `SERVER`, as a turn would, and prints
each of its tools with what every profile does with a call to it: `hidden`,
`allow`, `ask`, `deny`, or `program`. It runs the profiles' `api_key_command`s,
so that no key reaches a server. Run it after a server update to see the tools
it added.

Caveats:

- Name tools exactly, or by a narrow prefix, so tools a server adds later ask:
  `github get_.*` would allow a new `get_and_delete`. A `*` pattern in a
  profile's `mcp` likewise shows them.
- `.` in a regex matches any character but a newline: escape a `.` in a tool
  name as `\\.` in JSON.
- Switching profile stops new calls, not data already in the conversation:
  earlier results go to the new profile's provider. To keep data from another
  provider, start a new session with `:new`.
- Tool descriptions are server text the model reads: hiding tools also limits
  what a server can tell the model.

A result reads like a command's: `exit 0`, or `exit 1` when the tool says it
failed, then its text, kept in `tool-N.bin` and cut and named the same way, so
`output` and `input` carry it into a command. A result with no text gives its
structured content as JSON; images and other parts get one line each that
names them and are not sent to the model. A server that does not start,
breaks the protocol, or exits gives `failed` with `ServerFailed` and says why;
a timeout tells the server to stop. Both are data for the model; a cancel
stops the run.

The tool's description is the `mcp` file of `tool_descriptions` ([built
in](src/prompts/mcp.md)), then the profile's server names as the frame was
made, so a profile switch that changes them re-reads the
provider's cache. The
servers a call reaches are the config's now: one removed from it gets `not
run: unknown server`, though the frame still names it. A session whose log has
`mcp` calls keeps the tool, even under a profile without servers, where it
says none is available, so providers still take the old calls.

lh speaks MCP 2025-11-25, 2025-06-18, 2025-03-26, and 2024-11-05, and uses
only tools: no resources, prompts, sampling, or roots. It answers a server's
`ping` and refuses its other requests, and takes batches, answering a batch's
requests in one batch. A server that stops
reading its stdin gets nothing more, so its call times out. It has no HTTP
transport: for a hosted server, run a stdio bridge on this machine that holds
the login.

## Configuration

Strict JSON plus whole-line `//` comments. An unknown field, a repeated key, or
a number out of range fails, quoting its line. Paths are relative to the file
that names them. Each field comes from the profile, else the file, else the
[configuration built in](src/config.json), which `lh init` writes; a field set
wins whole, so lists and objects are not merged. A profile may set every field
but `default`, `profiles`, and `mcp_servers`; `hidden` is a profile's alone.
The built-in profiles are only examples. `lh config show` prints the result.
`--profile` picks a profile, else `default`, else the only one. The UI, with no
default and several profiles, takes the profile used last (from the newest
sessions, as above) unless it is hidden, else the first by name that is not
hidden (the first of all if every one is); its effort is `--effort`, else the
effort used last when the profile offers it, else the profile's own. Scripts
(`run`) use `load` and keep to `--profile` and `default`. A profile name is a
label shown as written: at most 64 characters, no control characters, no
leading or trailing space, and never starting with a dot.

```json
{
  "default": "local",
  "profiles": {
    "local": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "MODEL"}
  },
  "allow_http": true,
  "policy": {"shell": {"(git status|ls)( [^;&|<>$`()\\n]*)?": "allow", "git push.*": "deny"}},
  "cwd": ".."
}
```

| Provider field | Meaning |
| --- | --- |
| `endpoint`, `model` | Required |
| `wire` | `chat_completions` (default), `openai_responses`, or `anthropic_messages` |
| `api_key_command` | Command that prints the key, such as `lh auth token` for a ChatGPT login |
| `max_tokens` | Output cap, 1 or more; unset sends nothing, and a provider rejects a value above its own ceiling. Required on `anthropic_messages` |
| `cache_ttl` | `anthropic_messages` only: how long the prompt stays cached, `1h` (default) or `5m` |
| `reasoning_effort` | `default` (sends nothing), `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; `anthropic_messages` takes neither `none` nor `minimal` |
| `reasoning_efforts` | Allowed efforts, in picker order; `[]` offers none, for a model with no effort setting |
| `cost` | USD per million: `input_usd_per_million`, `output_usd_per_million`, optional `cache_read_usd_per_million`, `cache_write_usd_per_million` (on `anthropic_messages`, the rate of its `cache_ttl`: a write at the other TTL leaves the cost unknown), and optional `above`: `tokens` (1–10⁹) and a second set of these rates, none taken from the base, for the whole request when its prompt (cache reads and writes count) has more than `tokens` |
| `context_tokens` | Context window for the status line, 1–10⁹ |
| `compact_threshold` | Compact once the last response's tokens reach this, 1–10⁹; unset, four fifths of what `context_tokens` leaves beside `max_tokens`, and without `context_tokens` never on its own |
| `command_output_bytes` | Bytes of each command's output the model reads, 1024–1048576; default 32768 |
| `mcp` | Servers from `mcp_servers` and their tools this profile may use: `SERVER` or `SERVER PATTERN` (default none; see [MCP](#mcp)) |
| `media` | File types the model takes: `image/png`, `image/jpeg`, `image/webp`, `image/gif` (one frame), `application/pdf`; with any, `shell` offers `view` (default none) |
| `extra_body` | Object (≤ 4 KiB) merged into the request; may not set fields the harness sets |

Haiku 5.5 costs $0.10 input and $0.50 output per million tokens up to a
100k-token prompt, and $0.50 and $2.50 above:

```json
"cost": {"input_usd_per_million": 0.10, "output_usd_per_million": 0.50,
  "cache_read_usd_per_million": 0.01, "cache_write_usd_per_million": 0.20,
  "above": {"tokens": 100000, "input_usd_per_million": 0.50,
    "output_usd_per_million": 2.50, "cache_read_usd_per_million": 0.05,
    "cache_write_usd_per_million": 1.00}}
```

| Other field | Default |
| --- | --- |
| `policy` | None: every call asks; rules for `shell`, `mcp`, and `agent` (see [Policy and execution](#policy-and-execution)) |
| `agents` | None: the profiles this one may start with the `agent` tool (see [Sub-agents](#sub-agents)) |
| `max_running_agents` | 4 (max 64): the children a profile may have running at once |
| `hidden` | Off; on, the profile is left out of the `:profile` list, its Tab completion, and the UI's own pick, unless it is the current one; naming it still works |
| `cwd` | Where a new session's commands run: where lh starts |
| `environment` | `["/bin/bash", "-c"]`: what commands run through (see [Environment](#environment)) |
| `instructions` | The system message: these files, joined byte for byte; built in: [instructions](src/prompts/instructions.md) |
| `compact`, `resume` | The compaction prompt, and the prompt after a mid-turn compaction, as files like `instructions`; built in: [compact](src/prompts/compact.md), [resume](src/prompts/resume.md) |
| `tool_descriptions` | `{"shell": FILE, "mcp": FILE, "agent": FILE}`: each tool's description: the file's text, then the facts lh adds (see [Scripted use](#scripted-use), [MCP](#mcp), and [Sub-agents](#sub-agents)); built in: [shell](src/prompts/shell.md), [mcp](src/prompts/mcp.md), [agent](src/prompts/agent.md) |
| `snippets` | None: dirs and files Tab reads a `$name` from, in order; a dir lists its children (files only). A snippet named `instructions`, `compact`, or `resume` fails (`PromptSnippet`) unless the config sets that field: it once replaced the prompt |
| `ca_file` | System roots |
| `allow_http`, `allow_http_credentials` | Off; the second is needed to send a key over non-loopback HTTP |
| `proxy_env` | Off; on, `http_proxy`, `https_proxy`, `all_proxy`, and `no_proxy` apply |
| `idle_timeout_ms` | 120000 (max 600000): longest silence within a response |
| `command_timeout_s` | 60 (max 1800): default time limit for a shell call and for `api_key_command` |
| `notify` | On: an approval in the UI rings the bell and posts a notification (see [Terminal UI](#terminal-ui)) |
| `command_descriptions` | On: the model must describe each call in one short sentence, shown in place of the command; off: the command's first line is shown and the field is dropped from the tool schema |
| `retry_max`, `retry_base_ms`, `retry_max_ms` | 4 (max 16), 500, 8000 |
| `mcp_servers` | None: MCP servers by name, each `command` and optional `env` names (see [MCP](#mcp)) |
| `colors` | `{"background": "default", "foreground": "default", "secondary": 8, "accent": 3}`: `"default"` is the terminal's own, a number 0–255 is a palette entry (it follows the terminal's theme), or `"#rrggbb"` (drawn as a palette entry unless `COLORTERM` is `truecolor` or `24bit`; see [Terminal UI](#terminal-ui)) |

A session's frame holds what requests carry besides the messages (see
[Sessions](#sessions)); it changes only when you apply the config. The rest
applies at each turn, so a tightened rule or a new key takes effect at once:

| From the frame, until applied | From the config, at each turn |
| --- | --- |
| `endpoint`, `wire`, `model`, `reasoning_effort`, `max_tokens`, `instructions`, `extra_body`, `cache_ttl`, and the tools as described: `tool_descriptions`, with the facts lh adds from `media`, `mcp`, `agents`, `command_timeout_s`, and `command_descriptions` | `policy`, `environment`, `api_key_command`, the variables commands get, the limits and timeouts, `max_running_agents`, `retry_*`, `context_tokens`, `compact_threshold`, `command_output_bytes`, the network fields, `mcp_servers` and the servers a call may reach, `colors`, `notify`, the checks on a `view` file, `compact`, `resume`, `snippets` |

The tool text keeps the default time limit and the server names from when the
frame was made, until applied. The limit a call gets, and the servers it may
reach, follow the config at each turn.

A changed `endpoint` fails each turn (`EndpointChanged`) until applied: the
key goes only to its profile's endpoint. The UI reads the config before each
turn; `lh run` on each run.

An endpoint is an ASCII URL without a user name or fragment, sent as written.
With `proxy_env`, each variable is read in lowercase, then uppercase. A proxy
is plain `http://host:port` without credentials (else `InvalidProxy`); HTTPS
goes through a `CONNECT` tunnel, so the proxy sees the host but not the
request, and a refused tunnel is `ProxyRefused`. Commands never see `*_PROXY`
variables. `no_proxy` lists hosts, their subdomains, or `*`; a port on an
entry is ignored. A host name that does not resolve is `LookupFailed`, a host
that does not answer `ConnectFailed`, and a certificate the roots (or
`ca_file`) do not trust for the host `UntrustedCertificate`, which is not
retried.

A retry covers a fault that left no reply: a transport error, silence, a
stream cut before its end, an empty reply, a provider error, HTTP
408/425/429/5xx, or a reply whose calls cannot be answered (a missing, bad, or
reused call ID, or more than 16 calls). Delays double. After a 429 or 5xx, a
`retry-after` in seconds is the shortest delay; a wait longer than
`retry_max_ms` fails at once, and the error names it. A 401 gets one more
try at once with a new key from `api_key_command`, which uses no retry.
Malformed streams, authorization, and a reply the provider ended itself — a
cap, a content filter, or a refusal — are final: the same request gets the same
bytes. Text already shown is kept as an assistant message, so a retry continues
it instead of starting over; the model sees exactly what the user saw. Claude
takes no reply to continue from, so on `anthropic_messages` a retry drops the
text shown, marked `dropped`, and sends the same request again; a cancelled
reply keeps its text as above. Stream lines must end with LF or CRLF. Each
attempt is billed; failed attempts report no usage, so recorded cost is then a
lower bound.
No redirects, fallbacks, or model guessing. A failed request's own
`error.message`, from its JSON body or from an error event in the stream, is
shown on one bounded line and never recorded: it may echo the request, so it
reaches the terminal only. A failure names the provider's `request-id`, if it
sent one, for its support.

## Policy and execution

The config's `policy` decides each tool call. It holds rules for each tool,
`shell`, `mcp`, and `agent`; a tool it leaves out asks for every call:

```json
"policy": {
  "shell": {
    "(git (status|diff|log)|ls|rg|cat|head|tail|wc)( [^;&|<>$`()\\n]*)?": "allow",
    "git push.*": "deny",
    "make( .*)?": ["./policy/make-check"]
  },
  "mcp": {"github (get_issue|list_issues)": "allow"}
}
```

- A key is a regex, in [regex-lite](https://docs.rs/regex-lite) syntax, that
  must match the call's whole text: the command for `shell`, `SERVER TOOL`
  for `mcp`, the child's profile for `agent`. `git status` matches only
  `git status`. `.` does not match a newline unless the regex starts with
  `(?s)`.
- The last rule that matches decides, in the file's order; a call none
  matches asks. A tool can also take one action for every call instead:
  `"shell": "allow"` (for a sandbox or an unattended run), or `"mcp": "deny"`.
- An action is `allow`, `ask`, or `deny`, or a program that picks one. A
  denial cannot be overridden: it goes back to the model. Headless, a call
  that asks stops with exit 4.
- A profile's `policy` replaces the file's whole: a tool it leaves out asks.
- A bad regex or action, a repeated key, or a tool other than `shell`, `mcp`,
  and `agent` fails as the config loads, and so does a rule past the
  [limits](#limits).
- Rules keep the file's order, so a tool that rewrites the JSON can change
  which rule wins: `jq -S` sorts keys. `lh policy check` and `lh config show`
  print the rules in the order lh read them.

The safe argument class, `( [^;&|<>$`()\n]*)?`, after a command allows its
arguments but no second command, redirect, variable, or substitution. Use it
for a rule that allows a command with arguments. `.*` crosses `;`, `&&`, and
`|`, but not a newline: `"git status.*": "allow"` allows `git status; rm -rf ~`.

A program action is an argv; a program with a `/` is relative to the config
file, else found on `PATH`. It runs in the session directory with the variables commands get, and reads one JSON
object on stdin: `tool`, `text`, `profile`, and for `mcp` the `arguments`.
Its stdout is ignored. Exit 0 allows. Exit 2 denies, with the start of stderr
(up to 1 KiB, trimmed) as the reason, shown to the user and the model. Any
other exit asks, and so does a program that does not start, dies, or does not
exit within 10 s; the approval says why.

Every decision is logged in a `policy` record, with the number of the rule
that decided, from 1, when one did. The approval shows that rule. Rules only
see the call's text. **It is not a sandbox**: allowing `find` with any
arguments allows `find -exec`, and allowing `git` allows `git -c
core.pager=...`, which runs a command of its own. The
[environment](#environment) is the boundary.

Commands run one at a time, each in a fresh process of the `environment` (see
[Environment](#environment)): stdin empty or the `input`, stdout and stderr
merged unless `view`.
Variables named `*_API_KEY` or `*_PROXY` (any case), any variable holding a
key lh has fetched, and the shell startup files, credential-agent sockets and
stores a command could otherwise join (`BASH_ENV`, `ENV`, `SSH_AUTH_SOCK`,
`SSH_AGENT_PID`, `GPG_AGENT_INFO`, `KRB5CCNAME`, `KRB5_CONFIG`, `NETRC`,
`GNUPGHOME`) are removed from its environment, and so are `LH_SESSION_DIR`
and `LH_CONFIG`. An MCP server gets the same variables, plus the ones its
`env` names.
When a command ends or is stopped, its process group gets TERM, then KILL after
200 ms, or as soon as the program has exited and the output has closed.

Output goes to private `tool-N.bin` files. The model reads plain text: a line
that says what happened (`exit 1`, `killed by signal 9`, `not run: denied by
policy`, ...), notes, a blank line, and the output. Notes say what to do next:
the time limit after a timeout, a `cwd` that is not a directory or the
system's reason when the program did not start, not to work
around a denial or a declined call, that the turn stopped before a call ran, and
when the output was not UTF-8 (then shown with U+FFFD) or was saved under a
name. Output longer than the
profile's `command_output_bytes` keeps its first quarter and the rest from its
end, cut at line ends when one is within 1 KiB, with a line between them like
`[1118 lines omitted; the whole output is input "3"]`. The text is made
once and stored, so later requests repeat it byte for byte. A nonzero exit, a
timeout, the output limit, and a program that fails to start are data for the
model. A cancel, or failing to capture the output or stop the process group,
stops the run.

With `view: true`, stdout is one file for the model and stderr is the text.
After an exit 0, lh checks the file's structure (no decoding; lh never resizes
or re-encodes a file and sends no `detail` setting) and stores it as
`media-SHA256.EXT` in the session directory; the record keeps only its type,
size, and hash. The model reads `attached: image/png 1600x900, 812 KiB`, or
`no file attached:` with why and how stdout starts; the record keeps why. A PDF
has no pixel size (`application/pdf, 3 KiB`) and is sent with a file name: the
attached file's own name, else `media-SHA256.pdf`. An animated GIF is refused:
the model would see only its first frame. An `environment` must keep
stdout raw and apart from stderr: a tty (`ssh -t`, `docker exec -t`) breaks
the file. Rules see only the command, so a rule that allows `cat` now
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

## Environment

`environment` (config or profile) is the program commands run through, with
its first arguments; lh appends the command as exactly one last argument and
never parses it. The default `["/bin/bash", "-c"]` runs commands here; a
system without bash sets `["/bin/sh", "-c"]`. Others:

```text
["ssh", "-T", "host"]                         on another machine
["docker", "exec", "-i", "box", "sh", "-c"]   in a container
["lh-telegram", "--chat", "team"]             not a system at all
```

Any program works that passes stdin on (`input`), keeps stdout raw (`view`),
stops on TERM, and runs one command per process. Its output and exit status
are the result. The tool is still named `shell`, and rules still see only the
command. lh checks rules, and runs the key command, MCP servers, and snippets,
here, never through it: the key stays on this machine.

- A command starting with `-` is an invalid call unless the argv ends with
  `--`, which ends a program's options. Shells do not read it that way:
  `bash -c -x` reads `-x` as an option, and `bash -- -x` runs a file named
  `-x`. On Linux one argument holds at most 128 KiB.
- `view` works only when the environment writes the command's stdout
  unchanged, so a profile whose environment does not should set no `media`.
- Commands start in the session's directory on this machine.
- Stopping: lh stops the local process group. A command that detaches
  (`setsid`, a daemon) leaves that group, so a timeout does not stop it.
- lh removes `SSH_AUTH_SOCK` from a command's environment. An ssh environment
  that needs an agent must name the socket in argv, such as
  `-o IdentityAgent=PATH` with the path written out, since argv is not
  expanded.
- Wrapper facts, from their docs, untested:
  - stdin: `ssh` passes it on unless `-n`; `docker`, `podman`, and `kubectl
    exec` need `-i`, else `input` arrives empty without an error. `-t` (a tty)
    breaks `view` and `input`. A wrapper that ends in `< /dev/null`, or runs
    the command in tmux, gives none. 16 MiB of `input` over ssh takes time:
    give the call a `timeout_s` that covers it.
  - Killing a local `ssh` or `docker exec` client may leave the remote work
    running, so after a timeout lh stopped waiting, not the work. Prefer
    `docker run --rm -i --init` to `docker exec`: it passes TERM on to the
    command. `ssh` reports its own failure as exit 255, the same as a command
    that exits 255.
  - A remote program picks its own start directory: `ssh` starts in the home
    directory.
  - ssh opens a connection per call; `ControlMaster auto` with `ControlPersist`
    in `~/.ssh/config` reuses one.
- Unattended runs: use a profile whose environment is a sandbox wrapper (macOS
  `sandbox-exec`, Linux `bwrap`), with `"policy": {"shell": "allow"}`. The box limits
  commands; lh and the key command run outside it, so the key stays in lh.
  Start from a deny-by-default profile. Give the box a clone of
  the repository, not a worktree (a worktree writes the main repository's
  `.git`, where a planted hook runs later, outside). Deny writes to the lh
  config, the shell's startup files, `~/.ssh`, and your tmux socket directory.
  The environment sets no memory or CPU limits, so set them on the box or the
  host. A child runs its commands through its own profile's environment, so a
  profile like this is an unattended child (see [Sub-agents](#sub-agents)).

## Compaction

A compaction is a turn whose prompt is the config's `compact` files, else the
built-in one. The request is the one before plus that prompt, with the same
frame, so the provider's cache still matches; the
model may use the shell. Its last reply, the assistant messages without calls
that end the turn, is the summary. Then an edit deletes everything but the
system prompt, the compaction prompt, and the summary: your messages and
earlier summaries go too, so each summary must stand alone. The harness adds
no text of its own. Nothing is erased from the log, so the prompt can point
the model to it. With no user message or command result since the last
compaction prompt, there is nothing to compact.

One bound starts one, on the last response's tokens. Past `compact_threshold`
a turn compacts once the response that reached it is on record. After a batch
of results it compacts and sends the `resume` files, else the built-in
prompt, then goes on. A reply
that called no tool ends its turn, so it compacts before the next prompt is
recorded, and that prompt carries the turn on without a `resume` prompt to
repeat it: a chat-only session compacts like any other. A prompt already
queued for the previous turn still goes in first, so its compaction follows
one turn later. A reply that is streaming is never cut. Set the threshold below
the model's context minus `max_tokens`, with room for one batch of output. A compaction
that fails changes nothing and reports why.
If its request, or its reply, failed, the turn goes on, and it is not retried
until the next response; a cancel or a log that cannot be written stops the
turn. One that a
crash cut short stays in the conversation as it was; Esc can delete it.
`:compact` compacts now, and `:rewind` skips compaction prompts.

## Sessions

A session is a private directory (`$XDG_STATE_HOME/lh/sessions/` in the UI) with
one append-only log, `conversation.jsonl`, and output files. A session runs one
turn at a time, in whichever lh starts it; another writer, such as `lh run
--session` during that turn, fails with `SessionBusy` at once, without waiting.
Readers take no lock and read only whole lines, so `:resume` lists and opens a
session even during a turn. Every UI that shows a session follows its log: what
another lh appends shows up within about 100 ms while idle, and its frame,
`name`, `profile`, and `effort` are taken too, with a note; a profile this
config lacks is noted and the current one kept. A UI records only the settings
changed in it, over the newest in the log, so it never undoes another's. A log
that cannot be read, or has vanished, is noted once; a prompt is still checked
against the length last read. A prompt, or `:rewind`, sent before the UI showed
what changed fails with `SessionChanged`, so a turn never answers what you did
not see; a prompt sent during another lh's turn fails with `SessionBusy`. A
refused prompt goes back to the prompt, unshown. Approvals and Ctrl-C belong to
the lh running the turn. The log's first line is
`{"type":"session","version":9,...}`: the `cwd` and `created_ms`. Every later
line is a record, and a `frame` comes before any other:

| Record | Fields |
| --- | --- |
| `message` | `message`, as above |
| `policy` | `tool_call_id`, `command` (or `mcp`: `server`, `tool`, `arguments`; or `agent`: the child's profile), `decision`, `rule` (its number, when one decided), `approval`: written before the call runs or is skipped |
| `edit` | `messages`: the conversation as the user rewrote it |
| `frame` | `endpoint`, `wire`, `model`, `effort`, `max_tokens`, `instructions`, `tools`, `extra_body`, `cache_ttl`: where every request after it goes and what it carries besides the messages |
| `settings` | `name`, `profile`, `effort`: what `:name`, `:profile`, or `:effort` changed |
| `started` | `at_ms` (Unix milliseconds): a turn begins; turns are counted from 1 across runs |
| `attempt` | `attempt`, `http_status`, `error`, `bytes`, `ms`, `retry_ms`, `output_ms`, `answer_ms`, `usage`, `timings`, `body_sha256`, `unsent_thinking` (replies whose thinking the request left out, when any), `cost_usd_estimate` (the cost at the profile's rates, when the provider gave none and the profile's model is the frame's) |
| `child` | `name`, `profile`: an `agent` call sent the child in `agents/NAME` a message |
| `done` | `outcome` (`completed`, `approval_required`, or null), `error`, `ms` since the turn began |

`effort` is the one chosen with `--effort` or `:effort`; null means the
profile's own. The name and the profile are only ever shown, never sent. `{"type":"edit","messages":[0,1,{...}]}` replaces the
conversation: a number keeps that message, in order; an object is a new
message. A rewind is an edit that keeps the messages before the dropped
prompt. Nothing is erased, and output files keep their numbers. Totals, such
as tokens and cost, are sums of the `attempt` records. A record is checked
before it is written, so a log that was written always loads, and a record
that fails changes nothing. An `attempt` or `done` must fall inside a turn. Other versions are rejected, not
migrated. A failed write blocks further writes. Logs are not fsynced, so an
`interrupted` result does not prove a command did not run. A record never holds
a key, a provider's error body, or a header other than the `request-id` of a
failure. A reply's `reasoning` is its readable thinking on every wire: chat's
trace, Claude's thinking, or Responses' summary (its reasoning text when there
is no summary), none when hidden. Its `provider_state` is the provider's own
copy, `output`. It also records where it came from: `endpoint`, `wire`,
`model`, and `prefix` (the hash below). It is sent back only to the same
endpoint and wire and, except on Claude, the same model, and only while
`reasoning`, the text, and the calls still say what it does; else the reply
goes as its text, reasoning, and calls, and Responses and Claude, which take
reasoning only in their own copy, leave it out. Reasoning that a Responses or
Claude request cannot send (thinking you typed in, a reply from another wire, a
copy that no longer matches) counts in `unsent_thinking` on every request, and
the UI notes the count when it rises. A provider's `reasoning_details` of a
`reasoning.` type are stored whole, their streamed pieces joined by index and
type, with a hash of all the request sent before them. They are sent back in
place of the text while that hash still matches, as signed thinking requires;
once an edit, a compaction, or new tools or instructions change what came
before a reply, its text goes instead. Details of any other type (not
`reasoning.`) are skipped: not kept, not sent back. An edited chat reply keeps
its text and reasoning, without details. Responses items, hidden reasoning
included, are stored and sent back unchanged; an edited reply keeps only its
reasoning items. Claude's content blocks are stored whole with the same hash.
Its thinking goes back while that hash still matches; after a change to what
came before, it is left out, not sent as text, since the API would refuse it.
An edited reply keeps only its leading thinking blocks, so after an edit the
provider's copy of thinking that came after its text is gone; its `reasoning`
text stays. Its `usage` adds
`cache_write_1h_tokens`, the writes kept for an hour.
Sessions are never deleted automatically. The `:resume` list reads only the
first line and the end of each log.

The log answers questions with `jq`:

```sh
# Each frame's model and effort, and each change of profile.
jq -c 'select(.type=="frame" or .type=="settings") | [.type,.model // .profile,.effort]' DIR/conversation.jsonl
# Each request under its turn: status, error, output tokens, milliseconds.
jq -c 'if .type=="started" then "turn at \(.at_ms)" elif .type=="attempt"
  then [.attempt,.http_status,.error,.usage.completion_tokens,.ms] else empty end' DIR/conversation.jsonl
# Every call's result: its ID, how it ended, and how long it took.
jq -c 'select(.type=="message" and .message.role=="tool") | .message
  | [.tool_call_id,.result.status,.result.reason,.result.exit_code,.result.elapsed_ms]' DIR/conversation.jsonl
# Total tokens and cost, estimated where the provider gave none.
jq -s '[.[] | select(.type=="attempt")] | {prompt: (map(.usage.prompt_tokens // 0) | add),
  completion: (map(.usage.completion_tokens // 0) | add), cost: (map(.usage.cost // .cost_usd_estimate // 0) | add)}' DIR/conversation.jsonl
# Failed requests and turns, with their cause.
jq -c 'select(.error) | [.type,.error,.detail]' DIR/conversation.jsonl
```

## Limits

| Limit | Value |
| --- | --- |
| Prompt, instructions, compaction and resume prompts | 256 KiB |
| Request / response | 512 MiB / 16 MiB |
| Response head / line in a chunked body | 64 KiB, 64 headers / 4 KiB |
| Assistant text | 1 MiB |
| Calls per response | 16 |
| Call arguments / command | 64 KiB / 60 KiB |
| Policy rules per tool / regex key | 256 / 4 KiB, compiled to 256 KiB, nested 32 deep |
| Policy program: time / stderr read / reason | 10 s / 64 KiB / 1 KiB |
| Command output file, and so `input` / `view` file | 16 MiB / 384 MiB (stops the command) |
| MCP message / tool list / server stderr log | 16 MiB / 1024 tools in 64 pages / 1 MiB |
| Session record / history | 16 MiB / 64 MiB, 16384 records |
| UI prompt / sent prompts kept | 256 KiB / 1 MiB |
| Prompt undo: steps / remembered | 128 / 1 MiB |
| Snippet Tab: children scanned / names listed | 256 / 64 |
| Queued prompts | 64 / 256 KiB |

Limits bound work; they are not exact memory or time guarantees.
