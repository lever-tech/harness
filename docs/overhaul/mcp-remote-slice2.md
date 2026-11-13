# Remote MCP, slice 2

The native host now accepts Streamable HTTP beside stdio through the same lazy,
per-server RPC/catalog owner. HTTP owns `Box<dyn Credentials>`; the only concrete
implementation copies fixed configured headers (possibly empty). No credential
command, OAuth, token store, browser or login command is introduced.

Configuration uses exactly one of `command` or `url`. Remote fields are `url`,
`headers`, `allow_http`, `dialect` (`current` or `legacy`) and `timeout_s`.
Configuration/debug views redact header values. TLS is required except literal
loopback HTTP or explicit plaintext opt-in. Proxy environment lookup is disabled
for MCP. No credentials are attached to a redirected destination.

Current uses 2026-07-28 request metadata and `server/discover`; legacy negotiates
one of 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05, acknowledges initialization
and retains a private session handle. An unspecified dialect permits at most one
attempt each, and only explicit incompatibility permits fallback. Authentication,
cancellation, timeouts and ambiguous disconnects do not trigger fallback.

HTTP reuses the native client/head/body parsers and core SSE framer. Every request
keeps the operation's absolute deadline. Bodies/messages are bounded at 16 MiB,
SSE at 1,024 events, and headers at the existing HTTP parser bounds. Routing reuses
the owner's schema-location walk and scalar encoding, with an additional 4 MiB
aggregate retained-path budget. Invalid routing leaves the tool listed but fails
its call explicitly, before dispatch. Optional/null fields cannot hide collisions.

The HTTP wire does not repair or reserialize response result members. Shared RPC
extracts the exact raw member; daemon workers pass it to the existing `values.rs`.
A 401 calls `refused` with each challenge and returns only `sign in`. No automatic
replay, redirect, stream resume or reconnect is implemented. Failure after tool
dispatch reports an unknown remote outcome. Tasks, input/MRTR workflows and
server-initiated requests on HTTP response streams are explicitly unsupported.
Stdio retains its existing server-request handling and supervision.

The legacy engine/runtime explicitly refuses remote configuration rather than
inventing a command. The daemon and the existing `lh mcp tools` entry use native
remote targets. A failed HTTP catalog preflight now ends the operation instead of
falling through to a second discovery attempt. Stdio still permits a valid call
after catalog failure; routing annotations are not required for its dispatch.

## Qualification boundary

New acceptance tests run entirely over finite in-memory HTTP byte streams and
injected clocks; no DNS, sockets, sleeps, personal endpoints or credentials.
They exercise real framing, request metadata, dialect choice, sessions, routing,
limits, raw results, challenges and ambiguous dispatch outcomes. The existing
subprocess stdio tests and older socket-based HTTP client fixtures are retained.

Official conformance is **not run or claimed**. The intended pins remain suite
`96a6f9478b7f2e125cf0360a213383cf57533893` (0.2.0-alpha.12) and specification
`06e923405df3df242f1471b9300d9db90ebd10fd`. Neither suite/spec/scenario assets are
present in this repository or the inspected local harness cache. There is no
locked offline Nix derivation or conformance-only loopback sandbox here. Preparing
and qualifying those assets, the frozen requirements and the same-API driver
exceeds the one-hour allowance, so this slice omits the driver and pinning rather
than shipping an unverified second client or implying a conformance pass.
