# Test-only TLS material

Public, synthetic keys for the TLS tests in `crates/lh-host/src/http.rs`; never trusted by the
system. P-256, SAN `fixture.test` and `localhost` (no `127.0.0.1`, for the
wrong-host test).
Made with OpenSSL 3.6.3 on 2026-09-08; expires 2036. The CA key was discarded.
The tests serve these from rustls (`ServerConfig`), so the suite needs no
OpenSSL to run.

`chatgpt.pem` is a separate synthetic leaf/root chain for `chatgpt.com` and
`fixture.test`, using the same public `server.key`. The cache-affinity tests
trust it only in their isolated client and tunnel through a loopback peer;
no test resolves or contacts the real ChatGPT host. Its CA key was discarded.
Both certificates use named-curve P-256 and ECDSA/SHA-256, not legacy SHA-1
or explicit EC parameters. The chain expires ten years after generation.
OpenSSL is not needed at test time.
