---
name: mk
description: Use when building, testing, linting, running, or formatting this project, or when editing Taskfile.lua — this repo uses the `mk` task runner (axseem.task), not make or shell scripts.
---

- Run project tasks with `mk`, which reads `Taskfile.lua`. Never add a Makefile,
  justfile, or shell task script.
- `mk --list` lists tasks; `mk` runs the default (`check`); other tasks include
  `build`, `test`, `test-release`, `run`, `fmt`, `fmt-check`, `clippy`, `clean`.
- Tasks are defined in `Taskfile.lua` as argv values
  (`task("x", cmd("exe", "arg"))`), not as shell strings. `args()` marks where
  tokens after `mk x -- ...` are inserted; a task without it rejects arguments.
- Prefer `cmd`/`run` (argv, no shell) over `shell`/`sh`. Run `mk` inside
  `nix develop`, after `cargo fetch --locked` once.
