# Native remote MCP: slices 1–4

One lazy per-server RPC/catalog owner serves stdio and Streamable HTTP.
Configure exactly one of `command` or `url`; remote options include `headers`,
`allow_http`, `dialect`, `timeout_s`, and either `credential_command` argv or `oauth`.
OAuth config pins `issuer`, optional registered `client_id`, `scopes`, `callback_port`.
HTTPS is required except explicit MCP plaintext opt-in/literal loopback; OAuth stays HTTPS.
Header values are redacted. Proxy lookup and redirects are disabled; credentials never follow redirects.

Current dialect uses 2026-07-28 metadata/`server/discover`; legacy negotiates
2025-11-25, 2025-06-18, 2025-03-26 or 2024-11-05 and retains a private session.
Only typed incompatibility permits one attempt at the other dialect, never authentication or ambiguity.
HTTP bodies/messages ≤16 MiB, SSE ≤1,024 events, routing retained paths ≤4 MiB;
all requests share an absolute deadline. Invalid routing fails before dispatch.
RPC preserves exact raw result bytes; daemon `values.rs` alone formats retained values.
401 means `sign in`, never replay/browser launch; post-dispatch failure means unknown outcome.
No reconnect/resume, tasks, input/MRTR or HTTP server requests; stdio supervision remains.
HTTP catalog failure stops preflight; stdio can still call after catalog failure.

Credentials stay behind `Credentials { headers, refused }`; HTTP pins headers per operation.
Rotation stops that operation. argv stdout is bounded/trimmed/cached until refusal;
exit 5 means sign in; stderr is private. No fetched credential reaches child argv/environment.
OAuth uses code/S256 PKCE, random state, exact loopback Host/redirect and issuer binding.
0600 atomic token records under the host state root's `lh/mcp/credentials` have a 0700 parent;
locks, binding fingerprints, generations and pre-refresh tombstones prevent stale-token resurrection.
Refresh saves before use. No new dependency, Keychain, CIMD or helper packaging.
Daemon and `lh mcp tools` bind credentials lazily; direct `lh mcp login NAME`/`logout NAME`
select an offered profile server. Login prints only to `/dev/tty`, starts no browser child;
a fixed callback port supports SSH forwarding. Logout is local, not AS revocation.
Legacy engine/runtime explicitly refuse remote configuration. Raw/decoded/rendered secret guards
also inspect duplicate/escaped JSON members without changing returned bytes.

## Size decision and evidence

Slice 3: **1,470 → 1,445 production physical lines (25 saved)**, excluding tests/`cfg(test)`.
Removed the spec-only capability-advertisement prerequisite (15 lines): no named server
needs lh to reject missing `response_types_supported`, `grant_types_supported` or S256 metadata.
Requests still always use code/S256; there is no implicit-flow/plain-PKCE fallback.
Reused config's identical scope validator and HTTPS URL function (10 lines); no behavior lost.
This is a modest reduction, not a claim that unverified compatibility code is unnecessary.
The table partitions all 1,445 lines, including comments/blanks; shared helpers count once.
Paths abbreviate `crates/host/src/mcp/`; `O` = `oauth.rs`, `D/B/T/N` = `oauth/{discovery,browser,token,net}.rs`.
“All six” = Atlassian, Slack, Figma, Airtable, Mixpanel, Google; **unverified** means
retained pending live evidence, not a promise that every vendor exercises that branch.
Public docs: [Atlassian][a] describes OAuth 2.1; [Slack][s] documents PRM/AS discovery,
registered apps, no DCR, and PKCE support; [Airtable][t] explicitly needs DCR (CIMD can fail).
[Google][g] Developer Knowledge documents API-key/ADC bearer paths and no DCR;
this does not qualify Gmail/Calendar or another Google server. Figma's documentation
returned no usable content; Mixpanel's documentation returned HTTP 308. Both remain unverified.
Slack app approval/registration and Google setup are prerequisites, not automatic lh provisioning;
confidential-client login is unsupported; use fixed headers/argv for externally acquired tokens.

Offline qualification uses finite HTTP bytes, injected clocks and private temporary stores;
no personal endpoints, real credentials, real state, live browser login or vendor reach was tested.
Official conformance assets/driver are absent; no official pass is claimed. Intended pins:
suite `96a6f9478b7f2e125cf0360a213383cf57533893` (0.2.0-alpha.12), spec `06e923405df3df242f1471b9300d9db90ebd10fd`.

[a]: https://support.atlassian.com/atlassian-ai-gateway/docs/get-started-with-the-atlassian-remote-mcp-server/
[s]: https://docs.slack.dev/ai/slack-mcp-server/
[t]: https://support.airtable.com/docs/using-the-airtable-mcp-server
[g]: https://developers.google.com/knowledge/mcp

| OAuth/discovery behavior (source range) | Lines | Named-server need / decision |
| --- | ---: | --- |
| Metadata models/imports (`D:1–29`) | 29 | All six: shared support; unverified exact fields |
| Bounded JSON GET, 404/405 fallback, origin helper (`D:30–42`) | 13 | Slack discovery; fallback details all six unverified |
| Path/root protected-resource candidates (`D:43–52`) | 10 | Slack root documented; path fallback all six unverified |
| AS/OIDC issuer-path candidate variants (`D:53–68`) | 16 | Slack AS documented; OIDC/path variants all six unverified, retained |
| Bearer challenges, quotes/escapes, duplicate rejection (`D:69–142`) | 74 | All six unverified; retain bounded/security parsing |
| Challenge metadata same-origin restriction (`D:143–154`) | 12 | All six: security boundary, not vendor convenience |
| PRM-only root slash equivalence (`D:155–170`) | 16 | All six unverified, retained; issuer otherwise exact |
| Nonmutating probe, endpoint-only routing headers, PRM/resource/AS binding (`D:171–239`) | 69 | All six unverified wire details; preserve isolation |
| Challenge/config/PRM scopes, merge/dedup/limits (`D:240–252`) | 13 | Slack/Google scopes documented; merge rules all six unverified |
| Exact issuer/HTTPS authorization+token endpoints (`D:253–269`) | 17 | All six: security boundary |
| Owner/imports/construction (`O:1–36`) | 36 | All six: shared OAuth support, native applicability unverified |
| Cached token, refresh tombstone, save-before-use, generation refusal (`O:37–96`) | 60 | Required refresh; all six exact rotation behavior unverified |
| Loopback/fixed port, registered client or DCR, state, code exchange, concurrent logout (`O:97–170`) | 74 | Airtable DCR documented; others' exact callback/client rules unverified |
| Code/S256 PKCE, scope/resource/state URL, safe errors (`O:171–198`) | 28 | PKCE required; Slack PKCE documented; other exact URL needs unverified |
| Callback imports/limit (`B:1–15`) | 15 | All six: shared bounded receiver |
| Strict decoding, duplicates, state/iss/code/error checks (`B:16–69`) | 54 | All six: security; advertised mandatory `iss` unverified |
| Cancellable wait, loopback accept, 8 attempts, favicon, fixed reply (`B:70–115`) | 46 | All six: bounded browser support; favicon need unverified |
| 16 KiB/10 s HTTP head, exact GET/Host, no body (`B:116–168`) | 53 | All six: security boundary |
| Bearer/lifetime/scope validation; omitted refresh-token preservation (`T:1–67`) | 67 | Required refresh; all six exact responses unverified |
| Public DCR, exact redirect, refuse client secrets/CIMD (`T:68–102`) | 35 | Airtable documented; Slack/Google no DCR; others unverified |
| Refresh grant with resource parameter (`T:103–126`) | 24 | Required refresh; all six resource-parameter need unverified |
| No-proxy/no-redirect JSON exchanges, 32 KiB/30 s/deadline (`N`, production only) | 76 | All six: credential isolation and bounds |
| 0600 atomic store, 0700 parent, binding, locks/CAS/tombstones (`store.rs`, production only) | 188 | Required private persistence; all six security support |
| Remaining slice-3 config/static/argv/transport/RPC credential wiring (net delta) | 420 | Google ADC/API key documented; other external-token paths unverified |
