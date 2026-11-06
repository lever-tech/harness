## Rules

- Tests are offline, never contact a real provider.
- Tests never sleep or read the wall clock; they use the test clock.
- Bound every buffer, request, retry, wait, and test each limit.
- One writer per session log, and its lock is innermost. A format change bumps `session::VERSION`, with no converters.
- Credentials lh fetches never reach errors, logs, argv or child environments; children get lh's own environment whole.

- Crate edges point down. The portable crates (core, config, engine, front) do no I/O; their `clippy.toml` enforces it.
