-- harness tasks. `mk` runs this. Bodies are argv values; no shell.
default("check")

local cargo = bin("cargo")

-- Provision dependencies once; fetching is the one step that needs network.
task("fetch", cargo("fetch", "--locked"))

-- Tasks that need the network or no lockfile stay plain.
task("fmt", cargo("fmt", "--all"))
task("fmt-check", cargo("fmt", "--all", "--", "--check"))
task("clean", cargo("clean"))

-- Everything below is offline and lockfile-pinned.
task("clippy", cargo("clippy", "--offline", "--locked", "--all-targets", "--", "-D", "warnings"))
task("test", cargo("test", "--offline", "--locked"))
task("test-release", cargo("test", "--offline", "--locked", "--release"))
task("build", cargo("build", "--offline", "--locked", "--release"))
-- `mk run` opens the TUI; `mk run -- auth login` (or `-- --config FILE`) passes
-- arguments through to the harness.
task("run", cargo("run", "--offline", "--locked", "--", args()))

task("check", needs("fmt-check", "clippy", "test"))
