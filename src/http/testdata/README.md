# Test-only TLS material

Public, synthetic keys for the TLS tests in `src/http.rs`; never trusted by the
system. P-256, SAN `fixture.test` and `localhost` (no `127.0.0.1`, for the
wrong-host test).
Made with OpenSSL 3.6.3 on 2026-09-08; expires 2036. The CA key was discarded.
The tests serve these from rustls (`ServerConfig`), so the suite needs no
OpenSSL to run.
