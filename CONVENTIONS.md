# Engineering rules

- Every feature must justify its cost. Build nothing speculative.
- Scope: inference, controlled execution, conversation continuity. Tools:
  `shell`, `mcp` (stdio, tools only), `agent`. All else is another program.
- The key command, policy programs, MCP servers, and snippets run locally.
- A session records the launcher its commands run through; only explicit user
  action changes it, never a profile or config edit: `/environment` for one
  session, `/profile` for the profile's. A launcher is a program and its
  arguments, with the command appended last, and lh learns no directory syntax:
  a place is a word in the launcher, and a profile is a place. A command runs
  in the directory of the `lh` process that submitted it.
- One workflow over overlapping options. Minimal API; no implicit state
  beyond the shared runtime and documented config/session state.
- User-facing times are in seconds. A setting nobody tunes is a constant.
- The config picks the profile, for the UI and scripts alike; the UI
  remembers only the effort from the newest log.
- Concrete types, owned resources; no generic registries, plugins, or frameworks.
  One automatically started local runtime per state root and build, named for
  its executable's bytes, one owner per canonical session. A newer build
  starts beside an older runtime that still holds views instead of replacing
  or refusing it. It exits without views, accepted work or explicitly enabled
  persistent network entry. No internal service supervisor or automatic
  service installation. A trait needs two real users.
- Module edges point down. One concept per file. `lib.rs` is the module map.
- Unit tests sit with their code; `tests/` runs the built binary. A binary
  scenario is a table in `tests/scenarios/`: scripted replies, steps, and the
  requests, records and results it must end with.
- Parse into types that reject bad values. Check a record before writing it.
- A session log has one writer, its `Journal`: it holds the file and its
  lock, writes, then syncs (`file::sync`: fdatasync on Linux, fsync
  elsewhere). History checks a record before the write and applies it,
  infallibly, after; a failed write or sync marks the journal failed and it
  writes nothing more. The journal lock is innermost: no runtime lock is held
  across disk, network, output or a child.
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
- The config manual is `crates/lh-config/src/config.md`, printed by `lh config help`. Its field
  reference is generated from `Layer` itself: a field's doc comment is its row,
  its type says what it takes (`Accepts`), and the layer that may set it comes
  from `FILE_ONLY` and `PROFILE_ONLY`. A field without a doc comment does not
  compile, and a type without `Accepts` does not either.
- One page, from the same text: `lh --man` prints the commands and that manual
  as roff, and the build captures what the binary prints as `lh.1`, so no page
  is kept here and none can fall behind.
- One event schema, one `:` grammar, one log format: a second front end
  renders what the first one already reports, and unknown events generically.
- A view of a session reads its log: a turn in flight shows from the
  `Started` record it left, and status says whether it still runs (the
  runtime's `busy`; the log's lock only for a writer outside the runtime).
- Token refresh, session append, and `init` writes stay separate.
- One log per session, read with `jq`; totals are folds over it.
- Extra tracing is local, opt-in, metadata-only, and outside provider frames.
  Reuse recorded evidence before adding fields; never log secrets or bodies.
- One portable front end state: `lh_front::Core` is the session, `Local` is the
  screen, and `View` is one view of the pair. Both the terminal and the page
  fold the same `Event`/`AuthorityEvent`; a second renderer paints a `Scene` and
  never reimplements a row, a count, an approval, or a status line.
- The portable core does no I/O, reads no clock, and holds no path or secret.
  Time arrives in a message or a `Moment`; work that needs the host leaves as a
  correlated `Cmd` and comes back as a `Reply`. Every fold matches every known
  variant: no wildcard arm hides a new event.
- A `Scene` is a monospace frame at a size, not CSS-reflowable text. The host
  may choose the font and the colors; the core chooses every cell, span,
  block, cursor, hit, and row key. Width changes rebuild the local wrap cache.
- The transcript is a document, not a screen: `Core` keeps one window of
  logical rows (`Row`, `RowKind`, `Spacing`, `Link`) unwrapped, and width
  lives only in projections. `grid` wraps, clips, expands a rule and boxes a
  table for the terminal; the page groups the same rows into elements. Ingest
  never clips and never knows a width, so a rotation costs the core nothing.
- The window has one owner, `Core`: ids, `window_first`, the byte budget, the
  trim, and the D19 read back (`prepend`, `retract`, `start`, `done`). `Local`
  keeps the screen: the wrap cache, scroll, the picker, the banner's rows. A
  page reads rows and a state packet, never a frame; a terminal reads the
  frame. `gen` moves on a rebuild and `live_gen` on any change to the
  streaming block: the page drops elements on the first and re-sends nothing
  on the second unless it moved. Rows the budget drops are counted in one
  note at the window's top, `earlier`, never a row of the window. A click
  names a row by its id, through the frame that drew it, never by its text.
- A page owns no word of its own. Every label, count, kind, phase, route,
  prompt, picker item and approval line comes from the core; a page-side
  command list, a page sentence about the session, or a cost gate is a second
  owner and fails `scripts/web-lint.mjs`. Only RGB config colours reach CSS:
  a palette index belongs to the terminal that draws it.
- The browser textarea is the editing authority for local typing. It sends a
  byte-range `TextEdit`; the core is the authority for programmatic changes
  and the page applies those with `setRangeText`, never by replacing the value
  under the user's caret. IME composition is never routed through the core.
- A lent surface blocks painting, never the fold: approvals and worker
  messages queue while the editor or pager is open. When it returns, the host
  clears the key decoder, scroll, and wrap caches, asks for a full repaint, and
  resumes folding. A view that cannot borrow the screen keeps its state.
- The WASM boundary is the C ABI in `lh-wasm`, not `wasm-bindgen`. The module
  stays under 1 MiB raw and 350 KiB gzip; the size check names the artifact.
- UI logic is plain state, tested without a terminal. Editing is `$EDITOR`'s.
- Snippets expand on Tab, never on send. Renaming changes no request.
- UI colors are roles; add a role before a color.
- A choice is picked from a list the typed text filters; text that matches
  one choice acts at once. An action with a cost asks y/n first.
- Enter on the palette runs the command it names and leaves the draft as it
  was before the palette opened: the letters that filtered it leave with the
  list. Tab fills it in. A draft the user wrote is never spent by a command.
- A command is typed by its name or by an alias of it, and parses to one
  canonical name: an alias carries no behaviour of its own. An alias is a name
  of 1 to 32 letters, digits, `-` and `_`, starting with a letter or a digit,
  that no command holds, and it names a command the help lists.
- A session's files are never deleted by a command: `/remove` writes the
  `.removed` marker that hides the session and its children, and `/session`
  stops listing them. A session that ended and was not opened since gets the
  `.seen` marker when opened, and the picker puts what runs, then what
  finished unseen, first, marked `⢄` and `✓`.
- The transcript stays quiet: calls are single secondary `$` lines with
  inline metadata, left to the terminal to wrap without hanging indents or
  spacing of their own; a user message, and a call block, are set apart by one
  blank line; a running call shows a spinner in place of `$`, and a running
  `agent` call turns through `AGENT_FRAMES` while every other runs through
  `FRAMES`, so a row that waits on an agent never reads as a call that runs. A call block —
  the calls and the `Thinking Ns` rows between them — folds into one row when
  a row the user can read follows it, and stands folded until a click on that
  row opens it; a block that held a failed call keeps the accent, so folding
  never hides one. The row is `▸ 3 calls · 1.2s · <last label>`, `▾` when
  open. Model activity shows only `requested` before the first output,
  `generating` afterward, `tooling` while the calls it made run, and
  `agenting` while one of them waits on a child, never during a retry.
- The terminal UI takes the alternate screen and writes every row of it each
  frame, so nothing reaches the terminal's own scrollback and a row the
  conversation drops leaves the screen with it. The banner is the transcript's
  first rows: a logo three rows tall, drawn from half blocks, with the program
  and its version, the session's name and id, and its launcher on the rows
  beside it when the screen fits them, a blank row over and under it and two
  cells clear at each side; else the same facts on one row at the left edge,
  as the name's own glyphs, `lh · <name> · <id> · environment <launcher>`. The
  name is left out when the session has none. The input is pinned under the
  transcript, never after it. A frame is one write: it opens with the mark
  that tells two frames apart and ends where the cursor is, or with the hide
  that says it has none, and nothing hides the cursor before the paint, since
  a hide the terminal reads on its own leaves the cursor gone for a render and
  a running turn repaints forty times a second.
  One strip sits above the input's top rule: the question an approval waits on,
  drawn there with its keys and never in the transcript; a question cut to
  the room ends with `… N more rows · v shows the whole call`, and `v` lends
  the pager the whole call, then the
  running children, one row each as `<agent spinner> <name> · <activity> ·
  <time>`, the spinner secondary and a click on the row opening that child,
  then the badge `↓ latest message · <key>` while the reader is scrolled back:
  its own piece, the secondary colour behind foreground words, as wide as the
  words and no wider. The top rule carries the turn's phase three cells in, as in
  `───⢄ generating 12s`, and the bottom rule the session's name, or its id, at
  its right end; both rules and the phase are the accent, and the typed prompt
  between them is not. The prompt's rows cap at half the screen or three,
  whichever is more, and a longer prompt counts the rows out of sight on the
  middle of the rules around it, `↑ N more` above and `↓ N more` below, one
  column for both. A picker opens under the bottom rule, and the status line
  under that.
- A turn ends here when its live file has said so and its `Done` is read:
  until then the view holds its run, and a prompt is checked against it.
- The reader scrolls with the keys HELP names, and the offset counts back
  from the newest row, so a turn that keeps writing moves nothing that is
  being read. Rows leave the view past 16 MiB and are read back from the log a
  chunk of 2 MiB at a time, each chunk cut at a message so it folds as a whole
  file folds, and a chunk joins the one after it with one blank row. A session
  opens with the records its log's tail holds; `/rewind`, an editor edit, a
  switch and a new width repaint the screen from the log.
- A user message fills its rows to the screen's width, blank rows inside it
  alike, so it reads as a rectangle; one blank row sets it apart from the
  reply.
- Nothing shown is a placeholder. Counts put the number first.
- Reply text loses its Markdown markers and gains color: a fence keeps its
  backticks in the secondary color and its tag as written, and shows its
  content in the foreground color unparsed, a list's marker takes the accent,
  a table is laid out as a closed box as wide as the screen, its header bold
  and every row parted from the next by a rule, its cells wrapped inside their
  columns rather than clipped, a quote and indented code are secondary, a rule
  is one row, a heading takes the accent for its whole row, and a setext
  underline makes the row above it a heading. Only two things stay
  deliberately visible, a heading's `#`s, which name its level in the
  transcript and in a copy, and a link's URL, which follows the text that
  names it and which a terminal that takes OSC 8 makes clickable.
- Text wraps between words, never through one, and a row that starts indented
  hangs its later rows under its first word; a word wider than the row is cut.
  A table cell wraps by that same rule, so a table keeps its borders at every
  width, however narrow the screen.
- Validate external data with errors; assert only invariants.
- Bound every buffer, request, tool call, retry sequence and transport wait;
  test each limit. Pending approval is a user-input boundary, never permission
  to run a call without an answer.
- No wakeups without a cause. A loop sleeps on what it serves (a socket, a
  wake pipe, a runtime watch) until it has input or its next due moment; it
  never wakes on an interval to look again. A view's watch is answered by a
  change, by its own wake, or unchanged after `WATCH`.
- Losing views does not cancel accepted work. Continue until a final answer,
  user-input boundary, terminal failure or explicit cancellation. Do not invent
  whole-task time or attempt caps. A view cancels only what its own runtime
  owns: a turn another lh process runs is named, never shown as cancelled.
- Credentials never leak through errors, logs, argv, or child environments.
- Shared sessions support ordinary host execution; isolation is optional.
  Host-executed commands are trusted with the user's access, including local
  credentials and control channels. Policy is not a tamper-proof barrier
  against that code; private sockets separate OS users, not same-user tools.
  Keep local control private. External login/TLS must not be bypassable by
  untrusted network clients through direct backend access.
- One `policy` decides every call: whole-text regexes, last match wins, none
  matches asks. Server hints never decide. A program rule reads the call as
  JSON: `tool`, `text`, `profile`, the launcher as `environment`, and per
  call `arguments`, `input`, or a child's `name` and `prompt`. A reply's
  calls are all decided before the first runs, and nothing starts for a call
  policy has not allowed, MCP servers included. `--auto` allows every call and
  records an allow that names no rule; it is a process flag, never
  configuration, and the status line names it in an accent token it drops
  last.
- Never write your own TLS, DNS, JSON, crypto, or regex engine. Pick
  dependencies by whole-system cost.
- A data table names its source and rule.
- `cargo fmt`, Clippy clean, direct control flow.
- Crate edges point down; Cargo enforces them. `lh-core` holds values,
  formats and rules; `lh-config` the settings parsed from text, on
  `lh-core`; `lh-engine` the session engine, a run's model calls, retry,
  renewal and compaction over a `Host`, on `lh-core` and `lh-config`;
  `lh-front` the portable front end, on `lh-core`; `lh-host` the native host
  effects, on `lh-core` and `lh-config`; the native root and
  `lh-wasm` sit above them. A crate names another's items by
  their module paths; only a crate root re-exports, each line under
  `#[allow(clippy::useless_attribute, clippy::pub_use)]`.
- The fences are compiled, never a line scan: Cargo's dependencies; the
  workspace's safety lints (`unsafe_op_in_unsafe_fn`,
  `clippy::undocumented_unsafe_blocks`), which every crate inherits; each
  library crate's `#![deny(unreachable_pub, clippy::pub_use)]` and `//!` doc;
  each portable crate's `clippy.toml`, which refuses files, sockets,
  processes, threads, the environment, clock reads and `libc` (`lh-front`
  links `lh-core`'s; `lh-engine` also refuses locks and channels); and `mk wasm-core`, which builds the portable crates
  for `wasm32-unknown-unknown`. A new fence is proved by one planted
  violation.
- Tests are offline, seeded, with synthetic secrets, and never wait on real
  time: no `sleep`, no retry to pass, no polling a wall clock. Wait on the
  thing itself, bounded by the test clock. A gate step over its window is a
  slow test to fix, never a window to raise. Test failures and cleanup; a
  failed operation changes nothing.
- The fast gate is `mk check`. Release, fuzz, and hermetic `mk ci` run as the
  last step of a finished task, or when the user asks.
- Test support is one crate, `lh-testkit`: std and `serde_json`, no lh
  crate, so any crate's unit tests use it without a second copy of
  themselves. A helper that needs a native dependency stays a `#[cfg(test)]`
  item of the crate that has it.
- A seeded case owns its directory, peer and clock, so `fuzz_parallel!` runs
  them on threads; a case that shares state stays on `fuzz!`. The hang bound
  is seconds: a hung program fails the run, it does not hold it.
- A test's child is a program the suite ships; a test that needs a shell names
  it, and skips with the reason when it is missing.
- Plant a bug once to see the test catch it.
- Finish with diff review, fmt, Clippy, tests, and what was not verified.
- Ask before fetching, installing, live account actions, publishing, or
  destructive changes.
- README is a tiny, stable introduction and links, not a reference manual;
  change it only when its introduction or links become inaccurate.
- Behavior changes update the relevant `--help`, commented default config,
  or focused linked reference.
