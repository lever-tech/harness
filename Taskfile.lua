-- lh tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")
local nix = bin("nix")
local node = bin("node")

-- Provision dependencies once; fetching is the one step that needs network.
task("fetch", cargo("fetch", "--locked"))

-- Tasks that need the network or no lockfile stay plain.
task("fmt", cargo("fmt", "--all"))
task("fmt-check", cargo("fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- Everything below is offline and lockfile-pinned.
task("clippy", cargo("clippy", "--offline", "--locked", "--all-targets", "--", "-D", "warnings"))
task("test", cargo("test", "--offline", "--locked"))
task("audit", cargo("run", "--offline", "--locked", "--example", "session-audit", "--", args()))
task("test-audit", cargo("test", "--offline", "--locked", "--example", "session-audit"))
-- Explicit live opt-in: fixed Luna/medium, synthetic data, at most 3 inference attempts.
-- Nothing live runs in check/ci; the example refuses without --live.
task("eval-compaction", cargo("run", "--offline", "--locked", "--example", "compaction-eval", "--", args()))
task("test-compaction-eval", cargo("test", "--offline", "--locked", "--example", "compaction-eval"))
task("measure-tracing", cargo("test", "--offline", "--locked", "--lib", "session::trace::tests::capture_overhead", "--", "--ignored", "--nocapture"))
task("test-release", cargo("test", "--offline", "--locked", "--release"))
-- The seeded tests with 20 times their cases, on new seeds; a failure prints
-- the `LH_SEED` that replays it.
task("fuzz", with_env({ LH_RUNS = "20" }, cargo("test", "--offline", "--locked", "--lib", "--test", "binary")))
task("build", cargo("build", "--offline", "--locked", "--release"))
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

task("test-client", node("--test", "src/serve/client.test.cjs"))

task("check", needs("fmt-check", "clippy", "test", "test-client"))
-- What CI runs: fmt, Clippy, and the tests, each a hermetic Nix build.
task("ci", nix("flake", "check"))
