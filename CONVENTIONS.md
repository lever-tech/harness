# Engineering rules

Inspired by suckless: small scope, direct code, ordinary interfaces, understandable
cost. Not a promise of compliance with every upstream opinion.

**Reduce mechanisms, not guarantees.** A short implementation is not an excuse
to omit validation, cleanup, failure reporting, or tests.

- Keep the harness about inference, controlled execution, and conversation
  continuity. Editing, search, prompt rendering, MCP access, and model serving
  belong in independently useful external programs. No mandatory glue framework.
- Prefer one coherent workflow over overlapping settings. Runtime configuration
  is validated data, not source patches or executable templates.
- Make common operations easy through a few consistent rules. Unify operations
  that have the same meaning; separate genuinely different effects. Prefer a
  minimal, complete, flexible API over extra verbs, switches, or implicit state.
  Revisit existing interfaces and code when there is a clearly better design;
  correctness and explicit failure take precedence over convenience.
- Use concrete types, narrow modules, explicit state transitions, and owned
  resources. Avoid registries, factories, generic context bags, speculative
  traits, plugin runtimes, daemons, and process-per-responsibility designs.
- Pass I/O capabilities to operations. Use RAII for cleanup. Explain unsafe Unix
  calls at the site and keep them out of protocol/policy code.
- Validate external data with ordinary errors. Reserve assertions for internal
  invariants. Bound retained data and operations; name and test limit outcomes.
- Keep terminal/protocol text distinct. Never leak credentials through errors,
  logs, argv, or child environments. Test redaction with synthetic secrets only.
- Judge dependencies by whole-system cost: safety, maintenance, build/setup,
  helpers, CPU, memory, and binary size. No zero-dependency rule; no homemade
  TLS, DNS, JSON, crypto, or regex engine.
- Use Rust naming and `cargo fmt`; cohesive functions, direct control flow,
  short scopes, no arbitrary line quotas. Author source directly; use serializers
  for protocol data and literal fixtures when syntax itself is under test.
- Test invalid inputs, interrupted transitions, cleanup, and failed persistence,
  not just success. Unit and integration tests must not require provider access.
- Close slices with a complete diff/ownership review, formatter, Clippy, tests,
  measured costs, and explicit verification gaps. Never infer runtime platform
  support from a successful cross-build.
- Fetch/install/update, live account operations, publication, and destructive
  changes require applicable approval. Never modify the historical project.

The CLI and formats may still change deliberately. No compatibility shim is
required merely because the prototype happened to expose something. Safety
properties and user-visible semantics must nevertheless be documented honestly.
