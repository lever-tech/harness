//! Writes the table of the page's files: every file of the directory
//! `LH_WEB_DIR` names, which `gui/build-page` made. Without the `web` feature
//! there is no page, and nothing is asked for.
use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo::rerun-if-env-changed=LH_WEB_DIR");

    let mut files = Vec::new();
    if env::var_os("CARGO_FEATURE_WEB").is_some() {
        let dir = env::var_os("LH_WEB_DIR")
            .map(PathBuf::from)
            .expect("the `web` feature needs LH_WEB_DIR: the directory `gui/build-page` wrote");

        println!("cargo::rerun-if-changed={}", dir.display());
        walk(&dir, "", &mut files);
    }
    files.sort();

    let mut table = String::from("&[\n");
    for (name, file) in &files {
        let (name, packed) = match name.strip_suffix(".gz") {
            Some(name) => (name, true),
            None => (name.as_str(), false),
        };
        let path = if name == "/index.html" { "/" } else { name };
        let kind = kind(name);

        writeln!(
            table,
            "Asset {{ path: {path:?}, kind: {kind:?}, packed: {packed}, body: include_bytes!({file:?}) }},"
        )
        .expect("a string takes it");
    }
    table.push(']');

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo names it"));
    fs::write(out.join("assets.rs"), table).expect("the build's own directory");
}

/// Every file under `dir`, by the path a page asks for it at.
fn walk(dir: &Path, under: &str, files: &mut Vec<(String, PathBuf)>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));

    for entry in entries {
        let path = entry.expect("an entry").path();
        let name = path.file_name().and_then(|name| name.to_str());
        let name = format!("{under}/{}", name.expect("a name that is text"));

        if path.is_dir() {
            walk(&path, &name, files);
        } else {
            let file = path.canonicalize().expect("a file that is there");
            files.push((name, file));
        }
    }
}

fn kind(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        Some("webmanifest") => "application/manifest+json",
        Some("txt") => "text/plain; charset=utf-8",
        _ => panic!("{name} is of no kind a page is made of"),
    }
}
