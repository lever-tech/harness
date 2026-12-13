<img src="assets/banner.svg" alt="Lever Harness" width="100%">

**Lever Harness**

_A lean, fast, customizable agent harness_

## Features

- One daemon holds your sessions. Attach from the terminal, browser, or desktop app at the same time.
- Three tool kinds: shells (local or remote), MCP servers, and sub-agents.
- Tool calls chain through `store` and `load`, so large outputs skip the model context.
- Four provider wires: OpenAI Responses, Chat Completions, Anthropic Messages, and Gemini Interactions.[^dialects]
- One YAML config (`~/.config/lh/config.yaml`). Bad keys fail at the line they broke.
- Per-command policies and scoped file mounts control what a model can read or run.
- Manual ships in the binary: `lh --man` and `lh config help`.

## Quick Start

```sh
mkdir -p ~/.config/lh
nix run github:lever-tech/harness -- config default > ~/.config/lh/config.yaml
nix run github:lever-tech/harness
```

Or build with Cargo:

```sh
cargo install --path crates/lh
```

## Documentation

- [Configuration](./crates/config/src/config.md) (`lh config help`)
- [Providers](./PROVIDERS.md)
- [Desktop App](./desktop/README.md)

## License

MIT OR Apache-2.0. See [LICENSE-MIT](./LICENSE-MIT) and [LICENSE-APACHE](./LICENSE-APACHE).

[^dialects]: Auto-detects ChatGPT, Gemini, and OpenCode dialects from the endpoint.
