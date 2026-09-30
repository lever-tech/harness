# Engineering rules

An auditable, resource-light agent. Suckless-inspired: small scope, direct code,
ordinary interfaces. Fewer mechanisms, never weaker guarantees. Every feature
must justify its code, context, and maintenance cost.

- Scope: inference, controlled execution, conversation continuity. Shell is the
  only model tool. Everything else (editing, search, MCP, model serving) is a
  separate program, composed through files, streams, and exit codes.
- One workflow over overlapping options. Configuration is validated data.
- Minimal, complete API: unify same-meaning operations, separate different
  effects, no implicit state. Redesign when a clearly better design exists.
- Concrete types, narrow modules, explicit state, owned resources, RAII. No
  registries, factories, speculative traits, plugins, daemons, or widget or
  async app frameworks. Tokio stays inside HTTP.
- Keep token refresh, session append, and `init` writes separate: their
  guarantees differ.
- The UI is inline: the terminal owns scrollback, search, and copy. Keep its
  logic in plain state (`ui/state.rs`: keys in, lines out; `ui/editor.rs`: the
  vim grammar over one text buffer) tested without a terminal; pty tests cover
  only what needs one. Follow vim where a key exists; add no key vim lacks.
- Validate external data with errors; assert only internal invariants. Bound
  every retained buffer and operation, and test each limit.
- Never leak credentials through errors, logs, argv, or child environments.
- Choose dependencies by whole-system cost. Never write your own TLS, DNS, JSON,
  crypto, or regex engine.
- `cargo fmt`, Clippy clean, direct control flow.
- Test failures, interruptions, and cleanup, not only success. Tests stay
  offline, with synthetic secrets.
- Finish a change with diff review, formatter, Clippy, tests, and a note of what
  was not verified.
- Ask before fetching, installing, live account actions, publishing, or
  destructive changes.
- Formats and CLI may change without compatibility shims; document behavior
  honestly.
- Build nothing speculative (queues, subagents, multiple clients) without a
  real workflow that needs it.
