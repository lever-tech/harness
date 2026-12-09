<img src="assets/banner.svg" alt="Lever Harness" width="100%">

# Lever Harness

`lh` is a lean, fast, customizable agent harness: one daemon owns sessions and their logs while terminal, CLI, and web clients attach to it; a reply is a program of three tool kinds — named shells, `mcp`, and `agent` — passing content-addressed values through `store` and `load`; configuration is YAML assembled with `include`; and the test suite runs offline against local fixtures and a test clock.

Platforms: Linux and macOS.

## Install

With Nix, including the bundled web client and `lh(1)` man page:

```sh
nix run github:lever-tech/harness
nix profile install github:lever-tech/harness
```

With Cargo, for the native CLI/TUI:

```sh
cargo install --path crates/lh
```

To embed the web client in a Cargo build, build the Wasm module first and point the build at it:

```sh
sh scripts/web-wasm "$PWD/target"
LH_WEB_WASM="$PWD/target/wasm32-unknown-unknown/release/lh_web.wasm" cargo install --path crates/lh --features web
```

## Quickstart

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/lh"
lh config default > "${XDG_CONFIG_HOME:-$HOME/.config}/lh/config.yaml"
lh config check
export ANTHROPIC_API_KEY=...   # default claude profile (or OPENROUTER_API_KEY with --profile openrouter)
lh                             # or: lh run --session new --prompt "..."
```

## Environment

Commands inherit the daemon's environment, and a shell's `env` map overrides
it. A command that prints a key (`api_key_command`) gets the same variables but
no `BASH_ENV` or `ENV`, so no startup file prints into the key. `--auto` allows
calls that `policy` would ask about in a new session tree while keeping `deny`
rules enforced; `policy check` still reports the configured policy, and rules
are not a sandbox.

## Documentation

- `lh --help` — commands and options
- `lh --man` — the manual as a man page
- `lh config help` — every config field

## Development

```sh
nix flake check
```

Or, from `nix develop`:

```sh
cargo test --workspace
```

`crates/host/src/http/testdata/` holds self-signed TLS fixtures for tests only (`CN=fixture.test`).

## License

Dual-licensed under MIT or Apache-2.0.
