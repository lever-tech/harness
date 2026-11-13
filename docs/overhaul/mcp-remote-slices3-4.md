# Native MCP credential and wiring qualification

Slice 3 adds fixed headers, bounded argv credential commands and native public
OAuth behind `Credentials { headers, refused }`. SHA-256 and random bytes reuse
`file::sha256` / `file::random` and the workspace's existing ring dependency.
No package, Keychain integration, CIMD document or installed helper is added.

One 0600 record per server lives under the supplied host environment's state root,
in `lh/mcp/credentials`, with a checked private 0700 parent. Resource, issuer,
configured client, scopes and static context are bound by a fingerprint. The
existing private file/rename/sync primitives implement atomic replacement.
Per-server cross-process locks, generation checks, and a durable tombstone before
refresh prevent stale writers, spent-refresh reuse and logout resurrection.
A refused OAuth credential is invalidated only when its generation still matches.
A command token is cached until refusal; its stdout is trimmed and validated,
stderr/failure facts never leave the credential implementation, and exit 5 means
`sign in`. Commands use argv directly, with no implicit interpreter.

Discovery retains the owner's resource/issuer binding and bounded challenge
algorithms. Authorization code uses S256 PKCE, unpredictable state, an exact
loopback redirect/Host and issuer validation. Public dynamic registration is
available only when no registered client is configured and the pinned issuer
advertises it. Refresh and token exchange retain the resource parameter, reject
redirects, have 32 KiB / 30 s exchange bounds, and save before publishing a token.
OAuth internals do not cross into `http.rs`; that module owns only its boxed
credential implementation and whole-message wire state.

Slice 4 binds credentials lazily to daemon jobs and existing CLI listings. Direct
`lh mcp login NAME` / `logout NAME` select an offered server of the requested
profile. Login writes its URL only to `/dev/tty`, opens no browser child, and
supports a fixed SSH-forwarded callback port. No session/view/terminal protocol
change or credential-bearing daemon message was needed. Logout is a local
persistent tombstone, not an AS revocation or a vault-command operation.

HTTP pins credential headers across discovery/catalog/dispatch. Rotation ends
that operation before further MCP I/O; a new explicit operation can use the saved
identity. Refusal never causes replay or browser launch. Failed/cancelled HTTP
exchanges close local sockets and do not claim the remote tool stopped.

The owner's decoded/raw secret inspection is retained, with bounded inspection
of every original JSON string as well: duplicate members must not hide escaped
credentials from a decoded Value. Bounded rendered-copy inspection also covers
escape-suffix echoes. Neither inspection nor transport replaces a raw result.
Both HTTP dialects exercise the same exact null/large-number/mixed-part fixture;
the existing daemon `values.rs` remains the sole retained-value formatter.

New acceptance tests use finite HTTP bytes, synthetic commands/credentials and
injected clocks; token-file tests use private temporary directories. A real
browser/socket login, personal endpoint and real state directory were not used.
The official pinned conformance assets/driver remain absent, as documented in
`mcp-remote-slice2.md`; no official conformance or live-vendor reach is claimed.

The old adapter, claude-code helper and keychain-helper packaging paths were
already absent from this branch; there was nothing further to delete. The
legacy engine/runtime still explicitly refuses remote targets; the native daemon,
CLI listing and direct credential commands are the supported paths here.
