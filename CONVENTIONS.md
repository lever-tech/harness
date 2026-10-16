# Engineering rules

An auditable, resource-light agent. Suckless-inspired: small scope, direct code,
ordinary interfaces. Fewer mechanisms, never weaker guarantees. Every feature
must justify its code, context, and maintenance cost.

- Scope: inference, controlled execution, conversation continuity. The model
  tools are `shell`, which hands its text as one last argument to the
  configured `environment` (a shell by default, or ssh, a container, any
  program), `mcp`, a stdio MCP client that only uses tools, and `agent`,
  which runs a child: a session of its own with its own profile, in its
  parent's directory; `view` is how stdout becomes a file, and lh never reads
  a file the model names. The key command, policy programs, MCP servers, and
  snippets always run locally. A session's directory is fixed when it starts.
  Everything else (editing, search, model serving) is a separate program,
  composed through files, streams, and exit codes.
- One workflow over overlapping options. Configuration is validated data.
  The UI remembers the profile and effort from the newest session's log, not
  from a file of its own; config `default` always outranks it, and it never
  reaches a script.
- Minimal, complete API: unify same-meaning operations, separate different
  effects, no implicit state. Redesign when a clearly better design exists.
- Concrete types, narrow modules, explicit state, owned resources, RAII. No
  registries, factories, speculative traits, plugins, daemons, or widget or
  async app frameworks. HTTP is a small blocking client on `std::net`.
- A trait needs two real users; prefer std's `Read`, `Write`, and `BufRead`.
  Module edges point down: `file`, `text`, and `json` know nothing above them.
- One concept per file. A module that grows splits into private child files
  behind the same paths. `lib.rs` is the module map. Unit tests sit with the
  code they test; `tests/` only runs the built binary, plus `spawn.rs`, which
  needs a process of its own. The binary tests take `LH_BIN`, so they can
  check another build, such as the release one.
- One definition of validity. Parse into types that reject bad values, so
  errors name their line. A writer applies a record before writing it, so
  every log it writes loads; a change that makes old logs invalid bumps the
  session version.
- Keep the provider's cache: each request extends the one before byte for
  byte. Only the user's edits change the past, and compaction only deletes.
  Anything that changes the cached prefix (tools, instructions, earlier
  messages) is an explicit user action, and lh shows its cost first.
- A provider or wire is supported only once live requests qualify it; mock
  tests are not qualification. No consumer-token workarounds beyond the
  documented ChatGPT login, no silent history conversion, no billing fallback.
- The compaction prompt (`src/prompts/compact.md`) was tuned by a seeded eval
  (2026-10-02): it copies the user's rules and facts from the earlier summary
  unchanged, one per line with exact values, trusts that summary, and says it
  is not the user's. Change its rules only after a new eval.
- A grammar lives in its help text: CLI usage lines and the TUI help are
  parsed, not repeated in tables.
- Keep token refresh, session append, and `init` writes separate: their
  guarantees differ.
- One log per session holds the conversation and the facts about it
  (`frame`, `started`, `attempt`, `done`, `settings`), read by people and
  agents with `jq`; `--json` prints the same records. Totals are folds over
  it, never stored. It never holds a key, a provider's error body, or a header
  but a failure's request ID. What the model sees is fixed by the log: the header
  fixes the endpoint and wire, and every request carries the newest `frame`
  (model, effort, `max_tokens`, instructions, tools, `extra_body`,
  `cache_ttl`), written when a session starts and only on an explicit change:
  a profile switch, `:effort`, an edit of the instructions, or applying a
  changed config. How commands run follows the config each turn: rules,
  environment, key, limits, timeouts, retries, and compaction. Never let a
  config edit change a request on its own; warn and wait to be applied.
- The UI is inline: the terminal owns scrollback, search, and copy. Keep its
  logic in plain state (`ui/state.rs`: keys in, lines out; `ui/prompt.rs`: one
  text buffer) tested without a terminal; pty tests cover only what needs one.
  The prompt only takes typing and undo; real editing is `$EDITOR`'s job. Commands
  have one form: a prompt that starts with `:`. A snippet expands in the
  buffer on Tab, never on send: nothing rewrites a prompt the user sent. The
  UI has four colors, picked by role (`ui/line.rs` `Style`); add a role
  before a color. `ui/palette.rs` reads NO_COLOR and COLORTERM once; tests
  pass their values in, and a binary test sets or removes both. A session's
  own name is a `settings` record: a rename must change no message and no
  request.
- No placeholder, ever. Anything shown is real: the line that opens a session
  carries the program, its version, and that session's id, glyphs and all
  (`lib.rs` `NAME`); the name reads in the foreground, the session in secondary.
- One wording. Counts put the number first (`850 in`, `4 lines`,
  `1.1k/10k ctx`); names and states put the name first (`profile work`,
  `exit 1`). ` · ` in secondary separates parts, `, ` items in a part, `: ` a
  detail.
  Tokens go through `tokens`, times through `duration`, costs through `dollars`,
  counted words through `plural`; zero parts are left out. UI lines are
  lowercase fragments, CLI output is sentences, and a stderr message starts
  with `lh: `. `~` marks a number the harness worked out. A failure shows its
  error name, then the facts that locate it: indented `label: value` lines on
  stderr, ` · ` parts on one line elsewhere. Spell it `cancelled`. Commands are
  not echoed; one that changes a setting confirms it with a note `name value`.
- Validate external data with errors; assert only internal invariants. Bound
  every retained buffer and operation, and test each limit.
- Never leak credentials through errors, logs, argv, or child environments.
  An error's detail travels only as a `Fact` (`error.rs`): typed paths, fields,
  numbers, and hosts. The only outside text is the parser's reason and quoted
  line from a file the user wrote, the provider's bounded message, a policy
  program's deny reason (its stderr, cut to 1 KiB), and its request ID (128
  bytes at most, of letters, digits, and `-_.:`). Add a
  fact where the cause is known, in shared functions, not per call site.
- One `policy` decides every tool call: per tool, regexes over the call's
  whole text, the last match winning, and no match asking. A tool's rules
  never apply to another's. A profile shows MCP servers and tools; a hidden
  tool reads as one that does not exist, and listing or reading a tool is
  never gated. A server gets the commands' scrubbed environment plus the
  names its config lists, never a value from the config. Server hints
  (`readOnlyHint`) never decide policy.
- Choose dependencies by whole-system cost: a small protocol or table written
  here can beat a crate tree. Never write your own TLS, DNS, JSON, crypto, or
  regex engine. A data table names its source and rule.
- `cargo fmt`, Clippy clean, direct control flow.
- Test failures, interruptions, and cleanup, not only success. Tests stay
  offline, with synthetic secrets.
- Test parsers and stateful code with seeded random input against a simple
  model (`test_support::fuzz`): input split at every point, damaged input,
  and every limit. An operation that fails changes nothing; check that too.
  Plant a bug once to see the test catch it.
- Tests never wait on real time. Time limits, delays, and timestamps read
  `clock::Clock`, which a test moves; a test waits for an event, never for a
  duration. Only how often a loop looks again, and the guard that fails a hung
  test, are real time. A test command that moves the clock `exec`s what
  follows: a process forked as the stop signal goes out can miss it, and on a
  test clock the grace period waits for it.
- Finish a change with diff review, formatter, Clippy, tests, and a note of what
  was not verified.
- Ask before fetching, installing, live account actions, publishing, or
  destructive changes.
- Formats and CLI may change without compatibility shims; document behavior
  honestly.
- Build nothing speculative (queues, multiple clients) without a real workflow
  that needs it. A child is a session the `agent` tool runs, with its own
  profile; the approval queue is the only queue.
