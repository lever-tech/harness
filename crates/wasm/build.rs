//! Share final-link size optimization across Cargo tasks and Nix artifact builds.
fn main() {
    let wasm = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "wasm32");
    let debug = std::env::var("DEBUG").is_ok_and(|debug| debug == "true");
    if wasm && !debug {
        // Remove padded code relocations, not behavior. wasm-ld requires debug
        // stripping because compression changes code offsets; keep debug builds
        // untouched. The wasm profile already strips symbols as well.
        println!("cargo:rustc-link-arg-cdylib=--strip-debug");
        println!("cargo:rustc-link-arg-cdylib=--compress-relocations");
    }
}
