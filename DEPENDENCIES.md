# Dependencies and verification

`Cargo.lock` and `flake.lock` pin everything (nixpkgs `c043004d`, rustc 1.97.1,
which `rust-toolchain.toml` also names for a rustup shell). Nothing is
downloaded at runtime.

| Crate | Use |
| --- | --- |
| `serde`, `serde_json` | JSON, plus duplicate-key and depth checks |
| `rustls` (ring), `rustls-native-certs` | TLS, system roots |
| `ring` | SHA-256 (PKCE, session IDs), random IDs |
| `libc` | Files, signals, process groups, the terminal |
| `regex-lite` | Policy rules: linear-time regexes, no dependencies |

30 crates and about 410k lines of Rust on macOS: the lock holds 48 entries,
down from 174 before the dependency cut. regex-lite (about 10k lines, no
dependencies of its own) came back for policy rules (2026-10-16).
Most of the rest is `libc` (bindings for every platform), `syn` (serde's
derive), and `rustls`. Tests compile nothing the release build does not
already build.

Written here instead, each small and tested on its own:

- HTTP/1.1 client (`src/http/`): blocking, on `std::net`. One request per
  connection, no redirects, pool, or compression. Bodies end by length, chunks,
  or close. Plain HTTP proxies with `CONNECT` for HTTPS. Replaces reqwest,
  tokio, url, and httparse.
- Terminal (`src/ui/terminal.rs`, `src/ui/input.rs`): raw mode with termios,
  escape sequences written directly, and a decoder for the keys the UI uses,
  kitty keys, and bracketed paste. Replaces crossterm. The size is checked on
  each wake-up, so a resize redraws without waiting for a key.
- URL-safe base64 (`src/base64.rs`). Replaces base64.
- Test temporary directories (`tests/support`). Replaces tempfile and rustix.
- Character widths (`src/ui/width.rs`): a table from Unicode 16.0 East Asian
  widths and categories, with its rule in the header. Replaces unicode-width.
  It counts each character alone: emoji sequences and a few joining vowel
  signs can be off by a column.

Notes:

- Policy rules are regex-lite regexes matched against a call's whole text
  (`src/policy.rs`). They replaced the word prefixes read by a small lexer
  (2026-10-16), which had replaced regex-lite and its policy file
  (2026-10-09). regex-lite matches in linear time, and each rule's size and
  nesting are capped, so a rule cannot stall a turn.
- `subtle` and `getrandom` remain, pulled in by rustls and ring.
- On Linux, rustls-native-certs also needs `openssl-probe`: certificate paths
  only, no OpenSSL library.
- Tests serve TLS from rustls itself (`src/http.rs`), so the suite no longer
  checks the client against a second TLS implementation. The fixtures and their
  assertions are unchanged.
- ChatGPT login follows OpenAI Codex
  [`f45115a`](https://github.com/openai/codex/tree/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs)
  (not a stable API): device login, own identity, no borrowed credentials.

## Verification (2026-10-02, macOS ARM64)

All tests, Clippy, and fmt passed offline after the dependency cut. The binary
tests also pass with `LH_BIN` set to the built binary. Release binary
3.10 MB (4.47 MB before).

Dropping the openssl test peer (2026-10-05, Linux x86_64, rustc 1.97): fmt,
Clippy, and every test passes offline with no system OpenSSL and no pkg-config;
the lock drops from 56 to 48 entries; the release binary is byte-identical
(sha256 `181b6e5f`). macOS and the nix `doCheck` path were then unverified
(the `doCheck` path was reached later; see below).

Renamed the package and binary `harness` → `lh` (2026-10-06, Linux x86_64,
rustc 1.97.1): fmt, Clippy, and every test passes offline. `nix develop` does
not work offline on this machine (the bootstrap sources have no substitutes),
so the store's `rustfmt-1.97.1` and `clippy-1.97.1` were put on `PATH` beside
the system cargo. The ChatGPT `originator` header keeps the value `harness`: it
is a protocol identifier, and no live endpoint was contacted to check it.
The flake builds the binary as `lh`, sets `meta.mainProgram` so `nix run`
works, and keeps the suite out of a plain build: `nix build .#tests` or
`nix flake check` runs it. At the time, none of it was built here, since
realizing a stdenv then needed substitutes this machine could not reach
offline.

The session banner (`lever harness v0.0.0 · <id>` on stdout, the same name in
the window title and `--version`; `src/lib.rs` `NAME`) (2026-10-06, Linux
x86_64, rustc 1.97.1): fmt, Clippy, and every test passes offline in a fresh
target directory. The hint in the empty prompt now follows whether anything
is on the screen, not whether a prompt was sent: it shows while the prompt is
empty and no note, turn, or replayed session has written a line, so typing and
erasing brings it back. A new session's banner was also read back by hand in a
pty; a resumed one is covered by the pty suite, which opens a session by
`--session`, with a path and with an id.

The startup line, the window title, and `--version` gained the name's two
glyphs (`🭊🭊 lever harness v0.0.0`, `src/lib.rs` `NAME`), and the
startup line now reads in the UI's colors: the name in the accent, the
session in gray (`src/ui/terminal.rs` `banner`). The line is written to
stdout as a terminal frame rather than through `output::text`, which escapes
control characters; a `default` accent falls back to the palette-3 yellow the
harness itself defaults to, so the name always reads as the accent, unlike
the badge, which reads plain. A pty run with a temporary `HOME` was read back by
hand for the bytes. Unverified: terminals whose fonts lack U+1FB4A (the
glyphs are one column in `ui/width.rs`, where it is a Symbols for Legacy
Computing block character). (2026-10-08, Linux x86_64, rustc 1.97.1): fmt,
Clippy, and every test passes offline.

The flake's checks were built offline (2026-10-06, Linux x86_64, rustc
1.97.1): `nix build .#checks.x86_64-linux.fmt`, `…​.clippy`, and `…​.tests`
each produced a store path with no network and no `nix develop`, so the
`doCheck` path the earlier entries could not reach is now covered. `clippy`
runs through `buildRustPackage`, which vendors the lockfile's crates for it;
the pass found three `-D warnings` hits in the new tests, which are fixed. The
devshell itself still does not realize offline here.

Unverified: macOS since the rename, real accounts and billing, real proxies,
cancelling a slow connect (tests only reach loopback), power loss, large-load
memory, grapheme editing. No license chosen yet.

Verified live (2026-10-03, Linux, one OpenCode Go key): Chat Completions and
Responses wire replies, a shell tool round trip, prompt caching, and the 400
`MissingSessionID` the endpoint gives without the session header. Also live
that day: `deepseek-v4.1-flash`, `glm-5.3-flash`, `mimo-v2.6-flash`, and
`mimo-v2.6-pro` answer on Chat Completions, and accept `reasoning_effort`
`high` and `max`. `muse-spark-1.3-contributor` needs the Responses wire and
answers 400 "This Go model trains on request data" until the workspace's
Privacy settings allow such endpoints.
