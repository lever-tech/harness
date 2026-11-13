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
file's fields and shared defaults, the expanded selected profile, and the
other profiles with their own overrides. Keeping those profiles and their
shared inheritance preserves delegation; unused placeholders need not validate
or have their prompt files read. Each line ends in `# file`, `# profile`,
`# default`, the include that set it, or `# derived` for what lh works out,
such as `compact_threshold`. The shell command and every key's actions are included;
paths, including MCP executables, retain their original file's resolved base.
The output uses one read of the config and includes, never mixed generations.
A field no layer sets and no default supplies is left out.

## Layers

Three layers stack: the one built in, the file, and the profile chosen from
it. A field a layer sets replaces the whole field under it; lists and maps
are never merged item by item.

A profile is chosen by `--profile`, else the file's `default`, else the only
profile not `hidden`, or the only one there is. A session keeps the
model, rules, and tools it started with until `/profile` applies a changed
file; policy rules and limits apply at once. It keeps its shell through any
`/profile`; only `/shell` changes it.

A file may take settings from others: `include: [shared.yaml]` applies each
listed file beneath this one, later ones over earlier ones, every path
relative to the file that names it. A field a later file sets replaces the
earlier one's whole, maps such as `profiles` included. Only the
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
rates, whole: no rate is taken from the base then. Rates name the configured
model: a different `--model` does not borrow them. Provider-reported prices
remain usable; no local estimate is invented for the override.

## Shell

```yaml
profiles:
  claude:
    shell: printf '%s\n' env -C "$PWD" bash -c   # the default
  box:
    shell: printf '%s\n' ssh -T box
```

A new session's commands run through the words `shell` prints, one per line,
each command appended last. It runs once, in `/bin/sh`, with the variables and
directory of the `lh` that starts the session, for at most `command_timeout_s`;
a failure, or output that names no program, starts no session. The session
keeps what it printed, shows it in its banner, and names it in the shell
tool's description, so the model knows where it works: it holds no secret.
Commands start in `/`, so only the shell says where they run. `/new` and
children keep the shell of the session they come from, and `/profile` keeps
it. `/shell` with words, one per line, replaces it; alone, it puts the words
in the prompt to edit.

## MCP servers

```yaml
mcp_servers:
  github:
    command: [npx, -y, "@modelcontextprotocol/server-github"]
  remote:
    url: https://mcp.example/rpc
    dialect: current
    headers: {Authorization: "Bearer YOUR_TOKEN"}
profiles:
  claude:
    mcp: [github, "files read_*"]
```

A server name is 1 to 64 of `A-Z a-z 0-9 _ -`. `command` is `[PROGRAM,
ARG...]`, never empty, and starts in the config's directory, not the shell's:
a server that works on a project names it in its arguments. `timeout_s` is the deadline of
an `mcp` request that names no `timeout`, or of `lh mcp tools`' listing, in seconds from
1 to 1800; without it, the profile's `command_timeout_s` decides. A server whose
call times out is stopped and started again on the next call, so a tool may be
interrupted.
Use exactly one of `command` (stdio) or `url` (Streamable HTTP). HTTP uses
2026-07-28 with `dialect: current`, or the initialize family with `dialect: legacy`.
Without `dialect`, discovery tries current once, then legacy only on explicit
incompatibility, before any tool. Static `headers` are private credentials or
metadata; configuration views redact their values. HTTPS is required except for
literal loopback HTTP, unless `allow_http: true` explicitly permits plaintext.
Headers cannot override framing or protocol fields. HTTP never follows redirects,
reconnects a stream, or replays a dispatched call. A lost response means the remote
outcome is unknown. A 401 says `sign in`; it never opens a browser or replays the request.
Remote servers run through the daemon or `lh mcp tools`, not the legacy runtime.

### MCP credentials

Choose at most one of static `headers.Authorization`, `credential_command` or
`oauth`. Other static headers, such as tenant metadata, accompany the configured
resource's requests but are never forwarded to discovered metadata/token URLs.
Configuration views redact header values and credential-command argv; they are
not credential backups. Config loading and dormant profiles run nothing.

```yaml
mcp_servers:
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
mounts:
  skills: skills                      # model: read, the default
  mine: {dir: prompts, model: none}    # yours only
```

A mount names a host directory, wherever the session's shell runs. A relative
`dir` is the config's. Its name is 1 to 64 of `A-Z a-z 0-9 _ -`.
`model` is `read` or `none`, never `write`. Only `read` mounts are named in
the shell tool's description or reachable by the model.

`load`, on `shell`, `mcp` and `agent`, reads `MOUNT/PATH`: plain names of
files and directories, none `.` or `..`, at most 1024 bytes in all. Links
are followed. Directories cannot be loaded. On `shell`, `load` without
`command` returns the file's content without a process or a policy check;
with `command`, it supplies stdin. On `mcp`, it supplies the whole arguments
as one JSON object of at most 16 MiB. On `agent`, it appends text to the prompt.
A direct read keeps at most 16 MiB, or 384 MiB with `view`, as a command does.
`timeout` needs `command`.

Tab on a `$word` in the prompt inserts a mount entry's text: a file, or a
directory's `SKILL.md`. Both mount modes are searched, in mount-name order;
a duplicate name keeps the first mount's file. Hidden entries are skipped.
Bare `$` lists distinct names from all mounts; an exact name inserts its
file even when an earlier mount has a longer prefix match. A partial name
completes before another Tab inserts it.
`$./FILE`, `$~/FILE`, and `$/FILE` also insert text. Nothing is executed.
Completion examines at most 4096 entries per mount and 256 matching candidates
in all, and lists at most 64 distinct names; inserted text must fit the 256 KiB prompt.

A read mount's `DIR/SKILL.md` is a skill; so is a top-level `.md` file whose
YAML front matter has a `description`. A plain file without one is not a
skill. A directory's `SKILL.md` must describe itself; a present description
must be valid in either layout. Unknown front-matter keys are ignored.
The description is shown on one line of at most 1024 characters, after the
skill's path in the shell tool's description. Paths inside a skill are
relative to its directory. Discovery reads only the first 8 KiB; fences are
whole `---` lines, optionally after one UTF-8 BOM. A flat file without a
closed header or a description is not a skill. Each mount scans at most
4096 entries, and the catalog holds at most 64 KiB; past either limit,
the configuration is refused. A session keeps what its configuration listed.

Every process lh starts (commands, servers, policy programs) gets
the variables of the `lh` that starts it.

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
  `profile`, the session's `shell`, and per call `arguments`,
  `load`, or a child's `name` and `prompt`);

  exit 0 allows, exit 2 denies and the start of its stderr is the reason,
  anything else asks. It has 10 seconds.
- One action in place of the map is every call: `"shell": allow`. A tool the
  policy leaves out asks for every call.
- A regex is an implicit YAML key, which YAML reads up to 1024 characters; a
  longer one is written as `? REGEX` on one line and `: allow` on the next.
- Rules see text only: allowing `find` allows `find -exec`, and `.*` after a
  command allows a second one. **Rules are not a sandbox.**

## Checking a file

```text
lh config show                     # what applies, and where it came from
lh config show --profile srv       # the same for one profile
lh policy check shell "ls -l"      # which rule decides one call
lh policy check mcp "github get_issue"
lh config help                     # this manual
```

`lh --help` lists every command.
