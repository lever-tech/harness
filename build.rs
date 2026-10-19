//! Capture source provenance at build time, never while answering a prompt.
use std::{env, path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
        .map(|s| s.trim().into())
}

fn main() {
    let sources = ["src", "Cargo.toml", "Cargo.lock", "build.rs", "flake.nix"];
    for path in sources {
        println!("cargo:rerun-if-changed={path}");
    }
    // A source archive inside some unrelated repository is not that build.
    let Some(root) = git(&["rev-parse", "--show-toplevel"]) else {
        return;
    };
    if Path::new(&root).canonicalize().ok()
        != env::var_os("CARGO_MANIFEST_DIR").and_then(|dir| Path::new(&dir).canonicalize().ok())
    {
        return;
    }
    // Watch only HEAD, its current branch ref, and packed refs, including
    // linked worktrees. Index refreshes, fetches and GC are not build inputs.
    let mut refs = vec!["HEAD".to_owned(), "packed-refs".to_owned()];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        refs.push(branch);
    }
    for name in refs {
        if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
            let path = Path::new(&path);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            } else if name != "packed-refs" {
                // A packed current branch may acquire a loose ref. Watch
                // its nearest existing directory, never a missing file.
                let mut parent = path.parent();
                while let Some(directory) = parent {
                    if directory.exists() {
                        println!("cargo:rerun-if-changed={}", directory.display());
                        break;
                    }
                    parent = directory.parent();
                }
            }
        }
    }
    let Some(revision) = git(&["rev-parse", "--verify", "HEAD"]) else {
        return;
    };
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    println!("cargo:rustc-env=LH_BUILD_REVISION={revision}");
    // Exactly the watched build inputs, including new source files. No
    // private ignored sessions, runtime git commands, or index refreshes.
    let mut args = vec!["status", "--porcelain", "--untracked-files=normal", "--"];
    args.extend(sources);
    if let Some(status) = git(&args) {
        println!("cargo:rustc-env=LH_BUILD_DIRTY={}", !status.is_empty());
    }
}
