# Working protocol for implementing children

- **Worktrees.** Integration: `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-AGt0lS`
  (branch `wt/overhaul-AGt0lS`), owned by the coordinator; read its `docs/` freely, never edit it
  unless told a file there is yours. Yours: `/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-<area>`
  (branch `wt/overhaul-<area>`). Start every command with `cd` into yours. Never touch the main
  checkout `/Users/max/private/harness` or any other worktree.
- **Read first:** `AGENTS.md`, `docs/overhaul/design.md`, your own report in `docs/overhaul/`.
  The design wins over the reports. If the code proves a design point wrong or costly, say so with
  evidence and propose; do not silently diverge.
- **Environment.** `nix develop -c <command>`; the gate is `nix develop -c mk check`. The first
  build in a fresh worktree is cold. If offline cargo lacks crates, run `nix develop -c mk fetch` once.
- **Slices.** Work in the order given. A slice is a small coherent change with tests that fail
  before it (offline, test clock, no sleeps). While developing run the narrowest test. Commit each
  slice on your branch with a message in the repo's style (`area: what changed`).
- **Before you report:** `git rebase wt/overhaul-AGt0lS`, resolve conflicts, then run
  `nix develop -c mk check` once and read the verdict. Do not repeat a run on unchanged inputs.
  The coordinator merges your branch; you never merge into integration.
- **Ownership.** Edit your own crates and files. When a change must reach a file another child
  owns, keep it minimal and list it in the report.
- **Greenfield.** No converters, shims or legacy names. A log format change bumps
  `session::VERSION`. Delete what a change makes dead, including tests of removed behaviour.
- **Style.** Code reads top to bottom: blank lines between logical steps, one thing per line, long
  chains broken over lines, names over comments, no dense one-liners. Match the repo's comment
  voice (short, factual). Prefer deleting to adding; reuse before inventing.
- **Decide, then record.** Decide what the design leaves open and list the decision. Stop only for
  a true blocker (missing tool, broken setup, contradiction in the design).
- **Report** in at most 40 lines: slices done with commit hashes; the gate's verdict; behaviour
  changes; deviations and decisions; files of other owners touched; open questions; the next slice.
- **Shared machine.** Several children build at once, so the gate's wall windows can overrun
  without any test failing. Run the gate as `LH_BUDGET_SCALE=4 nix develop -c mk check`. An
  overrun even then, or any failed assertion, is a real finding. The coordinator runs the unscaled
  gate on the integration branch when the machine is quiet.
