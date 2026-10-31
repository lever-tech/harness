# Usage

Current CLI and operational reference. Run `lh --help` for invocation syntax,
`lh --man` for that and the config manual as a man page (`man lh` once
installed), `/help` in either UI for its command grammar, `lh config help` for
every config field and what it accepts, and `lh config show` for the effective
configuration.

## Quick start

```text
lh init                  # writes ~/.config/lh/config.yaml
lh auth login            # optional: log in with a ChatGPT subscription
lh                       # open the terminal UI
```

`lh init` writes the commented default config, which allows every `agent`
call and makes shell and mcp calls ask first; `--force` moves a differing
file to `NAME.old`. Edit its profiles: each names an endpoint, a model, and an
`api_key_command` that prints the key, such as `printenv ANTHROPIC_API_KEY` or
`lh auth token` for a ChatGPT login. A key command that fails names the
profile and the field, never the command itself. A key the provider refuses
with 401 is fetched once more; the same key again fails at once as
`KeyRejected`.

## Develop

```text
nix develop --no-update-lock-file   # add --offline after fetching
mk fetch          # download dependencies once
mk                # the gate: fmt-check, clippy, test, test-client-js, wasm-core, lint
mk ci             # nix flake check: the same, as hermetic builds
mk build          # release build, at target/release/lh
mk test           # every workspace crate's tests, one timed step per target
mk test-client-js # page, renderer, and composer in Node with a fake DOM
mk wasm-core      # check the portable core for wasm32-unknown-unknown
mk lint           # the core's and the page's source guards, after their fixtures
mk wasm-test      # build and test the real WebAssembly module in Node
mk wasm-size      # enforce 1 MiB raw / 350 KiB gzip and name the artifact
mk test-bin       # the binary tests; LH_BIN=PATH tests another build
mk fuzz           # the seeded tests, 20 times over on new seeds
mk run -- ARGS    # run lh
nix build         # the binary, at result/bin/lh
```

Use the [deployment procedure](#deployment) to put the binary on your `PATH`.
A failing seeded test prints the `LH_SEED=N` that replays it.

`mk` needs the devshell: each gate step runs inside a wall window measured by
`scripts/budget`, which uses GNU `date` and `timeout`. A step over its window
fails naming itself. Each worktree builds in its own `target/`.

## Deployment

Tested on **macOS arm64** with offline suites and desktop Chrome and Brave
for direct local-browser entry. Linux and x86 targets are defined but are not
verified by those checks; run the checks on the target before relying on them.
Real authenticated proxy/TLS/phone deployment requires separate
setup and verification; follow [Web client](#web-client), never expose the backend
directly. No installer, service activation or ingress configuration is implied.

Each executable names its runtime after its own bytes, so a newer build
starts its own runtime beside an older one that is still running: the old
runtime keeps its views and exits when the last of them closes, and the new
build never kills, replaces or refuses it. The same holds for `mk run` after a
rebuild. No terminal or persistent `lh serve` entry has to stop first. A
session the older runtime still holds answers `SessionBusy` to the newer build
until its work finishes or is cancelled, so finish that work in its own views
before opening the same session in the new build. A turn it is still running is
not cancellable from the newer build's views, which name that process rather
than claim a cancel they cannot make; cancel it in the old build's own view.

Before upgrading, retain the old executable, and back up session data
privately once its runtime has exited. Do not open backups as live sessions: a
copy becomes a separate execution. If the old executable is missing, restore a
byte-identical copy to reattach. Do not delete runtime sockets or locks: a
live runtime's name must stay bound. Forced termination can leave uncertain
effects or provider billing; inspect session logs before retrying work. A
runtime killed rather than exited leaves its socket name behind, which that
build reclaims when it next starts. `RuntimeIdentity` means the socket named
for this build answers as another executable, never that an older build is
running: each build's socket name and executable hash keep it apart.

Copy the new executable to a new filename in the destination directory, set its
executable permissions, then rename it over `lh`. Do not overwrite or truncate
the installed executable in place: that can terminate a still-running process
on macOS. Keep the destination directory private to trusted users. Session
formats have no conversion shim; keep the old binary and backups when older
logs are still needed. Build from the committed, clean checkout for recorded
source provenance; run `LH_BIN=/absolute/path/to/lh mk test-bin` against the
actual executable before deploying it.

Compaction is lossy. The current prompt has only small-pilot quality evidence,
not broad continuity qualification. Check summaries and logs before relying on
exact prior actions, references or visual details; retaining the prompt is not
a claim of superior quality.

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
  the default config. HTTPS requests to `chatgpt.com` include a `session-id`
  header matching the Responses `prompt_cache_key` for cache affinity. Both
  use the session path's hash, stable across turns and restarts; different
  session paths, including children, get distinct IDs. Within one running
  turn, the first valid `x-codex-turn-state` response header is echoed unchanged
  on later requests, including retries, tool continuations, queued input and
  compaction. It is private in-memory state, never saved or inherited by
  children; a new turn (also after cancellation/restart) starts without it.
  Credential renewal conservatively clears it. Empty, duplicate, non-forwardable or over-4,096-byte values are
  ignored; normal HTTP syntax/head limits still apply. Neither routing header
  is sent to other hosts or plaintext ChatGPT URLs. Cache hits still depend on
  the provider; local dollar estimates are not ChatGPT subscription charges.
  When only a new login helps, `lh auth token` exits 5 and a turn fails as
  `LoginRequired` with `fix: run lh auth login`; another key command's exit 5
  stays `ApiKeyCommandFailed`. `lh auth login` holds the login's lock only to
  save it, so running sessions keep their tokens while you approve, and it
  keeps polling through rate limits, server errors and dropped connections
  until the code expires.

Earlier documentation reports live tests of OpenCode Go on both wires and the
ChatGPT login. The maintainer reports live-tested, daily use of native
Anthropic. These are attributed reports, not retained live-test transcripts.
Claude through OpenRouter has offline fixture coverage only.

## Cache warming

Cache warming defaults to `streaming`, during active turns. Between-turn
warming is opt-in with global `cache_warming: idle`; `off` disables it.
Warming requires a known cache lifetime and usable prices. Only direct native
Anthropic requests have built-in lifetime defaults; other providers need
`prompt_cache` metadata, which neither enables caching nor changes requests.
See [Cache warming in the config manual](src/config.md#cache-warming) for
settings, lifetime selection, and price requirements.

A refresh is a real, separately billed replay of the saved request with a
one-output-token limit and no tools. Its generated output never enters the
conversation or subsequent context. Refresh usage is accounted separately
from inference context and speed, and included once in spending totals.
`/cache` in either UI shows status, scheduling, economics, and recorded refresh
spending. Failed refreshes are not retried.

The active warming horizon is at most 60 minutes and the idle horizon at most
30 minutes; idle warming stops when no views remain attached. A refresh is
scheduled only when estimated savings after its cost are at least $0.05.
These estimates establish neither a cache hit nor realized savings. With
Anthropic's existing one-hour TTL default, the 30-minute idle window can close
before the first refresh is due.

## Terminal UI

```text
lh [--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto]
```

Plain `lh` starts or joins a private local runtime under the state root; no
service is installed and no network listener starts. Opening the same session
in another terminal shares its actual turn, queued input, approvals and
cancellation. Approval answers target the displayed run and question directly;
a stale answer is never retried against another question. If a question has
already closed (answered elsewhere, cancelled, or its child stopped), the
terminal reports it and stays open. Closing or switching a view does not cancel
accepted work. A prompt whose submission lost its answer stays in the input
with `may have been sent; check the transcript before sending again`.
Use Ctrl-C or the cancel binding to stop it explicitly; a turn another
lh process's runtime owns is named instead, since only that process can cancel it. Idle
history edits still require a free session writer and are checked against the
log you saw.

The runtime owns tool/MCP resources, not the terminal that first started it.
A new idle turn uses the submitting view's host variables; queued messages keep
the running turn's environment. The session launcher comes from its settings
record, else from the header it began with. Key helpers must work without a
terminal.
Private same-user IPC is not isolation from host-executed tools.
The state root and its sessions directory must be owned and mode 0700;
existing unsafe modes are refused, never silently repaired. This includes
scripted callers that previously wrote sessions without a shared authority.

The authority admits at most 32 resident session owners and 64 control
connections. Idle unattached owners are evicted; a busy or linked child is
not. These are runtime-wide bounds, independent of a profile's agent limit.
They also bound parallel `lh run` callers. Deferred settings persistence reads
the bounded session log, at most once per authority maintenance pass; a view's
poll may also apply its own session's pending settings. Finishing a turn is not
a settings-save barrier. A change that cannot be saved is dropped with one
`settings not saved: NAME` warning; set it again. A queued follow-up that
cannot start warns `follow-up not started: NAME` and its prompts come back. If a later save changes history after a view's last
read, stale input is refused and returned rather than run against unseen
settings. Local disks are supported; slow/network filesystems and
uninterruptible kernel I/O are not qualified. Such stalls cannot guarantee a
shutdown deadline, stopped provider billing or forced cleanup.
Only working descendants appear on the strip above the input's top rule: one
row each, the agent spinner in the secondary colour, then the child's name,
what it is doing, and how long, as `⠋ reviewer · generating · 12s`. What it is
doing is the parent's own word for the phase, `generating`, `tooling` or
`agenting`. More children than the strip has rows leave `N more agents`. A
click on a row opens that child.
Idle children remain accessible through `/session`. Open one to inspect or
message it; busy input queues for the next pause, and idle input starts work.
While the parent waits for children, the first child to finish ends the wait:
the model reads what that one said and decides whether to act or to wait again
for the rest.
While the parent waits for children,
busy input ends that wait at once; the children keep running. Active parent cancellation still reaches linked
children; later independent work is not silently linked to an old parent.
Recorded descendant usage updates the parent's cost while children run,
without counting completion twice; incomplete prices remain a lower bound.

Queued input and admission receipts are currently memory-only. A runtime crash
can leave input or effects uncertain; lh never automatically resubmits it or
resumes interrupted work. A failed socket response can mean the request was
accepted: inspect the conversation before retrying. A runtime from a different
executable is refused, not killed; close its views and let accepted work finish
or explicitly cancel it before replacing that runtime. See [Deployment](#deployment)
for upgrades and recovery when the old executable is missing.

The UI takes the alternate screen and writes every row of it each frame, so
nothing reaches the terminal's own scrollback and a row the conversation drops
leaves the screen with it. The banner is the transcript's first rows: a
three-row logo of half blocks beside the program and its version, the session's
name and id, and its launcher, when the screen is wide and tall enough, set off
by a blank row above and below and inset two cells at each side; otherwise the
same facts on one row at the left edge after the name's glyphs,
`lh · <name> · <id> · environment <launcher>`. The name is left out when the
session has none. The input is pinned to the screen's last rows, never after
the transcript. The top rule carries the turn's phase three cells in, as
in `───⢄ generating 12s`, and the bottom rule carries the session's name, or
its id when it has none, at its right end. Both rules and the phase are the
accent; the typed prompt between them is not.

One strip sits above the top rule: the question an approval waits on, the
running children, and, while the reader is scrolled back, the badge
`↓ latest message · ctrl+down`, on the secondary colour behind the
foreground's words and only as wide as they are. `pgup` and `pgdn` read
further back and nearer the newest row, as `shift-up`, `shift-down` and the
wheel do; the offset counts back from the newest row, so a turn that keeps
writing moves nothing the reader is looking at. The view keeps 16 MiB of rows
and reads the log back 2 MiB at a time as the reader asks for more, so a
session of any length scrolls to its first prompt. `ctrl+down` returns to the
newest row.

The prompt's rows are capped at half the screen or three, whichever is more,
and a longer prompt counts what is out of sight on the middle of the rules
around it, `↑ N more` above and `↓ N more` below in one column, with the
cursor's row always in sight. `alt+up` and `alt+down` scroll the prompt's own
rows, and a click on a `↑ N more` count puts the cursor at that end. A picker opens under the bottom rule and the
status line under that. `/rewind` and an editor edit repaint the
transcript from the log, and a switch to another session or a new width reads
it again and writes it from the top.

Each call shows as one dimmed line: `$ git status · 1.2s` for the shell,
`$ mcp SERVER TOOL …` and `$ agent NAME …` for the others; only a failure such
as `exit 1` stands out. A call is one logical line, with metadata inline and
no hanging indent, wrapped by the view to the frame's width. One blank line
sets a user message apart from the reply and its calls, and a block of calls
apart from the text around it; a user message fills its rows to the screen's
width, so it reads as a rectangle.

The calls between two rows you can read, and the `Thinking 4s` rows between
them, fold into one row: `▸ 1 call · 1.2s · git status`, or `▸ 3 calls …` with
what they took together and the last thing they ran. A block stays open while
nothing follows it, and a click on a folded row opens it under a `▾`, the rows
it holds coming back, and folds it again. A block that held a failed call
keeps its arrow and count in the accent, so folding never hides a failure.

Reply text reads as Markdown: `**bold**`, `*italic*` and `***both***` take the
styles they name and nest inside each other either way, `` `code` `` the
accent color, a `#` heading takes the accent for its whole row, hashes
included, so the level still reads, and a setext underline makes the row above
it a heading. A fence keeps its opening row, the backticks in the secondary
color and the tag the model wrote, and shows its content in the foreground
color as written. A list's `-`,
`*`, `+`, `N.` or `N)` marker takes the accent and its rows are indented by
the level. A table's rows starting and ending with `|` are laid out in a
closed box drawn with `│`, `─` and `┼`, as wide as the screen allows, its
header bold and every row parted from the next by a rule so a row that wraps
cannot run into the one after it, its delimiter row dropped, and a cell too
wide for its column wraps inside that column, so no text is lost; a table with
more columns than the screen can hold prints as written. `>` quotes and
four-space indented code take their own rows, as do `---`, `***` and `___`
rules, a rule as wide as the screen. A backslash makes the punctuation after
it text and goes itself. A link shows its text, then its URL in the accent,
which a terminal that takes OSC 8 makes clickable and a copy keeps.
Unmatched markers, `snake_case` and images stay as written.

Its output stays in `tool-N.bin` in the session directory. A model request
shows `requested` in the top rule until its first text, reasoning, or
tool-argument output arrives, then `generating` through the rest of the
stream, with the turn's elapsed time. A call the request made names the phase
instead: `tooling` while it runs, and `agenting` while one of the calls waits
on a child, in the accent like the word it replaces. The status line names no
key of its own: the phase in the top rule is what says a turn runs. It is
absent during approval waits,
retry delays, and local cancellation. Hidden provider reasoning without
streamed output leaves it at `requested`. A busy turn recovered from the log
alone shows no model phase until a request event arrives.
Running calls have a Braille spinner (cli-spinners `dots10`) where `$` will
show once they end, and a running `agent` call turns through a second set
(cli-spinners `dots`), so a row that waits on an agent never reads as a call
that runs; a finished call joins the transcript as a secondary row.
Reasoning shows as the time it took, `Thinking 4s`, in the block of calls it
led to; what it said is never shown, and Ctrl-G shows it in the editor.

With queued messages and empty input, Enter interrupts the model response,
cancels running commands and child work, and sends all undelivered messages
in order as soon as cancellation cleanup finishes. This explicit send does
not ask for confirmation; it can discard paid generation and resend context.
It defers automatic compaction for the first request, so an already-full
context may be rejected by the provider. Cancellation cannot undo command effects or guarantee remote work has stopped.
If restarting fails while the runtime is available, undelivered input is
returned; runtime crashes have the memory-only limits above. Empty Enter
without queued messages does nothing.

| Default key | Action |
| --- | --- |
| Enter | Send; while a turn runs, queue for its next pause, or end a wait for children at once. With empty input, interrupt and send all queued messages now |
| Shift-Enter, Alt-Enter, Ctrl-J | New line (Shift-Enter needs the kitty keyboard protocol) |
| Esc | Close a list. Esc twice, soon after: cancel a running turn; again, clear the prompt |
| Ctrl-G | Edit the whole conversation in `$VISUAL` or `$EDITOR`; a chat with no messages opens with its system message |
| Up, Down | Move between lines, then through sent prompts |
| PgUp, PgDn, Shift-Up, Shift-Down, wheel | Read the transcript further back or nearer the newest row |
| Ctrl-Down | Return to the newest row |
| Alt-Up, Alt-Down | Scroll the prompt's own rows, when it holds more than fit |
| Ctrl-Left, Ctrl-Right | Step back or on through the sessions that run or wait |
| `/` | Open the command list at once; each letter filters it |
| Ctrl-P | Close a list, or open every command over what is typed: Enter runs one and leaves the draft, Tab fills it in |
| Tab | Complete a `/` command or `$name` snippet; several open a list |
| Ctrl-W, Ctrl-U, Ctrl-A, Ctrl-E | Delete a word or to the line's start; jump to the line's start or end |
| Ctrl-C | Cancel the turn; else clear the prompt, which Up brings back; else exit |
| Ctrl-D | Exit, on an empty prompt |

A click acts on what its row says: the turn's phase cancels it, a `↑ N more`
or `↓ N more` count puts the cursor at the start or the end of the prompt,
`↓ latest message` returns to the newest row, a list's row is chosen and a
second click takes it, a question's hint answers with that key, the session's
name opens the session list, a call's row opens the file its output went to,
and a folded block's row opens or folds the block. A drag over anything a click does not act on selects the cells it covers,
shown reversed, and letting go copies them as they are drawn to the terminal's
clipboard, through OSC 52: a terminal that does not take that sequence copies
nothing. Inside tmux the text also goes to tmux itself, as its newest buffer,
which the version that can writes to the terminal outside tmux too; a tmux
without that keeps the buffer alone, so paste inside tmux works and paste
elsewhere needs `set-clipboard on`. Shift+drag is the terminal's own
selection, over every row.

The `commands` section of the config gives the `/` commands other names:
`{"s": "session", "delete": "remove"}` makes `/s` and `/delete` work as
`/session` and `/remove`. An alias is 1 to 32 letters, digits, `-` and `_`,
starts with a letter or a digit, and names a command the help lists, never
another alias. The command list and the palette show each alias after the
commands, with the usage of the command it runs, and Tab completes it; the
help keeps one row per command, since an alias names no command of its own.

The `keys` section of the config binds each key to actions, tried in order:
the first whose condition holds runs, and a key none applies to types as
usual. A key listed there replaces its built-in actions; `[]` leaves it
unbound. `twice:NAME` acts only when the key is pressed a second time within a
second, the first press having done nothing. Typing, editing and navigation
disarm it. Editing keys, including Shift-Enter, may be rebound; confirmations
and approvals keep their fixed keys, including single-Esc approval
cancellation.

| Command | Action |
| --- | --- |
| `/new [TEXT]` | Start a new session, named TEXT |
| `/name [TEXT]` | Name this session, or clear the name |
| `/profile [TEXT]` | Switch profile and apply the config, or pick one |
| `/effort [VALUE]` | Set reasoning effort, or pick one |
| `/environment` | Edit the launcher in effect for this session, one word per line; `/profile` replaces it |
| `/session [TEXT]` | Open a session by id, name, or profile, or pick one; the list puts the sessions that run, or finished unseen, first, marked `⢄` and `✓` |
| `/rewind [N]` | Drop the last N prompts and their replies, or pick N |
| `/remove` | Hide this session, and its child sessions, then start a new one; their files stay |
| `/compact [TEXT]` | Summarize and drop the work so far |
| `/help`, `/q` | Help, quit |

In a list, typing filters it, Up and Down move, Enter picks, Tab fills the
choice into the prompt, and Esc closes it. Text that matches one choice acts
at once. In the palette Enter runs the command it names and leaves the draft
as it was before the palette opened, and Tab fills it in instead, for a draft the user is still writing. A profile switch that re-reads the conversation shows its cost and
waits for **y**.

In the editor each message is a `::: kind` block; change, delete, or add
blocks.

An approval shows the exact command, the model's one-sentence description
when `"command_descriptions": true`, and the rule that asked, wrapped to the
terminal with its own lines kept. An approval, and the end of a turn, ring the
bell and post a desktop notification naming the session; approvals queued
behind the one shown do not ring again (`"notify": false` turns both off).
**y** runs the call once, **n** declines it, Esc cancels the turn, and **v**
shows the whole call in `$PAGER`; a call taller than its strip ends with a row
that counts the rows it hides. Other keys work as they would with no question
waiting. Nothing is remembered. The shared execution owner can hold at most 65 pending approvals
runtime-wide, including descendants; further approval requests fail with
`ApprovalLimit`, never imply permission.

## Web client

```text
lh serve [--config FILE] [--session ID|DIR] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto] [--bind ADDR] [--port N] [--socket PATH --origin URL]
```

`lh serve` is an explicitly persistent browser entry to the same private local
runtime that ordinary terminals start or join automatically. Terminal and browser
views share the actual running turn, approvals, queued input and cancellation;
opening another view does not start a second inference. The listener keeps entry
available after old views and work end. It does not install a service or restart
interrupted jobs. Without this persistent entry, a phone cannot start fresh work
after the local runtime has exited.

Local-browser mode accepts only `--bind 127.0.0.1` (the default) or `::1`,
port 8790. Either choice acquires both standard loopback families exclusively
before creating its origin or credential; only an unavailable IPv6 loopback
address permits IPv4-only operation. Port 80 is refused because browsers omit
its explicit port. A busy port is refused; choose another with `--port`.

Startup prints only the path of a private HTML file under the state root.
Open that file in **desktop Google Chrome or Brave**, then click its link.
Other browsers, including Safari and iOS browsers, are unsupported and receive
no actionable link. The link uses a fresh unpredictable
`lh-<random>.localhost:PORT` origin on every start, separate from its bearer
capability. Supported browsers resolve this name locally; never copy it into
a browser or proxy with different resolution behavior. The fresh origin
separates earlier service workers and stored browser state. The application
CSP prohibits workers. Host and supplied Origin must match exactly, including
the port, even for static shells; IP aliases and port-remapping tunnels are
not supported. Cookies are ignored; oversized attacker cookies can still deny
service, not grant control.

The link fragment supplies a fresh per-start capability, stored in this tab's
origin/port-scoped `sessionStorage` and removed from the visible URL before
requests. Protected requests carry it only in an Authorization header, never
a query or cookie. A new tab needs the link again; a restored old tab holds a
dead origin/capability after restart. This is not an account/password system.
The link is mode 0600 inside an owned 0700 directory and removed on normal exit;
a stale link after a crash contains a dead capability. Do not copy it or share
that browser tab. No hostname, URL or credential is printed at startup.

Other local OS users can connect but cannot control sessions without the
capability; bounded connection slots can still be denied service. Same-user
host programs and root remain trusted. Do not use this local TCP port as a
phone proxy backend; use the private Unix mode below. Public static shells
reveal no session inventory or content.

For phone access, use `--socket PATH --origin https://HOST[:PORT]` instead of
`--bind`/`--port`. The backend socket is private to your OS user, in an owned
0700 directory, with mode 0600. The proxy must run on the same host and as a
user permitted to access that socket. It must authenticate **every** request
before forwarding, provide TLS, preserve the public Host and Origin, and not
buffer SSE. The backend checks the configured public origin itself. Never add
a public forwarder around that proxy. There is no built-in login or TLS and
no service is installed. Actual proxy/device deployment needs separate setup
and verification; offline checks do not qualify your ingress configuration. Shared sessions support ordinary host
execution: same-user host commands are trusted with the user's access, not
isolated from credentials or local control. Isolation is optional, and existing
policy still decides calls.

The HTTP head is limited to 8 KiB and 32 headers, and the body to 260 KiB.
Requests may have one decimal `Content-Length`; duplicate lengths and any
`Transfer-Encoding` are rejected with 400, as are malformed or truncated
requests. Heads over 8 KiB or 32 headers, and bodies over 260 KiB, receive
413. Methods over 16 bytes or targets over 2048 bytes receive 400. Socket
reads and writes have 30-second per-operation timeouts, not an overall
connection deadline. A slow peer or an event-stream reader can retain one
of the 16 connection slots; these limits are not a safe public-ingress boundary.

The page is a WebAssembly client at `/s/ID/` and `/s/ID/app.html`. It loads
one copy of `/lh.wasm` from the origin root, folds `/view` events in the
portable `lh-front`, and renders the transcript as a **document**, not a grid:
paragraphs, headings, lists, fences, tables, calls, notes and queued prompts
are real elements the browser lays out, so they reflow, copy, link and read
on a phone. Every word comes from the core.

The core polls twice per frame. Poll kind 3 carries the transcript window:
`{schema, gen, window_first, live_gen, rows, live}`. `rows` are logical rows
(`paragraph`, `heading`, `list`, `quote`, `rule`, `fence_open/body/close`,
`table`, `call`, `output`, `note`, `queued`, `user`) with their runs, their
link ranges (byte offsets into the row's text, covering a link's label) and
their spacing. A row keeps the `(url)` after a label; the page turns the label
into an anchor and keeps the URL in sight after it, as the terminal does, so a
label never hides where it goes. The first
poll, and any poll after `gen` changes, carries the whole window; later polls
carry only the rows that follow the last id the page holds, and `window_first`
rides on every poll so a trim reaches the page. `live` is the streaming block:
the unfinished reply row, the running calls and the queued prompts. It has no
ids, is replaced wholesale, and is re-sent only when `live_gen` changes. Poll
kind 2 carries the state: the session's facts and colours, the turn, the status
tokens with their ranks, the prompt and its limit, the queued count, the
approval with the core's own display lines, and the picker with its matches.

The composer is a visible textarea and the editing authority: one `TextEdit`
per change, one `setRangeText` for a change the core makes, and composition
that never reaches the core. Enter sends (and queues while a turn runs),
Shift-Enter and Ctrl-J keep a newline, Ctrl-P and Ctrl-K open the palette over
the draft, Esc closes the picker and returns to the newest row, and Ctrl-C
cancels the turn (twice within a second clears the draft); a click on the
turn's phase in the status line cancels it too, as in the terminal. The
approval card is pinned above the composer with **allow**, **skip this call**,
and **cancel turn**: the third is cancellation, never an answer. A new question
takes the focus on its heading, never on a button, and each answer names the
question it was drawn for: the core refuses one whose question no longer waits,
so a held Enter never answers the next call. A page shows no picker of
its own for sessions, profiles or rewinds; those lists are the terminal's, and
`/session ID` and `/new` stay server commands.

Page colours come from the config's RGB values and the session's accent, the
one the session's id picks in every view;
palette-index and default colours fall back to the page's own tokens, because
an index belongs to the terminal that draws it. `NO_COLOR` leaves the page its
own tokens.

The first poll and the state packet are served from the same core the terminal
folds: one reducer, one window, no second document model. The startup link goes
through `/`, a capability hop that sends this tab to its session page; the
fragment never enters the session page's visible URL.

Routes below are relative to `/s/ID/`. `/view` is an SSE stream of
`AuthorityEvent` (`x-lh-wire: lh-wire-1`): a bounded snapshot, then redacted
records and live lines. Frame instructions, trace records, provider state, and
reasoning text never cross it. A stale cursor resets from a bounded snapshot
instead of guessing.
`POST prompt` carries `text`; inference, `/compact` and `/rewind` also require
`target: {incarnation, run, seen}` from the browser's observed control state.
An explicit `run: null` means idle; `seen` is the observed log byte boundary,
including `0` for a fresh session. Missing state is not permission to select
current work. `POST answer` requires `incarnation`, `run`, `id` and `choice`;
`POST cancel` requires `incarnation` and `run`. Targets refer to one exact
runtime, turn and history revision. Stale or missing targets never act on a
successor or silently retry against newer history.
The first valid approval answer wins and every view sees its resolution. A
pending approval has no automatic permission or browser deadline; reconnecting
views can answer it. Policy denial cannot be overridden by these actions.

Input sent while busy joins the shared queue at safe delivery boundaries, with
an admission receipt. Full undelivered text is recoverable (in terminal Up history
if its combined display exceeds the input limit), not silently put into
model history. Background polling does not acknowledge recovery: the terminal
first retains complete text, and the browser entry waits for a successful SSE
write. A successful write is not proof someone read it. Returned input is
merged into the page's prompt and announced with one transcript note; the page
keeps no prompt text in `sessionStorage`, so a reload keeps only what the core
holds. Restoring a prompt never submits it.
Transport failure can leave admission uncertain; clients do not
retry it automatically. Every command carries a 16-byte key the client
generates, and the runtime keeps the last 128 receipts, so a command resent
under the same key reads the reply it was owed instead of running twice.
Event-stream cursors are opaque and generation-qualified.
A replay gap or server restart resets the view from a bounded log snapshot and
current approvals. A call's output is at `/artifact/tool-N.bin`.

## Embedding the core

`lh-front` (on `lh-core`) is a plain Rust library. `lh-wasm` is a small C ABI over one `View` per
instance: `lh_new`, `lh_dispatch`, `lh_poll`, `lh_alloc`, `lh_dealloc`,
`lh_dispose`, and `lh_abi_version`. Messages and commands are JSON; poll kind 0
returns the packed `LHS1` frame, kind 1 the commands from the last dispatch,
kind 2 the state packet, and kind 3 the document the page paints. A host
supplies the clock in `tick`, the stream
as `authority` messages, and performs commands such as submit, answer, cancel,
wait, notify, and copy. No credentials, filesystem, or network access belongs
in the module. The ABI version and frame schema are checked, not guessed.

Closing a browser, leaving the terminal, switching sessions or stopping the HTTP
listener detaches that view; it does not cancel accepted work. Work continues to
a final answer, user-input boundary, failure or explicit cancellation. The private
runtime exits when no views, accepted work or persistent entry remain. Process
crash or forced exit cannot guarantee cleanup, rollback or stopped provider
billing; restart never automatically repeats uncertain effects.

Each page selects its own session; opening `/s/ID/` or using `/new` and
`/session ID` never retargets another page or terminal. Session-specific routes
use the `/s/ID/` prefix. The entry caches a bounded number of adapters, not every
historical session. Reopening an evicted adapter resets its replay cursor; it
does not restart accepted work. Unknown IDs create nothing.

`/profile` and `/q` are refused; choose a profile by restarting
`lh serve --profile NAME`. `/remove` is refused too: a page is bound to its
session's id, and hiding it under the other pages of a shared session is not
one viewer's call. Hide a session from the terminal UI. `/effort VALUE`
requires an explicit value.
`/session ID` requires an ID, not a terminal name/path picker, and only opens
sessions with the current profile. Bare `/rewind` drops one
prompt instead of opening the terminal picker/editor. Profile changes made in
another local view are followed. To apply config edits to an existing session,
restart with `--session ID --profile NAME`.

## Scripted use

```text
lh run --session ./s1 --prompt "Show the working directory." --json
lh run --session ./s1 --prompt-file - < task.txt
lh policy check shell "git status"
```

`lh run` admits one idle-only, noninteractive turn through the same private
authority. A busy session is refused without queuing or renaming it. Another
terminal or phone view can watch or cancel that exact running turn. Calls that
need approval stop the scripted root or child with exit 4; attaching a view does
not silently grant permission. A `--session` path is created if missing.
A discoverable state root is required; there is no standalone-writer fallback.

stdout gets the final reply; `--json` streams this turn's emitted durable
records and transient events in order. `requested` starts each model attempt;
`generating` marks its first streamed text, reasoning, or tool arguments, and
`attempt` ends it before any retry delay. The session header and initial frame
are stored without being emitted, as before. Replay overflow warns that
transient events were dropped, without losing durable records or replaying
effects. A known completion ends with `done`; transport loss or detached output
can leave status unknown and must not fabricate task completion. Inspect the
session before retrying an uncertain admission. A mismatched old runtime is
refused until its views/work end; it is not killed automatically.

SIGINT and SIGTERM request cancellation of the accepted run. Terminal hangup,
SIGKILL, or closed stdout only detach this caller; accepted work can continue.
Input accepted from another view may join this turn, but later follow-up runs
do not extend this caller's completion boundary. Queued input and follow-up runs
keep the scripted run's noninteractive approval boundary; resend from an idle
terminal to start interactive work. A definite scripted preflight failure
acknowledges only this caller's own returned prompt after reporting the error,
so it cannot leave an idle authority or surprise another view with that draft.
Uncertain admission, HUP or failed output do not discard recoverable input. Offline evaluation/library
hosts alone use the same registry in-process without a control socket.

| Exit | Meaning |
| --- | --- |
| 0 | Done, rules allow, or a control operation returned its JSON result |
| 1 | Failure |
| 2 | Invalid invocation |
| 3 | The rules deny |
| 4 | Approval required |
| 5 | `lh auth token`: log in again with `lh auth login` |
| 130 | Caller interrupted; a hangup may leave shared work running |

### Control an existing live session

```sh
lh status --session ./s1
target=$(lh status --session ./s1 | jq -er '.target') || exit 1
lh send --target "$target" --prompt-file - < failure.txt
# Cancel only that observed run; if it has ended, this refuses.
lh cancel --target "$target"
```

`status`, `send` and `cancel` print one JSON line on success, with
`"version":1`. All accept `--config FILE`. Errors use the usual stderr and
nonzero exit status; stdout is not a failure or completion stream.

- **status --session ID|DIR** requires an existing session with a recorded
  header. It returns `{"version":1,"type":"status","busy":7,"seen":123,
  "queued":0,"questions":0,"target":"lh1.…"}`. `busy` is the current run
  number or null, `seen` the runtime's observed log cutoff or null, and
  `queued`/`questions` are counts, not input or approval delivery. The opaque
  `target` is null when idle. Status never claims or acknowledges recoverable
  input for another view. It attaches to the same private runtime and may
  start one if needed; it is not a side-effect-free filesystem inspection.
- **send --target TOKEN (--prompt TEXT | --prompt-file FILE)** accepts the
  same bounded text and `--prompt-file -` stdin as `run`. It queues ordinary
  input to exactly the observed busy run and returns
  `{"version":1,"type":"accepted","receipt":{"client":"…","id":1,
  "run":7,"queued":true}}`. This is **memory-only admission**, not delivery,
  model execution, synchronized storage or task completion. The sender exits
  without cancelling accepted work. Input follows normal safe delivery and
  follow-up boundaries and keeps the running turn's environment and approval
  mode. Receipt identity is `(client,id)`; its run is the admission run, not a
  target for controlling a later follow-up.
- **cancel --target TOKEN** returns
  `{"version":1,"type":"cancel","run":7,"requested":true}` only when
  cancellation was requested for that exact run (including its linked work).
  It does not wait for cleanup, roll back effects or guarantee stopped billing.

Pass targets unchanged, not edited or constructed: they bind the canonical
session path, authority incarnation, busy run and observed cutoff. They are
local observations, **not credentials**; keep session paths private. Sending
or cancelling a stale run/authority refuses (`RuntimeChanged` or
`RuntimeIncarnation`), never redirects to a successor or starts idle work.
Malformed targets refuse with `InvalidTarget`. A run's normal log progress
does not invalidate its busy target. Use `lh run` to start idle scripted work,
and the terminal/browser to receive recovered text or answer approvals.

These controls use the same executable/build and state root as the live
session, and need its saved profile to remain available in the config. They
never request a name, profile, model, effort or launcher change and never
create a session for an unknown ID/path. An idle snapshot is **not proof of
successful or durable completion**; inspect the session log for recorded
outcomes. No streaming/watch, result replay, approval API or crash recovery is
provided. A lost response/output can leave admission or cancellation uncertain:
inspect the conversation before retrying; these commands never resubmit on
transport failure. Reusing a target is not idempotent: each send is a new
message. Polling status is not an exactly-once receipt lookup. Interrupting a
control command does not request cancellation of shared work; use `cancel`.

## Sub-agents

A profile that lists `agents`, the profiles it may start, gets an `agent`
tool. A child is a session in `SESSION/agents/NAME` with its own profile's
model and policy. A new child inherits its parent's launcher, not its
profile's environment. An existing child keeps its own recorded launcher. The
policy's `agent` rules decide each message by the child's profile name. Only
working descendants appear on the strip above
the input's top rule; `/session PARENT/NAME` opens any child, including idle
ones, through its existing
authority, without another engine. Busy input queues at safe boundaries; idle
input starts normal work. A message sent while the parent waits for children
ends the wait at once: the wait
reports the children as they stand, the message goes in, and the children
keep running.
During active delegation, parent cancellation still stops linked child work,
including queued follow-up turns. Direct work started when the child is idle
is independent. Approvals are single-use in the child and linked parent views.
Costs include actual descendant attempts as they land, once each, not again
on completion. A child reads its profile/config afresh when the parent sends;
a failed config reload in the parent's view does not hide a bad child config.
Mark child-only profiles `"hidden": true`. Treat a child's answer as data: it can
carry instructions from what it read.

## MCP

lh is an MCP client for tools over stdio, with servers on this machine. Name
each in `mcp_servers` (`command`, and the variable names it gets in `env`),
and list in a profile's `mcp` what it may use: `SERVER` or `SERVER get_*`. The
policy's `mcp` rules decide each call on the text `SERVER TOOL`. `lh mcp
tools` shows what each profile does with each tool. For a hosted server, run a
local stdio bridge.

## Configuration

YAML, where `#` starts a comment. Each field comes from the profile, else
the file, else the built-in default. `lh config help` is the manual: every
field, what it accepts, the layer that may set it, and the blocks a field
takes. `lh config default` prints the [built-in file](src/config.yaml)
without writing it, and `lh config show` prints what applies and where each
value comes from, naming the file that set it. `--profile` picks a profile,
else `default`, else the only one not hidden.

A setting shared by several profiles is written once: `&name` marks a block,
`*name` reuses it whole, and `<<: *name` adds fields to a copy of it. Files
share settings too: `include: [shared.yaml]` applies each listed file beneath
the one that names it, later files over earlier ones, every path relative to
the file it is written in. Only the file named on the command line includes,
one level: an included file that includes is refused, so no file can reach
itself. A setting an included file makes can be overridden, never removed.

The configuration is the format lh reads as YAML; a malformed one is refused
at its line. A policy rule's key is an implicit key, which YAML reads only up
to 1024 characters; a longer regex is written in the explicit form, `? key`
then `: allow` on the next line.

What follows is how the fields behave together. Each one's accepted values
and layer are in the manual.

`accent` takes one color or a list of them. With a list, each session picks
one color by its session id and keeps it, in every view and every rerun, so
two sessions side by side read as two. The built-in list is the bright
entries of your theme, 9 to 14.

The session name uses `accent` as its badge background, with text in the UI
background color (including the terminal default). A `default` accent leaves
the name plain. Your prompts use a `secondary` background that fills each of
their rows to the screen's width, blank rows inside the message included; a
`default` secondary leaves them on the background.

A session keeps its model, rules, and tools until `/profile` (or `lh
run --profile`) applies a changed config; each turn warns until then. Policy
rules and limits apply at once. Its recorded launcher does not change with the
config, even when the frame is explicitly applied: `/environment` and
`/profile` change it, and nothing else.
`config show` describes configuration, not an existing session's saved launcher.

### The launcher

`environment` is a program and its arguments. lh appends the command as the
last argument and starts it in the directory of the `lh` process that
submitted the turn, so a command runs where that `lh` was started unless the
launcher puts it elsewhere; an MCP server starts there too, and one started
elsewhere is started again. A prompt queued into a running turn runs where
that turn runs. lh saves no directory: a place belongs to the launcher, not
to the session.

A directory is then one word in the launcher, and a place is a profile:

```yaml
srv:
  endpoint: https://api.example.com/v1/chat/completions
  model: plan
  environment: [env, -C, /srv/project, bash, -c]
```

`env -C DIR` (GNU coreutils 8.28 or later) changes the directory and execs, so
nothing is left running. Where `env -C` is missing, `sh -c 'cd DIR && exec
"$@"' sh bash -c` does the same with one shell. A wrapper program named by a
profile's `environment` covers a target whose "directory" is not a path at
all, such as a Postgres console. A one-off needs none of it: the model's own
`cd DIR && …` runs through the launcher like any other command.

`environment` is a profile field. A file-level one is refused, `InvalidConfig`
on field `environment`, and the error names the file that holds it: an older
config that sets one stops loading, in `lh run` and in `lh policy check` alike,
until the key moves into each profile. `lh init --force` writes the new
template and keeps the old file as `config.yaml.old`. An include's key is
refused too, though the error names only the root file.

`/environment` edits the launcher in effect for this session, not the
profile's, in `$EDITOR`: one word per line, the program first, then each
argument, empty lines dropped. A word may hold spaces and quotes, which is why
the editor, not a prompt line, is its grammar. Text that reads back unchanged,
or does not read back, changes nothing and says why. The new launcher is
recorded in the session's settings record, so a config edit never moves a live
session; `/profile` is the user's other way, and it replaces an `/environment`
edit with the profile's launcher. Before the first turn there is no record to
append to, and the launcher the first turn's header saves is the edited one.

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
  call that asks stops with exit 4, and stderr carries its policy record,
  whose `why` names the rule as `lh policy check` does. A call row that
  asked or was denied shows the same.
- An action is `allow`, `ask`, `deny`, or a program that decides (exit 0
  allows, 2 denies, anything else asks). `"shell": "allow"` allows every
  call.
- A profile's `policy` replaces the file's whole, and the file's replaces
  the default's, which allows every `agent` call.
- `--auto` on `lh`, `lh run`, or `lh serve` allows every shell, mcp, and
  agent call: no rule decides, no program rule runs, and no approval is
  asked. The policy record names no rule, and the terminal's status line says
  `auto`. It belongs to the process, so it covers the turns that process
  starts and the children they start, and a config read again or a profile
  switch keeps it. No config field sets it, and the browser has no command
  for it: start `lh serve --auto` to allow its pages' calls. `lh policy check`
  still reports the configured policy.
- `( [^;&|<>$`()\n]*)?` after a command allows arguments but no second
  command, redirect, or substitution. `.*` does not: `git status.*` allows
  `git status; rm -rf ~`.

**Rules are not a sandbox.** They see only the text: allowing `find` allows
`find -exec`, `rg` allows `rg --pre=PROG`, and `git log` allows `git log
--output=FILE`. The session's saved `environment` selects the shell-command
launcher, such as `ssh` or a sandbox wrapper. Only a setup that actually confines
filesystem access, credentials and control endpoints is an isolation boundary;
a wrapper's name proves nothing. MCP servers, key commands, policy programs
and snippets run on this machine, outside `environment`. Use unattended
`"shell": "allow"` only with an independently verified, suitable boundary.

## Privacy and safety

- Keys come only from `api_key_command`, which runs on this machine in the
  config's directory, never through `environment`. A key is never written to the config, sessions, or
  logs. Commands never see `*_API_KEY` variables or a key lh fetched. An MCP
  server gets the same variables plus the ones its `env` names, but never a
  key fetched in the same task environment. Parent and delegated children share
  that remembered-key set; unrelated tasks do not retain each other's keys.
  Frontend snippets run locally and do not receive the runtime's in-memory
  fetched-key set. Name-based credential stripping still applies there.
- The ChatGPT login is kept unencrypted, by default in
  `$XDG_STATE_HOME/lh/chatgpt`; keep it outside projects.
- Switching providers sends the replayable conversation, including tool output
  and reasoning that the target wire accepts, to the selected provider. A preview
  reports omitted reasoning or why the target cannot send; it does not convert
  incompatible opaque state. `lh run` validates explicit profile/model/effort
  changes before recording them. `/compact` sends a summary instead of the
  earlier history; to keep previous results away from a new provider, start a
  new session with `/new`.
- An MCP server's stderr and any command's output can reach the model.
- At executable startup, inherited descriptors numbered 3 and above are marked
  close-on-exec, so tools, MCP servers, key/policy helpers, snippets and editors
  do not inherit them. Standard input/output/error remain explicit. Inherited
  jobserver, agent and socket-activation descriptors no longer reach children;
  path-based sockets such as `SSH_AUTH_SOCK` are unaffected.
  Linux uses `close_range` or `/proc/self/fd`; macOS uses `/dev/fd`. If the pass
  cannot complete, startup fails before commands run. Internal library callers
  must run `lh::executor::protect_inherited_fds` before starting threads. Later
  native descriptor creation, Mach ports and closed standard streams are not
  covered.
  This is descriptor hygiene, not a sandbox.
- Shared sessions support ordinary host execution; an isolated environment
  is optional. Clearing child variables is not process or filesystem isolation.
  Host-executed commands are trusted with your user's access: they can read
  your files, alter config and reach local control endpoints, including approval
  channels. Policy controls normal tool use, not malicious code already running
  as you. Private sockets separate OS users, not same-user commands. Use an
  independently confined environment when you need that stronger boundary;
  sharing a session does not provide one. Network authentication and TLS remain
  separate requirements when exposing control to untrusted networks.

## Sessions

A session is a private directory, by default under
`$XDG_STATE_HOME/lh/sessions/`, with an append-only log, `conversation.jsonl`,
the calls' output files, and `live-INCARNATION-RUN.jsonl` for a turn that
reports while it runs: its streamed text and its phase, which the log does not
hold yet. The log is the record, and every view reads the same two files.
Each line is a JSON record, so `jq` reads it:

```sh
jq -c 'select(.type=="attempt") | [.http_status, .usage.completion_tokens, .error]' DIR/conversation.jsonl
```

On exit the UI prints the command that resumes the session; `/session` and `lh
--session ID` open one. Several windows may open one session: each shows what
the others write, and share one live turn, queue, approvals and cancellation.
Each window selects its own session. Selection and disconnect never cancel work;
only an explicit cancellation does. Nothing a turn wrote is deleted
automatically, except its live file: opening the session removes the files of
turns that never closed and all but the newest four that did.

The first record saves `environment` as a program/argument array: the
launcher the session began with. Programs containing `/` are saved as
normalized absolute host paths. Bare program names are looked up on the
host's `PATH` at each spawn: the argv is saved, not the binary or its contents.
No record saves a directory: each command runs in the directory of the `lh`
process that submitted its turn.

`/environment` changes the launcher for one session and appends a settings
record; the next turn runs through it and a running turn keeps the one it
froze. The header keeps the launcher the session began with. To edit that
first record instead, first finish or explicitly cancel all work and close
every lh instance using the session, then edit it in its source
`conversation.jsonl` and reopen it. Each turn reads and freezes the values
under its writer lock; it does not hot-reload them during work or approval.
The lock is advisory: editing an open log can corrupt it or lose appended
records, and open views cannot reliably detect same-length edits. Model-run
commands are not prevented from rewriting these fields; persistence is not
isolation. Protect the session source with your execution boundary.

The current format is **12**, with a required saved launcher and no directory.
Version 11 and other formats are refused without modification, including torn
tails; there is no automatic conversion or fallback, and the picker counts an
unreadable session as unavailable rather than listing it. Start a new session
rather than changing only an old log's version number.

## Local tracing

Set `"tracing": true` in the file or a profile for additional local metadata:
build provenance, effective rates/limits, child dispatch origin and completion
wall time. It is **off by default**; omitted, `null` (unset), or `false` uses
normal config precedence. Each child resolves its own setting. Changes apply
on the next turn; turning it off never deletes earlier data.

No provider requests, prompts or caches change. Nothing is uploaded. Ordinary
conversation/usage/tool logs continue with tracing off. Trace records stay
hidden in both UIs and appear in `lh run --json`. Tracing does not itself
change the format; the current writer and auditor require session version 13.
Older logs are not converted, and older binaries cannot read version 13. See the
[runbook](examples/session_audit/README.md#tracing-records) for metadata,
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
recorded tracing provenance. Counts do not establish that work was wasteful or
that quality was preserved. Reports omit transcript text, commands, outputs,
provider state, and model/profile labels; the manifest contains private source
paths. Nothing is uploaded, executed, repaired, or repriced.

For historical work, pin **every** participating log with `--lines ID=N`; a
parent's cutoff never clips its children. Reports revalidate the frozen
complete-line prefixes and pinned recipe/options; changed prefixes fail, while
later append-only work stays excluded. Discovery is not an atomic snapshot,
and an unterminated turn is not assumed to be running or crashed.

Use new output directories outside session trees. Source paths must have no
symlink components (on macOS use `/private/tmp`, not `/tmp`), and logs must
retain their private permissions. Keep the manifest and matching auditor
sources/binary to reproduce an audit. See the
[runbook](examples/session_audit/README.md) and `mk audit -- --help` for
limits, accounting rules, and copying a dataset.

## Compaction quality check

`mk test-compaction-eval` tests the scorer and full runner offline, using
isolated subprocesses and loopback peers for success, tool proposals, failed
responses and accounting failures. A separate opt-in smoke check can send a
fixed synthetic history to the `luna` profile:

```text
mk eval-compaction -- --live --config /absolute/config.yaml --output /absolute/new-eval-dir
```

This is **live, paid inference**, never part of ordinary tests or CI. The
runner accepts only `gpt-6-luna` on `openai_responses` at explicit medium
effort and the built-in compaction prompt. It runs at most three inference attempts:
raw continuation, compaction, then compacted continuation, stopping early on
failures. Each request asks for at most 8192 output tokens, including
reasoning; a successful response reporting more stops the run. This is not
a server-side guarantee or an enforced dollar cap. Tools are declared but never executed,
inference retries and 401-triggered reauthentication are refused, and no owner
history is sent. The original config's key helper runs locally before each
phase (up to three times); that helper may perform its own network/account
operations, including credential refresh. Those are not inference attempts.
The config is not copied. Model and effort are checked in the client request,
not independently attested by the server. Failed/incomplete responses may
have unreported token usage and cost; unknown is never treated as free. An
incomplete response has its own inconclusive status; its cause is not assumed
to be the output limit. Unobserved replies have null scores, not failed
facts or zero tool proposals. Completed-phase accounting is saved before
snapshots and replay checks; persistent storage failure can still prevent a
terminal report.

The new private output directory contains synthetic logs and a JSON report
with seed/prompt/scoring/request hashes, fact/continuation checks, recorded
usage and cost where available. A failing raw control is inconclusive, not a
compaction failure. One seed/model sample cannot establish general quality,
latency or savings; a pass means only no gross loss was observed on that
sample. Prompt-rule changes still require a new applicable seeded evaluation.

Add `--case media` for a separate fixed PNG-view case; the loaded profile must
already declare PNG support. Raw and summary requests carry the same stored
image, while resumed continuation must use only the textual summary. A correct
resumed answer without its visual fact in the summary is `unsupported_pass`
(possible guessing), not a smoke pass. The report records the image hash and
predeclared separate rubric. Completed-command retention is diagnostic in this
case, unlike the unchanged default legacy rubric: this difference was chosen
after the legacy pilot omitted a required command, and does not relabel that
failure. This deliberately easy swatch does not establish general media or
compaction quality. Neither case changes production prompt rules.

## Compaction

Compaction checks the last response's prompt plus completion tokens against
`compact_threshold` (by default four fifths of what `context_tokens` leaves
beside `max_tokens`). The check runs after a tool batch and before the next
user prompt, not on a timer; reaching the threshold there with new work to
compact triggers compaction. lh asks for one summary response without
executing tools. Only a usable summary replaces the earlier history; the log
keeps the original records. Failed, empty or tool-calling summaries restore
the original conversation when the log remains writable; a failed log write
aborts the turn and reports its error. An automatic compaction that failed is
not tried again in that turn; the next turn or `/compact` tries again. A compaction prompt written before the
failure can remain active. A later user prompt continues from that history;
no tool calls are rerun automatically. The status line shows the last
response's tokens against that threshold. `/compact [TEXT]` summarizes and
stops unless more work is queued; TEXT replaces the compaction prompt.
Automatic compaction continues the ongoing task.
`compact` and `resume` replace the built-in prompts.
