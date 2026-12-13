<img src="assets/tui.svg" alt="Lever Harness TUI" width="100%">

**Lever Harness**

_A lean, fast, customizable agent harness_

## Features

- **Shared daemon:** attach terminal, web, desktop, and mobile clients to the same live sessions.
- **Three tool primitives:** local/remote shells, native stdio/HTTP MCP (with OAuth PKCE), and sub-agents.
- **Out-of-context piping:** chain tool calls with `store` and `load` so large outputs never bloat context.
- **Self-hosted web & mobile:** `lh serve` embeds the WASM UI and pairs phones over QR/deep link—no cloud relay.
- **Live control:** steer mid-stream, queue follow-ups, and approve tool calls from any attached client.
- **Explicit boundaries:** per-command policies and scoped mounts gate what the model can read or run.
- **Immutable logs:** append-only history with effect boundaries; branch, rewind, edit, or compact any turn.

<img src="assets/trust-surface.svg" alt="Production lines of code" width="100%">

## License

MIT OR Apache-2.0. See [LICENSE-MIT](./LICENSE-MIT) and [LICENSE-APACHE](./LICENSE-APACHE).
