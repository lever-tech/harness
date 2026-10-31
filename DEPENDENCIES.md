# Dependencies

`Cargo.lock` and `flake.lock` pin everything (nixpkgs `31ecbaca`, rustc
1.99.0, also named in `rust-toolchain.toml`). Nothing is downloaded at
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
| `termion` | The alternate screen and the raw-mode handover around `lh`'s own frame writer |

The workspace's edges point down: portable `lh-core` (`serde`,
`serde_json`), portable `lh-config` on it (plus `serde_yaml`), portable
`lh-front` on `lh-core` (plus `unicode-width`), a `lh-wasm`
cdylib around `lh-front`, and the native root package above them all;
`lh-testkit` is a dev-dependency only. `lh-core` owns values, records, the
authority protocol, wire values, usage, warming economics, base64, key, alias
and colour values, the `/` commands' grammar, and the live-file name.
`lh-front` owns the `Core`/`Local` fold, `View`, `Msg`/`Cmd`, input values,
the prompt, picks, Markdown, text layout, columns, and the semantic `Scene`.
`lh-config` owns the settings layers, profiles, strict YAML, policy rule
parsing, the generated manual and page, and the built-in prompts; the host
reads the files and resolves includes. None has clock, path, socket, process,
or file access: each crate's `clippy.toml` refuses those calls and
`mk wasm-core` builds them for `wasm32-unknown-unknown`. The native root names
portable modules by their `lh_core`, `lh_config` and `lh_front` paths, with no
re-export files of its own, and keeps `ring`, `rustls`, `httparse`, `libc`,
and `regex-lite`, plus every host action a `Cmd` names.

The WebAssembly target is `wasm32-unknown-unknown`, built by the pinned rustc
with `--profile wasm` (`opt-level = "z"`, `panic = "abort"`, LTO, stripped).
There is no `wasm-bindgen`, `wasm-pack`, or `wasm-opt`: the browser speaks a
small C ABI and decodes a packed `LHS1` frame in `web/lh.mjs`. `lh-wasm` has no
I/O, clock, or secret access. The browser side has no build step and no
framework: `web/lh.mjs` (ABI, frame decode, document and state polls),
`web/document.mjs` (logical rows grouped into elements),
`web/composer.mjs` (the textarea, one diff, one edit), `web/app.mjs`
(transport, dispatch, one poll of each per frame, lifecycle), and
`web/boot.mjs` (the `/` capability hop). `web/render.mjs` paints a `Scene`
for an embedding host and the page no longer imports it.
`web/transport.mjs` carries `/s/ID/view` `AuthorityEvent` frames, and `/` is
the capability hop. `build.rs` embeds `web/lh.wasm` only when
`LH_WASM` or that file exists, so `mk check` never builds the browser bundle.
Current measured artifact: 763.5 KiB raw, 217.0 KiB gzip, inside the enforced
1 MiB / 350 KiB budget (`scripts/wasm-size.mjs`).

`serde_yaml` is archived upstream and pinned. It brings `indexmap` and
`unsafe-libyaml`, a transliteration of libyaml; YAML is read only for files
the user writes, while logs, wire bodies and runtime frames stay JSON.

The terminal backend is a merge decision worth naming. `main` carried a commit
that swapped crossterm for termion to shrink the tree; a later renderer brought
crossterm back through `ratatui`. The frame is now `lh`'s own: `src/ui/canvas.rs`
writes every cell of every row, and `termion` supplies only the alternate
screen and the raw-mode handover. Raw mode is still ours, on `libc` `termios`,
and key decoding is still `src/ui/input.rs`.

Written here instead:

- HTTP/1.1 client (`src/http/`): blocking, on `std::net`, with `CONNECT`
  proxies.
- Terminal (`src/ui/terminal.rs`, `src/ui/canvas.rs`, `src/ui/input.rs`): raw
  mode on `libc` `termios`, the frame's own cells and ANSI, and key decoding.
- URL-safe base64 (`crates/lh-core/src/base64.rs`).
- Test support (`crates/lh-testkit`, std and `serde_json` only): temporary
  directories, a loopback provider, seeded cases.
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
