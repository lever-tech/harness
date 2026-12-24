# Configuring lh

lh reads one YAML file: `$XDG_CONFIG_HOME/lh/config.yaml`, by default
`~/.config/lh/config.yaml`, or the file `--config FILE` names. With no file
yet, `lh` in a terminal asks what to run on and writes the starter with that
provider as its default. It never changes a file that is there: the file is
yours, to keep with your other dotfiles. `lh config default` prints the same
starter, to begin without being asked:

```text
mkdir -p ${XDG_CONFIG_HOME:-$HOME/.config}/lh
lh config default > ${XDG_CONFIG_HOME:-$HOME/.config}/lh/config.yaml
```

`#` starts a comment.

The file is read when a command needs it. A malformed one is refused at the
line that broke it, and a field the tables below do not list is an error, not
a typo that passes silently.

```text
lh config help      # this manual
lh config path      # the effective source path
lh config edit      # open it in $VISUAL or $EDITOR, even if it has an error
lh config default   # the built-in file, comments and all
lh config show      # effective fields and their file:line origins
lh config check     # every profile and the agents it reaches, running nothing;
                    # it also names the keys it can see are missing
```

A file is a closed unit. Entries have names from that file's root, and fields
that take records accept either a name or an inline record. An unknown field
is refused at its key's line; required fields are refused at the record's line.
lh inherits and merges nothing: a record is complete as written.
Omitted fields use constants, not the starter.

A root key is one lh reads (the tables below), a file an include brings
in, or a namespace of entries, which a name in this file reaches or does
not: `servers: {slack: ...}` is read because a profile says
`mcp: [servers/slack]`, and a map nothing names is where an anchor's fields
wait to be taken with `<<`. A key that is neither, or that holds a value
where entries belong, is refused at its line with the key it was probably
meant to be: a `profile:` for `profiles:` would otherwise quietly hide every
entry under it.

```yaml
providers:
  local: {endpoint: http://127.0.0.1:8080/v1/chat/completions}
models:
  small: {provider: providers/local, id: local}
profiles:
  home: {model: models/small}
```

Choose `--profile NAME`, else the root `default`, else the only listed profile.
An explicit profile can also name an entry outside `profiles`. Listed names omit
`profiles` components: `crew/profiles/lead` is `crew/lead`.

A profile is a role; a model is what it runs on, and the two are written apart.
A profile that names no `model` runs on the one `default` names, so one file
holds the roles and the models they take:

```yaml
default: {profile: builder, model: models/strong}
models:
  strong: {id: gpt-6.1, provider: providers/openai, efforts: [low, high], default_effort: high}
  cheap: {id: gpt-6.1-mini, provider: providers/openai, efforts: [low, high], default_effort: low}
profiles:
  builder: {effort: [high, low]}
```

`effort` on a profile is a preference, in order: the session takes the first
effort the model offers, so a role is valid against every model. A profile that
prefers none takes the model's `default_effort`, and a model that names none
leaves the effort to the wire. How full a window may be before compaction, and
`efforts` itself, are the model's: one model states them once, for every role
that runs on it.

`--model NAME` pairs one session with another model of this file than the one
its profile names: the provider, the window, the efforts, the threshold and the
rates are the record's it names, written as `models/NAME` or by its key there.
A role that names no model, and a role that names one, can run either. A name
the file has no model of is refused with the ones it has. Agent names are entry
paths or listed short names, counted from the file writing them. An `agents`
entry may also be `{profile, name}`: the profile it names, started under a name
of this profile's own, which is all this profile's model is told, calls, and
reads back. Another profile naming the same entry starts it by its own name.
An entry may also name the model its child runs on and the efforts it prefers:
`{profile, name, model, effort}`.

Which model a session runs on, in order:

- A root session runs on the model a person chose for it (`--model`, or the
  model picked in a session), else the profile's `model`, else the `default`
  model.
- A child runs on the model its `agents` entry gives it, else its own profile's
  `model`, else the model its parent runs on, else `default`.
- The one exception: an inline parent model has no name to pass down. A child
  of one with no `model` of its own runs on its own `model`, else on `default`,
  and is refused without either.

Which effort a session runs on, in order:

- A root session runs at the effort a person chose for it (`--effort`, or the
  effort picked in a session), else the first its profile `effort` prefers
  that the model offers, else the model's `default_effort`, else the wire's.
- A child runs at the first effort its `agents` entry prefers that the model
  offers, else the first its own profile `effort` prefers that the model
  offers, else the model's `default_effort`, else the wire's.
- An effort a preference names that the model does not offer is not taken, so
  a profile or an entry is valid against every model.

A child keeps the model it was born on for its whole life, across every reopen.
A root keeps its chosen model across a close and a reopen, and across a profile
switch, which changes its profile and not its model. Choosing the empty model
resets a session to its profile's own model.

The client's `/model` chooses one of the names this file's `models` holds, or
the profile's own, for the root session shown; a child refuses it. The change
waits for the session's next request, as `/profile` does. The list is what the
file writes, in its order, with the profile's own first.

A profile may say `hidden: true`: it is left out of the listing, which is what
`/profile` offers and what the only-listed-profile rule counts, while its name,
short or as a path, and another profile's `agents` still reach it, and `lh
config check` reads it as any other.

Split files with `crew: {include: ../crew, with: {strong: models/small}}`.
A directory include reads its `config.yaml`. The included file declares
`inputs: [strong]` and uses `model: strong`; `with` supplies exactly its inputs.
Includes are independent copies, at most 64 files and 8 levels, without cycles.
`replace` replaces whole entries defined by the included file, never fields.
A given value keeps the path base and confinement of the file that wrote it.
Paths in a foreign include stay inside its directory, including symlink targets.
Root-owned files may reach elsewhere in the root directory tree.
Names never reach outside their file.
Inside one file an alias (`*name`) repeats a whole value, and `<<` takes a map's
fields: `{<<: *base, model: models/small}` reads as if the fields of `base` were
written where `<<` stands, except those the record writes itself. A field is taken
or replaced whole. Tags, duplicate keys and multiple documents are refused. Scalars stay text until a field asks for a number,
boolean or JSON. Map order is preserved, including policy rule order.

`lh config show` prints one closed profile record, with a root-file header and origins
relative to its directory (full labels outside it); constants use `# default`.
Header values and credential-command arguments are redacted. It is an inspection
view, not a credential backup or an export of the whole delegation graph.
`lh config check` reads every profile, a hidden one too, and its reachable
agents, including prompts and skills, and reports independent failures
together. Neither command runs a key command, a shell's command, policy program
or server.

A session at work keeps the profile as it was read. An idle root session
reads its profile again before its next turn whenever a tracked
configuration file changes on disk, and any session does so when opened
again after resting or after the daemon started anew. It goes on with the
model, prompts, tools and rules the file names now: the change is a line of
its log, and an invalid edit refuses the turn cleanly. Each of its shells
goes on with the command it had (see Shells).

A command's `--session` accepts an id or any unique beginning with the same
number of `/` parts. An exact id wins over longer ids that begin alike.

`lh sessions` prints the daemon's list, every session in it. A session put
away is marked `archived`, and `--json` carries the same as its `archived`
field. `--archived` keeps only the sessions put away; `--watch` follows them
too. `--json` prints one session per JSON line; `--watch` keeps printing
changes. `--state-dir DIR` selects the daemon; `--config FILE` applies only if
this command starts it.

A turn that ended wants the person until it is seen: `lh sessions seen`
marks what `--unseen`, `--failed`, `--headless` or `--all` picks, or the ids
it names. `--headless` is a root that no attended client began or prompted,
as `lh run` begins one; one attended prompt makes it attended for good, and
it is headless no more. A session nobody is at ended with nobody to tell: it
ranks idle rather than unseen, though a failure still asks.
`lh archive` and `lh delete` take those filters too, `--idle` with them.
`lh archive` and `lh delete` with a filter leave out any session something
runs in. `lh delete` with a filter needs `--yes`. `lh sessions seen` leaves
out a session something runs in. A session put away is treated like any
other: it is listed, reached by its id or a beginning of it, and a filter
takes it.

`lh archive ID` puts a session away by marking its root `archived` in the
state directory; nothing moves, so it keeps running and can be prompted. A
session named by its id is put away while it runs; a filter does not pick it.
`lh restore ID` clears the mark. A filter given to `lh restore` takes running
sessions too, since restoring moves nothing. Putting away one that is already
put away, or restoring one that is listed, changes nothing and succeeds.
`lh run` and `lh fork` put what they make away unless `--listed` is given.

`lh next` opens the first session that asks, failed, or finished unseen,
with `--config FILE` and `--state-dir DIR`. With none it prints
`no session needs you` and leaves the terminal alone.

`--host COMMAND`, in place of `--state-dir DIR`, makes any client command
one of a daemon elsewhere: the one `COMMAND` reaches, whose stdin and stdout
are the connection. `lh pipe` is the other end, so `--host 'ssh box lh pipe'`
opens the sessions on `box`, with the configuration there. Who may reach a
daemon is whoever may run the command.

`lh paths [NAME] [--json]` prints where the configuration, state, socket,
log and login are, or the one `NAME` asks for, as JSON with `--json`. A
client exits 0 when the work completed or the call was allowed, 1 on a
failure, 2 on a usage, 3 when policy denied the call, 4 when it needs an
approval, 5 when auth needs a login, and 130 when cancelled or signalled.

## Fields

These tables are the same closed field lists used by the reader. `[X...]` is a
YAML sequence. Optional fields not listed in a record use schema constants.

{{fields}}
## Cost

```yaml
models:
  claude:
    cost:
      input_usd_per_million: 4.0
      output_usd_per_million: 20.0
      cache_read_usd_per_million: 0.2
      cache_write_usd_per_million: 8.0
      above:
        tokens: 200000
        input_usd_per_million: 8.0
        output_usd_per_million: 40.0
```

The input and output rates are required and the two cache rates optional.
`above` prices a request whose prompt is longer than its `tokens` at its own
rates, whole: no rate is taken from the base then.

A provider keeps a prompt it has seen for a while, and a request that finds
it there costs a fraction (measured: a twentieth to a tenth). No provider
says whether it still has one. A model's `cache_ttl` is how long it keeps
one after it last saw it: Claude is asked for it, and of any other it is
your word. With it, the status bar's `cache` part says for how long the provider
still has the session's context (`warm 43m`), counted from when the provider
was given the prompt: the request that measured it began the clock, and its
own time in flight is already gone from it. `warm` is lh's countdown, not
the provider's word, so it is right to within a request's length.

When that countdown is out and nothing has measured the cache since, the
part says `stale`, with what the next request costs if the provider has
let go (`stale $0.34`, with rates). That cost is a bound; `stale` is lh's
own countdown being past its end, and whether the provider still holds the
prompt, nothing says.

A request that comes back says what the provider did, and the part repeats
that in place of the countdown while lh's countdown for that request has
anything left:

- `warm 43m`: it served part of the prompt from what it kept, or wrote the
  prefix anew (`cache_write_tokens`), so the next request finds one again.
- `miss:new`: it served none, after what is sent was made anew between the
  two requests — an edit, a rewind, a new frame, or a prompt that came back
  shorter.
- `miss:timer`: it served none, and lh's countdown had run out before the
  request went.
- `miss`: it served none, and no record lh holds says why. The word claims
  nothing beyond that: the provider may have let go early, or key the same
  prefix in a way lh cannot see.

Once the countdown lh counted for that request is out, the part says
`stale` with its bound again: a miss is what a request found, not a promise
about the one after it.

A wire that counts no cache at all leaves the countdown to say what it says,
and so does the first request of a session, which finds nothing because
there is nothing yet: a cold start is not a cache lh saw go.

Before a long session's next prompt you see whether to go on, to `/compact`
first (which asks no model, and so costs nothing) or to begin anew.
Measured in November 2026: the ChatGPT endpoint still had a prompt after an
hour, and not always after an hour and a half.

`lh warm SESSION` (and `/warm`) is the only warm there is: it sends the
prefix the next turn would send, as that turn sends it, and asks for the
least answer a provider takes, so that the provider keeps the prefix for
another `cache_ttl`. There is no automatic warming, and no setting turns it
on: a warm pays the whole prefix read to keep a cache that the hour-long TTL
usually keeps anyway, so it is worth it only when a prompt is known to come
after the provider has let go. Nothing warms a session on its own.

## Limits

A subscription is not a bill: what a plan allows is spent in windows, and a
provider that tells you so is not charged by the token. `limits`, under a
provider, says where it tells you: the response headers it writes it in, a
command that prints it, or both.

```yaml
providers:
  codex:
    endpoint: https://chatgpt.com/backend-api/codex
    wire: openai_responses
    dialect: chatgpt
    billing: plan
    limits:
      headers:
        - {label: 5h, used: x-codex-primary-used-percent, scale: percent,
           reset: {header: x-codex-primary-reset-at, form: epoch}}
        - {label: 7d, used: x-codex-secondary-used-percent, scale: percent,
           reset: {header: x-codex-secondary-reset-at, form: epoch}}
```

Each window is a `label` the status bar calls it by, 1 to 16 bytes without
spaces (`5h`), the `used` header, and how that header writes it: `scale:
percent` for `37`, `scale: fraction` for `0.37`. `reset` names the header
that says when the window starts again, and how it writes it: `epoch` for
Unix seconds, `rfc3339` for `2027-01-01T00:00:00Z`, or `seconds_after` for
how many seconds from the response the window resets. A header that does not
read is that window left out; the others still stand. At most 8 windows, each
label once.

A provider whose data is not in its headers is asked by a command, which
prints the same windows as JSON on stdout and nothing else:

```yaml
    limits:
      command: [/home/you/.local/bin/plan-windows, --json]
      timeout_s: 5
      max_bytes: 16384
      interval_s: 60
```

```json
{"windows": [{"label": "5h", "used": 0.37, "reset_ms": 1767225600000},
             {"label": "7d", "used": 0.12}]}
```

`used` is the part of the window used, `reset_ms` optional Unix
milliseconds. The command runs with lh's own environment, from `/`, and
never through a shell, so the program is the argv's first word and no
quoting reaches it: write it as `[/path/to/program, arg...]`. It runs at most
once every `interval_s` (10 to 3600, default 60, and never less than
`timeout_s`, so that two runs cannot overlap), only when a session on that
provider makes a request, in a thread of its own: no turn waits for it. It is
killed at `timeout_s` (1 to 30, default 5), and of what it prints only the
first `max_bytes` (512 to 65536, default 16384) are read. What it writes to
stderr is captured and bounded, and reaches no surface at all: not the
status bar, not the model. It runs no earlier than a request: loading, checking
and showing a configuration run no command.

### The status bar

`status` lists what the bar under the draft says at its `left` and at its
`right`, each in its order. A part is one of `phase`, `profile`, `model`,
`effort`, `context`, `cost`, `agents`, `asks`, `running`, `plan`, `cache` and
`zoom`, or a variable of one of the session's shells:

- `$cwd`: where the first shell runs, `~` for home, cut to its end where long;
- `$NAME`: a variable of the first shell's own `env`;
- `$SHELL.cwd`, `$SHELL.NAME`: the same of the shell `SHELL`.

```text
status:
  left: [phase, model, context, $cwd]
  right: [asks, $db.cwd, $db.PGDATABASE]
```

A change waiting for the next request reads `~/a → ~/b`. A session with no
such shell, or a shell with no such variable, says nothing there. Only what a
shell is started with is known: an `export` or a `cd` inside a command ends
with that command.

The status bar of the terminal client and the header of the web page say
what the last reading was. In the terminal it is the `plan` part, which the
default `status` puts at the right after the other sessions waiting and
running, before the session's name at the right end:

```text
─ $1.24 24% 1 agent at work 1 asks 1 running 5h 37% ──────────── fake max root ─
```

A window at four fifths of its limit or more is said in the color of a
question, and at nineteen twentieths or more in the color of a fault. A part
is said whole or not at all, and the right is placed before the left. A
reading is kept by the daemon for the session's provider and is dropped where
it is not the provider the session runs at any more.

Where nothing is known, nothing is said: no `limits` in the file, no reading
yet, a command that failed or printed what is not that JSON, a header that is
not there, or a window that has reset, all cost not one column: no
placeholder, no dash, no empty separator. A window that has reset is never
shown from the reading it was in, and a reading with one window still open
says that one alone. The reading is not kept across a restart of the daemon:
a session shows its plan again from the first request it makes. A window
that names no reset stands an hour from the reading that said it, and is not
said after that: nothing shows for ever on the strength of one header.

Examples, and how each was checked:

- ChatGPT/Codex: the family above, `x-codex-{primary,secondary}-used-percent`
  with `x-codex-{primary,secondary}-reset-at` beside it. The names are from
  the Codex client's own strings (0.163.0 and 0.172.0): the `primary-...`
  and `secondary-...` fragments are in both, and the `x-codex-` prefix is
  what the client builds them with. Unverified here against a live
  response: `scale: percent` and `form: epoch` are read off the name and the
  client's own event, which says `used_percent` and `resets_at`. The client
  also carries `x-codex-window-id`, `x-codex-rate-limit-reached-type`,
  `x-codex-promo-message` and `x-codex-credits-{has-credits,unlimited,balance}`,
  none of which the status bar shows.
- Claude subscriptions: the upstream names are
  `anthropic-ratelimit-unified-*`, unverified: nothing offline here was read
  to confirm them, and a plan's window may not be in them at all. An
  intermediary that forwards upstream `anthropic-ratelimit-*` headers
  verbatim can be declared as any other provider's headers are; lh knows
  nothing of the intermediary, and a header it does not declare is not read.
- OpenCode Go: there is no per-request header to read, so only `command`
  can serve it: a program of yours asking the provider's own account
  endpoint and printing the JSON above. The same holds for any provider
  whose plan is only visible where you logged in.

### Going on when a limit resets

A turn that fails on a limit says when it resets (`limit resets 14:00`),
where the provider said so: with the refusal, else in the reading above.
`/resume` (`alt+g r`) then has the session go on by itself at that time, and
the bar says `goes on at 14:00` until it does. The same command takes it
back, and so does a prompt. Nothing goes on that nobody asked for.

By then the provider has usually let go of the context. One of more than
60,000 tokens is therefore refreshed first, as `/compact` does it, rather
than read again whole at the full price; within `cache_ttl` of the last
request it is sent as it is.

A yes is good for one time: a session that meets the limit again fails as
any turn does, and waits for you. The wait is in the session's log, so it
outlives a restart of the daemon, and a daemon that a session waits in does
not leave for having no client. The machine has to be on: one that slept
goes on within a minute of waking.

## Shells

```yaml
shells:
  bash: {command: [bash, -c]}
  box: {command: [ssh, -T, box], input: stdin, target: box}
profiles:
  claude:
    model: models/small
    # no `shells`: the shell of every default, `/bin/sh -c`
  ops:
    model: models/small
    shells: [shells/bash, {shell: shells/box, name: docker, target: /srv}]
  talk:
    model: models/small
    shells: []          # no shell tool
```

A shell is a record, and a profile's `shells` is the list of those it
offers, in the order written. Each is a tool of its name: 1 to 64 of
`A-Z a-z 0-9 _ -`, and not `mcp` or `agent`. A profile has at most 16;
without `shells` it has the one of every default, and `shells: []` gives it
none: a profile with no shell, no `mcp` and no `agents` offers the model no
tool, and only talks. The one of every default is
`{command: [/bin/sh, -c], cwd: $target, target: $PWD}`, running where the
session began; a record written in the file says what it says, and no more.

- `command` is `[PROGRAM, ARG...]`, required and at most 4096 bytes: what
  each of the tool's commands runs through, as its last argument unless
  `input` is `stdin`, which writes the command to its stdin instead. A word
  `{input}` is where the command goes, in the middle of the argv, as in
  `[ssh, -T, box, sh, -c, {input}]`; with `input: stdin` there is none, and
  one is refused. A program written with a `/` resolves against the file
  declaring it, including an include, and stays inside a foreign include's
  directory; one without a `/` is looked up on the far side's `PATH`.
- `cwd` is the directory its commands run in, 1 to 4096 bytes without NUL.
  Unsaid, it is left to the far side's own directory, `/`; a shell runs
  where its target does only when it says `cwd: $target`.
- `target` names where the shell runs, a host or a container, or `$PWD` for
  where lh itself runs. Unsaid, it names none, and a `$target` word of the
  `command` or a `cwd` of `$target` is refused.
- `env` adds variables to lh's own environment, at most 64 and 16384 bytes
  together, with a name that is not empty and holds no `=` or NUL, and a
  value without NUL.
- `description` is the file that replaces the tool's own description; lh
  adds what it knows, such as the limits and the mounts. Without one, the
  built-in description of a shell applies, which a version brings anew.
- `timeout_s` is the deadline of a call that names no `timeout`, 0 to 86400 (0 for no limit; default 60)
- `max_timeout_s` is the longest `timeout` a call may ask for, 0 to 86400 (0 for no limit; default 86400)
- `output_bytes` is the output the model reads of a call, 1024 to 1048576,
  32768 unless said.

A shell whose far side needs more than one word, an image or a mount or a
user, takes one: `target` a name that a wrapper of your own parses, as in
`{command: [my-box, $target], input: stdin}`. lh substitutes whole words
only, and runs no `cd` of its own.

A whole word `$session` of `command` is the id of the session a command
runs for, read as each command runs; an agent's is `PARENT/NAME`. A wrapper
that keeps something per session, a sandbox, a scratch directory or a
workspace elsewhere, is keyed on it: `{command: [my-box, $session, sh, -c,
{input}]}`. The session keeps the word, so its fork runs as itself.

A shell is written once and selected by name, as any record:
`shells: [shells/bash]` offers the entry `bash` under its own name. A
selection is `{shell, name, target}`: `name` names the tool where the shell
is written in place, `{shell: {command: [psql]}, name: db}`, and is refused
without one there; over a named entry it renames it. `target` overrides the
record's for this profile alone.

No tool's description says what a session works with, so a description is
the same for every session of a profile. The conversation says it, in a
message nobody sent, where it begins and again after a compaction: what each
shell's commands run through, the MCP servers, and the profiles an agent may
run with. What changes later is said once, before the next request.

A session keeps the shells its profile named when it began. When the config
changes, or the session goes on as another profile, a shell the session
already has keeps its place, one the profile no longer has is gone, and a
new one is offered before the next request; one line of the conversation
says what changed. An agent has the shells of its own profile.

`/shell [NAME] TARGET` moves one: the shell `NAME` names runs where `TARGET`
says from then on, a directory, a host or a container, as far as its
`command` lets its words say. Without a name it is the first shell; with
nothing typed, the shell goes on where it already runs. Only this session
moves, and no other conversation of the profile.

`/model [NAME]` goes on with another model of the file's `models`. Its list
begins with the profile's own, which is the row that takes the model away; a
typed name that is no row is sent as the name typed. `/profile` and `/model`
are the two commands that change what a session runs on; a model change is
said once the next request is made, not in the status bar. In the draft, `ctrl+m`
opens the same choice where the terminal reports Ctrl+M apart from Enter (the
kitty keyboard protocol); a terminal that cannot sends Enter.

## MCP servers

```yaml
servers:
  github:
    command: [npx, -y, "@modelcontextprotocol/server-github"]
  remote:
    url: https://mcp.example/rpc
    dialect: current
    headers: {Authorization: "Bearer YOUR_TOKEN"}
profiles:
  claude:
    mcp: [servers/github, {server: servers/files, tools: [read_*]}]
```

A server name is 1 to 64 of `A-Z a-z 0-9 _ -`. `command` is `[PROGRAM,
ARG...]`, never empty, and starts in the config's directory, not the shell's:
a server that works on a project names it in its arguments. `timeout_s` is the deadline of
an `mcp` request that names no `timeout`, or of `lh mcp tools`' listing, in seconds from
1 to 1800; without it, 60 seconds decides. A server whose
call times out is stopped and started again on the next call, so a tool may be
interrupted.
Use `command` (stdio) or `url` (Streamable HTTP), never both. Neither means an
absent server: selecting it grants nothing and starts nothing. HTTP uses
2026-07-28 with `dialect: current`, or the initialize family with `dialect: legacy`.
Without `dialect`, discovery tries current once, then legacy only on explicit
incompatibility, before any tool. Static `headers` are private credentials or
metadata; configuration views redact their values. HTTPS is required except for
literal loopback HTTP, unless `allow_http: true` explicitly permits plaintext.
Headers cannot override framing or protocol fields. HTTP never follows redirects,
reconnects a stream, or replays a dispatched call. A lost response means the remote
outcome is unknown. A 401 says `sign in`; it never opens a browser or replays the request.

### MCP credentials

Choose at most one of static `headers.Authorization`, `credential_command` or
`oauth`. Other static headers, such as tenant metadata, accompany the configured
resource's requests but are never forwarded to discovered metadata/token URLs.
Configuration views redact header values and credential-command argv; they are
not credential backups. Config loading and dormant profiles run nothing.

```yaml
servers:
  vault:
    url: https://mcp.example/rpc
    credential_command: [my-vault, read, mcp-token]
  account:
    url: https://mcp.example/rpc
    oauth:
      issuer: https://identity.example/tenant
      client_id: your-registered-public-client
      scopes: [tools]
      callback_port: 3210
```

`credential_command` is argv, not an implicit shell command. It runs in the
config's directory with the host's complete supplied environment. An executable
path containing `/` resolves against the file declaring it, including an include.
Stdout is a
trimmed bearer token, at most 8 KiB, and stderr is discarded. The command and its
process group share the operation deadline/cancellation. Exit 5 means `sign in`;
other failures never expose the command's output. A token is cached until refused.
A command that explicitly invokes an interpreter owns that interpreter's startup.
Vault login/logout remains the vault's own operation; lh never invents one.

```text
lh mcp login --profile NAME account
lh mcp logout --profile NAME account
```

Both commands require the selected profile to offer the server. Login writes the
authorization URL only to the person's controlling terminal (`/dev/tty`), not
captured stdout, and never starts a browser child. Open it yourself. On SSH, forward
the chosen callback port from browser localhost to the same port on the host,
for example `ssh -L 3210:127.0.0.1:3210 HOST`. An omitted/zero `callback_port` selects
an ephemeral port; a fixed one must match the public client's registration.

OAuth pins the configured HTTPS issuer and exact resource, discovers protected
resource and AS/OIDC metadata, and uses authorization code + S256 PKCE and refresh.
Omit `client_id` only if that issuer permits public dynamic registration. There is
no client secret, CIMD, device flow, Keychain or installed helper. Each server's
record is `$XDG_STATE_HOME/lh/mcp/credentials/NAME.json`, by default
`~/.local/state/lh/mcp/credentials/NAME.json`, mode 0600 under a checked 0700 parent.
Writes are atomic and synced; a per-server lock serializes refresh. Refresh first
persists a login-required tombstone, then performs one exchange and saves before
using its answer. Failed/ambiguous refresh does not reuse the spent token. Logout
writes a tombstone and supersedes pending login rather than reviving old tokens.

Credentials remain pinned across discovery/catalog/dispatch; a change ends the
operation before any further MCP request. Start a new explicit operation to use
the refreshed identity. Secret inspection withholds a response on credential/session
echoes, including escaped strings, without repairing or rewriting result members.
Plaintext remote access remains an explicit user risk even when OAuth endpoints
are HTTPS. Sign-in grants no authority to a profile or tool it did not already have.

A tool pattern is a tool name of 1 to 128 of `A-Z a-z 0-9 _ . -`, or a start
ending in `*`.

## Mounts

```yaml
profiles:
  home:
    model: models/small
    mounts: {skills: skills}            # the model reads them, you send their files
    private_mounts: {mine: prompts}     # only you send their files
```

A mount names a host directory, wherever the session's shells run. A relative
path is the config's. Its name is 1 to 64 of `A-Z a-z 0-9 _ -`, and is in
one of the two maps. Nothing writes to a mount. Only those of `mounts` are
named in the description of the first tool that `load`s (the first shell, else
`mcp`, else `agent`), and only they are reachable by the model: a session
reads the mounts of its own profile, and no other session's say narrows or
widens them. With a shell the description also says that `load` with `/`
lists what this session may read; without a shell, only the mount names are
listed, without the skills catalog or the `/` listing note.

A shell that reads its command from stdin, `input: stdin`, still supports a
bare `load` without `command`, and refuses combining `command` with `load`
because its stdin is the command.

`load`, on a shell, `mcp` and `agent`, reads `MOUNT/PATH`: plain names of
files and directories, none `.` or `..`, at most 1024 bytes in all. Links
are followed while they stay in the mount, whose own directory may be a
link: a mount shows what is in it, never what a file in it points at
elsewhere. A directory, the mount's own as `MOUNT/`, loads as the list of
what is in it: a line a name, a directory's ending in `/`, a file's followed
by its size. `/` loads as the list of everything `load` can name: each output
by its number with its size, its lines if it is text and the call it is of,
then the stored names, the attachments and the mounts. On a shell, `load` without
`command` returns the file's content without a process or a policy check;
with `command`, it supplies stdin. On `mcp`, it supplies the whole arguments
as one JSON object of at most 16 MiB. On `agent`, it appends text to the prompt.
A direct `load` is bounded by 16 MiB, also with `view`. A command may produce
up to 16 MiB of text or 384 MiB with `view`.
`timeout` needs `command`.

In `mounts`, a `DIR/SKILL.md` is a skill; so is a top-level `.md` file whose
YAML front matter has a `description`. A plain file without one is not a
skill. A directory's `SKILL.md` must describe itself; a present description
must be valid in either layout. Unknown front-matter keys are ignored.
The description is shown on one line of at most 1024 characters, after the
skill's path in the description that names the mounts. Paths inside a skill are
relative to its directory. Discovery reads only the first 8 KiB; fences are
whole `---` lines, optionally after one UTF-8 BOM. A flat file without a
closed header or a description is not a skill. Each mount scans at most
4096 entries, and the catalog holds at most 64 KiB; past either limit,
the configuration is refused. A session keeps what its configuration listed.

You send a file of any mount along with a prompt, also of one the model
does not read: in the terminal, `@` where a word begins lists them, and a
prompt that names one as `@MOUNT/PATH` appends UTF-8 text (an empty line
before it, up to 256 KiB for the prompt) or attaches a permitted media file
(allowed by `model.media`, up to 16 files and 384 MiB per file). At most 64
files may be loaded with one prompt. The name stays in the prompt, so the
model knows what it was given and where a skill's own files are. A text you
write again and again is a file in a mount; a skill only you hand out is one
in a private mount. The list holds each mount's plain files and each
directory's `SKILL.md`, none whose name begins with a dot. A file that
cannot be read or exceeds a limit refuses the prompt, and the draft comes
back.

Every process lh starts (commands, servers, policy programs) gets
the variables of the `lh` that starts it.

## Policy

```yaml
policies:
  careful:
    shell:
      "(git (status|diff)|ls|cat)( [^;&|<>$`()\n]*)?": allow
      "git push.*": deny
      "curl .*": [/srv/bin/check-curl]
    mcp: {github: allow}
    agent: allow
# A profile selects it with policy: policies/careful.
```

- A tool's rules are under its name: `mcp`, `agent`, or a shell's. A name may
  be a shell's the profile lacks: the rules bind the agents it starts too,
  whose own profiles may have it.
- Each key is a [regex-lite](https://docs.rs/regex-lite) regex that must match
  a call's whole text: the command, `SERVER TOOL`, or the child's profile. A
  call that loads `NAME` is checked as `COMMAND < "NAME"`, or
  `SERVER TOOL < "NAME"`, never by what `NAME` holds. Listing
  a server's tools is checked as `SERVER`, and describing or calling one as
  `SERVER TOOL`; a list or a describe that no `mcp` rule matches runs
  unasked, so a rule that matches them decides them.
- The last rule that matches wins. A call no rule matches asks, and headless a
  call that asks stops with exit 4. One tool holds at most 256 rules, and the
  same regex twice is refused.
- A rule's value is `allow`, `ask`, `deny`, or a program as `[PROGRAM,
  ARG...]`. The program gets the call as JSON on its stdin (`tool`, `text`,
  `profile`, and per call the `launcher` a shell's command runs through and
  the `cwd` it runs in, `arguments`, `loads` (frozen value descriptors), or a
  child's `name` and `prompt`);

  exit 0 allows, exit 2 denies and the start of its stderr is the reason,
  anything else asks. It has 10 seconds.
- One action in place of the map is every call: `"shell": allow`. A tool the
  policy leaves out asks for every call.
- A regex is an implicit YAML key, which YAML reads up to 1024 characters; a
  longer one is written as `? REGEX` on one line and `: allow` on the next.
- Rules see text only: allowing `find` allows `find -exec`, and `.*` after a
  command allows a second one. **Rules are not a sandbox.**

## Theme

`theme` is how the terminal client looks: a look for each role it draws.
The client reads it from its own file when it starts.

```yaml
theme:
  text: {fg: '#d5d1c8', bg: '#15161b'}
  muted: bright-black
  code: 6
  ask: {fg: yellow, bold: true}
```

- A file with no `theme` uses the terminal's own colors: its foreground and
  background, and of its palette the first sixteen, which follow the
  terminal's theme.
- A look is stated whole and nothing is derived: a role the theme names
  looks as written there, and one it leaves out as in a file with no theme.
  Only the colors a look does not name are taken from `text`.
- A color is `default` (the terminal's own), one of `black`, `red`,
  `green`, `yellow`, `blue`, `magenta`, `cyan`, `white` or the same after
  `bright-`, a palette index from 0 to 255, or six hex digits, bare or as
  `'#rrggbb'`. YAML reads an unquoted `#` as a comment.
- A look that is only a color is the color of its text.
- `paper` is the ground a message of yours stands on: its `bg` runs the
  whole width of the row in the history, and a role inside the row that
  names no color takes its own. The draft names no ground.
- `theme` may name a record elsewhere, as `theme: themes/night`. With
  `themes: {include: themes.yaml}` that record is in a file of its own, so
  a color scheme your dotfiles generate stays apart from the rest.
- A terminal without truecolor (`COLORTERM` is not `truecolor` or `24bit`)
  shows each hex color as its nearest of the 256. With `NO_COLOR` set and
  not empty no color is used; attributes stay, and a role with a background
  of its own is shown reversed.

## Meter

`meter`, on a profile and off by default, adds a line to the end of every tool
result: what the model should know of its own budget.

```yaml
profiles:
  builder:
    meter: {template: "[ctx {context_pct}% · {limits} · {cost}]"}
```

- `template` is the line, 1 to 512 bytes. It may hold `{session_id}`,
  `{profile}`, `{model}`, `{tool}`, `{turn}`, `{calls}`, `{context_tokens}`,
  `{context_window}`, `{context_pct}`, `{input_tokens}`, `{cached_tokens}`,
  `{output_tokens}`, `{cost}`, `{cost_usd}`, `{limits}`, `{elapsed_ms}` and
  `{cwd}`.
- `command` is a program here that is given the same values as JSON on its
  stdin and prints the line. A meter has a template, a command, or both.
- `timeout_s` is how long the command may take, 1 to 30 seconds, 2 unless said.
- `max_bytes` cuts the line, 64 to 4096, 512 unless said.

`{cost}` is written as everywhere else (`$0.25`), and `{cost_usd}` is the bare
number (`0.2500`). Both are empty on a plan, and until a response has a price.
`{limits}` is the plan's rate windows (`5h 37% · 7d 12%`), empty until the
provider has said them.

An empty value takes one separator beside it along, so `ctx 50% · {limits}`
reads `ctx 50%`. A separator is a space, `·` or `|`, and a space.

## Status bar

The line under the draft says what the session is and does. The session's name
stands at its right end, after the answers the next key takes.

`status` lists what each side says, in its order. These are the defaults, and a
side left out keeps its own:

```yaml
status:
  left: [phase, profile, model, effort, context, cost, agents, $cwd]
  right: [asks, running, plan]
```

- `phase`: what the session is doing, or when it retries.
- `profile`, `model`: what the session runs on.
- `effort`: how hard the model thinks, when the session offers another effort.
- `context`: how full the context is, as a share of where it is refreshed.
- `cost`: what the session and every agent beneath it have cost, once a response
  has a price: the known sum, with no mark for what a failed or an unpriced
  response may have spent besides.
- `agents`: how many of the session's agents are at work.
- `asks`, `running`: how many other sessions wait for you, and how many run.
- `plan`: what the provider last said of the plan's rate windows; see Limits.
- `cache`: for how long the provider still has the context; see `cache_ttl`
  under Cost.
- `zoom`: how the history is shown, when it is not the level your file opens it
  at; see Zoom.
- `$cwd`: where the session's first shell runs. `$NAME` is a variable of that
  shell's `env`, and `$SHELL.NAME` one of the shell so named.

A part with nothing to say is left out, and `[]` says nothing on that side. Like
`theme`, the client reads `status` from its own file when it starts.

## Zoom

`zoom` is how much of a session the terminal client shows when it opens,
before you ask to see more or less of it. Like `theme`, the client reads it
from its own file when it starts.

```yaml
zoom: steps
```

- `story`: prompts and answers. Everything a turn did in between is one
  line.
- `steps`: and a line for each thing done: a call, a thought, a note.
- `everything`: and what each of them holds: output, reasoning, the turn's
  ledger.

A file with no `zoom` opens at the story. One key, `ctrl+t`, goes around the
three levels and says which you are at; changing level unfolds what you had
opened by hand, because every block is then as the new level shows it.

The `zoom` part of the status bar says the level whenever it is not the one your
file opens at.

## Spelling

The terminal client underlines the misspelled words of a draft as you write it.
It needs nothing installed: English is built in, and the Hunspell dictionaries
your system has are used where there are any.

`spell`, the command, which is also `alt+g z`, takes the misspelled word at the
caret or the nearest one before it. It lists what you likely meant, and last
the choice to add the word to your own. Those go in `words.txt` beside your
configuration, a word on a line, which you may edit; a client reads it as it
starts.

```yaml
spell: {dictionaries: [en_GB, de_DE]}
```

- `true` is the default, `false` marks nothing, and `dictionaries` names the
  ones to check by, and no others.
- With none named, lh takes those of the languages your locale names (`LC_ALL`,
  `LC_MESSAGES` or `LANG`, and `LANGUAGE`), an English one, and those in
  another alphabet than the Latin. A word is right when any of them has it. A
  second language in the Latin alphabet is one you name, because it would hide
  mistakes in the first.
- Where your locale's own language is in the Latin alphabet and has no
  dictionary installed, nothing is checked: English would mark every word.
  `dictionaries: [en_US]` checks by English all the same.
- The English that is built in is American.
- Dictionaries are pairs of `NAME.aff` and `NAME.dic`, looked for in `DICPATH`,
  then `hunspell` and `myspell` under `~/.local/share`, each of
  `XDG_DATA_DIRS`, the usual system directories and Homebrew's, then
  `~/Library/Spelling` and `/Library/Spelling`. macOS keeps its own languages
  in a form lh cannot read: put a Hunspell pair in `~/Library/Spelling` for a
  language besides English.
- Code between backticks, paths, addresses, `@` mentions, flags, words with
  digits, names like `getElement` and the word you are still typing are passed
  over. So is a line most of whose words are unknown: it is in a language no
  dictionary is there for.

The color is the `misspelled` role of `theme`. The web page leaves spelling to
your browser.

## Notifications and keys

At the root of the file, `notify` says what the terminal client tells you when
a session needs you and you are not at the client. `true`, the default, tells
you everything; `false` nothing; a record says which:

```yaml
notify:
  on: [asks, failed, done]    # which needs ring
  when: away                  # or always, while you look too
  sessions: all               # or shown: the one on screen and its agents
  how: [desktop, bell]        # a notification of the terminal's, the bell
  command: [notify-send]      # run with the title and the body added
  report: [status, resume]    # what the terminal itself is told
```

A field left out keeps its default, which is the one above, with no `command`.
A program that is run finds the session's id in `LH_SESSION`, empty where the
ring is about several.

- A need rings after it has stood a second and a half, so one you answer at
  another client does not. Those that come together are one ring, and rings
  stand four seconds apart.
- What is already waiting when a client starts does not ring. What began while
  it was disconnected does.
- With several clients open on one machine, one of them rings.
- You are away when the terminal has lost the focus. Inside tmux or screen,
  which may never say, you are also away after a minute with no key pressed;
  `set -g focus-events on` in tmux makes it exact.
- `desktop` inside tmux needs `set -g allow-passthrough all` to reach the
  terminal outside; the bell needs nothing.

`report` is for a terminal or a multiplexer that shows many programs. `status`
says what the session on screen and each agent beneath it is doing (idle,
working, waiting for you, failed, done) by the
[Program Status Protocol](https://mitchellh.com/writing/program-status-osc7501),
OSC 7501. `resume` names the command that opens the session again, by the
Program Resume Protocol, OSC 7577, and only to a terminal that gave lh an
`OSC7577_TOKEN`. lh takes that token out of its environment as it starts, so
nothing it runs has it. `notify: false` leaves both on; `report: []` is none.

The web page asks your browser as you send your first prompt. `notify` in its
palette chooses `all`, `needed` (a question or a failure) or `off` for every
device of the server. A browser rings only while the page is open,
and only on an `https` address or on this machine.

`keys` binds a key sequence to a command of the terminal client, both text:

```yaml
keys:
  alt+c: compact
```

A sequence is one key or two, `ctrl+s` or `alt+g t`: the first waits a moment
for the second, and the status bar says which keys are waiting until
it comes or the moment passes. Which commands have two keys, and what reaches
each, is what the client's help lists under every key.

The draft answers some keys itself, and those are no binding: a bare
character, which the draft is typed in; a chord of its editor, as `alt+b`
moves a word and `ctrl+k` kills a line; and the named keys it moves and erases
with, as `left` and `backspace`. `ctrl+n` goes down a row there, so it is the
draft's too; `ctrl+p` opens the palette, and the draft gives it up for that.
`enter` and `tab` are the client's: a file may have them. One that binds a key
of the draft is refused.

A command name of nothing unbinds the sequence, so that a file may take a key
away as well as give one:

```yaml
keys:
  ctrl+s: ''
  alt+g t: ''
```

A file with no `keys` binds none.

## Checking a file

```text
lh config check                    # all listed profiles and reachable agents
lh config show                     # what applies, and where it came from
lh config show --profile srv       # the same for one profile
lh policy check shell "ls -l"      # which rule decides one call
lh policy check mcp "github get_issue"
lh config help                     # this manual
```

`lh --help` lists every command.
