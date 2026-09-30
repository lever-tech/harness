# harness

A small native agent: streaming inference, policy-controlled shell commands,
bounded output artifacts, and private conversation logs. One Unix executable,
usable by humans and programs through the same interfaces.

The Rust project takes the Zig prototype's ideas, not its compatibility burden.
There is **no legacy-data compatibility promise**. Review old configuration and
policy before use; do not assume old regex patterns mean the same thing here.
The historical project is not a build dependency.

See [engineering rules](CONVENTIONS.md), [scope and architecture](PLAN.md), and
[dependencies and qualification](DEPENDENCIES.md). Linux and macOS are intended
hosts. This is an experimental prototype, not a supported provider release.

## Develop

The project-local flake pins the toolchain and native test dependencies. From
the project directory:

```text
CARGO_HOME="$PWD/.cargo-home" nix develop --no-update-lock-file
```

Inside that shell:

```text
cargo fetch --locked     # provision dependencies once (explicit step)
mk                       # default: check (fmt-check + clippy + test)
mk build                 # cargo build --release --offline --locked
mk run                   # start the TUI (needs an existing config)
mk run -- auth login     # one-time guided config
mk run -- --help         # arguments after -- go to the harness
mk --list                # every task
```

`mk` is the task runner (`axseem.task`, installed by the dotfiles); this
repository ships only `Taskfile.lua`, where every command is an argv list with
no shell. Arguments after `--` fill the selected task's `args()` placeholder.

Fetching is an explicit development step. Once provisioned, add `--offline` to
`nix develop` too. Nix offline mode does not put Cargo offline. Missing tools or
packages are setup gaps, not permission to update locks or install globally.
Keep flake files tracked by Git: otherwise Nix may snapshot ignored build caches.
There is one Cargo package, no workspace framework, build script, vendored regex
source, shell-script toolchain, or external agent runtime. Cargo's library target
exists for internal reuse/tests; it is not a stable public library API.

The tested macOS executable still links Nix-store libiconv. Treat it as a Nix
development build, not a relocatable standalone release; see DEPENDENCIES.md.

## Use

Run `harness` in a terminal to open the TUI. It uses the XDG configuration below
and starts a new conversation. No arguments, widgets, sidebars, or Markdown
rendering are needed.

```text
harness
harness --config examples/config.json --profile local
harness --profile ds-inference-net
harness --session /path/to/existing/session
harness --session-id SESSION_ID
```

Assistant messages are plain text. User messages start with `>` on a gray
background. A reasoning model's trace streams dim directly above the answer; it
is provisional display data, not conversation: it is never recorded in the
session or replayed. Shell commands are dim and collapsed; click a command to
show its command, cwd, status, and captured output tail. Expansion is
display-only: it never approves or reruns anything. The input and metadata stay
below the history.

| Input | Action |
| --- | --- |
| Enter | Send, or toggle the selected command |
| Alt-Enter | Insert a newline (shown as `↵` in the single-line editor) |
| Tab | Select the next command; after the last, return to input |
| Escape | Return to input; cancel an active turn |
| PgUp/PgDn, mouse wheel | Scroll history |
| Ctrl-End | Follow the latest output |
| Ctrl-P | Open the profile/session/effort menu; Enter opens an item, Esc closes |
| `/profile NAME` | Switch profile; `/profile` alone opens the picker |
| Ctrl-E | Choose reasoning effort; Enter selects, Esc cancels |
| `/effort VALUE` | Set reasoning effort (`default`/`off`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `/new` | Start a new session in the current directory; the previous one stays on disk |
| Left/Right, Home/End, Backspace/Delete, Ctrl-U | Edit input |
| Ctrl-C | Cancel the active turn; exit when idle |
| Ctrl-D on empty input | Exit, canceling and joining active work |

Trimmed input that is exactly `/profile`, `/effort`, or `/new`, or starts with
`/profile` or `/effort` plus a space, is a command, not a prompt. `/new` takes
no argument: it starts a fresh session with the current profile and working
directory, leaving the previous session on disk, and nothing is written until
the next turn. Switching profiles reloads the configuration
file, so edits apply without a restart. The working directory belongs to the
session, not the profile: a reload never moves it, and a switch that changes the
session identity (endpoint, model, wire, instructions, or shell) starts a new
session in the current directory; the previous one stays on disk. Reasoning
effort is per request: changing it continues the current session, and an explicit
`--effort` or picker choice outlives a profile switch unless the new profile does
not offer it. A profile may declare `reasoning_efforts` to match the model's
accepted values; the picker, `/effort`, and `--effort` then accept only those.

**Session** in the Ctrl-P menu lists the newest sessions under the sessions
directory: working directory, model, and ID. Older valid entries and unreadable
directories are counted in the picker line, never read or listed. Enter resumes
the selected session: its recorded working directory replaces the configured one
and the transcript is reloaded, without running anything or writing to the log.
The same adoption applies to `--session DIR` and to `--session-id ID`, which
resolves one directory name under `$XDG_STATE_HOME/harness/sessions/`. Other
identity mismatches still fail as `SessionConfigMismatch`; a session ID that does
not resolve fails as `UnknownSession` before the terminal changes.

When a policy rule says `ask`, the TUI pauses for a command review:

- Click **Approve once** or press **Ctrl-Y** to execute just that call.
- Click **Deny**, press **Ctrl-N**, or press **Enter** to return a denied result
  to the model and continue the turn. Enter never approves.
- **Esc/Ctrl-C** cancels the turn. **Ctrl-D** exits without approving.

The review shows the call ID, exact command, resolved cwd, shell and timeout.
Control/non-ASCII bytes are escaped so hidden bytes cannot disguise the request.
PgUp/PgDn, arrows and the mouse wheel scroll long requests. Approval is disabled
until all rows have been available for review and the terminal is at least 60×5.
Draft input is preserved while the review takes focus. Pasted data, ordinary
typing and pre-prompt queued input cannot approve. Command expansion in history
is still display-only, not a permission button.

Each answer belongs to one live call; even an identical later command asks again.
There is no allow-always action, remembered permission, or policy-file rewrite.
Recorded approvals are audit data, never authority on reopening. A historical
`approval_required` stop is already closed: submit a new message if you want the
model to request the command again, rather than executing stale history.

Bracketed paste preserves newlines without submitting them. Input is limited to
256 KiB. Drafting while a turn runs is allowed; sending waits until it finishes.
Editing is UTF-8 character-based, not a full grapheme-aware editor. Joined emoji
may wrap conservatively. Terminal size, mouse events and normal exit/cancellation
are handled by Crossterm. Raw mode, cursor, mouse and alternate screen are restored
on ordinary errors and panics; SIGKILL cannot run cleanup.

The UI retains at most 8 MiB/16,384 entries. Layout keeps the latest 20,000 display
rows, with a notice when older rows are hidden; the session log and model context
are not truncated. Binary output is identified rather than rendered. Shell output
uses the existing bounded tail; full output remains in session artifacts.

### XDG files and metadata

| File/directory | Purpose |
| --- | --- |
| `$XDG_CONFIG_HOME/harness/config.json` | Shared settings and named provider/model profiles |
| `$XDG_CONFIG_HOME/harness/tui.json` | Optional status bar settings |
| `$XDG_STATE_HOME/harness/sessions/` | Private sessions, with a fresh random name per launch |
| `$XDG_STATE_HOME/harness/credentials/` | API keys and their bound endpoint origins saved by `harness auth add`; never read into configuration or session data |

Unset, empty or relative XDG variables fall back to `$HOME/.config` and
`$HOME/.local/state`. `--config`, `--session`, `--session-id`, `--profile`, and
`--model` override the respective TUI defaults. Paths inside `config.json`,
**including cwd**, remain relative to that file; set an explicit working
directory for a global config. Nothing automatically reads project configuration
or third-party credentials. Sessions are created on first submission, not merely
by viewing the empty UI. The session path is shown on opening and printed on
exit. Reopening a session validates it without running tools and adopts its
recorded working directory; each submitted turn refreshes the view from its
locked on-disk history. Switching to a profile with a different endpoint, model,
wire, instructions, or shell starts a new session; the old one stays on disk.
Routing-only changes (`extra_body`, credential) continue the current session.

For ChatGPT, `harness auth login` now defaults to the XDG configuration path and
creates the default config directory after confirmation. It also publishes
`tui.json` if absent. Otherwise, place your own inference config at the path above
(see `examples/config.json`), along with a reviewed policy. Missing provider
configuration produces setup instructions, not a guessed model or network request.

`tui.json` is strict version-1 JSON. Start with `examples/tui.json`. Fields may be
reordered or omitted; `"status_bar": []` hides metadata but not activity/errors:

```json
{
  "version": 1,
  "status_bar": ["profile", "context", "cost"],
  "models": {
    "your-exact-model-id": {"context_tokens": 128000}
  }
}
```

- `profile` shows the selected profile's name only; `model` is still accepted as
  the old spelling of this field.
- `context` shows the last response's input plus output tokens and the configured
  token capacity, in thousands (e.g. `context: 1.1k/128k`), never bytes. `?`
  marks unknown usage. This is not a tokenizer estimate of the next request;
  the serialized-request bound below remains the hard wire limit.
- Cost prefers the provider-reported `usage.cost` when every recorded response
  carried one (OpenRouter), shown as `cost: $0.0042`. Otherwise it is a
  session-wide **estimate** from recorded token counts and the selected profile's
  `cost` rates (see Configuration), including cached input when the provider
  reports it. It is not a provider bill or ChatGPT subscription charge; caching
  beyond the reported counts, discounts, and provider-specific billing are not
  modeled. Missing rates, missing usage, a reported cache count with no matching
  rate, mixed cost reporting, or a failed recorded turn show
  `cost: unavailable`, never guessed zero. Reopening recomputes estimates with
  the current rates.
- Settings never alter policy, context limits, credentials or model requests.
  Changes apply on the next launch. No arbitrary templates or shell interpolation.

### Scripted commands

Existing noninteractive interfaces remain explicit:

```text
harness policy check --policy examples/policy.json --command pwd
harness infer --config examples/config.json --request examples/request.json --json
harness run --config examples/config.json --session ./session-001 --prompt "Show the working directory." --json
harness run --config examples/config.json --session ./session-001 --prompt "Explain what you found." --json
harness session inspect ./session-001
```

The example endpoint/model must refer to an existing server. The harness does
not install or serve models. `run` accepts exactly one of `--prompt TEXT`,
`--prompt-file FILE`, or `--stdin`. `infer` takes a normalized JSON request with
`version:1`, 1–256 `messages`, and optional `tools:false`. `tools:true` requires
`--json`: it advertises the shell schema but **never executes** a call.
Both commands accept `--profile NAME` to select a profile, `--model ID` to
override its model, and `--effort VALUE` to override its reasoning effort, for
that invocation only. For an existing session, the effective endpoint and model
must match the recorded session header.

`run` submits one new user message. An absent session directory is created; an
existing session is locked, validated, and continued. Use the same path to
continue, or a new path to start another conversation. There is no implicit
"latest session," resume switch, or retry of the previous turn. Repeating a
prompt submits it again. A turn runs until the model stops calling tools, a call
requires approval, or the run fails; there is no fixed model-request budget.

Continuation requires a closed turn, ordered results for every tool call, and
all referenced artifacts. A closed approval stop or recorded failure can
qualify; success is not required. Busy, empty, damaged, incomplete, or
incompatible existing sessions are rejected without appending a new message or
starting inference/tools. No fallback to a fresh conversation or silent repair.

Endpoint, model, wire, auth mode, resolved cwd/shell paths, and instruction text
must match the session header. (The TUI adopts a resumed session's recorded
working directory before this comparison; `run` uses the configuration as
resolved.) Policy, credential source, transport settings, and resource bounds
come from the current caller configuration. Stored policy paths are provenance
only. Context overflow rejects continuation without dropping history. Conversation
is restored, not files, processes, or approvals. The loader never runs historical
tools; a new model response may request the same command again, subject to current
policy. Recovery and compaction are not implemented.

Messages have `role` (`system`, `user`, `assistant`, `tool`), nullable `content`,
optional `tool_calls`, optional `tool_call_id`, and optional `provider_state`.
Calls use `id`, `type:"function"`, and `function` containing `name` and an
`arguments` JSON string. Only `shell` is supported. Its arguments are required
`command` and `cwd`, plus optional `timeout_ms`. Unknown fields and duplicate
JSON keys fail. Every call must receive a result, in order, before continuing;
IDs cannot be reused within a transcript.

### ChatGPT subscription (experimental)

```text
harness auth login
```

`harness auth login` prompts for the login method and a private auth directory,
then signs in. Creating a configuration is a separate step: `harness config init
--profile NAME --auth-dir DIR` previews paths and requires `yes`, fetches the
account's model catalog, and offers a numbered picker. Without an existing policy
it creates an ask-only policy. Configuration is saved only after model selection;
generated runs allow two model requests. Start with nonexecuting `infer` when
qualifying a provider, or bare `harness` for the TUI.
No browser is automatically opened. Keep printed login URLs/codes private.

Browser login binds only `127.0.0.1`, using registered localhost redirect port
1455 or, if occupied, 1457. Device login works with a remote browser but must be
enabled for the account/workspace. Callback/polling windows are 15 minutes;
individual token exchanges are bounded to 30 seconds. Ctrl-C cancels owned work.

```text
harness auth login --auth-dir /absolute/private/auth --method browser
harness auth login --auth-dir /absolute/private/auth --method device
harness auth status --auth-dir /absolute/private/auth
harness models --auth-dir /absolute/private/auth --json
harness config init --profile chatgpt --auth-dir /absolute/private/auth
```

Explicit login without `--method` uses device authorization. `config init
--profile NAME --auth-dir DIR` reuses the selected login to create or replace that
profile. Discovery failure retains the saved login; no guessed model or API-billing
fallback is used. Catalog membership proves neither entitlement nor successful
inference. Backend model instructions and tool metadata never change the
harness's permissions.

These commands perform real account operations when **you** run them. Tests use
synthetic credentials and owned loopback peers only. The harness never discovers
or imports Codex/OpenCode credentials. It owns only the selected auth directory.
Credentials are unencrypted: mode-0700 directory, mode-0600 files, owner/type/
no-follow checks, stable lock. Keep this directory **outside projects and tool
access**. This is not a keyring, secret sandbox, or remote validity guarantee.
`auth status` reads metadata without refreshing. There is no logout/revocation
command. Explicit login can replace that directory's prior login.

Refresh takes a bounded lock, reloads the winner's record, and durably saves a
`refreshing` marker **before** attempting rotation. Saves sync the file, rename
atomically, and sync the directory. Ambiguous network/save outcomes leave login
unusable until explicit reauthentication. Never remove the marker to force retry.
Account changes and unsupported regional/FedRAMP claims stop. A model 401 is not
retried. Browser/device login and discovery use system trust with no proxy;
inference and its refresh use the configuration's trust/proxy selection.

Setup never overwrites existing files or symlinks. Each publication is atomic
and no-clobber, not a multi-file transaction or power-loss guarantee. A late failure
can leave the reported ask-only policy. EOF or a partial line never confirms.
No credential lock or network operation survives a model-selection prompt.

### Guided setup (OpenAI-compatible endpoints)

Credentials and configuration are separate operations:

```text
harness auth add NAME --endpoint URL
harness config init --profile NAME (--credential NAME | --endpoint URL) --model ID [--extra-body JSON] [--default]
```

`auth add` prompts for the API key on the controlling terminal with echo
disabled — no stdin fallback, so piped input cannot supply a credential — and
stores it under `$XDG_STATE_HOME/harness/credentials/` (mode-0700 directory,
mode-0600 files, one cooperating writer), bound to the endpoint's origin
(scheme, host, port). `URL` is the full request URL, not a base URL: for
OpenRouter, `https://openrouter.ai/api/v1/chat/completions`. HTTPS and loopback
HTTP are accepted; plaintext non-loopback endpoints are refused. It contacts no
provider, so the key is stored unvalidated; re-running replaces the stored key.
Run it once per provider, not once per model. A store file from an incompatible
format is rejected as `UnsupportedCredentialStore`; remove it and re-run
`auth add`.

`config init` prompts for the configuration file (default
`$XDG_CONFIG_HOME/harness/config.json`) and, only when the file is new, an
optional existing policy (blank creates ask-only). It never prompts for a secret.
It adds or replaces one profile and leaves other profiles and shared settings
alone; a new file sets `default` to the written profile, and `--default` promotes
an existing profile. The written entry comes from the command inputs. Replacing a
profile retains the fields this command cannot express (`max_tokens`,
`reasoning_effort`, `reasoning_efforts`, `cost`); `extra_body` is replaced by
`--extra-body` and dropped from that profile when the flag is omitted. With `--credential NAME` the endpoint comes from that store
entry, and the generated profile references the credential; configuration,
sessions, and logs never contain the key. Inference refuses to send a stored key
to another origin (`CredentialEndpointMismatch`); use `api_key_env` for a proxy
that fronts the service at a different host. With `--endpoint URL` the profile
carries no credential, which is the path for local or unauthenticated endpoints.
Adding another provider or model for the same file is another `config init
--profile NAME ...`, and `--profile NAME` selects it at runtime; `--model ID`
overrides the selected profile's model for one invocation. Neither asks for the
key again. Endpoints beginning with `http://` are written with `allow_http`. There
is no `auth list`/`auth forget` verb yet: remove the store file to delete a key.
`config init --profile NAME --auth-dir DIR` instead reuses a ChatGPT login, and
`auth login` alone only acquires those credentials.

### OpenRouter (experimental)

OpenRouter is an OpenAI-compatible Chat Completions endpoint; configure it with
the steps above:

```text
harness auth add openrouter --endpoint https://openrouter.ai/api/v1/chat/completions
harness config init --profile ds-inference-net --credential openrouter \
  --model deepseek/deepseek-v4.1-flash \
  --extra-body '{"provider":{"only":["inference-net"],"allow_fallbacks":false}}'
harness config init --profile ds-novita --credential novita \
  --model deepseek/deepseek-v4.1-flash
```

Model IDs are used verbatim, so routing variants such as `:nitro`, `:floor`, and
`:free`, and presets referenced as `@preset/<slug>`, work without harness
support. Provider routing is available per profile through `extra_body`
(see Configuration):

```json
"extra_body": { "provider": { "only": ["inference-net"], "allow_fallbacks": false } }
```

Use `order` instead of `only` to prefer a provider while keeping fallbacks. Swap
profiles with `--profile ds-inference-net` / `--profile ds-novita`, or with
`/profile` in the TUI. Presets remain an alternative that keeps routing
server-side. `models` fallbacks, web search/plugins, catalog access, and
attribution headers (`HTTP-Referer`, `X-OpenRouter-Title`) are not implemented.

For `api_key_env` instead of the store, start from `examples/config.openrouter.json`:

```json
{
  "profiles": {
    "openrouter": {
      "endpoint": "https://openrouter.ai/api/v1/chat/completions",
      "model": "anthropic/claude-sonnet-4",
      "api_key_env": "OPENROUTER_API_KEY",
      "reasoning_efforts": ["default", "low", "medium", "high"]
    }
  },
  "policy": "policy.json",
  "cwd": ".."
}
```

Set `OPENROUTER_API_KEY` before launching, or supply it through a wrapper that
reads it from your password manager. Model IDs are used verbatim, so routing
variants such as `:nitro`, `:floor`, and `:free` work without further support.

Reasoning-model streams are accepted; the trace streams dim above the answer in
the TUI (and as provisional `reasoning` events under `--json`), is recorded with
the assistant message, and is echoed back on later requests for the same
conversation, so models that require their reasoning to be preserved keep it.
Reasoning effort is selectable per profile
(`reasoning_effort`), per invocation (`--effort`), or in the TUI picker; declare
`reasoning_efforts` to match the model's accepted values. Provider-reported
`usage.cost` is shown when every recorded response reports it; otherwise set the
profile's `cost` block for an estimate. Provider routing preferences, model
fallbacks, web search and plugins, the OpenRouter catalog, and attribution
headers (`HTTP-Referer`, `X-OpenRouter-Title`) are not implemented.

## Configuration

Strict JSON: one `profiles` object with at least one named profile, each with a
complete `endpoint` and an explicit `model`. Shared settings stay at the top
level; `run` also requires `policy`. Paths resolve relative to the config; CLI
paths resolve relative to invocation cwd. Tool cwd resolves from configured cwd,
lexically, not as a containment restriction.

`--profile NAME` selects a profile. Without it, `default` applies, or the only
profile when there is exactly one. Several profiles without a `default` fail as
`MissingProfile`; a requested or defaulted name that does not exist fails as
`UnknownProfile`. Profile names use the credential-name alphabet (letters,
digits, `-`, `_`, `.`; up to 64 bytes). Unknown fields are rejected, including
provider fields at the top level. `--model ID` still overrides the selected
profile's model for that invocation.

Shared top-level fields:

- `cwd` (default `.`), `shell` (default `/bin/bash`, otherwise `/bin/sh`),
  `instructions` (rendered UTF-8 file), `policy`, `ca_file`.
- `allow_http` (default false); credential-bearing non-loopback HTTP also needs
  `allow_http_credentials`. HTTP emits a warning.
- `proxy_env` (default false): explicitly enables Reqwest's environment proxy
  handling, including its `NO_PROXY` behavior. Broad proxy coverage is unqualified.
- `retry_max` (default 0, maximum 8): automatic retries after the first attempt,
  only for transient faults. `retry_base_ms` (default 500, 1–60000) is the first
  backoff delay; each further retry doubles it, capped by `retry_max_ms`
  (default 8000, between `retry_base_ms` and 600000). Retries stop once any
  content or reasoning has been emitted, so streamed output is never duplicated;
  the provider may still bill a failed attempt even though it reports no usage,
  so the recorded cost is a lower bound whenever a turn retried or failed.
- Resource bounds listed below.

Per-profile fields:

- `endpoint` and `model` (required).
- `wire`: `chat_completions` (default) or `openai_responses`.
- `api_key_env`: caller-owned environment variable name; never written to logs.
- `credential`: name in the private credential store (see `harness auth add`).
  The endpoint must share the stored entry's origin; inference refuses to send
  the key elsewhere (`CredentialEndpointMismatch`). Mutually exclusive with
  `api_key_env` and `auth_dir`; plaintext non-loopback HTTP requires
  `allow_http_credentials` here too.
- `auth_dir`: owned ChatGPT credentials. Requires Responses and exactly
  `https://chatgpt.com/backend-api/codex/responses`; cannot combine with an API
  key, HTTP allowances, `max_tokens`, or `extra_body`.
- `max_tokens`: optional response cap, 1–65536.
- `reasoning_effort`: optional `default` (`off` is an accepted alias), `none`,
  `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`. `default` (or omitting
  the field) sends nothing; `none` is an explicit disable and may be rejected by
  models with mandatory reasoning. Chat Completions sends `reasoning_effort`;
  Responses sends `reasoning: {"effort": ...}`. `--effort VALUE` overrides the
  profile for one invocation; the TUI picker overrides it until exit, and a
  profile switch drops an override the new profile does not offer. It is not part
  of session identity.
- `reasoning_efforts`: optional non-empty subset of the values above, in picker
  order. When present it is the allowlist for `reasoning_effort`, `--effort`,
  `/effort`, and the picker; when absent all eight values are offered. Use it to
  match the model (OpenRouter advertises `reasoning.supported_efforts` per
  model).
- `cost`: optional local rates for the TUI estimate, used only when the provider
  reports no `usage.cost`. `input_usd_per_million` and
  `output_usd_per_million` are required together; `cache_read_usd_per_million`
  and `cache_write_usd_per_million` are optional. Rates are finite and
  0–1000000. A reported cache count with no matching rate makes the estimate
  unavailable rather than mispriced. Illustrative shape, not a price catalog:
  `{"input_usd_per_million": 1.0, "output_usd_per_million": 2.0, "cache_read_usd_per_million": 0.1}`.
- `extra_body`: JSON object (≤ 4 KiB, ≤ 64-byte keys) merged into the wire
  request body. `config init --extra-body JSON` writes it; it can also be added
  by editing the file. Keys harness writes itself are rejected (`model`,
  `messages`, `stream`, `stream_options`, `max_tokens`, `tools`,
  `reasoning_effort`; Responses equivalents including `reasoning`). Harness
  validates shape and bounds, not provider semantics.
  Example OpenRouter provider pin:
  `{"provider": {"only": ["inference-net"], "allow_fallbacks": false}}`.

HTTPS verifies hostnames and system roots, or exclusively the supplied CA bundle.
Endpoint user-info, query strings, and fragments are rejected. Redirects are
disabled, and inference retries are off by default. `retry_max` opts into
bounded retries of transient faults only: transport failures, streams that end
before their terminal event, and HTTP 408/425/429/5xx. Each retry re-sends the
same prepared request after a growing, bounded delay; a retry never follows
emitted content or reasoning, so streamed output cannot duplicate. Every attempt
is a separate provider request and is billed like any other. There is no
model/endpoint guessing, provider failover, account fallback, or implicit switch
to API billing.

## Policy and execution

Policy JSON has `version:1`, explicit `fallback`, and ordered `fragments`, each
with a unique `name` and `rules` (`pattern`, `action`). First match wins; actions
are `allow`, `ask`, and `deny`. No discovery, includes, or model-owned policy.

Patterns use [regex-lite syntax](https://docs.rs/regex-lite/0.1.9/regex_lite/#syntax),
**not PCRE2**. They search UTF-8 strings; `.` matches a character, not a byte.
Character classes/case folding are ASCII-oriented. `\A…\z` matches the entire
command. `$` does not implicitly match before a final newline. Backreferences,
lookaround, and Unicode property classes are unsupported. Invalid or oversized
patterns reject the whole policy before inference/spawn; never skip a bad rule.

In the TUI, `ask` waits for approve-once/deny. In headless `run`, it stops without
prompting or spawning, reports the exact command/cwd/shell, and reconciles later
calls as not executed (`approval_required`, exit 4). `deny` always becomes
model-visible data and cannot be overridden by the approval UI.

The policy and child environment are snapshotted for each turn; policy-file edits
apply on the next turn, not to an already waiting call. The prepared command,
cwd, shell, timeout and environment stay fixed during approval. The original
`ask` decision and a per-call `approval` (`allow_once`, `deny`, or `cancelled`)
are appended before execution; persistence failure never grants permission.
Cancellation or UI closure leaves waiting/later commands unexecuted. This does
not freeze filesystem contents or shell/script executables while you review.

Policy sees only command text: it cannot inspect scripts, descendants, files,
privileges, or side effects. **It is not a sandbox.**

Each approved command runs serially in a fresh non-login shell with `-c`, null
stdin, explicit cwd, and merged stdout/stderr. The selected credential variable,
known provider key variables, proxy variables, `BASH_ENV`, and `ENV` are removed
from the child environment. Other secrets and files remain accessible.
`HARNESS_SESSION_DIR` and `HARNESS_ARTIFACT_DIR` identify the session.

The harness retains the child identity until process-group TERM, 200 ms grace,
KILL, and reap; normal shell exit also cleans background descendants. Remaining
capture draining has a one-second ordinary deadline. Escaped descendants and
stalled DNS/kernel/filesystem operations remain best-effort boundaries.

## Streams, artifacts, and limits

Human output streams assistant text with terminal control characters escaped;
diagnostics use stderr. `--json` produces version-1 JSONL events: `accepted`,
provisional `delta`, provisional `reasoning` (trace; recorded for chat
continuation, omitted from plain text output), `assistant`, `approval_required`, `tool`, `transport_error`,
and `final`. `accepted.continued` distinguishes a new session from an existing
conversation. A delta is not completion. Only a complete, valid **whole batch**
may reach policy/execution.

Chat requires an accepted finish reason and `[DONE]`. Responses requires created,
added/done item lifecycles and `response.completed`. EOF is not proof. A stream
that ends before its terminal event fails as `IncompleteStream`; a terminal
event that is semantically incomplete (provider truncation or refusal, or an
unsupported finish reason) fails as `IncompleteResponse`. Only
`IncompleteStream` is a transient fault eligible for `retry_max`.
Calls, IDs, streamed/final arguments, and terminal snapshots are checked before execution.
Chat requests include `stream_options.include_usage:true`; a compatible server may
still omit usage, in which case the TUI does not estimate cost. A reported
`usage.cost` is recorded in the session and preferred over profile rate
estimates; reported cache token counts (`prompt_tokens_details` /
`input_tokens_details`) are recorded and priced only when matching rates exist.
Responses stores opaque output items in `provider_state:{wire,output}`. Preserve
the returned assistant message unchanged for continuation; replay is checked
against normalized text/calls and cannot be sent to Chat. A Chat reasoning trace
is recorded with the assistant message and echoed back on later requests;
Responses reasoning stays inside the opaque replay and is never split out. Provider built-in tools,
images/audio, and cross-wire history conversion are unsupported. Usage is null
when unknown.

| Bound | Default / maximum |
| --- | --- |
| `retry_max` / backoff | 0 / 8 retries; 1–600000 ms, capped per retry |
| `max_tokens` | Chat 4096 / 65536; optional for API/local Responses; forbidden for ChatGPT auth |
| `request_timeout_ms` | 120000 / 600000 |
| `command_timeout_ms` | 60000 / 300000; tool override up to 300000 |
| Prompt / instructions / infer input | 256 KiB / 256 KiB / 1 MiB |
| Serialized request / response wire | 4 MiB / 16 MiB |
| SSE event | Chat 256 KiB; Responses 2 MiB |
| Assistant text / Responses replay | 1 MiB / 2 MiB, 64 items |
| Calls / call arguments / command / tool cwd | 16 / 64 KiB / 8192 bytes / 4096 bytes |
| Policy / fragments / rules | 1 MiB / 64 / 256 |
| Pattern / approximate compiled regex / nesting | 8192 bytes / 128 KiB / 64 |
| Command artifact / model-visible tail | 16 MiB / 64 KiB |
| Catalog | 2 MiB / 256 entries, 30-second request, no persistent cache |
| JSON nesting / session record | 64 / 16 MiB |
| Session history | 64 MiB / 16384 records, including metadata |

Bounds are operational mechanisms, not exact RSS or wall-clock guarantees.
Request timers do not impose deadlines on every blocking consumer/filesystem
operation. Ordinary stdout-pipe cancellation is tested; hard OS/TTY stalls remain
outside that guarantee.
Allocation failure follows Rust's ordinary process-abort behavior. Regex matching
has an `O(pattern size × input size)` worst-case bound, not PCRE2 step budgets.

Output is spooled immediately into private `tool-N.bin` artifacts. The model gets
only the tail, omitted-byte count, and artifact name; invalid UTF-8 tails use
base64. Overflow stops the producer and run. Nonzero command exit/signal is data;
timeouts, cancellation, capture/spawn/cleanup failures halt the run.

Sessions use mode-0700 directories and mode-0600 JSONL logs/artifacts, with one
cooperating writer locked throughout validation and the new turn. Append failure
poisons the writer; no later record follows a known partial write. Ordinary logs
are not fsync-backed transactions and do not provide exactly-once execution. A
missing result never proves a command did not run. Artifact numbering continues
across turns; exclusive creation never overwrites a file. A collision stops the
attempted execution rather than replacing the artifact.

The header records the initial system instructions. Each turn starts with a user
message and ends with a `final` record; a following user message starts the next
turn. Partial response records remain diagnostic data, never replayable assistant
messages. Responses output items, including opaque encrypted reasoning, are
validated against normalized messages and preserved unchanged for replay.

Inspection and continuation share the same streaming log validator. Inspection
uses a read lock and discards message bodies after validation. It reports closed
turn count, recorded `responses`, failed requests (`failures`), missing
header/results/artifacts/final record, and incomplete tails, plus a
`usage` summary (`prompt`, `completion`, `cached`, `cache_write`, `complete`,
`reported_cost_usd`, and `provider_cost_usd`). `reported_cost_usd` sums the
provider-reported costs of the responses that reported one; it is a lower bound
when `complete` is false and null when nothing reported cost.
`provider_cost_usd` is non-null only when every recorded response reported cost.
Inspection executes nothing and loads no credentials/policy.
`history_complete` describes
log structure and artifact presence, not current configuration, context capacity,
provider readiness, or unchanged artifact contents. Corrupt interior records fail;
inspection never repairs or prunes. Continuation retains only bounded active
context. History limits apply to reading and appending; exhausting a limit during
a turn can leave an incomplete session, not an automatically recoverable one.

| Exit | Meaning |
| --- | --- |
| 0 | Completed, or policy allow |
| 1 | Validation, protocol, transport, storage, or operational failure |
| 2 | Invalid invocation |
| 3 | Policy check denied |
| 4 | Approval required |
| 130 | Observed cancellation |

Required output failures are non-success. During headless prompt input,
signals retain ordinary OS termination. No recovery, compaction, persistent shell,
telemetry, automatic updates, or automatic deletion of session data is implemented.
Existing sessions belong to their owner until explicitly removed.
