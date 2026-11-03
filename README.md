# lh

Lever Harness runs model conversations and rule-checked tools from a Unix
executable. It streams replies in a terminal, scripts or a browser, and keeps
messages, tool results and usage in private, append-only session logs.

Conversations can continue across models and providers, with protocol-specific
state checked before replay. Media read through shell commands, MCP results and
delegated child results feed back into session history and accounting. Policies
control calls; they are not a sandbox.

Experimental: tested on macOS arm64 only.

- [Open decisions](NOTES.md)
- [Default configuration](crates/config/src/config.yaml); `lh config help` prints the manual
- [Agent guide](AGENTS.md)
