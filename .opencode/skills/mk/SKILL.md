---
name: mk
description: Use when building, testing, linting, running, or formatting this project, or when editing Taskfile.lua — this repo uses the `mk` task runner (axseem.task), not make or shell scripts.
---

- Run project tasks with `mk`, which reads `Taskfile.lua`. Never add a Makefile,
  justfile, or shell task script.
- `mk --list` lists tasks; `mk` runs the default (`check`: `fmt-check`,
  `clippy`, `test`). Others: `fetch`, `build`, `test-release`, `run`, `fmt`,
  `clean`.
- Tasks are argv values (`task("x", cmd("exe", "arg"))`), not shell strings.
  `args()` marks where tokens after `mk x -- ...` go; a task without it rejects
  arguments. Prefer `cmd`/`run` (no shell) over `shell`/`sh`.
- Run `mk` inside `nix develop`, after `mk fetch` once.
