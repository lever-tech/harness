//! Stamps the version this build carries: the tag it is at or follows, how
//! far past it, and the commit's date.
//!
//! The facts come from git, or from the environment when Nix builds this: Nix
//! strips `.git` and hands over the commit it fetched instead. A build never
//! fails for the want of git, it says the source is unknown.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "src/version.rs"]
mod version;

/// What git's `describe` is asked for: the tags of this repository, the count
/// of commits past one, and dirt.
const DESCRIBE: [&str; 7] = [
    "describe",
    "--tags",
    "--long",
    "--dirty",
    "--abbrev=8",
    "--match",
    "v*",
];

/// The environment Nix sets in place of the git it does not carry, and the
/// flag that says a build is its tag's release.
const NAMED: [&str; 5] = [
    "LH_RELEASE",
    "LH_GIT_DESCRIBE",
    "LH_GIT_REV",
    "LH_GIT_DATE",
    "LH_GIT_DIRTY",
];

/// What the build learns about its source.
#[derive(Default)]
struct Source {
    describe: Option<String>,
    rev: Option<String>,
    date: Option<String>,
    dirty: bool,
}

fn main() {
    let cargo = env!("CARGO_PKG_VERSION");
    let source = source(cargo);

    let facts = version::Facts {
        cargo,
        describe: source.describe.as_deref(),
        rev: source.rev.as_deref(),
        date: source.date.as_deref(),
        dirty: source.dirty,
    };
    let stamp = version::stamp(&facts);
    println!("cargo:rustc-env=LH_VERSION={}", stamp.version);
    println!("cargo:rustc-env=LH_LONG_VERSION={}", stamp.long);

    // The version changes when the commit, a tag, the environment, or this
    // grammar does, and nowhere else: everything else must not rerun this, or
    // an incremental build pays for a `git log` it does not need. The dirt
    // flag is read when this runs, so it lags an edit that moves no pointer.
    for name in NAMED {
        println!("cargo:rerun-if-env-changed={name}");
    }
    println!(
        "cargo:rerun-if-changed={}",
        manifest().join("src/version.rs").display()
    );
    watch();
}

/// The environment first: Nix builds without `.git`, and names the commit it
/// fetched instead. Git fills in what the environment leaves unsaid.
fn source(cargo: &str) -> Source {
    let mut source = Source {
        describe: env_text("LH_GIT_DESCRIBE"),
        rev: env_text("LH_GIT_REV"),
        date: env_text("LH_GIT_DATE").or_else(|| git(&["log", "-1", "--format=%cs"])),
        dirty: env_text("LH_GIT_DIRTY").is_some(),
    };

    // A release is its tag, whatever the history around it says.
    if env_text("LH_RELEASE").as_deref() == Some("1") {
        source.describe = Some(format!("v{cargo}"));
        source.rev = None;
    } else if source.describe.is_none() {
        source.describe = described(cargo);
    }

    // A tag's describe carries the dirt itself; a history with no tag yet
    // leaves it to be asked. A release built over changes says so too.
    let said = source
        .describe
        .as_deref()
        .is_some_and(|describe| describe.ends_with("-dirty"));
    if !source.dirty && !said {
        source.dirty = uncommitted();
    }

    source
}

/// `git describe`'s answer, or the one it would give at a commit no tag
/// reaches: the workspace's version, and the whole history past it.
fn described(cargo: &str) -> Option<String> {
    if let Some(describe) = git(&DESCRIBE) {
        return Some(describe);
    }

    let count = git(&["rev-list", "--count", "HEAD"])?;
    let rev = git(&["rev-parse", "--short=8", "HEAD"])?;
    Some(format!("v{cargo}-{count}-g{rev}"))
}

/// Whether tracked files carry changes no commit has: what `--dirty` adds to
/// a tag's answer, asked where there is no tag to ask about.
fn uncommitted() -> bool {
    Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .current_dir(manifest())
        .output()
        .is_ok_and(|output| output.status.success() && !output.stdout.is_empty())
}

/// A git command's answer, trimmed, and `None` where git is missing, the
/// checkout is none, or the answer is empty.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(manifest())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

/// An environment variable's text, and `None` where it is unset or empty: Nix
/// passes an empty string for what it cannot say.
fn env_text(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Watches what the version depends on: git's pointers, wherever this
/// checkout keeps them.
fn watch() {
    let Some(git) = git_dir() else {
        return;
    };
    let head = git.join("HEAD");
    println!("cargo:rerun-if-changed={}", head.display());
    let refs = shared(&git);
    for path in [refs.join("packed-refs"), refs.join("refs/tags")] {
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }

    // The branch this checkout is on moves the ref `HEAD` names, which a
    // linked worktree keeps in the repository it shares.
    let Ok(text) = fs::read_to_string(&head) else {
        return;
    };
    let Some(name) = text.trim().strip_prefix("ref: ") else {
        return;
    };
    let branch = refs.join(name);
    if branch.exists() {
        println!("cargo:rerun-if-changed={}", branch.display());
    }
}

/// The `.git` of this checkout: a directory, or the file a linked worktree
/// keeps pointing at the one it shares.
fn git_dir() -> Option<PathBuf> {
    let path = manifest().join("../../.git");
    let path = path.canonicalize().ok()?;
    if fs::metadata(&path).ok()?.is_dir() {
        return Some(path);
    }

    let text = fs::read_to_string(&path).ok()?;
    let named = text.trim().strip_prefix("gitdir: ")?;
    Some(path.parent()?.join(named))
}

/// Where the refs live: a worktree's own `.git` names the repository that
/// holds every branch and tag it shares.
fn shared(git: &Path) -> PathBuf {
    let Ok(text) = fs::read_to_string(git.join("commondir")) else {
        return git.to_owned();
    };

    let path = git.join(text.trim());
    path.canonicalize().unwrap_or(path)
}

/// This crate's directory, which its build script runs in.
fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}
