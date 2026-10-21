# Engineering rules

- Every feature must justify its cost. Build nothing speculative.
- Scope: inference, controlled execution, conversation continuity. Tools:
  `shell`, `mcp` (stdio, tools only), `agent`. All else is another program.
- The key command, policy programs, MCP servers, and snippets run locally.
- A session's directory is fixed when it starts.
- One workflow over overlapping options. Minimal API, no implicit state.
- User-facing times are in seconds. A setting nobody tunes is a constant.
- The config picks the profile, for the UI and scripts alike; the UI
  remembers only the effort from the newest log.
- Concrete types, owned resources; no registries, plugins, daemons, or
  frameworks. A trait needs two real users.
- Module edges point down. One concept per file. `lib.rs` is the module map.
- Unit tests sit with their code; `tests/` runs the built binary.
- Parse into types that reject bad values. Check a record before writing it.
- Formats change without shims; invalidating old logs bumps the session
  version.
- Each request extends the last byte for byte. Only explicit user actions
  change the past or the frame, cost shown first; a config edit never does.
- Compaction only deletes.
- A provider or wire is supported only once live requests qualify it.
- No silent history conversion, billing fallback, or consumer-token
  workaround beyond the ChatGPT login.
- Change the compaction prompt's rules only after a new seeded eval.
- A grammar lives in its help text, not in tables; each front end says what
  it does with every command, and a test holds the two together.
- One event schema, one `:` grammar, one log format: a second front end
  renders what the first one already reports, and unknown events generically.
- A view of a session reads its log: a turn in flight shows from the
  `Started` record it left, and `busy` says whether it still runs.
- Token refresh, session append, and `init` writes stay separate.
- One log per session, read with `jq`; totals are folds over it.
- Extra tracing is local, opt-in, metadata-only, and outside provider frames.
  Reuse recorded evidence before adding fields; never log secrets or bodies.
- UI logic is plain state, tested without a terminal. Editing is `$EDITOR`'s.
- Snippets expand on Tab, never on send. Renaming changes no request.
- UI colors are roles; add a role before a color.
- A choice is picked from a list the typed text filters; text that matches
  one choice acts at once. An action with a cost asks y/n first.
- The transcript stays quiet: calls are secondary `$` rows, wrapped to the
  width; user, reply, and call blocks are separated by one blank line;
  thinking is never shown, and what the turn does sits on its last line.
- Nothing shown is a placeholder. Counts put the number first.
- Validate external data with errors; assert only invariants.
- Bound every buffer and operation; test each limit.
- Credentials never leak through errors, logs, argv, or child environments.
- One `policy` decides every call: whole-text regexes, last match wins, none
  matches asks. Server hints never decide.
- Never write your own TLS, DNS, JSON, crypto, or regex engine. Pick
  dependencies by whole-system cost.
- A data table names its source and rule.
- `cargo fmt`, Clippy clean, direct control flow.
- Tests are offline, seeded, with synthetic secrets, and never wait on real
  time. Test failures and cleanup; a failed operation changes nothing.
- A test's child is a program the suite ships; a test that needs a shell names
  it, and skips with the reason when it is missing.
- Plant a bug once to see the test catch it.
- Finish with diff review, fmt, Clippy, tests, and what was not verified.
- Ask before fetching, installing, live account actions, publishing, or
  destructive changes.
- The README says what a user needs to act, not every edge case; details
  live in `--help`, the commented default config, and error names.
