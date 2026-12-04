//! The person's ricing: `$XDG_CONFIG_HOME/lh/desktop.json`, or
//! `~/.config/lh/desktop.json` when there is no config home. Every field is
//! optional and its absence is a default, so an empty file and no file say the
//! same thing.
//!
//! The window this names is still the shell's: no command of it reaches the
//! page. The one thing written *into* the page is a `data-ground` attribute on
//! the root element, before the page's own scripts run — the same attribute the
//! page's `theme.js` writes from its own storage, and the one thing the clear
//! ground is. There is no IPC in it: a string, not a capability.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The clear ground: the page keeps its rules and its surfaces and paints no
/// ground, so the host's own wallpaper is what shows through. `theme.js` reads
/// the same attribute from the device's storage; this is the host saying it.
const CLEAR: &str = "document.documentElement.dataset.ground='clear';";

/// What `~/.config/lh/desktop.json` may say.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `"solid"` (the page's own ground) or `"clear"` (the host's wallpaper).
    pub ground: Ground,
    /// The window's size, in logical pixels.
    pub width: u32,
    pub height: u32,
    /// The window manager's frame: a ricing knob, and its default is the frame.
    pub decorations: bool,
    /// The server the app opens on, when the person has one: an `http` address,
    /// handed to the page as the `?server=` it already reads. Without one, the
    /// app opens its bundle and the page asks to pair.
    pub server: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ground: Ground::Solid,
            width: 1200,
            height: 800,
            decorations: true,
            server: None,
        }
    }
}

/// The one choice the page has two of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ground {
    #[default]
    Solid,
    Clear,
}

impl Config {
    /// The file's contents as a config. A field that is misspelled, of the
    /// wrong type or not one of the two grounds is an error naming it: a ricing
    /// silently ignored is worse than one refused.
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// What the person asked for, or the defaults, and one line on stderr when
    /// the file says something this cannot read.
    pub fn load() -> Self {
        let Some(path) = path() else {
            return Self::default();
        };

        match std::fs::read_to_string(&path) {
            Ok(text) => match Self::parse(&text) {
                Ok(config) => {
                    eprintln!("ricing: {}", path.display());
                    config
                }
                Err(error) => {
                    eprintln!("ricing: {}: {}; the defaults", path.display(), error);
                    Self::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("ricing: {}: {}; the defaults", path.display(), error);
                Self::default()
            }
        }
    }

    /// The script the page starts with, when the ground is clear. `None` is the
    /// solid ground: the page's own, which needs no word from the host.
    pub fn init_script(&self) -> Option<&'static str> {
        self.is_clear().then_some(CLEAR)
    }

    /// Whether the window has to be see-through for the ground to be clear.
    pub fn is_clear(&self) -> bool {
        self.ground == Ground::Clear
    }
}

/// Where the ricing is read from: the config home's `lh/desktop.json`, and
/// `~/.config/lh/desktop.json` when there is none. Nothing is created or
/// looked for beyond the one file: no file is not an error.
pub fn path() -> Option<PathBuf> {
    resolve(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// The same rule with the environment handed in, so a test can say which.
fn resolve(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    // The XDG base directory spec: an unset or empty config home is none, and a
    // relative one counts as unset, so the fallback is the home directory's.
    let config = xdg
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            home.filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".config"))
        })?;

    Some(config.join("lh").join("desktop.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_said_is_every_default() {
        let config = Config::parse("{}").expect("an empty object");

        assert_eq!(config, Config::default());
        assert_eq!(config.ground, Ground::Solid);
        assert_eq!((config.width, config.height), (1200, 800));
        assert!(config.decorations);
        assert_eq!(config.server, None);
        assert_eq!(config.init_script(), None);
        assert!(!config.is_clear());
    }

    #[test]
    fn the_clear_ground_is_the_one_script_and_a_see_through_window() {
        let config = Config::parse(r#"{"ground": "clear"}"#).expect("the clear ground");

        assert_eq!(config.ground, Ground::Clear);
        assert!(config.is_clear());
        assert_eq!(
            config.init_script(),
            Some("document.documentElement.dataset.ground='clear';")
        );
        // The rest is still what an absent field means.
        assert_eq!((config.width, config.height), (1200, 800));
    }

    #[test]
    fn the_solid_ground_is_written_out_loud_too() {
        let config = Config::parse(r#"{"ground": "solid"}"#).expect("the solid ground");

        assert_eq!(config.ground, Ground::Solid);
        assert_eq!(config.init_script(), None);
    }

    #[test]
    fn every_window_knob_and_the_server_are_read() {
        let config = Config::parse(
            r#"{"ground": "clear", "width": 900, "height": 600, "decorations": false,
                "server": "https://lh.example.com/k/"}"#,
        )
        .expect("a whole ricing");

        assert_eq!(config.width, 900);
        assert_eq!(config.height, 600);
        assert!(!config.decorations);
        assert_eq!(config.server.as_deref(), Some("https://lh.example.com/k/"));
        assert!(config.is_clear());
    }

    #[test]
    fn a_field_that_is_not_one_is_refused_by_name() {
        let error = Config::parse(r#"{"ground": "transparent"}"#).expect_err("no third ground");
        assert!(error.to_string().contains("unknown variant"), "{error}");

        let error = Config::parse(r#"{"widht": 900}"#).expect_err("a misspelling");
        assert!(error.to_string().contains("unknown field"), "{error}");

        let error = Config::parse(r#"{"width": "900"}"#).expect_err("not a number");
        assert!(error.to_string().contains("invalid type"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_json_is_refused() {
        assert!(Config::parse("").is_err());
        assert!(Config::parse("ground = clear").is_err());
        assert!(Config::parse("null").is_err());
    }

    #[test]
    fn the_config_home_comes_first() {
        let path = resolve(
            Some(OsString::from("/xdg")),
            Some(OsString::from("/home/someone")),
        );

        assert_eq!(
            path,
            Some(PathBuf::from("/xdg/lh/desktop.json")),
            "the config home's lh/desktop.json"
        );
    }

    #[test]
    fn without_a_config_home_the_home_directory_answers() {
        let path = resolve(None, Some(OsString::from("/home/someone")));

        assert_eq!(
            path,
            Some(PathBuf::from("/home/someone/.config/lh/desktop.json"))
        );

        // An empty or a relative config home is not one, per the XDG spec.
        for said in ["", "relative/config"] {
            let path = resolve(
                Some(OsString::from(said)),
                Some(OsString::from("/home/someone")),
            );

            assert_eq!(
                path,
                Some(PathBuf::from("/home/someone/.config/lh/desktop.json")),
                "{said:?} is no config home"
            );
        }
    }

    #[test]
    fn with_neither_there_is_no_file_to_read() {
        assert_eq!(resolve(None, None), None);
        assert_eq!(resolve(Some(OsString::new()), Some(OsString::new())), None);
    }
}
