//! Builds the module `lh serve` gives a browser, so that the one binary
//! holds the page it serves: `crates/page` for `wasm32-unknown-unknown`, by
//! the cargo that builds this crate, with the same lockfile and offline.
use std::{env, path::PathBuf, process::Command};

/// What the module is made of: a change to any is a change to it.
const SOURCES: [&str; 6] = ["page", "view", "front", "session", "core", "../Cargo.toml"];

fn main() {
    let crates =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("..");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets it"));

    for source in SOURCES {
        println!("cargo::rerun-if-changed={}", crates.join(source).display());
    }

    // A directory of its own, beside the build's: the build's is locked by
    // the cargo that runs this, and every profile of it shares the module.
    let target = crates.join("../target/page");

    let mut cargo = Command::new(env::var_os("CARGO").expect("cargo sets it"));
    cargo
        .args(["build", "--offline", "--locked", "--package", "lh-page"])
        .args(["--target", "wasm32-unknown-unknown", "--profile", "page"])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&crates);

    // What the outer build was told about its own target and tools is not
    // for this one: flags for the host, a linter in the compiler's place.
    for (name, _) in env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        let outer = name.starts_with("CARGO_ENCODED_")
            || name.starts_with("CARGO_BUILD_")
            || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_TARGET_")
            || [
                "RUSTFLAGS",
                "RUSTC_WRAPPER",
                "RUSTC_WORKSPACE_WRAPPER",
                "RUSTC",
                "RUSTDOC",
            ]
            .contains(&name.as_str())
            || name.starts_with("CLIPPY_");

        if outer {
            cargo.env_remove(&name);
        }
    }

    let status = cargo.status().expect("cargo runs");
    assert!(
        status.success(),
        "the page's module did not build: see above"
    );

    let built = target.join("wasm32-unknown-unknown/page/lh_page.wasm");
    std::fs::copy(&built, out.join("lh_page.wasm")).expect("the module is where cargo puts it");
}
