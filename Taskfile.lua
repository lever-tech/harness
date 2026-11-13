-- lh tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")
local nix = bin("nix")
local node = bin("node")
-- Child checks run from temporary directories; resolve paths here, where
-- Cargo interprets a relative target directory, before handing them off.
local root = assert(require("posix.unistd").getcwd())
local function absolute(path)
  return path:sub(1, 1) == "/" and path or (root .. "/" .. path)
end
local target = absolute(os.getenv("CARGO_TARGET_DIR") or "target")
local wasm = target .. "/wasm32-unknown-unknown/wasm/lh_wasm.optimized.wasm"

-- Every gate step runs inside a wall window, and a step over its window fails
-- naming itself. `scripts/budget` measures it with GNU `date` and `timeout`,
-- which the devshell provides: run `mk` inside `nix develop`. A test that waits
-- on real time fails at once instead of making the gate slow to run: fix the
-- test, never raise the window. Each cargo step first runs the same command
-- untimed (tests choosing none), so a window times the work, never rustc nor
-- the scan macOS gives a new executable's first start (~0.5 s).
local budget = bin("sh")
local measure = root .. "/scripts/budget"
local function step(seconds, ...)
  return budget(measure, tostring(seconds), ...)
end
local function warmed(seconds, ...)
  return seq(cargo(...), step(seconds, "cargo", ...))
end
local function tests(seconds, ...)
  local run = { "test", "--offline", "--locked", ... }
  local warm = { unpack(run) }
  for _, word in ipairs({ "--", "--exact", "warm-up" }) do
    warm[#warm + 1] = word
  end
  return seq(cargo(unpack(warm)), with_env({ RUST_TEST_NOCAPTURE = "1" }, step(seconds, "cargo", unpack(run))))
end

-- Provision dependencies once; fetching is the one step that needs network.
task("fetch", cargo("fetch", "--locked"))

task("fmt", cargo("fmt", "--all"))
task("fmt-check", step(10, "cargo", "fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- Offline source-size comparison; explicit revisions/cached harnesses only.
task("loc", bin("python3")("scripts/loc-table.py", args()))

-- The fast gate, `mk check`: offline, lockfile-pinned, every workspace crate.
task("clippy", warmed(45, "clippy", "--offline", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"))
-- One step per target, or per crate when its suite fits one window. Windows
-- sum to 45 s. `crates/lh/tests/worker.rs` is the spawn tests' child program, a module of
-- their binary. `lh-testkit` has no test target: the tests that use it are its tests.
task("test", seq(
  tests(2, "-p", "lh-tui", "--lib"),
  tests(1, "-p", "lh-serve", "--lib"),
  tests(3, "-p", "lh-runtime", "--lib"),
  tests(2, "-p", "lh-session"),
  tests(2, "-p", "lh-daemon"),
  tests(2, "-p", "lh-view"),
  tests(2, "-p", "lh-terminal"),
  tests(1, "-p", "lh", "--bin", "lh"),
  -- Stage A, unscaled: binary 5.77 s; bin <0.01 s; spawn 1.31 s
  -- (the adapted inherited-fd case alone is 0.65 s). Keep bin/spawn windows.
  tests(8, "-p", "lh", "--test", "binary"),
  tests(4, "-p", "lh", "--test", "spawn"),
  tests(4, "-p", "lh-host", "--lib"),
  tests(3, "-p", "lh-core"),
  tests(2, "-p", "lh-yaml"),
  tests(2, "-p", "lh-config"),
  tests(2, "-p", "lh-engine"),
  tests(3, "-p", "lh-front"),
  tests(2, "-p", "lh-wasm")
))
-- Default to app/page tests. Explicit LH_WASM adds ABI tests against that
-- prebuilt module in the same gate run; this task never builds WebAssembly.
-- `wasm-test` remains the standalone build-and-test path.
local client_tests = { "web/app.test.mjs", "web/page.test.mjs" }
if os.getenv("LH_WASM") then
  client_tests[#client_tests + 1] = "web/lh.test.mjs"
end
task("test-client-js", step(20, "node", "--test", unpack(client_tests)))
-- The portable crates build for the browser target. With Cargo's edges and
-- their `clippy.toml` lists of host calls, this is their fence.
task("wasm-core", warmed(30, "check", "--offline", "--locked", "-p", "lh-core", "-p", "lh-yaml", "-p", "lh-config", "-p", "lh-engine", "-p", "lh-front", "--target", "wasm32-unknown-unknown"))
-- The page's guard, after its own fixtures: it parses no HTML, evaluates no
-- string, keeps no command list of its own, and its sheet's colours keep
-- their contrast.
task("lint", seq(
  step(5, "node", "scripts/web-lint.mjs", "--self-test"),
  step(5, "node", "scripts/web-lint.mjs", "web")
))
task("check", needs("fmt-check", "clippy", "test", "test-client-js", "wasm-core", "lint"))

-- Builds an unsigned macOS qualification shell; no GUI enters the gate.
task("desktop-attach", nix("build", ".#desktop-attach", "--no-link", "--print-out-paths"))

-- A pinned headless engine, separate from the fast gate and provider-free.
task("test-browser", seq(
  node("--test", "tests/browser/cdp.test.mjs"),
  step(60, "nix", "develop", "--offline", ".#browser", "-c", "node", "tests/browser/run.mjs")
))

-- Slow checks. Run one only when you believe the task is finished and it is
-- your last step, or when the user asks: they are not part of `mk check`.
-- Linking the WebAssembly module stays out of `mk check`; its portable core's
-- build for the browser target is in it. All final artifact paths use the
-- shared driver; Cargo's raw module stays separate from its optimized output.
task("wasm", seq(
  budget("scripts/build-wasm"),
  step(5, "cp", wasm, "web/lh.wasm")
))
-- The page's own tests need the core compiled for the browser: an
-- explicit file list, because `web/lh.test.mjs` reads `LH_WASM`.
task("wasm-test", seq(
  budget("scripts/build-wasm"),
  step(40, "env", "LH_WASM=" .. wasm, "node", "--test", "web/lh.test.mjs", "web/app.test.mjs")
))
task("test-release", seq(
  cargo("test", "--offline", "--locked", "--release", "--workspace"),
  cargo("test", "--offline", "--locked", "--release", "-p", "lh-host", "--lib", "session::cold_open::generated_gib_cold_open", "--", "--exact", "--ignored", "--nocapture"),
  cargo("test", "--offline", "--locked", "--release", "-p", "lh-tui", "--lib", "physical_acceptance::", "--", "--ignored", "--nocapture")
))
-- The seeded tests with 20 times their cases, on new seeds; a failure prints
-- the `LH_SEED` that replays it.
task("fuzz", with_env({ LH_RUNS = "20" }, cargo("test", "--offline", "--locked", "--workspace", "--lib", "--test", "binary")))
-- A distributable binary includes the built browser core, even in a clean
-- checkout. Never depend on an ignored web/lh.wasm from an earlier local build.
task("build", seq(
  budget("scripts/build-wasm"),
  with_env({ LH_WASM = wasm }, cargo("build", "--offline", "--locked", "--release", "-p", "lh", "--bin", "lh"))
))
-- What CI runs: the gate's commands, each a hermetic Nix build, plus the
-- WebAssembly module's tests.
task("ci", nix("flake", "check", args()))

-- Pure performance-harness regressions, not the runtime measurements.
task("test-perf", cargo("test", "--offline", "--locked", "-p", "lh-runtime", "--example", "perf"))
task("measure-tracing", cargo("test", "--offline", "--locked", "-p", "lh-host", "--lib", "session::trace::tests::capture_overhead", "--", "--ignored", "--nocapture"))
-- The performance budgets (warm dense-session attach, key to frame, idle CPU,
-- admission to request), measured on the release build in a temporary HOME with a
-- loopback provider. A missed budget is a finding printed on its row, not a
-- failure.
local release = target .. "/release/lh"
task("perf", seq(
  cargo("build", "--offline", "--locked", "--release", "-p", "lh", "--bin", "lh"),
  with_env({ LH_BIN = absolute(os.getenv("LH_BIN") or release) },
    cargo("run", "--offline", "--locked", "--release", "-p", "lh-runtime", "--example", "perf", "--", release))
))
-- `mk run` opens the TUI; `mk run -- auth login` (or `-- --config FILE`) passes
-- arguments through to lh.
task("run", cargo("run", "--offline", "--locked", "-p", "lh", "--bin", "lh", "--", args()))

-- The binary tests can check another build of lh: `mk test-bin` checks this worktree's debug build, and
-- `LH_BIN=PATH mk test-bin` checks a build of your own.
-- The path must be absolute: a binary test runs from a temporary directory.
local built = target .. "/debug/lh"
task("test-bin", seq(
  cargo("build", "--offline", "--locked", "-p", "lh", "--bin", "lh"),
  with_env({ LH_BIN = absolute(os.getenv("LH_BIN") or built) }, cargo("test", "--offline", "--locked", "-p", "lh", "--test", "binary"))
))
