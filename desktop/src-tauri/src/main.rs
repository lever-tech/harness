//! The desk's binary. Everything is the library's, which a phone's build loads
//! as its own entry instead (`lib.rs`).

// No console window behind the app's on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    lever_harness::run()
}
