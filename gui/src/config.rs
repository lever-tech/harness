//! What the person asks of the window. A desktop's is a file,
//! `$XDG_CONFIG_HOME/lh/desktop.json` or `~/.config/lh/desktop.json`: every
//! field may be left out, and one this does not know is an error that names
//! it. A page's is the server's, one for every device.
#[cfg(not(target_arch = "wasm32"))]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use lh_web::action::Rings;
use serde::{Deserialize, Serialize};

use crate::link::Launch;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The window's size, in points. A page is as large as its tab.
    pub width: u32,
    pub height: u32,
    pub theme: Theme,
    /// What rings while the person is elsewhere.
    pub notify: Rings,
    /// The command that reaches an owner elsewhere, as `lh --host` takes it.
    pub host: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Dark,
    Light,
}

/// The settings a server keeps for its pages.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Kept {
    pub theme: Theme,
    pub notify: Rings,
}

#[cfg(any(target_arch = "wasm32", test))]
impl Kept {
    /// Reads the server's document, which says more of each than its value.
    pub fn read(document: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Document {
            values: Kept,
        }

        serde_json::from_str::<Document>(document)
            .map(|document| document.values)
            .map_err(|error| error.to_string())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            width: 1200,
            height: 800,
            theme: Theme::System,
            notify: Rings::All,
            host: None,
        }
    }
}

impl Config {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|error| error.to_string())
    }

    /// What the server keeps for its pages, or the defaults and why not.
    #[cfg(target_arch = "wasm32")]
    pub async fn load() -> (Self, Option<String>) {
        match crate::platform::preferences().await {
            Ok(kept) => (
                Self {
                    theme: kept.theme,
                    notify: kept.notify,
                    ..Self::default()
                },
                None,
            ),
            Err(why) => (
                Self::default(),
                Some(format!("the settings were not read: {why}")),
            ),
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn launch(&self) -> Launch {
        Launch
    }

    /// The file's, or the defaults and what is wrong with the file: a setting
    /// silently ignored is worse than one refused.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = path(
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("HOME"),
        ) else {
            return (Self::default(), None);
        };

        let said = match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.to_string()),
        };

        match said {
            Ok(config) => (config, None),
            Err(why) => (Self::default(), Some(format!("{}: {why}", path.display()))),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn launch(&self) -> Launch {
        match &self.host {
            Some(command) => Launch::Through(command.clone()),
            None => Launch::Here(binary(
                std::env::var_os("LH_BIN"),
                std::env::current_exe().ok().as_deref(),
            )),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn path(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let config = xdg
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            home.filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".config"))
        })?;

    Some(config.join("lh").join("desktop.json"))
}

/// The `lh` that is asked for by name, the one beside this program, or the one
/// `PATH` finds.
#[cfg(not(target_arch = "wasm32"))]
fn binary(asked: Option<OsString>, exe: Option<&Path>) -> PathBuf {
    if let Some(asked) = asked.filter(|asked| !asked.is_empty()) {
        return asked.into();
    }

    exe.and_then(Path::parent)
        .map(|dir| dir.join("lh"))
        .filter(|beside| beside.is_file())
        .unwrap_or_else(|| "lh".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_said_is_every_default() {
        assert_eq!(Config::parse("{}"), Ok(Config::default()));
    }

    #[test]
    fn every_field_is_read() {
        let config = Config::parse(
            r#"{"width": 900, "height": 600, "theme": "light", "notify": "needed",
                "host": "ssh box lh pipe"}"#,
        )
        .expect("a whole file");

        assert_eq!((config.width, config.height), (900, 600));
        assert_eq!(config.theme, Theme::Light);
        assert_eq!(config.notify, Rings::Needed);
        assert_eq!(config.launch(), Launch::Through("ssh box lh pipe".into()));
    }

    #[test]
    fn a_field_that_is_not_one_is_refused_by_name() {
        let error = Config::parse(r#"{"widht": 900}"#).expect_err("a misspelling");

        assert!(error.contains("widht"), "{error}");
    }

    #[test]
    fn a_page_reads_what_its_server_keeps() {
        let document = r#"{"rev": 2, "schema": [], "values": {"theme": "dark", "notify": "off"}}"#;
        let kept = Kept {
            theme: Theme::Dark,
            notify: Rings::Off,
        };

        assert_eq!(Kept::read(document), Ok(kept));
        assert!(Kept::read("nothing here").is_err());
    }

    #[test]
    fn a_relative_config_home_is_none() {
        let home = || Some(OsString::from("/home/someone"));
        let default = Some(PathBuf::from("/home/someone/.config/lh/desktop.json"));

        assert_eq!(
            path(Some("/xdg".into()), home()),
            Some(PathBuf::from("/xdg/lh/desktop.json"))
        );
        assert_eq!(path(Some("relative".into()), home()), default);
        assert_eq!(path(None, home()), default);
        assert_eq!(path(None, None), None);
    }

    #[test]
    fn the_binary_asked_for_is_the_one_meant() {
        assert_eq!(binary(Some("/a/lh".into()), None), PathBuf::from("/a/lh"));
        assert_eq!(
            binary(None, Some(Path::new("/nowhere/app"))),
            PathBuf::from("lh")
        );
    }
}
