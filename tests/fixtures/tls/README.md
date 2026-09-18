# Public, test-only TLS material

Copied from the historical harness's synthetic fixtures; never used as system
trust or for real services. `server.key` is an intentionally disclosed test key,
not a credential. The CA private key is not retained.

Generated with OpenSSL 3.6.3 on 2026-09-08; leaf reissued 2026-09-09. P-256 CA
and leaf, SAN `fixture.test` and `localhost`, 3650-day validity. Numeric
`127.0.0.1` is deliberately absent for the wrong-host test. Regenerate before
2036, retaining positive and negative verification tests.

`tests/tls.rs` uses an independent OpenSSL loopback peer to exercise the product's
Rustls transport. The explicit test CA is never installed in a trust store.
