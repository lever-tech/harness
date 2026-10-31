# lh

Lever Harness runs model conversations and rule-checked tools from a Unix
executable. It streams replies in a terminal, scripts or a browser, and keeps
messages, tool results and usage in private, append-only session logs.

Conversations can continue across models and providers, with protocol-specific
state checked before replay. Media read through shell commands, MCP results and
delegated child results feed back into session history and accounting. Policies
control calls; they are not a sandbox.

Experimental. See [tested platforms and deployment limits](USAGE.md#deployment).

- [Usage, setup and safety](USAGE.md)
- [Default configuration](crates/lh-config/src/config.yaml)
- [Offline session audits and tracing](crates/lh-host/examples/session_audit/README.md)
- [Dependencies](DEPENDENCIES.md)
- [Engineering conventions](CONVENTIONS.md) and [agent guide](AGENTS.md)
