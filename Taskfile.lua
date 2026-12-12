-- lh tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")
local nix = bin("nix")
-- Child checks run from temporary directories; resolve paths here, where
-- Cargo interprets a relative target directory, before handing them off.
local root = assert(require("posix.unistd").getcwd())
local function absolute(path)
  return path:sub(1, 1) == "/" and path or (root .. "/" .. path)
end
local target = absolute(os.getenv("CARGO_TARGET_DIR") or "target")

-- Every gate step runs inside a wall window, and a step over its window fails
-- naming itself. `scripts/budget` measures it with GNU `date` and `timeout`,
-- which the devshell provides: run `mk` inside `nix develop`. A test that waits
-- on real time fails at once instead of making the gate slow to run: fix the
-- test, never raise the window. Each cargo step first runs the same command
-- untimed (tests choosing none), so a window times the work, never rustc nor
-- the scan macOS gives a new executable's first start (~0.5 s).
local sh = bin("sh")
local measure = root .. "/scripts/budget"
local function step(seconds, ...)
  return sh(measure, tostring(seconds), ...)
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
task("fmt-check", step(1, "cargo", "fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- Stage C warm, unscaled measurements: fmt 495 ms, clippy 148 ms, wasm-core 68 ms.
-- Changed suites: host 1120 ms, config 96 ms, front 127 ms.
-- Core split warm, unscaled: core 85 ms, wire 175 ms; each gets the minimum 1 s window.
-- Retained session/daemon/view/terminal, binary, spawn and yaml windows stay put.
-- The fast gate, `mk check`: offline, lockfile-pinned, every workspace crate.
task("clippy", warmed(1, "clippy", "--offline", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"))
-- One step per target, or per crate when its suite fits one window. Windows
-- sum to 34 s. `crates/lh/tests/worker.rs` is the spawn tests' child program, a module of
-- their binary. `lh-testkit` has no test target: the tests that use it are its tests.
task("test", seq(
  tests(2, "-p", "lh-session"),
  tests(2, "-p", "lh-daemon"),
  tests(2, "-p", "lh-view"),
  tests(1, "-p", "lh-web"),
  tests(2, "-p", "lh-terminal"),
  tests(1, "-p", "lh", "--bin", "lh"),
  -- The binary suite is the long one: 151 tests, none ignored.
  -- Stage A: bin <0.01 s; spawn 1.31 s. Keep bin/spawn windows.
  tests(12, "-p", "lh", "--test", "binary"),
  tests(4, "-p", "lh", "--test", "spawn"),
  tests(2, "-p", "lh-host", "--lib"),
  tests(1, "-p", "lh-core"),
  tests(1, "-p", "lh-wire"),
  tests(2, "-p", "lh-yaml"),
  tests(1, "-p", "lh-config"),
  tests(1, "-p", "lh-front")
))
-- The portable crates build for the browser target. With Cargo's edges and
-- their `clippy.toml` lists of host calls, this is their fence.
local wasm_core = root .. "/scripts/wasm-core"
task("wasm-core", seq(sh(wasm_core), step(1, "sh", wasm_core)))
task("check", needs("fmt-check", "clippy", "test", "wasm-core"))

-- Slow checks, outside the fast gate.
-- The page's own tests (the carrier, the pace a reply is shown at) and the
-- session-audit tests: neither `node` nor `python3` is in the devshell, so
-- these stay out of `check`; run them where installed.
task("test-js", bin("node")("--test", "crates/web/tests/reveal.test.mjs", "crates/web/tests/notice.test.mjs", "crates/web/tests/transport.test.mjs", "crates/web/tests/link.test.mjs", "crates/web/tests/objects.test.mjs", "crates/web/tests/fold.test.mjs", "crates/web/tests/shine.test.mjs", "crates/web/tests/head.test.mjs", "crates/web/tests/drafts.test.mjs", "crates/web/tests/empty.test.mjs", "crates/web/tests/stats.test.mjs", "docs/kit/web/palette.test.mjs"))
task("test-audit", bin("python3")("-B", "scripts/test-audit-sessions.py"))
task("test-release", cargo("test", "--offline", "--locked", "--release", "--workspace"))
-- The seeded tests with 20 times their cases, on new seeds; a failure prints
-- the `LH_SEED` that replays it.
task("fuzz", with_env({ LH_RUNS = "20" }, cargo("test", "--offline", "--locked", "--workspace", "--lib", "--test", "binary")))
-- Native distribution; no browser artifact is embedded.
task("build", cargo("build", "--offline", "--locked", "--release", "-p", "lh", "--bin", "lh"))
-- Local release iteration: four codegen units parallelize codegen (46.7 s
-- against 85.7 s measured) for a binary about 15 % larger. `mk build` keeps the
-- manifest's `codegen-units = 1` for the shipped artifact. The same override
-- works by hand: `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 mk build`.
task("build-fast", with_env({ CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "4" },
  cargo("build", "--offline", "--locked", "--release", "-p", "lh", "--bin", "lh")))
-- Web distribution: build the module explicitly, then embed it in lh.
local wasm = target .. "/wasm32-unknown-unknown/release/lh_web.wasm"
task("build-web", seq(
  sh(root .. "/scripts/web-wasm", target),
  with_env({ LH_WEB_WASM = wasm }, cargo("build", "--offline", "--locked", "--release", "-p", "lh", "--bin", "lh", "--features", "web"))
))
-- Run after build-web, or set LH_BIN to the installed web binary to smoke.
task("test-web-bridge", with_env({
  LH_BIN = absolute(os.getenv("LH_BIN") or (target .. "/release/lh")),
  LH_WEB_WASM = wasm
}, cargo("test", "--offline", "--locked", "-p", "lh", "--features", "web", "--test", "binary", "serve::serve_confines_routes_and_joins_a_stream_to_the_daemon", "--", "--exact")))
-- CI evaluates the same reduced workspace and portable fence hermetically.
task("ci", nix("flake", "check", args()))

-- `mk run` opens the terminal client; `mk run -- auth login` (or `-- --config FILE`) passes
-- arguments through to lh.
task("run", cargo("run", "--offline", "--locked", "-p", "lh", "--bin", "lh", "--", args()))
-- Opt-in live conformance canary against a configured profile (strictly outside `mk check`).
task("probe", cargo("run", "--offline", "--locked", "-p", "lh", "--example", "probe", "--", args()))

-- The binary tests can check another build of lh: `mk test-bin` checks this worktree's debug build, and
-- `LH_BIN=PATH mk test-bin` checks a build of your own.
-- The path must be absolute: a binary test runs from a temporary directory.
local built = target .. "/debug/lh"
task("test-bin", seq(
  cargo("build", "--offline", "--locked", "-p", "lh", "--bin", "lh"),
  with_env({ LH_BIN = absolute(os.getenv("LH_BIN") or built) }, cargo("test", "--offline", "--locked", "-p", "lh", "--test", "binary"))
))
