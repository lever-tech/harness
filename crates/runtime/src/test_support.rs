//! Setup the runtime's unit tests share.
use lh_host::{config::Config, executor::Variables};
use lh_testkit::{call, chat, response};
use serde_json::json;
use std::{path::Path, sync::Arc};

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
pub(crate) fn loaded(path: &Path, profile: Option<&str>) -> Config {
    let mut cfg = Config::load(path, profile).unwrap();
    cfg.shell = Some(vec!["/bin/sh".into(), "-c".into()].try_into().unwrap());
    cfg
}
pub(crate) fn never_executed(id: &str) -> Vec<u8> {
    response(&chat(Some(json!([call(0, id, "printf never-executed")]))))
}
pub(crate) fn without_shell() -> bool {
    let missing = !Path::new("/bin/sh").is_file();
    if missing {
        eprintln!("skipping: /bin/sh is not available");
    }
    missing
}
