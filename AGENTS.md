# Agent guide

Read [CONVENTIONS](CONVENTIONS.md), [README](README.md), and the `plan/` file
for the task.

`plan/` is local and gitignored, one file per pending piece of work. When the
work is done or rejected, move lasting rules into CONVENTIONS and behavior
into its relevant tracked reference, then delete the file. Never commit plans.

## Commands

```text
nix develop --offline --no-update-lock-file
mk          # fmt-check, clippy, test: run before calling a change done
mk fmt      # format
```

Use `mk` tasks from `Taskfile.lua`, not ad-hoc scripts. Never fetch, update
locks, or install without approval. The user's shell is fish: wrap multi-step
commands in `sh -c '...'`.

The devshell has `rustfmt` and `clippy`; crates come from the default cargo
home, which `mk fetch` filled. A change is done when `mk` passes, or the
note says which of fmt, clippy, and test could not run and why.

## Rules

- Tests are offline: loopback peers, temporary `HOME`/`XDG_*` for every
  spawned binary, synthetic secrets. Never contact a real provider.
- Keep behavior documentation current as CONVENTIONS directs. Write plainly
  and briefly.
- Never delete ignored user data in the repo root: `chatgpt.json*`,
  `session-*/`, `.lh-chatgpt/`, `.harness-chatgpt/`.
- Search with `git ls-files`, or exclude `.cargo-home/` and `target/`.
- Commit only when asked.
