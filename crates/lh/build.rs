//! Capture checkout provenance at build time, never during a prompt.
#[path = "../../scripts/provenance.rs"]
mod provenance;
fn main() {
    let root =
        std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo manifest"))
            .join("../..");
    provenance::capture(&root);
}
