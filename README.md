<img src="assets/banner.svg" alt="Lever Harness" width="100%">

**Lever Harness**

_A lean, fast, customizable agent harness_

## Features

- One daemon owns sessions while terminal, web, and desktop clients attach to it live.
- Three tool kinds: shells (local or remote), `mcp`, and `agent` — no embedded script runtime.
- Tool calls run in order, wiring outputs through `store` and `load` without filling context.
- Four provider wires: OpenAI Responses, Chat Completions, Anthropic Messages, and Gemini Interactions.[^dialects]
- One YAML config file (`~/.config/lh/config.yaml`) with strict validation, explicit `include`s, and zero implicit merging.
- Scoped mounts (`mounts` and `private_mounts`), per-command policy rules, and isolated sub-agent sessions.
- Built-in manual: `lh --man` and `lh config help` ship inside the binary.

## Quick Start

```sh
mkdir -p ~/.config/lh
nix run github:lever-tech/harness -- config default > ~/.config/lh/config.yaml
nix run github:lever-tech/harness
```

Or build from source with Cargo:

```sh
cargo install --path crates/lh
```

## Documentation

- [Configuration Manual](./crates/config/src/config.md) (`lh config help`)
- [Provider Specification](./PROVIDERS.md)
- [Desktop Wrapper](./desktop/README.md)

## License

MIT OR Apache-2.0. See [LICENSE-MIT](./LICENSE-MIT) and [LICENSE-APACHE](./LICENSE-APACHE).

[^dialects]: Auto-detects provider dialects for ChatGPT, Gemini, and OpenCode.
