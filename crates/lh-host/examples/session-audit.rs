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

use lh_core::digest::hex;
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
    hex(&lh_host::file::sha256(bytes))
}
/// A source the recipe pins, named from the workspace root.
macro_rules! source {
    ($path:literal) => {
        (
            $path,
            include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../", $path)),
        )
    };
}
const RECIPE_INPUTS: &[(&str, &[u8])] = &[
    source!("crates/lh-host/examples/session-audit.rs"),
    source!("crates/lh-host/examples/session_audit/README.md"),
    source!("crates/lh-host/examples/session_audit/analyze.rs"),
    source!("crates/lh-host/examples/session_audit/fs.rs"),
    source!("crates/lh-host/examples/session_audit/snapshot.rs"),
    source!("crates/lh-host/examples/session_audit/tests.rs"),
    source!("tests/fixtures/session-lookup.json"),
    source!("Cargo.lock"),
    source!("Cargo.toml"),
    source!("build.rs"),
    source!("crates/lh-host/src/auth.rs"),
    source!("crates/lh-host/src/auth/chatgpt.rs"),
    source!("crates/lh-host/src/cancel.rs"),
    source!("src/cli.rs"),
    source!("crates/lh-host/src/clock.rs"),
    source!("crates/lh-config/src/config.md"),
    source!("crates/lh-config/src/config.yaml"),
    source!("crates/lh-host/src/config.rs"),
    source!("crates/lh-config/src/document.rs"),
    source!("crates/lh-config/src/layer.rs"),
    source!("crates/lh-config/src/manual.rs"),
    source!("crates/lh-config/src/prompts.rs"),
    source!("crates/lh-config/src/settings.rs"),
    source!("crates/lh-config/src/show.rs"),
    source!("src/control.rs"),
    source!("crates/lh-host/src/error.rs"),
    source!("crates/lh-host/src/executor.rs"),
    source!("crates/lh-host/src/executor/inherited.rs"),
    source!("crates/lh-host/src/file.rs"),
    source!("crates/lh-host/src/http.rs"),
    source!("crates/lh-host/src/http/body.rs"),
    source!("crates/lh-host/src/http/proxy.rs"),
    source!("crates/lh-host/src/http/stream.rs"),
    source!("crates/lh-host/src/http/testdata/README.md"),
    source!("crates/lh-host/src/http/testdata/ca.pem"),
    source!("crates/lh-host/src/http/testdata/server.key"),
    source!("crates/lh-host/src/http/testdata/server.pem"),
    source!("src/lib.rs"),
    source!("src/main.rs"),
    source!("crates/lh-host/src/mcp.rs"),
    source!("crates/lh-host/src/media.rs"),
    source!("crates/lh-host/src/output.rs"),
    source!("src/policy.rs"),
    source!("crates/lh-core/src/policy.rs"),
    source!("crates/lh-config/src/prompts/agent.md"),
    source!("crates/lh-host/src/prompts/compact.md"),
    source!("crates/lh-config/src/prompts/instructions.md"),
    source!("crates/lh-config/src/prompts/mcp.md"),
    source!("crates/lh-host/src/prompts/resume.md"),
    source!("crates/lh-config/src/prompts/shell.md"),
    source!("src/queue.rs"),
    source!("src/runtime.rs"),
    source!("src/runtime/owner.rs"),
    source!("src/runtime/registry.rs"),
    source!("src/runtime/reaper.rs"),
    source!("src/runtime/transport.rs"),
    source!("src/serve.rs"),
    source!("src/serve/http.rs"),
    source!("src/serve/local.rs"),
    source!("src/serve/socket.rs"),
    source!("src/serve/startup.html"),
    source!("crates/lh-host/src/session.rs"),
    source!("crates/lh-host/src/session/follow.rs"),
    source!("crates/lh-host/src/session/live.rs"),
    source!("crates/lh-host/src/session/spending.rs"),
    source!("crates/lh-core/src/history.rs"),
    source!("crates/lh-host/src/session/id.rs"),
    source!("crates/lh-host/src/session/list.rs"),
    source!("crates/lh-host/src/session/trace.rs"),
    source!("crates/lh-config/src/roff.rs"),
    source!("crates/lh-core/src/sse.rs"),
    source!("src/turn.rs"),
    source!("src/turn/agents.rs"),
    source!("crates/lh-engine/src/compaction.rs"),
    source!("crates/lh-engine/src/model.rs"),
    source!("src/turn/model.rs"),
    source!("src/turn/tools.rs"),
    source!("src/ui.rs"),
    source!("src/ui/canvas.rs"),
    source!("src/ui/edit.rs"),
    source!("src/ui/input.rs"),
    source!("src/ui/line.rs"),
    source!("src/ui/palette.rs"),
    source!("src/ui/snippet.rs"),
    source!("src/ui/state.rs"),
    source!("src/ui/state/ask.rs"),
    source!("src/ui/state/transcript.rs"),
    source!("src/ui/terminal.rs"),
    source!("src/ui/worker.rs"),
    source!("crates/lh-core/src/wire.rs"),
    source!("crates/lh-core/src/wire/anthropic.rs"),
    source!("crates/lh-core/src/wire/chat.rs"),
    source!("crates/lh-core/src/wire/responses.rs"),
    source!("crates/lh-config/src/yaml.rs"),
    source!("crates/lh-host/src/http/testdata/chatgpt.pem"),
    source!("crates/lh-host/src/session/journal.rs"),
    source!("src/cli/control.rs"),
    source!("src/warming.rs"),
    source!("src/warming/request.rs"),
    source!("src/warming/tests.rs"),
    source!("crates/lh-host/src/socket.rs"),
    source!("crates/lh-host/src/lib.rs"),
    source!("crates/lh-host/Cargo.toml"),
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
