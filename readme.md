<img src="assets/tui.svg" alt="Lever Harness TUI" width="100%">

**Lever Harness**

_A lean, fast, customizable agent harness_

## Features

- **Shared daemon:** attach terminal, desktop, browser, and phone clients to the same live sessions.
- **Three tool primitives:** local/remote shells, native stdio/HTTP MCP, and sub-agents.
- **Out-of-context piping:** chain tool calls with `store` and `load` so large outputs never bloat context.
- **Self-hosted web & mobile:** `lh serve` hands out the desktop client as a page and pairs phones over QR/link.
- **Live control:** steer mid-stream, queue follow-ups, and approve tool calls from any attached client.
- **Explicit boundaries:** per-command policies and scoped mounts gate what the model can read or run.
- **Immutable logs:** append-only history with effect boundaries. Branch, rewind, edit, or compact any turn.

<img src="assets/trust-surface.svg" alt="Production lines of code" width="100%">

## Desktop

`nix run .#desktop` opens the graphical client in a window, drawn by
[Rune](https://github.com/anomalyco/rune). `lh serve` hands out the same client
as a page, whose `theme` and `notify` are in its palette. The window's are in
`~/.config/lh/desktop.json`, which may set:

- `width`, `height`: the window's size.
- `theme`: `system`, `dark` or `light`.
- `notify`: `all`, `needed` (questions and failures) or `off`.
- `host`: a command that reaches a daemon elsewhere, as `lh --host` takes it.

## Orchestration

Drive sessions from ordinary code with the `lh run`, `sessions` and `fork`
commands. Teams, org charts, routing and review loops stay in user-space code:
see [external sessions](docs/external-sessions.md), the
[events of `lh run --json`](docs/run-json.md) and the
[Python patterns](examples/orchestration/README.md).

## License

MIT OR Apache-2.0. See [LICENSE-MIT](./LICENSE-MIT) and [LICENSE-APACHE](./LICENSE-APACHE).
