## Rules

- Tests are offline, never contact a real provider.
- Tests never sleep or read the wall clock; they use the test clock.
- Bound every buffer, request, retry, wait, and test each limit.
- One writer per session log, and its lock is innermost. A format change bumps `record::VERSION`.
- Old logs, by the version of lh in `Cargo.toml`: at `0.0.0` nothing is converted. From `0.1.0` lh opens the logs of every release since: a change of the log format lands with a converter from the last released format, and a test that opens a log that release wrote. A format no release carried needs none. The last `0.x` release converts every old log on disk, so that `1.0.0` can delete the converters; whoever upgrades runs that release first. From `1.0.0` the format no longer breaks.
- Credentials lh fetches never reach errors, logs, argv or child environments; children get lh's own environment whole.

- Crate edges point down. The portable crates (core, wire, yaml, config, session, front, view, web) do no I/O; their `clippy.toml` enforces it.

## Design

- Three kinds of tool: a shell under each name a profile gives one, mcp, agent. A reply is a program: its calls run in order, wired by `store` and `load`, each decided when it is reached. Complete a wire before adding a tool, a parameter or a rule.
- Effects are ordinary calls, each one visible and decided on its own. No model-written script performs effects and lh embeds no interpreter: computing on data is one more call, a command fed by `load`. Nested dispatch, replay and long-lived cells are what code mode cost pi, Codex and opencode.
- A mount is the one name for host data: `mounts` the model reads too, `private_mounts` only the person sends from. What the model cannot name it cannot reach. No per-file visibility flag.
- A thing is advertised when it describes itself, as a skill does with its front matter's `description`. What is advertised sits in the fixed prefix and a session keeps it.
- The far side of a shell may be remote and not UNIX, and holds none of the host's files. What lh already holds reaches the model without a process.
- Before adding a mechanism, name the measured gain it buys (data kept out of context, definitions on demand, fewer round trips) and its cost. Deferred until a need is measured: writable mounts, a directory as tar, calls as data.

## Interface

- No perpetual teaching. The interface never spends permanent or recurring space on how to operate it: no line that repeats a key or a command the user learns in the first few uses (`press enter again to send the queue`). Operation is learned on demand, from one place that shows the effective bindings (help, palette). What may appear unasked is state and consequence: what is happening, what a destructive or consent-giving action will do, what was lost or is uncertain. The test: does the line still inform on the user's thousandth day? If not, it belongs in help.
- History holds what was said and done. Lifecycle chatter goes nowhere, transient feedback goes to the status line and expires.
- A client renders what the runtime states. It does not invent a phase, a clock or a history.
- A menu grows up from its query, and the cursor opens on the row against it: the first command, the best match, the setting the session has now. The arrows read upward from there. A tree's roots read upward like any menu's list, the first of them against the query; what a branch holds hangs under it, and every branch opens closed.
- A timeline reads as the chat does, oldest first, and opens on where the conversation stands. The conversation goes straight down; a way it left stands one step in, in sight. Only the calls of a turn open closed.

## Style

- Code reads top to bottom: blank lines between logical steps, one thing per line, a long chain broken over lines. No dense one-liners.

## Working here

- There is no CI: these checks are the only ones, and whoever makes the change runs them.
- While editing: `nix develop -c cargo clippy --offline --locked --workspace --all-targets -- -D warnings` and `nix develop -c cargo test --offline --locked --workspace`.
- Before a change lands on `main`: `nix flake check` passes, whole. It adds formatting, the graphical client's lints and tests, the page's build, the Python tests, and a sandbox with none of this machine's programs. A test that fails once in many runs is a failure to explain, never one to run again.
- The graphical client, `gui/`, is one program for the window and for the page `lh serve` hands out, and its own Cargo workspace. What a window and a browser do each in their own way is in `platform.rs` and `link/`; nothing else asks which it is. While editing it, or a crate it uses (`client`, `core`, `web`), run in `nix develop .#desktop`: `cargo clippy --all-targets -- -D warnings` and `cargo test`, both with `--locked --manifest-path gui/Cargo.toml`.
- A page is built by `gui/build-page DIR`, and `LH_WEB_DIR=DIR cargo build -p lh --features web` puts it in `lh`. A release build of it takes minutes. No test runs it in a browser: a change to `platform.rs`, `link/` or `gui/page/` is tried in one by hand.
- A new revision of Rune: change it in every line of `gui/Cargo.toml` at once, then compare `gui/page/page.css` with the sheets it names, and the `wasm-bindgen` version with the one nixpkgs has.
- The flake reads only git-tracked files: `git add -N` every new file before a `nix build` or `nix run`, or the build the owner runs (`nix run .# -- serve`) fails while yours passed.
- Search with `rg`: it skips `target/` and what `.gitignore` names, where `grep -r` walks every build artifact.
