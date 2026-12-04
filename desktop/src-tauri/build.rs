//! What every Tauri app's build script does: read `tauri.conf.json`, generate
//! the context and the platform's resources, and rerun when either changes.
fn main() {
    tauri_build::build()
}
