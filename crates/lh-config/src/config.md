# Configuring lh

lh reads one YAML file: `$XDG_CONFIG_HOME/lh/config.yaml`, by default
`~/.config/lh/config.yaml`, or the file `--config FILE` names. `lh init`
writes it as a commented default that runs as written. `#` starts a comment.

The file is read when a command needs it. A malformed one is refused at the
line that broke it, and a field the tables below do not list is an error, not
a typo that passes silently.

```text
lh config help      # this manual
lh config default   # the built-in file `lh init` writes, comments and all
lh config show      # the settings that apply, and the layer each comes from
lh config show --profile NAME
```

`lh config show` prints the selected profile as a config file lh loads: the
file's own fields, then the profile with every other field, each line ending
in `# file`, `# profile`, `# default`, the include that set it, or `# derived`
for what lh works out, such as `compact_threshold`. The launcher and every
key's actions are included, paths are resolved, and a field no layer sets is
left out.

## Layers

Three layers stack: the one built in, the file, and the profile chosen from
it. A field a layer sets replaces the whole field under it; lists and maps
are never merged item by item, and the one exception is `keys`, whose
entries replace the built-in action list of the keys it names.

A profile is chosen by `--profile`, else the file's `default`, else the only
profile not `hidden`, or the only one there is. A session keeps the
model, rules, tools, and launcher it started with until `/profile` applies a
changed file; policy rules and limits apply at once.

A file may take settings from others: `include: [shared.yaml]` applies each
listed file beneath this one, later ones over earlier ones, every path
relative to the file that names it. A field a later file sets replaces the
earlier one's whole, maps such as `keys` and `profiles` included. Only the
named file includes, one level, so an included file that includes is refused.
A setting an included file makes can be overridden, never removed.

YAML's own `&name` marks a block, `*name` reuses it whole, and `<<: *name`
adds fields to a copy of it, so a block written once is used twice:

```yaml
profiles:
  claude:
    cost: &claude_cost
      input_usd_per_million: 4.0
      output_usd_per_million: 20.0
  openrouter:
    cost: *claude_cost
```

## Fields

Each field below says what it takes, in the words of its type, and which layer
may set it: **file** is the file's own, **profile** is a profile's own, **both**
is either. A profile that sets a field the file owns, or the file a field a
profile owns, is refused. A `[X...]` takes a YAML sequence of X.

A field a file leaves out takes the built-in value, which is the file
`lh config default` prints. Every row below is generated from the loader: the
field's doc comment is its text, its type says what it takes, and the layer that
may set it is the same list the loader enforces.

{{fields}}
## Cost

```yaml
profiles:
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

## Cache warming

`cache_warming` is global and file-only: `streaming` (the default) keeps
caches warm during active turns, `idle` also warms between turns, and `off`
disables warming. These are **charged provider requests**, not free cache
maintenance. Warming requires a known cache lifetime and usable prices. It is
live-qualified only on `anthropic_messages`; Responses and Chat warming is
unqualified, including requests to the ChatGPT host (`chatgpt.com`) with the
login's token.

For a provider with implicit caching and a documented 15-minute lifetime:

```yaml
cache_warming: streaming          # use off to disable, idle for between turns
profiles:
  hosted:
    endpoint: https://provider.example/v1/chat/completions
    model: example-model
    api_key_command: printenv MODEL_API_KEY
    prompt_cache: {short: 900}
    cost:
      input_usd_per_million: 3.0
      output_usd_per_million: 15.0
      cache_read_usd_per_million: 0.3
```

Replace the endpoint, model, lifetime, and prices with the provider's actual
values. Enable caching separately if that provider requires request settings.
`prompt_cache` is **metadata only**: it never adds request body parameters,
enables a cache, changes `cache_ttl`, or rewrites a recorded frame or history.
It may be set in the file or a profile; a profile replaces the whole block.

The block accepts only `short` and `long`, each a whole number of seconds
from 1 to 86400. `long` is selected only when the recorded frame has
`cache_ttl: 1h`; every other frame, including one with no TTL, uses `short`.
Thus an implicit cache lasting an hour uses `prompt_cache: {short: 3600}`.
An omitted tier is unknown, even if the other tier is present; `{}` declares
both unknown. Explicit metadata applies only when the recorded frame's model
matches the profile's model.

Without any `prompt_cache` block, only recorded `anthropic_messages` frames
going directly to HTTPS `api.anthropic.com` on port 443 have built-in
lifetimes: 3600 seconds for `cache_ttl: 1h` (normally the default), otherwise
300 seconds. A gateway, regional host, other wire, or plain HTTP has no
inferred lifetime. These defaults use the recorded frame, not a newly edited
profile's endpoint or TTL. Configure metadata for other providers.

The estimate uses the price tier for the full prompt size, including its
cached-read rate. A refresh costs the cached read plus one output token; a
miss costs the extra cold-input price over a cached hit. Explicit cache
writes require a known write rate: a missing rate is never replaced with
base input. Implicit caches use a positive write rate when supplied, otherwise
input. Unknown prices or an all-zero price block do not trigger warming.

Warming proceeds only when expected savings after the refresh reach $0.05:
a continuation is estimated at probability 1 during streaming and 0.15 while
idle. The active window is at most one hour and the idle window at most
30 minutes. Refreshes are scheduled at 90% of the lifetime or ten seconds
before expiry, whichever is earlier; lifetimes of ten seconds or less cannot
be warmed safely. So `idle` never fires with a one-hour lifetime, as on the
built-in `claude` and `openrouter` profiles: the first refresh would fall at
54 minutes, after the idle window closed. Prices are local estimates, never a promise of a cache hit
or a bill.

## MCP servers

```yaml
mcp_servers:
  github:
    command: [npx, -y, "@modelcontextprotocol/server-github"]
    env: [GITHUB_TOKEN]
profiles:
  claude:
    mcp: [github, "files read_*"]
```

A server name is 1 to 64 of `A-Z a-z 0-9 _ -`. `command` is `[PROGRAM,
ARG...]`, never empty. `env` names variables the server gets even where
commands would not: 1 to 128 of `A-Z a-z 0-9 _`, never starting with a digit.
A tool pattern is a tool name of 1 to 128 of `A-Z a-z 0-9 _ . -`, or a start
ending in `*`.

## Policy

```yaml
policy:
  shell:
    "(git (status|diff)|ls|cat)( [^;&|<>$`()\n]*)?": allow
    "git push.*": deny
    "curl .*": [/srv/bin/check-curl]
  mcp: {github: allow}
  agent: allow
```

- Each key is a [regex-lite](https://docs.rs/regex-lite) regex that must match
  a call's whole text: the command, `SERVER TOOL`, or the child's profile. A
  command that reads a saved output is checked as `COMMAND < "NAME"`.
- The last rule that matches wins. A call no rule matches asks, and headless a
  call that asks stops with exit 4. One tool holds at most 256 rules, and the
  same regex twice is refused.
- A rule's value is `allow`, `ask`, `deny`, or a program as `[PROGRAM,
  ARG...]`. The program gets the call as JSON on its stdin (`tool`, `text`,
  `profile`, the launcher as `environment`, and per call `arguments`,
  `input`, or a child's `name` and `prompt`), with only its own variables;
  exit 0 allows, exit 2 denies and the start of its stderr is the reason,
  anything else asks. It has 10 seconds.
- One action in place of the map is every call: `"shell": allow`. A tool the
  policy leaves out asks for every call.
- A regex is an implicit YAML key, which YAML reads up to 1024 characters; a
  longer one is written as `? REGEX` on one line and `: allow` on the next.
- Rules see text only: allowing `find` allows `find -exec`, and `.*` after a
  command allows a second one. **Rules are not a sandbox.** USAGE has the
  fuller account, under "Policy and execution".

## Keys

A key is `esc`, `enter`, `tab`, `backspace`, `delete`, `left`, `right`, `up`,
`down`, `home`, `end`, `pgup`, `pgdn`, or one character with `ctrl+` or `alt+`
before it, such as `ctrl+g` or `alt+x`. Modifiers are written `ctrl+`, `alt+`,
`shift+`, in any order, and none twice.

What a terminal sends apart is accepted, and nothing else: `esc` takes no
modifier, `enter` and `tab` no `ctrl`, `backspace` no `ctrl` or `shift`. Ctrl-I,
Ctrl-M, and Ctrl-H are Tab, Enter, and Backspace. A bare letter would replace
typing, so a letter takes a modifier; a capital is refused.

Each key holds actions, tried in the order written: the first whose condition
holds runs, and a key none applies to keeps its text-editing meaning. The
actions are:

| Action | Runs when |
| --- | --- |
| `list.close` | A list is open: close it |
| `list.up`, `list.down` | A list is open: move its choice |
| `list.pick` | A list is open: put its choice in the prompt and send it, or run it |
| `list.fill` | A list is open: put its choice in the prompt without sending it |
| `prompt.send` | Send the prompt, or queue it; an empty prompt interrupts and sends what is queued. Closes a list |
| `prompt.complete` | Complete a `/` command or a `$` snippet, or list them |
| `prompt.clear` | The prompt holds text: clear it, so Up brings it back |
| `app.quit` | The prompt is empty: exit |
| `turn.cancel` | A turn runs: cancel it |
| `editor.open` | Edit the whole conversation in `$VISUAL` or `$EDITOR` |
| `palette.open` | Open every command over the prompt, filling it and never sending it |
| `scroll.up`, `scroll.down` | Read the transcript further back, or nearer the newest row |
| `scroll.latest` | Back to the newest row, from a scroll |
| `input.up`, `input.down` | Read the prompt's rows the window hides |
| `session.previous`, `session.next` | The session before or after this one among those that run, or finished unseen |

`twice:ACTION` acts only on a second press of the key within a second, the
first having done nothing.

```yaml
keys:
  esc: [list.close, twice:turn.cancel, twice:prompt.clear]
  ctrl+j: [prompt.send]
  home: []
```

A key the file names replaces its built-in actions; a key it leaves out keeps
theirs, and `[]` leaves a key unbound. The confirmation and approval keys are
fixed, single Esc among them, and no file rebinds them.

## Slash commands

`commands` gives the `/` commands other names:

```yaml
commands: {s: session, delete: remove}
```

An alias is 1 to 32 letters, digits, `-` and `_`, starting with a letter or a
digit, and names a command the help lists, never another alias: `new`, `name`,
`profile`, `effort`, `environment`, `session`, `rewind`, `remove`, `compact`,
`help`, `q`. An alias keeps the command it stands for, with its argument.

## Colors

`background`, `foreground`, `secondary`, and `accent` each take `default` for
the terminal's own, a palette index `0` to `255`, or `#rrggbb`.

```yaml
colors:
  background: default
  foreground: default
  secondary: 8
  accent: [9, 10, 11, 12, 13, 14]
```

`accent` also takes one color. With a list, each session picks one by its own
id and keeps it, in every view and every rerun, so two sessions side by side
read as two. `NO_COLOR` turns the four off.

## Checking a file

```text
lh config show                     # what applies, and where it came from
lh config show --profile srv       # the same for one profile
lh policy check shell "ls -l"      # which rule decides one call
lh policy check mcp "github get_issue"
lh config help                     # this manual
```

`lh --help` lists every command, and USAGE.md carries the rest: sessions, the
UI's keys and commands, the browser and phone entry, and the deployment
procedure.
