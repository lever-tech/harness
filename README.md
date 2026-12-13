<img src="assets/banner.svg" alt="Lever Harness" width="100%">

**Lever Harness**

_A lean, fast, customizable agent harness_

## Features

- One daemon holds your sessions. Attach from the terminal, browser, desktop or mobile apps at the same time.
- Three tool kinds: pluggable shells (local or remote), MCP servers, and sub-agents.
- Tool calls chain through `store` and `load`, so large outputs skip the model context.
- Per-command policies and scoped file mounts control what a model can read or run.
- 71k lines of runtime code, 55 crates, zero async runtime. No Node, Electron, or embedded script VM.
- Append-only session logs with recorded effect boundaries. Branch, rewind, edit, or compact any turn without losing history.
- Steer a running turn mid-stream, queue follow-ups, and approve or deny tool calls from any attached client.
- `lh serve` ships the WASM web UI inside the binary and pairs phones over QR or deep link. No cloud relay.
- Four direct provider wires (OpenAI Responses, Chat Completions, Anthropic Messages, Gemini Interactions) and native stdio/HTTP MCP with OAuth PKCE.
- Closed-schema YAML config with explicit `include`s, line-exact errors, and `lh config check`. No hidden inheritance.
- Live cost, prompt-cache diagnostics, compaction headroom, and provider rate limits in the status line and `/cost`.

<img src="assets/trust-surface.svg" alt="Lines of code you trust to run each harness" width="100%">

## Documentation

- [Configuration](./crates/config/src/config.md) (`lh config help`)
- [Providers](./crates/wire/src/providers.md)
- [Desktop App](./desktop/README.md)

## License

MIT OR Apache-2.0. See [LICENSE-MIT](./LICENSE-MIT) and [LICENSE-APACHE](./LICENSE-APACHE).
