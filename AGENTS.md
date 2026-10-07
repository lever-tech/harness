# Agent guide

Read first: [CONVENTIONS](CONVENTIONS.md) (rules), [README](README.md)
(behavior), and the `plan/` file for the task at hand.

`plan/` is local and gitignored: one file per pending piece of work. Delete the
file when the work is done or rejected; move lasting rules into CONVENTIONS and
behavior into README first. Never commit plans.

## Commands

```text
CARGO_HOME="$PWD/.cargo-home" nix develop --offline --no-update-lock-file
mk          # fmt-check, clippy, test: run before calling a change done
mk fmt      # format
```

Use `mk` tasks from `Taskfile.lua`, not ad-hoc scripts. Never fetch, update
locks, or install without approval. The user's shell is fish: wrap multi-step
commands in `sh -c '...'`.

`nix develop` cannot build its devshell offline here (the bootstrap sources
have no substitutes), so `rustfmt` and `clippy` are not on `PATH` as the shell
above assumes. Put the store's `rustfmt-1.97.1` and `clippy-1.97.1` on `PATH`
(and `rustc-1.97.1/lib` on `LD_LIBRARY_PATH`) beside the system cargo, so `mk`
still runs. A change is not done until `mk` passes, or the note says which of
fmt, clippy, and test could not run and why.

## Rules

- Tests are offline: loopback peers, temporary `HOME`/`XDG_*` for every spawned
  binary, synthetic secrets only. Never contact a real provider.
- Change README in the same change as the behavior it describes. Write docs
  concisely, in plain words.
- Never delete ignored user data in the repo root: `chatgpt.json*`,
  `session-*/`, `.lh-chatgpt/` and `.harness-chatgpt/`.
- Search with `git ls-files` or exclude `.cargo-home/` and `target/`.
- Commit only when asked.
