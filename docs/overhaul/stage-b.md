# Stage B: remove the old stack

Based on `wt/overhaul-AGt0lS:docs/overhaul/cut.md`, with yaml explicitly retained.

## Scope

- Remove tui/runtime/engine/serve/wasm, web/desktop and their exclusive browser,
  packaging, performance and qualification tooling.
- Keep yaml and its test step. The portable compile fence is core/yaml/config/front.
- Remove the custom wasm profile and prune the lockfile. Native build no longer
  embeds a browser artifact; Nix checks/packages mirror the reduced task graph.
- No stage-B edits in any kept crate, including host/core/config/front, or in
  session/view/terminal. Metadata reports no kept-to-deleted dependency.
- The extra orphan cleanup is `tests/scenarios/`: those ten tables were used
  only by the deleted engine after stage A copied applicable CLI tables into
  `crates/lh/tests/binary/scenarios/`. Browser tests and scripts are named by
  the inventory. Shared provenance remains for lh, minus its deleted web input.

## Checks

- Rebased stage A: cargo test -p lh passes: 10 CLI, 73 binary, 19 spawn;
  75 binary regressions remain explicitly ignored in cut-gaps.md. One newly
  exposed G09 catalog-cache behavior retains its assertion, ignored rather than
  redefined. Spine attach clock handling and its PTY helper are kept verbatim.
- Warm unscaled measurements: fmt 729 ms, clippy 273 ms, wasm-core 124 ms.
  Their changed-content windows become 2/2/1 seconds. No retained test window changes.
- Native release build (`mk build`) and Nix flake evaluation (`--offline --no-build`)
  pass. Nix builds and incompatible-system outputs were not executed.
- Requested scaled gate: exit 1, `target/stage-b-gate.log`. No matches for
  `FAILED|panicked|^error` (zero real matching failure lines), but one real budget
  failure: lh-view exceeded its unchanged scaled 8-second window at 8030 ms.
  The last output is `Running tests/live.rs`, before any harness verdict.
- Diagnostic serial execution of only that file passes all seven tests in
  <0.01 seconds. No protected source or unchanged window was altered to hide
  the unresolved startup/scheduling stall; no unchanged full-gate retry.
- All gate steps not reached after that timeout were tested separately:
  lh-terminal/lh/host/core/yaml/config/front pass. This is not a green-gate claim.
