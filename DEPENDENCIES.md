# Dependencies

`Cargo.lock` and `flake.lock` pin everything (nixpkgs `c043004d`, rustc
1.97.1, also named in `rust-toolchain.toml`). Nothing is downloaded at
runtime. Node.js, pinned by the same Nix input, runs the client tests with
its built-in test runner; it is not a runtime dependency of `lh`.

| Crate | Use |
| --- | --- |
| `serde`, `serde_json` | JSON, with duplicate-key and depth checks |
| `rustls` (ring), `rustls-native-certs` | TLS, system roots |
| `ring` | SHA-256, random IDs |
| `libc` | Files, signals, process groups, the terminal |
| `regex-lite` | Policy rules: linear-time regexes |

Written here instead:

- HTTP/1.1 client (`src/http/`): blocking, on `std::net`, with `CONNECT`
  proxies.
- Terminal (`src/ui/terminal.rs`, `src/ui/input.rs`): raw mode and key
  decoding.
- URL-safe base64 (`src/base64.rs`).
- Test temporary directories (`tests/support`).
- Character widths (`src/ui/width.rs`), from Unicode 16.0.
- ChatGPT login (`src/auth/chatgpt.rs`), following OpenAI Codex
  [`f45115a`](https://github.com/openai/codex/tree/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs).
