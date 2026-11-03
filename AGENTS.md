# Agent guide

Read [README](README.md) and the `plan/` file for the task.

`plan/` is local and gitignored, one file per pending piece of work. When the
work is done or rejected, delete the file. Never commit plans, and never add
other markdown files.

## Commands

```text
nix develop --offline --no-update-lock-file
mk          # the fast gate: fmt-check, clippy, test, test-client-js, wasm-core, lint
mk fmt      # format
```

`mk` is the whole fast gate, and it runs after every change. Run it inside
the devshell: `scripts/budget` needs GNU `date` and `timeout`. Each step runs
inside a wall window and a step over its window fails naming itself: that is
a slow test to fix, never a window to raise. Each cargo step first runs the
same command untimed (tests choosing none), so a window times the work, not
the compiler or a new executable's first start; `test` has one step per test
target.

Slow work is last-step work: `mk test-release`, `mk fuzz`, `mk ci`, a release
build, anything measured in minutes. Run one only when you believe the task is
finished and it is your last step, or when the user asks. Never start a slow
check to see how it goes.

Each worktree builds in its own `target/`, cargo's default, so one
worktree's tests never run another worktree's `lh`. A cold build is paid once
per worktree.

Use `mk` tasks from `Taskfile.lua`, not ad-hoc scripts. Never fetch, update
locks, or install without approval. The user's shell is fish: wrap multi-step
commands in `sh -c '...'`.

The devshell has `rustfmt` and `clippy`; crates come from the default cargo
home, which `mk fetch` filled. A change is done when `mk` passes, or the
note says which of fmt, clippy, and test could not run and why.

## Rules

- Tests are offline: loopback peers, temporary `HOME`/`XDG_*` for every
  spawned binary, synthetic secrets. Never contact a real provider.
- Never delete ignored user data in the repo root: `chatgpt.json*`,
  `session-*/`, `.lh-chatgpt/`, `.harness-chatgpt/`.
- Search with `git ls-files`, or exclude `.cargo-home/` and `target/`.
- Commit only when asked.

## Design rules

- Bound every buffer, request, retry and wait, and test each limit.
- Nothing wakes without a cause: wait on the event, never poll. Tests never
  sleep or read the wall clock; they use the test clock.
- One writer per session log, and its lock is innermost. A format change bumps
  `session::VERSION`, with no converters.
- Credentials never reach errors, logs, argv or child environments.
- Crate edges point down. The portable crates (core, config, engine, front) do
  no I/O; their `clippy.toml` enforces it.
- A behavior change updates `lh --help`, `config.yaml` or `config.md`.
