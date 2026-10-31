//! Manually invoked, offline reader. See session_audit/README.md and --help.
#[path = "session_audit/analyze.rs"]
mod analyze;
#[path = "session_audit/fs.rs"]
mod fs;
#[path = "session_audit/snapshot.rs"]
mod snapshot;
#[cfg(test)]
#[path = "session_audit/tests.rs"]
mod tests;

use ring::digest::{Context, SHA256};
use std::path::PathBuf;

const FILE_BYTES: usize = 64 * 1024 * 1024;
const RECORD_BYTES: usize = 16 * 1024 * 1024;
const RECORDS: usize = 16_384;
const BATCH_BYTES: usize = 256 * 1024 * 1024;
const LOGS: usize = 128;
const ROOTS: usize = 64;
const DEPTH: usize = 8;
const ENTRIES: usize = 65_536;
const ROWS: usize = 65_536;
const MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const REPORT_BYTES: usize = 32 * 1024 * 1024;

type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, PartialEq, Eq)]
struct Error {
    code: &'static str,
    log: Option<usize>,
    line: Option<usize>,
}
impl Error {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            log: None,
            line: None,
        }
    }
    fn at(mut self, log: usize, line: usize) -> Self {
        self.log = Some(log);
        self.line = Some(line);
        self
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code)?;
        if let Some(log) = self.log {
            write!(f, " log={log}")?;
        }
        if let Some(line) = self.line {
            write!(f, " line={line}")?;
        }
        Ok(())
    }
}
fn hash(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes).as_ref())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
const RECIPE_INPUTS: &[(&str, &[u8])] = &[
    (
        "examples/session-audit.rs",
        include_bytes!("../examples/session-audit.rs"),
    ),
    (
        "examples/session_audit/README.md",
        include_bytes!("../examples/session_audit/README.md"),
    ),
    (
        "examples/session_audit/analyze.rs",
        include_bytes!("../examples/session_audit/analyze.rs"),
    ),
    (
        "examples/session_audit/fs.rs",
        include_bytes!("../examples/session_audit/fs.rs"),
    ),
    (
        "examples/session_audit/snapshot.rs",
        include_bytes!("../examples/session_audit/snapshot.rs"),
    ),
    (
        "examples/session_audit/tests.rs",
        include_bytes!("../examples/session_audit/tests.rs"),
    ),
    (
        "tests/fixtures/session-lookup.json",
        include_bytes!("../tests/fixtures/session-lookup.json"),
    ),
    ("Cargo.lock", include_bytes!("../Cargo.lock")),
    ("Cargo.toml", include_bytes!("../Cargo.toml")),
    ("build.rs", include_bytes!("../build.rs")),
    ("src/auth.rs", include_bytes!("../src/auth.rs")),
    (
        "src/auth/chatgpt.rs",
        include_bytes!("../src/auth/chatgpt.rs"),
    ),
    ("src/cancel.rs", include_bytes!("../src/cancel.rs")),
    ("src/cli.rs", include_bytes!("../src/cli.rs")),
    ("src/clock.rs", include_bytes!("../src/clock.rs")),
    (
        "crates/lh-config/src/config.md",
        include_bytes!("../crates/lh-config/src/config.md"),
    ),
    (
        "crates/lh-config/src/config.yaml",
        include_bytes!("../crates/lh-config/src/config.yaml"),
    ),
    ("src/config.rs", include_bytes!("../src/config.rs")),
    (
        "crates/lh-config/src/document.rs",
        include_bytes!("../crates/lh-config/src/document.rs"),
    ),
    (
        "crates/lh-config/src/layer.rs",
        include_bytes!("../crates/lh-config/src/layer.rs"),
    ),
    (
        "crates/lh-config/src/manual.rs",
        include_bytes!("../crates/lh-config/src/manual.rs"),
    ),
    (
        "crates/lh-config/src/prompts.rs",
        include_bytes!("../crates/lh-config/src/prompts.rs"),
    ),
    (
        "crates/lh-config/src/settings.rs",
        include_bytes!("../crates/lh-config/src/settings.rs"),
    ),
    (
        "crates/lh-config/src/show.rs",
        include_bytes!("../crates/lh-config/src/show.rs"),
    ),
    ("src/control.rs", include_bytes!("../src/control.rs")),
    ("src/error.rs", include_bytes!("../src/error.rs")),
    ("src/executor.rs", include_bytes!("../src/executor.rs")),
    (
        "src/executor/inherited.rs",
        include_bytes!("../src/executor/inherited.rs"),
    ),
    ("src/file.rs", include_bytes!("../src/file.rs")),
    ("src/http.rs", include_bytes!("../src/http.rs")),
    ("src/http/body.rs", include_bytes!("../src/http/body.rs")),
    ("src/http/proxy.rs", include_bytes!("../src/http/proxy.rs")),
    (
        "src/http/stream.rs",
        include_bytes!("../src/http/stream.rs"),
    ),
    (
        "src/http/testdata/README.md",
        include_bytes!("../src/http/testdata/README.md"),
    ),
    (
        "src/http/testdata/ca.pem",
        include_bytes!("../src/http/testdata/ca.pem"),
    ),
    (
        "src/http/testdata/server.key",
        include_bytes!("../src/http/testdata/server.key"),
    ),
    (
        "src/http/testdata/server.pem",
        include_bytes!("../src/http/testdata/server.pem"),
    ),
    ("src/lib.rs", include_bytes!("../src/lib.rs")),
    ("src/main.rs", include_bytes!("../src/main.rs")),
    ("src/mcp.rs", include_bytes!("../src/mcp.rs")),
    ("src/media.rs", include_bytes!("../src/media.rs")),
    ("src/output.rs", include_bytes!("../src/output.rs")),
    ("src/policy.rs", include_bytes!("../src/policy.rs")),
    (
        "crates/lh-core/src/policy.rs",
        include_bytes!("../crates/lh-core/src/policy.rs"),
    ),
    (
        "crates/lh-config/src/prompts/agent.md",
        include_bytes!("../crates/lh-config/src/prompts/agent.md"),
    ),
    (
        "src/prompts/compact.md",
        include_bytes!("../src/prompts/compact.md"),
    ),
    (
        "crates/lh-config/src/prompts/instructions.md",
        include_bytes!("../crates/lh-config/src/prompts/instructions.md"),
    ),
    (
        "crates/lh-config/src/prompts/mcp.md",
        include_bytes!("../crates/lh-config/src/prompts/mcp.md"),
    ),
    (
        "src/prompts/resume.md",
        include_bytes!("../src/prompts/resume.md"),
    ),
    (
        "crates/lh-config/src/prompts/shell.md",
        include_bytes!("../crates/lh-config/src/prompts/shell.md"),
    ),
    ("src/queue.rs", include_bytes!("../src/queue.rs")),
    ("src/runtime.rs", include_bytes!("../src/runtime.rs")),
    (
        "src/runtime/owner.rs",
        include_bytes!("../src/runtime/owner.rs"),
    ),
    (
        "src/runtime/registry.rs",
        include_bytes!("../src/runtime/registry.rs"),
    ),
    (
        "src/runtime/reaper.rs",
        include_bytes!("../src/runtime/reaper.rs"),
    ),
    (
        "src/runtime/transport.rs",
        include_bytes!("../src/runtime/transport.rs"),
    ),
    ("src/serve.rs", include_bytes!("../src/serve.rs")),
    ("src/serve/http.rs", include_bytes!("../src/serve/http.rs")),
    (
        "src/serve/local.rs",
        include_bytes!("../src/serve/local.rs"),
    ),
    (
        "src/serve/socket.rs",
        include_bytes!("../src/serve/socket.rs"),
    ),
    (
        "src/serve/startup.html",
        include_bytes!("../src/serve/startup.html"),
    ),
    ("src/session.rs", include_bytes!("../src/session.rs")),
    (
        "src/session/follow.rs",
        include_bytes!("../src/session/follow.rs"),
    ),
    (
        "src/session/live.rs",
        include_bytes!("../src/session/live.rs"),
    ),
    (
        "src/session/spending.rs",
        include_bytes!("../src/session/spending.rs"),
    ),
    (
        "crates/lh-core/src/history.rs",
        include_bytes!("../crates/lh-core/src/history.rs"),
    ),
    ("src/session/id.rs", include_bytes!("../src/session/id.rs")),
    (
        "src/session/list.rs",
        include_bytes!("../src/session/list.rs"),
    ),
    (
        "src/session/trace.rs",
        include_bytes!("../src/session/trace.rs"),
    ),
    (
        "crates/lh-config/src/roff.rs",
        include_bytes!("../crates/lh-config/src/roff.rs"),
    ),
    (
        "crates/lh-core/src/sse.rs",
        include_bytes!("../crates/lh-core/src/sse.rs"),
    ),
    ("src/turn.rs", include_bytes!("../src/turn.rs")),
    (
        "src/turn/agents.rs",
        include_bytes!("../src/turn/agents.rs"),
    ),
    (
        "src/turn/compact.rs",
        include_bytes!("../src/turn/compact.rs"),
    ),
    ("src/turn/model.rs", include_bytes!("../src/turn/model.rs")),
    ("src/turn/tools.rs", include_bytes!("../src/turn/tools.rs")),
    ("src/ui.rs", include_bytes!("../src/ui.rs")),
    ("src/ui/canvas.rs", include_bytes!("../src/ui/canvas.rs")),
    ("src/ui/edit.rs", include_bytes!("../src/ui/edit.rs")),
    ("src/ui/input.rs", include_bytes!("../src/ui/input.rs")),
    ("src/ui/line.rs", include_bytes!("../src/ui/line.rs")),
    ("src/ui/palette.rs", include_bytes!("../src/ui/palette.rs")),
    ("src/ui/snippet.rs", include_bytes!("../src/ui/snippet.rs")),
    ("src/ui/state.rs", include_bytes!("../src/ui/state.rs")),
    (
        "src/ui/state/ask.rs",
        include_bytes!("../src/ui/state/ask.rs"),
    ),
    (
        "src/ui/state/transcript.rs",
        include_bytes!("../src/ui/state/transcript.rs"),
    ),
    (
        "src/ui/terminal.rs",
        include_bytes!("../src/ui/terminal.rs"),
    ),
    ("src/ui/worker.rs", include_bytes!("../src/ui/worker.rs")),
    (
        "crates/lh-core/src/wire.rs",
        include_bytes!("../crates/lh-core/src/wire.rs"),
    ),
    (
        "crates/lh-core/src/wire/anthropic.rs",
        include_bytes!("../crates/lh-core/src/wire/anthropic.rs"),
    ),
    (
        "crates/lh-core/src/wire/chat.rs",
        include_bytes!("../crates/lh-core/src/wire/chat.rs"),
    ),
    (
        "crates/lh-core/src/wire/responses.rs",
        include_bytes!("../crates/lh-core/src/wire/responses.rs"),
    ),
    (
        "crates/lh-config/src/yaml.rs",
        include_bytes!("../crates/lh-config/src/yaml.rs"),
    ),
];
fn recipe() -> String {
    let mut digest = Context::new(&SHA256);
    for (name, source) in RECIPE_INPUTS {
        digest.update(&(name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update(&(source.len() as u64).to_be_bytes());
        digest.update(source);
    }
    hex(digest.finish().as_ref())
}
const HELP: &str = "session-audit: offline, read-only session accounting (v9)

  snapshot --output DIR [--sessions-root ROOT] [--lines ID_OR_PATH=N ...] ID_OR_PATH...
  report --manifest FILE [--output DIR]

Use -- to end options. Explicit paths start with /, ./ or ../; they name a
session directory or conversation.jsonl. Other arguments are exact session
IDs, with first-root Crockford folding; children use PARENT/NAME.
--lines pins an inclusive complete-line cutoff for that physical log only.
It does NOT limit children: pin their cutoffs too for historical slices.
Without a cutoff, all complete lines observed at collection are selected.
Roots: absolute XDG_STATE_HOME/lh/sessions, else HOME/.local/state/lh/sessions.
All path components must be real directories, never symlinks (including ROOT).

snapshot creates a NEW private DIR containing manifest.json, report.json and
report.txt. report verifies frozen prefixes and the compiled recipe/options;
with --output it creates a NEW private directory containing both reports,
otherwise prints report.txt. No output is overwritten. No raw logs are copied.
The manifest contains sensitive source paths; reports contain only allowlisted
structure/counts/hashes. Hashes are NOT anonymization. Sources are not locked;
discovery is non-atomic, open turns are not called running or crashed.
Bounds: 64 roots, 128 logs, depth 8, 65536 unique directory entries per collection,
64 MiB/log, 256 MiB/batch and verification pass, 128 source-directory bindings,
16 MiB/record, 16384 lines/log, 65536 report rows,
4 MiB manifest, 32 MiB/report. Errors never echo input paths or record content.
See examples/session_audit/README.md for accounting rules and limitations.
";

#[derive(Debug)]
enum Command {
    Snapshot {
        output: PathBuf,
        root: Option<PathBuf>,
        lines: Vec<(String, usize)>,
        inputs: Vec<String>,
    },
    Report {
        manifest: PathBuf,
        output: Option<PathBuf>,
    },
    Help,
}
fn cli(args: Vec<String>) -> Result<Command> {
    if args.is_empty() || args == ["--help"] || args == ["-h"] {
        return Ok(Command::Help);
    }
    if args.len() > ROOTS + 2 * LOGS + 8 || args.iter().any(|a| a.len() > 4096) {
        return Err(Error::new("ArgumentLimit"));
    }
    let mode = &args[0];
    let (mut output, mut root, mut manifest) = (None, None, None);
    let (mut lines, mut inputs) = (Vec::new(), Vec::new());
    let mut it = args.iter().skip(1);
    let mut positional = false;
    while let Some(arg) = it.next() {
        if !positional && arg == "--" {
            positional = true;
            continue;
        }
        if !positional && arg.starts_with('-') {
            let value = it.next().ok_or(Error::new("MissingOptionValue"))?;
            let target = match arg.as_str() {
                "--output" => &mut output,
                "--sessions-root" if mode == "snapshot" => &mut root,
                "--manifest" if mode == "report" => &mut manifest,
                "--lines" if mode == "snapshot" => {
                    let (id, n) = value
                        .rsplit_once('=')
                        .ok_or(Error::new("InvalidBoundary"))?;
                    let n = n
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=RECORDS).contains(n))
                        .ok_or(Error::new("InvalidBoundary"))?;
                    if id.is_empty() {
                        return Err(Error::new("InvalidBoundary"));
                    }
                    lines.push((id.to_owned(), n));
                    continue;
                }
                _ => return Err(Error::new("UnknownOption")),
            };
            if target.replace(PathBuf::from(value)).is_some() {
                return Err(Error::new("DuplicateOption"));
            }
        } else {
            inputs.push(arg.clone());
        }
    }
    match mode.as_str() {
        "snapshot" if !inputs.is_empty() && inputs.len() <= ROOTS => Ok(Command::Snapshot {
            output: output.ok_or(Error::new("OutputRequired"))?,
            root,
            lines,
            inputs,
        }),
        "report" if inputs.is_empty() => Ok(Command::Report {
            manifest: manifest.ok_or(Error::new("ManifestRequired"))?,
            output,
        }),
        _ => Err(Error::new("InvalidArguments")),
    }
}
fn run(command: Command) -> Result<()> {
    match command {
        Command::Help => print!("{HELP}"),
        Command::Snapshot {
            output,
            root,
            lines,
            inputs,
        } => {
            let manifest = snapshot::collect(root, &inputs, &lines)?;
            let report = snapshot::report(&manifest)?;
            let destination = snapshot::validate_output(&manifest, &report, &output)?;
            snapshot::write(destination, Some(&manifest), &report)?;
        }
        Command::Report { manifest, output } => {
            let manifest = snapshot::load(&manifest)?;
            let report = snapshot::report(&manifest)?;
            if let Some(output) = output {
                let destination = snapshot::validate_output(&manifest, &report, &output)?;
                snapshot::write(destination, None, &report)?;
            } else {
                print!("{}", report.text());
            }
        }
    }
    Ok(())
}
fn main() {
    let args = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| Error::new("InvalidArguments"));
    if let Err(error) = args.and_then(cli).and_then(run) {
        eprintln!("session-audit: {error}");
        std::process::exit(1);
    }
}
