-- lh tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")
local nix = bin("nix")
local node = bin("node")
local target = os.getenv("CARGO_TARGET_DIR") or ((os.getenv("PWD") or ".") .. "/target")
local wasm = target .. "/wasm32-unknown-unknown/wasm/lh_wasm.wasm"

-- Every gate step runs inside a wall window, and a step over its window fails
-- naming itself. `scripts/budget` measures it with GNU `date` and `timeout`,
-- which the devshell provides: run `mk` inside `nix develop`. A test that waits
-- on real time fails at once instead of making the gate slow to run: fix the
-- test, never raise the window. Each cargo step first runs the same command
-- untimed (tests with `--no-run`), so a window times the work, never rustc.
local budget = bin("sh")
local measure = (os.getenv("PWD") or ".") .. "/scripts/budget"
local function step(seconds, ...)
  return budget(measure, tostring(seconds), ...)
end
local function warmed(seconds, ...)
  return seq(cargo(...), step(seconds, "cargo", ...))
end
local function tests(seconds, ...)
  local run = { "test", "--offline", "--locked", ... }
  local build = { unpack(run) }
  build[#build + 1] = "--no-run"
  return seq(cargo(unpack(build)), step(seconds, "cargo", unpack(run)))
end

-- Provision dependencies once; fetching is the one step that needs network.
task("fetch", cargo("fetch", "--locked"))

task("fmt", cargo("fmt", "--all"))
task("fmt-check", step(10, "cargo", "fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- The fast gate, `mk check`: offline, lockfile-pinned, every workspace crate.
task("clippy", warmed(45, "clippy", "--offline", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"))
-- One step per test target, so an overrun names its target. The windows sum
-- to 40 s. `tests/worker.rs` is the spawn tests' child program, a module of
-- their binary; the examples' tests run in `test-audit` and
-- `test-compaction-eval`, so `lh-host` runs only its `--lib`. `lh-testkit`
-- has no test target: the tests that use it are its tests.
task("test", seq(
  tests(6, "-p", "lh", "--lib"),
  tests(14, "-p", "lh", "--test", "binary"),
  tests(4, "-p", "lh", "--test", "spawn"),
  tests(4, "-p", "lh-host", "--lib"),
  tests(3, "-p", "lh-core"),
  tests(2, "-p", "lh-config"),
  tests(2, "-p", "lh-engine"),
  tests(3, "-p", "lh-front"),
  tests(2, "-p", "lh-wasm")
))
-- The page's tests that need no WebAssembly build: `web/lh.test.mjs` needs
-- one and runs in `wasm-test`.
task("test-client-js", step(20, "node", "--test", "web/render.test.mjs", "web/app.test.mjs", "web/page.test.mjs"))
-- The portable crates build for the browser target. With Cargo's edges and
-- their `clippy.toml` lists of host calls, this is their fence.
task("wasm-core", warmed(30, "check", "--offline", "--locked", "-p", "lh-core", "-p", "lh-config", "-p", "lh-engine", "-p", "lh-front", "--target", "wasm32-unknown-unknown"))
-- The page's guard, after its own fixtures: it parses no HTML, evaluates no
-- string, keeps no command list of its own, and its sheet's colours keep
-- their contrast.
task("lint", seq(
  step(5, "node", "scripts/web-lint.mjs", "--self-test"),
  step(5, "node", "scripts/web-lint.mjs", "web")
))
task("check", needs("fmt-check", "clippy", "test", "test-client-js", "wasm-core", "lint"))

-- Slow checks. Run one only when you believe the task is finished and it is
-- your last step, or when the user asks: they are not part of `mk check`.
-- Linking the WebAssembly module stays out of `mk check`; its portable core's
-- build for the browser target is in it.
task("wasm", seq(
  cargo("build", "--offline", "--locked", "-p", "lh-wasm", "--target", "wasm32-unknown-unknown", "--profile", "wasm"),
  step(5, "sh", "-c", "cp " .. wasm .. " web/lh.wasm")
))
-- The page's own tests need the core compiled for the browser: an
-- explicit file list, because `web/lh.test.mjs` reads `LH_WASM`.
task("wasm-test", seq(
  cargo("build", "--offline", "--locked", "-p", "lh-wasm", "--target", "wasm32-unknown-unknown", "--profile", "wasm"),
  step(40, "env", "LH_WASM=" .. wasm, "node", "--test", "web/lh.test.mjs", "web/app.test.mjs", "web/render.test.mjs")
))
task("wasm-size", seq(
  cargo("build", "--offline", "--locked", "-p", "lh-wasm", "--target", "wasm32-unknown-unknown", "--profile", "wasm"),
  step(10, "node", "scripts/wasm-size.mjs", wasm)
))
task("test-release", cargo("test", "--offline", "--locked", "--release", "--workspace"))
-- The seeded tests with 20 times their cases, on new seeds; a failure prints
-- the `LH_SEED` that replays it.
task("fuzz", with_env({ LH_RUNS = "20" }, cargo("test", "--offline", "--locked", "--workspace", "--lib", "--test", "binary")))
task("build", cargo("build", "--offline", "--locked", "--release"))
-- What CI runs: the gate's commands, each a hermetic Nix build, plus the
-- WebAssembly module's tests and size.
task("ci", nix("flake", "check"))

task("audit", cargo("run", "--offline", "--locked", "-p", "lh-host", "--example", "session-audit", "--", args()))
task("test-audit", cargo("test", "--offline", "--locked", "-p", "lh-host", "--example", "session-audit"))
-- Explicit live opt-in: fixed Luna/medium, synthetic data, at most 3 inference attempts.
-- Nothing live runs in check/ci; the example refuses without --live.
task("eval-compaction", cargo("run", "--offline", "--locked", "-p", "lh", "--example", "compaction-eval", "--", args()))
task("test-compaction-eval", cargo("test", "--offline", "--locked", "-p", "lh", "--example", "compaction-eval"))
task("measure-tracing", cargo("test", "--offline", "--locked", "-p", "lh-host", "--lib", "session::trace::tests::capture_overhead", "--", "--ignored", "--nocapture"))
-- The performance budgets that exist (key to frame, idle CPU, admission to
-- request), measured on the release build in a temporary HOME with a
-- loopback provider. A missed budget is a finding printed on its row, not a
-- failure.
local release = target .. "/release/lh"
task("perf", seq(
  cargo("build", "--offline", "--locked", "--release", "--bin", "lh", "--example", "perf"),
  cargo("run", "--offline", "--locked", "--release", "--example", "perf", "--", release)
))
-- `mk run` opens the TUI; `mk run -- auth login` (or `-- --config FILE`) passes
-- arguments through to lh.
task("run", cargo("run", "--offline", "--locked", "--", args()))

-- The binary tests against another build of lh, as USAGE.md
-- documents: `mk test-bin` checks this worktree's debug build, and
-- `LH_BIN=PATH mk test-bin` checks a build of your own.
-- The path must be absolute: a binary test runs from a temporary directory.
local built = target .. "/debug/lh"
task("test-bin", seq(
  cargo("build", "--offline", "--locked"),
  with_env({ LH_BIN = os.getenv("LH_BIN") or built }, cargo("test", "--offline", "--locked", "--test", "binary"))
))
