//! Setup the runtime's unit tests share.
use lh_host::{config::Config, executor::Variables};
use lh_testkit::{call, chat, response};
use serde_json::json;
use std::{path::Path, sync::Arc};

/// The configuration `path/config.json` holds: the model "synthetic" at
/// `endpoint`, with no variables.
pub(crate) fn config_at(path: &Path, endpoint: &str) -> Config {
    let config_path = path.join("config.json");
    lh_testkit::write(
        &config_path,
        lh_testkit::config(json!({
            "endpoint": endpoint, "model": "synthetic",
        })),
    );
    let mut cfg = loaded(&config_path, None);
    cfg.variables = Arc::new(Variables::new(Vec::new()));
    cfg
}
/// The configuration at `path`, with the shell a new session starts with
/// already chosen, as a view would: `/bin/sh -c`.
pub(crate) fn loaded(path: &Path, profile: Option<&str>) -> Config {
    let mut cfg = Config::load(path, profile).unwrap();
    cfg.shell = Some(vec!["/bin/sh".into(), "-c".into()].try_into().unwrap());
    cfg
}
/// A reply whose one shell call `id` runs `printf never-executed`.
pub(crate) fn never_executed(id: &str) -> Vec<u8> {
    response(&chat(Some(json!([call(0, id, "printf never-executed")]))))
}
/// Whether `/bin/sh` is missing, so a test that needs it says so and skips.
pub(crate) fn without_shell() -> bool {
    let missing = !Path::new("/bin/sh").is_file();
    if missing {
        eprintln!("skipping: /bin/sh is not available");
    }
    missing
}
