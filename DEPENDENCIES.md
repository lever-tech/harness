# Dependencies and qualification

This records development evidence, not a portable distribution manifest or a
provider-support claim. Cargo.lock owns crate versions/checksums; flake.lock owns
the Nix revision. Runtime never downloads, updates, or installs anything.

## Selected components

The flake pins nixpkgs `c043004d1c6985732bcc1cbc5a9c9aecbbb4e0f0`. On the tested
macOS ARM64 host it supplies rustc 1.97.1, Cargo reporting 1.97.0, rustfmt/Clippy,
and the native compiler/test tools. No minimum Rust or OS version is qualified.

| Direct crate (locked version) | Purpose |
| --- | --- |
| `serde` 1.0.229, `serde_json` 1.0.151 | Typed formats and syntax; a small visitor adds duplicate-key/depth rejection |
| `regex-lite` 0.1.9 | Policy patterns; no normal dependencies or regex FFI |
| `reqwest` 0.12.28 | HTTP via Rustls/system roots; defaults off, native-root TLS only |
| `tokio` 1.53.1 | Current-thread transport runtime, timers, cancellation race; only rt/net/time/macros features |
| `url` 2.5.8 | Endpoint and OAuth form/query encoding |
| `httparse` 1.10.1 | Bounded loopback callback HTTP-head parsing |
| `libc` 0.2.189 | Narrow Unix file, signal, poll, wait, and process-group integration |
| `crossterm` 0.29.0 | Raw mode, alternate screen, terminal input/mouse/resize and paste; defaults off, only `events` and `bracketed-paste` |
| `unicode-width` 0.2.2 | Terminal column widths; default features off |
| `getrandom` 0.3.4, `sha2` 0.10.9, `base64` 0.22.1, `subtle` 2.6.1 | OS randomness, PKCE/argument hashes, encoding, constant-time state comparison |

Reqwest/Tokio have a substantial transitive graph. They are selected to avoid
owning TLS, DNS, HTTP, and cancellation machinery—not presented as dependency-free
networking. HTTP/1 only, redirects/retries disabled, no idle connection pool,
no ambient proxies by default. The serialized model request buffer moves into
the request rather than remaining alongside a second transport copy. Rustls uses
ring's maintained crypto implementation, which requires native build tools.

Test-only: `tempfile` 3.27.0 and `openssl` 0.10.81 with Nix OpenSSL 3.6.3.
The independent TLS peer is compiled Rust/OpenSSL, not Python, a provider, an
external service, or the product's own TLS engine. Its disclosed synthetic key
and certificate provenance live in `tests/fixtures/tls/README.md`.

No PCRE2 source/build, bindgen, curl, Codex executable, or Zig runtime/build is
required. A PCRE2 archive fetched during initial planning may remain in the
shared Nix store; this project no longer references it.

### Terminal dependency decision

The UI uses Crossterm directly, not Ratatui or another widget/layout framework.
Its input parser and terminal lifecycle avoid a local escape-sequence/raw-mode
backend. [Crossterm's feature list][crossterm-features] was reviewed on 2026-09-18;
Cargo's feature graph confirms only events and bracketed paste are enabled.
No async event stream, derive-more, Windows backend, clipboard/OSC52, or Serde
integration is enabled. Unicode-width supplies column measurements rather than
bundling a general text editor. Character-based editing and conservative joined
emoji wrapping are documented limitations.

The lockfile adds 12 packages (two direct dependencies, plus synchronization,
signal handling, documentation helpers, and a target-specific Redox package).
This is not a zero-dependency claim. No application runtime/thread pool or UI
framework is added: one UI thread owns the terminal, and one joined worker runs
the existing serial engine, with an eight-event bounded channel.

Known limitation: Crossterm 0.29's Unix event source, with mio's edge-triggered
epoll, can drop a pending tty readiness when SIGWINCH and input arrive in the
same poll batch. The resize branch returns before the tty token is read, and
edge-triggered epoll does not report the still-readable descriptor again, so the
input is delayed until the next input edge (not lost permanently). It reproduced
in the pty tests in roughly 1 of 30 runs; upstream master still returns early in
`src/event/source/unix/mio.rs`. The TUI tests wait for the resize redraw before
sending input, which keeps the two events in separate poll batches. A real fix
requires a crossterm/mio change, not harness policy or shell code.

## Regex decision and research

Reviewed primary documentation on 2026-09-18:

| Candidate | Finding |
| --- | --- |
| [`regex-lite` 0.1.9][lite] | Selected: no normal dependencies; explicitly optimized for binary size/compile time. UTF-8 character matching, ASCII-oriented classes/folding, bounded compilation, `O(m × n)` matching. |
| [`regex` 1.13.1 byte API][bytes], [feature graph][features] | Could preserve byte matching with defaults off and `std` only, but still needs regex-automata/regex-syntax. No longer justified once prototype compatibility was waived. |
| [`fancy-regex` 0.19.2][fancy] | Adds backreferences/lookaround and potentially exponential backtracking. More machinery without a demonstrated need; not a PCRE2 compatibility layer. |

The user explicitly prioritized quality/minimality over prototype compatibility.
Policy therefore uses the documented Rust regex dialect, with no importer,
fallback engine, emulation, or compatibility version bump. Backreferences and
lookaround fail; `.` matches a character; `$` does not implicitly match before
a final LF. Existing patterns require review: a changed deny match can expose
an allow fallback. Whole-command examples use `\A…\z`.

Source/input/compiled-size/nesting limits remain, but they are not PCRE2's
step/depth/heap mechanisms. No claim of equal memory usage, universal runtime
deadline, or the smallest possible binary. Cargo's resolved graph confirms
regex-lite's default `std`/`string` features and no regex dependencies. See
[upstream limits and untrusted-input guidance][limits].

## Experimental Codex protocol evidence

Carried from the historical prototype's source review, pinned to OpenAI Codex
`f45115a13746bca56274551136cb9bc6dbcbf203`, not a stable public API or independent
OAuth registration/authorization guarantee:

- [Browser flow and registered localhost redirects][browser]: independent random
  state/PKCE, fixed issuer/client, reduced inference/refresh scopes, honest harness
  identity. No borrowed credentials or Codex impersonation.
- [Device grant][device] and [token management][tokens]: owned credentials and
  account binding. JWT payloads are issuer-response metadata, not locally verified
  signatures. Regional/FedRAMP routes remain unsupported.
- [Responses stream parser][responses]: output-item completion and terminal proof;
  compact completed events may omit repeated status/output. Opaque encrypted
  reasoning is retained, never promoted to instructions or permissions.
- [Model catalog endpoint][catalog]: compatibility selector `client_version=0.153.0`,
  not the harness version or a bundled guessed model catalog.

These links explain the implementation, not current provider entitlement or
terms. No real credentials were read and no live account requests were made
during the Rust migration. Provider/account/model qualification remains pending.

## Verification

On 2026-09-18, macOS ARM64: offline tests exercise both wires through the CLI,
whole-batch rejection, ask/deny, within-run and cross-invocation continuation,
model overrides, credential scrubbing, process cleanup, timeouts/output limits,
cancellation, broken/blocked
stdout, private sessions, poisoned append, inspection gaps, duplicate JSON,
stream splitting, and bounded inputs. Auth fixtures cover callback validation,
synthetic device login, durable pre-rotation markers, concurrent refresh,
revocation/disconnect/account change, and failed post-refresh saves. Independent
TLS tests reject untrusted roots and wrong hostnames before HTTP publication.

Continuation tests cover both wires, exact opaque Responses replay, changed
policy paths and credential variables, closed approval/step-limit/failure turns,
no replay of provisional text, identity mismatches, context/history bounds,
competing writers, empty/interrupted headers, corrupt interior records, missing
results/artifacts, poisoned appends, and artifact collisions. Scratch counters
prove that loading/inspection does not rerun historical tools, including when a
result is missing after a command has already run. That continuation slice added
no dependency; the later TUI additions are listed above.

Pre-TUI closing run: **51/51 tests pass in debug and release** (31 unit, 16 CLI/agent,
3 HTTP, 1 independent TLS). Formatter and all-target Clippy with warnings denied
pass. All tests are offline. Counts group multiple scenarios and split widths;
they are not a claim of one-to-one equivalence with the Zig test suite.

Release profile: thin LTO, one codegen unit, debug information stripped. Pre-TUI
executable size: **4,157,280 bytes**, up 144,384 bytes (3.6%) from the
pre-continuation build. `/usr/bin/time -l` for two sample `pwd` policy checks
reported **6,504,448 bytes maximum RSS** and **1,655,096 bytes peak memory
footprint**. Elapsed time was **0.48 seconds** for the first post-build sample and
**0.01 seconds** for the repeat. These are different OS metrics, not interchangeable;
these short policy-only samples are not inference/continuation memory, a latency
benchmark, or a whole-process-set budget.

`otool -L` reports system Security/CoreFoundation/libSystem plus **Nix-store
libiconv 115.100.1**. No PCRE2 or OpenSSL product linkage. The binary is a Nix
development artifact, **not a qualified relocatable distribution**. Portable
packaging must address that store reference rather than copy this executable
elsewhere and assume it is standalone.

Remaining qualification: native Linux and other architectures/minimum OSes;
real browser/device accounts, model entitlement, and live opaque continuation;
broad proxy/regional behavior; physical power loss; arbitrary-policy worst-case
headroom; large-context/output/concurrency RSS and latency; pathological OS/TTY/
filesystem stalls. Ordinary unread-stdout cancellation is tested, but request
timers are not universal deadlines around blocking consumer or filesystem work.

No publication, telemetry, account access, or credential migration was performed.
No project distribution license has been selected; review dependency notices and
distribution obligations before a public release. Legacy qualification results
and licenses for legacy-only dependencies are not silently carried forward.

### Initial TUI qualification

On 2026-09-18, macOS ARM64: **69/69 tests pass in debug and release** (45 unit,
16 CLI/agent, 3 HTTP, 1 TLS, 4 pseudo-terminal integration). All-target Clippy with
warnings denied, formatter, release build, and diff checks pass. Tests use only
synthetic configuration and owned loopback peers; no live provider/account access.

PTY tests exercise bare-command XDG startup, streaming, gray user rows, plain
assistant text, collapsed tools, mouse and keyboard expansion, bracketed multiline
paste, resizing, multiple turns, read-only reopening and cost restoration, partial
response failure without replay, Ctrl-C and SIGTERM during work, nonterminal and
missing-config rejection, and restoration of terminal flags/mouse/alternate screen.
Unit tests cover settings/path validation, unknown/duplicate fields, control/bidi
escaping, wide characters, long/zero-width input, display bounds, channel closure
and cancellation, and unavailable usage/pricing.

Product release size is **4,431,104 bytes**, up **273,824 bytes (6.6%)** from the
pre-TUI baseline. A two-second idle 120×24 PTY sample with synthetic configuration
and no request reported **6,848,512 bytes maximum RSS**, **1,687,864 bytes peak
memory footprint**, and **0.00 seconds user/system CPU** at the tool's precision.
Wall time was 2.63 seconds, including startup and the intentional idle interval.
This is a sample, not a latency benchmark or a hard memory budget. `otool -L`
still reports the same system libraries and Nix-store libiconv dependency.

Remaining TUI gaps: native Linux and physical terminal/emulator qualification,
large-history/flood peak resource profiling, real provider usage/billing behavior,
and grapheme-aware editing. OS-level TTY stalls and SIGKILL cannot guarantee
cleanup. Subscription pricing, cached-token discounts and provider billing are
not inferred from token counts. Guided XDG setup publication is covered by the
existing no-clobber primitives; the live account setup path was not exercised.

### Interactive approval qualification

On 2026-09-18, macOS ARM64: **76/76 tests pass in debug and release** (48 unit,
16 CLI/agent, 3 HTTP, 1 TLS, 8 pseudo-terminal integration). Formatter, all-target
Clippy with warnings denied, release build, and diff checks pass. No dependency
was added and no real provider, credential, or policy file was used or changed.

Approval tests cover mouse and keyboard approve-once, Enter/default denial,
mouse denial, repeated identical commands requiring fresh approval, unchanged
policy files, stale/closed reply channels, paste rejection, escaped invisible
bytes, full review of long commands, narrow-terminal rejection, cancellation,
Ctrl-D/SIGTERM while waiting, reconciliation of later calls as not executed,
read-only reopening without restored grants, rejection of forged approvals on
deny records, and hard-deny rules offering no override. Existing headless ask
tests still pass. A cancellation fixture now has separate startup and shutdown
deadlines instead of spending its cleanup budget on a competing-writer probe.

Release size: **4,450,880 bytes**, up **19,776 bytes (0.45%)** from the initial TUI.
A two-second idle 120×24 PTY sample (no model request) reported **6,799,360 bytes
maximum RSS**, **1,638,712 bytes peak memory footprint**, 0.00 seconds user/system
CPU at the tool's precision, and 2.48 seconds wall time including the intentional
idle interval. Differences between short samples are not an improvement claim.
Pending-approval peak-resource profiling, native Linux, physical terminals and
live provider qualification remain open. Approval freezes the prepared values,
not filesystem contents, and session appends are still not power-loss transactions.

[lite]: https://docs.rs/regex-lite/0.1.9/regex_lite/
[crossterm-features]: https://docs.rs/crate/crossterm/0.29.0/features
[limits]: https://docs.rs/regex-lite/0.1.9/regex_lite/#untrusted-input
[bytes]: https://docs.rs/regex/1.13.1/regex/bytes/index.html
[features]: https://docs.rs/crate/regex/1.13.1/features
[fancy]: https://docs.rs/fancy-regex/0.19.2/fancy_regex/
[browser]: https://github.com/openai/codex/blob/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs/login/src/server.rs
[device]: https://github.com/openai/codex/blob/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs/login/src/device_code_auth.rs
[tokens]: https://github.com/openai/codex/blob/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs/login/src/auth/manager.rs
[responses]: https://github.com/openai/codex/blob/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs/codex-api/src/sse/responses.rs
[catalog]: https://github.com/openai/codex/blob/f45115a13746bca56274551136cb9bc6dbcbf203/codex-rs/codex-api/src/endpoint/models.rs
