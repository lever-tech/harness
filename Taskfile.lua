-- lh tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")
local nix = bin("nix")
local node = bin("node")
local target = os.getenv("CARGO_TARGET_DIR") or ((os.getenv("PWD") or ".") .. "/target")
local wasm = target .. "/wasm32-unknown-unknown/wasm/lh_wasm.wasm"

-- Every gate step runs inside a wall window, and a step over its window fails
-- naming itself. `scripts/budget` measures it, so a test that waits on real
-- time fails at once instead of making the gate too slow to run: fix the test,
-- never raise the window. The windows below sum to under a minute and a half,
-- and a warm run of the whole gate takes about twenty-five seconds.
local budget = bin("sh")
local measure = (os.getenv("PWD") or ".") .. "/scripts/budget"
local function step(seconds, ...)
  return budget(measure, tostring(seconds), ...)
end

-- Provision dependencies once; fetching is the one step that needs network.
task("fetch", cargo("fetch", "--locked"))

task("fmt", cargo("fmt", "--all"))
task("fmt-check", step(10, "cargo", "fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- The fast gate: `mk check` after every change. Offline and lockfile-pinned.
task("clippy", step(45, "cargo", "clippy", "--offline", "--locked", "--all-targets", "--", "-D", "warnings"))
-- A build is paid outside the window: the gate times the run, not rustc.
task("test", seq(
  cargo("test", "--offline", "--locked", "--no-run"),
  step(30, "cargo", "test", "--offline", "--locked")
))
task("test-client", step(20, "sh", "-c", "node --test web/render.test.mjs web/app.test.mjs web/page.test.mjs"))
task("test-core", step(10, "cargo", "test", "--offline", "--locked", "-p", "lh-core"))
task("wasm-core", step(30, "cargo", "check", "--offline", "--locked", "-p", "lh-core", "--target", "wasm32-unknown-unknown"))
task("core-lint", step(10, "node", "scripts/core-lint.mjs", "crates/lh-core/src"))
-- The page's source guard: no HTML parsing, no eval, no page-side command
-- list, and a contrast table the sheet keeps.
task("web-lint", step(10, "node", "scripts/web-lint.mjs", "web"))
task("check", needs("fmt-check", "clippy", "test", "test-core", "test-client", "core-lint", "web-lint"))

-- Slow checks. Run one only when you believe the task is finished and it is
-- your last step, or when the user asks: they are not part of `mk check`.
-- WebAssembly is additive: its build and tests stay out of `mk check`, and
-- the source lint remains in the fast gate.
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
task("test-release", cargo("test", "--offline", "--locked", "--release"))
-- The seeded tests with 20 times their cases, on new seeds; a failure prints
-- the `LH_SEED` that replays it.
task("fuzz", with_env({ LH_RUNS = "20" }, cargo("test", "--offline", "--locked", "--lib", "--test", "binary")))
task("build", cargo("build", "--offline", "--locked", "--release"))
-- What CI runs: fmt, Clippy, and the tests, each a hermetic Nix build.
task("ci", nix("flake", "check"))

task("audit", cargo("run", "--offline", "--locked", "--example", "session-audit", "--", args()))
task("test-audit", cargo("test", "--offline", "--locked", "--example", "session-audit"))
-- Explicit live opt-in: fixed Luna/medium, synthetic data, at most 3 inference attempts.
-- Nothing live runs in check/ci; the example refuses without --live.
task("eval-compaction", cargo("run", "--offline", "--locked", "--example", "compaction-eval", "--", args()))
task("test-compaction-eval", cargo("test", "--offline", "--locked", "--example", "compaction-eval"))
task("measure-tracing", cargo("test", "--offline", "--locked", "--lib", "session::trace::tests::capture_overhead", "--", "--ignored", "--nocapture"))
-- `mk run` opens the TUI; `mk run -- auth login` (or `-- --config FILE`) passes
-- arguments through to lh.
task("run", cargo("run", "--offline", "--locked", "--", args()))

-- The binary tests against another build of lh, as USAGE.md
-- documents: `mk test-bin` checks target/debug/lh, and `LH_BIN=PATH mk test-bin`
-- checks a build of your own.
-- The path must be absolute: a binary test runs from a temporary directory.
local built = (os.getenv("PWD") or ".") .. "/target/debug/lh"
task("test-bin", seq(
  cargo("build", "--offline", "--locked"),
  with_env({ LH_BIN = os.getenv("LH_BIN") or built }, cargo("test", "--offline", "--locked", "--test", "binary"))
))
