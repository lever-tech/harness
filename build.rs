//! Capture source provenance at build time, never while answering a prompt,
//! and carry the WebAssembly client into the binary when a build has one.
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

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
    wasm();
    let sources = [
        "src",
        "crates",
        "web",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "flake.nix",
    ];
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

/// Copy the WebAssembly client into `OUT_DIR`, or leave an empty file:
/// `serve` embeds whatever is there and answers 501 without it, so no build of
/// `lh` needs the toolchain that makes it. `LH_WASM` names an artifact a build
/// produced elsewhere; a `web/lh.wasm` beside the sources is used as it stands.
fn wasm() {
    let out = env::var_os("OUT_DIR").expect("cargo runs a build script with OUT_DIR");
    let asset = Path::new(&out).join("lh.wasm");
    let local = Path::new("web/lh.wasm").to_owned();
    // The build that embeds the asset must notice a new one. `main` watches
    // the directory `web`, so a missing `web/lh.wasm` is not a change.
    println!("cargo:rerun-if-env-changed=LH_WASM");
    let named = env::var_os("LH_WASM")
        .map(PathBuf::from)
        .unwrap_or_else(|| local.clone());
    if named != local {
        println!("cargo:rerun-if-changed={}", named.display());
    }
    let copied = named
        .is_file()
        .then(|| fs::copy(&named, &asset).ok())
        .flatten();
    if copied.is_none() {
        fs::write(&asset, b"").expect("write the empty wasm asset");
    }
}
