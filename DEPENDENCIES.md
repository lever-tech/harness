# Dependencies

`Cargo.lock` and `flake.lock` pin everything (nixpkgs `c043004d`, rustc
1.97.1, also named in `rust-toolchain.toml`). Nothing is downloaded at
runtime. Node.js, pinned by the same Nix input, runs the client tests with
its built-in test runner; it is not a runtime dependency of `lh`.

| Crate | Use |
| --- | --- |
| `serde`, `serde_json` | JSON, with duplicate-key and depth checks |
| `serde_yaml` | Configuration and policy documents: YAML, with duplicate-key and depth checks |
| `rustls` (ring), `rustls-native-certs` | TLS, system roots |
| `ring` | SHA-256, random IDs |
| `httparse` (std only) | Inbound HTTP/1 request-head grammar; raw targets and duplicate fields |
| `libc` | Files, signals, process groups, the terminal |
| `regex-lite` | Policy rules: linear-time regexes |
| `unicode-width` (no default features) | Unicode 17 per-character terminal-column estimates |
| `ratatui` (no default features, `crossterm_0_29`) | The frame: the buffer diff, layout rectangles, and the paragraph each row is drawn into |
| `crossterm` | Terminal backend: the alternate screen and its commands, and the backend the frame draws through |

`serde_yaml` is archived upstream and pinned. It brings `indexmap` and
`unsafe-libyaml`, a transliteration of libyaml; YAML is read only for files
the user writes, while logs, wire bodies and runtime frames stay JSON.

The terminal backend is a merge decision worth naming. `main` carried a commit
that swapped crossterm for termion to shrink the tree; the frame renderer that
followed draws a whole alternate-screen buffer each pass through `ratatui`,
whose backend and event types are crossterm's, so crossterm returned and the
crate count went back up. The swap is superseded, not reverted: the commit
stays in history and `ratatui` plus `crossterm` replace both termion and the
bare crossterm calls it had removed. Raw mode is still ours, on `libc`
`termios`, and key decoding is still `src/ui/input.rs`.

Written here instead:

- HTTP/1.1 client (`src/http/`): blocking, on `std::net`, with `CONNECT`
  proxies.
- Terminal (`src/ui/terminal.rs`, `src/ui/input.rs`): raw mode on `libc`
  `termios`, the frame's own rows, and key decoding.
- URL-safe base64 (`src/base64.rs`).
- Test temporary directories (`tests/support`).
- ChatGPT login (`src/auth/chatgpt.rs`), following OpenAI Codex
  [`f45115a`](https://github.com/openai/codex/tree/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs).

Terminal layout sums per-character widths from `unicode-width`; it does not
use whole-string/grapheme widths. Clipping and cursor accounting use that same
estimate, including three-column characters. Joined emoji and script ligatures
can differ from a terminal's rendering, and an atomic cell wider than its row
still occupies that row. These are not claims of font-specific accuracy.
Selected rules count soft hyphen and spacing marks such as Bengali U+09BE as
zero columns, and Khmer U+17D8 as three. The crate has no transitive dependency;
the default CJK alternate-width feature is disabled.

The inbound server keeps its bounded raw-socket transport, fixed-length body
policy, response writers and SSE. `httparse` parses the request head without
normalizing the target or hiding duplicate fields; local checks enforce head,
header and body limits, UTF-8 values, one decimal Content-Length and no
Transfer-Encoding. It has no transitive dependencies, but includes a build
script and optimized unsafe parsing internals. Adopting it is not isolation or
authentication, nor a replacement for Host/Origin checks.
