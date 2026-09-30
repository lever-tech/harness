# Dependencies and verification

`Cargo.lock` and `flake.lock` pin everything (nixpkgs `c043004d`, rustc 1.97.1).
Nothing is downloaded at runtime.

| Crate | Use |
| --- | --- |
| `serde`, `serde_json` | JSON, plus duplicate-key and depth checks |
| `regex-lite` | Policy patterns; no dependencies |
| `reqwest` (Rustls, system roots), `tokio` (current-thread) | HTTP/1, no redirects, pool, or default proxy |
| `url` | URLs, login forms |
| `libc` | Files, signals, process groups |
| `crossterm` (`events`, `bracketed-paste`), `unicode-width` | Terminal UI |
| `getrandom`, `sha2`, `base64` | Random IDs, PKCE, hashes |
| `tempfile`, `openssl` (tests) | Temporary files; independent TLS peer |

- `httparse` and `subtle` are unused since browser login went; removing them
  needs a lock update.
- Reqwest and Tokio are large but avoid owning TLS, DNS, and HTTP code.
- regex-lite beat `regex` (more crates) and `fancy-regex` (backtracking).
- Crossterm, not Ratatui: no widget framework. Known bug: input arriving with a
  resize can wait until the next keypress (Crossterm/mio early return); UI
  tests wait for the redraw before typing.
- ChatGPT login follows OpenAI Codex
  [`f45115a`](https://github.com/openai/codex/tree/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs)
  (not a stable API): device login, own identity, no borrowed credentials.

## Verification (2026-09-30, macOS ARM64)

All tests, Clippy, and fmt passed offline after the inline-UI refactor. Release
binary 4.47 MB. Idle memory not remeasured (6.8 MB for the old full-screen TUI).

Unverified: Linux, real accounts and billing, live continuation, proxies, power
loss, large-load memory, grapheme editing. No license chosen yet.
