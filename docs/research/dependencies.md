This records which standards lh buys, which adapters it owns, and why.
It keeps dependency experiments, rejected options, and unqualified limits.

## Why not buy the runtime and MCP stack?

The owner rejects the rmcp size trade: "That's a huge and I don't like it.
I don't feel like it worth it. Is there an optimal compromise? If not perhaps
it's better to keep our own solutions, but with clear separation so they
could easily be replaced with dependencies if needed." [D-27]
The outcome is in-process remote MCP, not the proposed separate bridge.
`host::mcp` separates whole-message `Transport` from `Credentials`; stdio and
HTTP share one RPC/catalog owner. No tokio, reqwest, ureq, rmcp or oauth2.

## What did the runtime experiments actually measure?

A macOS arm64 probe parks 500 native threads or 500 pending current-thread
Tokio tasks: resident deltas are 9,520 KiB versus 208 KiB. Threads reserve
2,109,440 bytes each virtually. Active throughput/wake latency are unmeasured;
file-descriptor budgets remain necessary under either executor.

| Historical linked probe | Packages | Stripped executable bytes |
| --- | ---: | ---: |
| Own stdio MCP host | 44 | 677,856 |
| rmcp + current-thread Tokio + auth | 145 | 6,167,264 |
| Multithread Tokio + reqwest + axum + rmcp | 158 | 6,601,936 |
| rmcp helper plus std-only launcher | 145 + 1 | 6,574,624 |

Release probes: arm64 macOS, Rust 1.99, thin LTO, one codegen unit, one run.
Normal/build closures include each probe; auth is linked, not live-login tested.
Not whole-lh deltas. A helper moves cost; revisit async for measured load pressure.

## Why own HTTP and SSE?

`host/http` owns blocking HTTP/1.1, pooling, framing, deadlines and cancellation;
httparse parses heads, rustls/ring supply TLS/crypto, native roots supply trust.
No HTTP/2, WebSocket client, redirects, transport retry, decompression or SOCKS.
[OpenAI](https://developers.openai.com/api/docs/guides/streaming-responses) and
[Anthropic](https://platform.claude.com/docs/en/build-with-claude/streaming) document
ordinary SSE streaming without establishing an H2/WS requirement for that path.
`wire::sse` handles LF/CRLF, not bare CR or EventSource id/retry/reconnection.

## How much MCP and OAuth is implemented?

Tools-only JSON-RPC uses stdio or POST JSON/SSE. MCP 2026-07-28 uses discover,
per-request metadata and routing headers. Legacy initialize accepts 2025-11-25,
2025-06-18, 2025-03-26 and 2024-11-05, with private session headers. Only explicit
incompatibility permits one pre-tool attempt at the other dialect.
OAuth implements resource/AS/OIDC discovery, challenge scopes, code/S256 PKCE,
state/issuer/resource binding, public preregistration or DCR, and refresh.
Private atomic token files use locks and pre-refresh tombstones; save precedes
use. Credential/session echoes cause withholding, not result rewriting.
No old HTTP+SSE, resume/reconnect replay, tasks, MRTR/input workflows, HTTP
server requests, resource/prompt APIs, or full JSON Schema validation.
No CIMD, client secrets, device flow, Keychain or remote token revocation.
Logout is local. The proposed vault/memory fallback is not built: storage is files.
Offline fixtures are not vendor qualification; no live login/reach was tested.
Official conformance assets/driver are absent; no official pass is claimed.

## Is the YAML grammar home-made?

No. `lh-yaml` pins saphyr-parser 0.3.4; it owns marked untyped trees and budgets.
A stock typed Serde value loses scalar spelling/presentation and source origins.
The owner rejects TOML: "if we need yaml anyway, why also introduce toml on top".
A 722-line subset prototype disagrees with YAML on 8/16 accepted adversarial
inputs: rejected as owning YAML grammar by stealth, despite corpus success.
The parser probe passes 402/402 [official suite](https://github.com/yaml/yaml-test-suite)
event cases. Its narrower policy layer accepts 3,335 skill headers; 69,581
mutations show no panic/hang or accepted-tree disagreement with serde-saphyr.
This is not sustained coverage-guided fuzzing or proof for today's language.
Today's reader permits bounded acyclic aliases and shallow merges, superseding
the reports' rejection of both; tags, complex/duplicate keys and multiple
documents fail. Valid colon-tab separation still fails (`yaml/src/tests.rs`).

## Why own the terminal layer?

Native Windows is not a goal, removing crossterm's main adoption argument.
`lh-terminal` owns Unix termios/restoration, legacy/kitty keys, paste,
mouse/focus and row diffs, not emulation. A framework does not replace history
or the composer; the browser shares the pure view, not native terminal I/O.

`lh-web` uses `pulldown-cmark` without its HTML renderer for semantic
CommonMark blocks, including nested lists that the terminal's line projection
cannot represent. The parser adds `unicase` to the lockfile. The ES modules
use the browser's DOM, fetch and WebAssembly APIs. Plain native builds need
neither the browser parser nor a Wasm linker.

## Which packages are in Cargo.lock now?

Lock enumeration gives 68 package/version identities: 13 workspace, 55 registry.
Build/dev and inactive targets count, not just linked runtime crates.
- `arraydeque`: YAML scanner lookahead.
- `bitflags`: Apple security flags and Markdown parser options.
- `cc`: build ring native code.
- `cfg-if`: target-specific selection.
- `core-foundation`: Apple object wrappers.
- `core-foundation-sys`: Apple object FFI.
- `find-msvc-tools`: locate Windows native compiler.
- `getrandom`: OS randomness for ring.
- `httparse`: HTTP head parsing.
- `itoa`: JSON integer formatting.
- `lh`: native CLI entry point.
- `lh-config`: configuration and generated manual.
- `lh-core`: portable values, policy and formats.
- `lh-daemon`: session actors and workers.
- `lh-front`: styled lines, Markdown and widths.
- `lh-host`: native I/O, HTTP, MCP and credentials.
- `lh-session`: log fold and pure session machine.
- `lh-terminal`: Unix terminal input and painting.
- `lh-testkit`: development-only fixtures and peers.
- `lh-view`: shared composer, outline and interaction.
- `lh-web`: portable browser session coordinator and Wasm boundary.
- `lh-wire`: provider codecs and SSE.
- `lh-yaml`: bounded marked YAML trees.
- `libc`: Unix syscall bindings.
- `memchr`: byte searching in JSON and Markdown.
- `once_cell`: TLS lazy initialization.
- `openssl-probe`: Unix certificate paths, not OpenSSL TLS.
- `proc-macro2`: derive token representation.
- `pulldown-cmark`: CommonMark parsing for browser DOM projection.
- `quote`: derive token generation.
- `regex-lite`: policy and tool-pattern matching.
- `ring`: TLS crypto, hashes and signatures.
- `rustls`: TLS protocol implementation.
- `rustls-native-certs`: OS trust-root loading.
- `rustls-pki-types`: certificate and key types.
- `rustls-webpki`: certificate verification.
- `saphyr-parser`: YAML grammar/events.
- `schannel`: Windows certificate-store access.
- `security-framework`: Apple trust-store access.
- `security-framework-sys`: Apple Security FFI.
- `serde`: serialization traits and facade.
- `serde_core`: serialization core traits.
- `serde_derive`: serialization derives.
- `serde_json`: JSON values and raw JSON.
- `shlex`: native compiler argument splitting.
- `subtle`: constant-time crypto primitives.
- `syn`: derive syntax parsing.
- `thiserror`: YAML parser error derives.
- `thiserror-impl`: error derive implementation.
- `unicase`: case-insensitive Markdown reference labels.
- `unicode-ident`: derive identifier parsing.
- `unicode-width`: terminal display-cell widths.
- `untrusted`: checked crypto-input reading.
- `wasi`: WASI randomness bindings.
- `windows-link`: Windows import linkage.
- `windows-sys 0.52.0`: ring Windows system bindings.
- `windows-sys 0.61.2`: certificate-store Windows bindings.
- `windows-targets`: Windows target import dispatch.
- `windows_aarch64_gnullvm`: ARM64 GNU/LLVM import libraries.
- `windows_aarch64_msvc`: ARM64 MSVC import libraries.
- `windows_i686_gnu`: x86 GNU import libraries.
- `windows_i686_gnullvm`: x86 GNU/LLVM import libraries.
- `windows_i686_msvc`: x86 MSVC import libraries.
- `windows_x86_64_gnu`: x64 GNU import libraries.
- `windows_x86_64_gnullvm`: x64 GNU/LLVM import libraries.
- `windows_x86_64_msvc`: x64 MSVC import libraries.
- `zeroize`: erase sensitive buffers.
- `zmij`: JSON float formatting.
