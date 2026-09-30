use crate::{
    config,
    error::{Error, Result},
    json,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
const MAX_MODELS: usize = 128;
const MAX_MODEL_NAME: usize = 256;
const MAX_CONTEXT_TOKENS: u64 = 1_000_000_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config: PathBuf,
    pub ui: PathBuf,
    pub sessions: PathBuf,
    pub credentials: PathBuf,
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let home = std::env::var_os("HOME");
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME");
        let xdg_state = std::env::var_os("XDG_STATE_HOME");
        discover_from(
            xdg_config.as_deref().map(Path::new),
            xdg_state.as_deref().map(Path::new),
            home.as_deref().map(Path::new),
        )
    }
}

fn discover_from(
    xdg_config: Option<&Path>,
    xdg_state: Option<&Path>,
    home: Option<&Path>,
) -> Result<Paths> {
    let home = home.filter(|path| path.is_absolute());
    let config_root = xdg_config
        .filter(|path| path.is_absolute())
        .map(Path::to_owned)
        .or_else(|| home.map(|path| path.join(".config")))
        .ok_or(Error::new("ConfigPathUnavailable"))?;
    let state_root = xdg_state
        .filter(|path| path.is_absolute())
        .map(Path::to_owned)
        .or_else(|| home.map(|path| path.join(".local/state")))
        .ok_or(Error::new("StatePathUnavailable"))?;

    Ok(Paths {
        config: config_root.join("harness/config.json"),
        ui: config_root.join("harness/tui.json"),
        sessions: state_root.join("harness/sessions"),
        credentials: state_root.join("harness/credentials"),
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// Selected profile's name. `model` was the old spelling of this field.
    #[serde(rename = "profile", alias = "model")]
    Profile,
    Context,
    Cost,
}

fn default_status_bar() -> Vec<Field> {
    vec![Field::Profile, Field::Context, Field::Cost]
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMetadata {
    #[serde(default)]
    pub context_tokens: Option<u64>,
}

impl ModelMetadata {
    fn validate(&self) -> Result<()> {
        if self
            .context_tokens
            .is_some_and(|tokens| !(1..=MAX_CONTEXT_TOKENS).contains(&tokens))
        {
            return Err(Error::new("InvalidTuiSettings"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub version: u32,
    #[serde(default = "default_status_bar")]
    pub status_bar: Vec<Field>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelMetadata>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            status_bar: default_status_bar(),
            models: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match config::read(path, MAX_SETTINGS_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.name() == "FileNotFound" => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let settings: Self = json::parse(&bytes)?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1
            || self.models.len() > MAX_MODELS
            || self
                .status_bar
                .iter()
                .enumerate()
                .any(|(index, field)| self.status_bar[..index].contains(field))
        {
            return Err(Error::new("InvalidTuiSettings"));
        }
        for (name, metadata) in &self.models {
            if name.is_empty() || name.len() > MAX_MODEL_NAME || name.contains('\0') {
                return Err(Error::new("InvalidTuiSettings"));
            }
            metadata.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn xdg_paths_take_precedence_and_relative_values_are_ignored() {
        let paths = discover_from(
            Some(Path::new("/xdg/config")),
            Some(Path::new("relative/state")),
            Some(Path::new("/home/test")),
        )
        .unwrap();
        assert_eq!(
            paths.config,
            PathBuf::from("/xdg/config/harness/config.json")
        );
        assert_eq!(paths.ui, PathBuf::from("/xdg/config/harness/tui.json"));
        assert_eq!(
            paths.sessions,
            PathBuf::from("/home/test/.local/state/harness/sessions")
        );
        assert_eq!(
            paths.credentials,
            PathBuf::from("/home/test/.local/state/harness/credentials")
        );
    }

    #[test]
    fn fallback_paths_require_absolute_home() {
        let paths = discover_from(None, None, Some(Path::new("/home/test"))).unwrap();
        assert_eq!(
            paths.config,
            PathBuf::from("/home/test/.config/harness/config.json")
        );
        assert_eq!(
            paths.sessions,
            PathBuf::from("/home/test/.local/state/harness/sessions")
        );
        assert_eq!(
            paths.credentials,
            PathBuf::from("/home/test/.local/state/harness/credentials")
        );
        assert!(discover_from(None, None, Some(Path::new("relative"))).is_err());
    }

    #[test]
    fn valid_settings_and_defaults() {
        let value = serde_json::json!({
            "version": 1,
            "status_bar": ["profile", "cost"],
            "models": {"demo": {"context_tokens": 8192}}
        });
        let directory = tempdir().unwrap();
        let path = directory.path().join("tui.json");
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let settings = Settings::load(&path).unwrap();
        assert_eq!(settings.status_bar, vec![Field::Profile, Field::Cost]);
        assert_eq!(settings.models["demo"].context_tokens, Some(8192));
    }

    #[test]
    fn model_is_still_accepted_as_the_old_name_of_the_profile_field() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tui.json");
        std::fs::write(&path, br#"{"version":1,"status_bar":["model","context"]}"#).unwrap();
        let settings = Settings::load(&path).unwrap();
        assert_eq!(settings.status_bar, vec![Field::Profile, Field::Context]);
    }

    #[test]
    fn invalid_settings_are_rejected() {
        for value in [
            serde_json::json!({"version": 2}),
            serde_json::json!({"version": 1, "status_bar": ["model", "model"]}),
            serde_json::json!({"version": 1, "unknown": true}),
            serde_json::json!({"version": 1, "models": {"demo": {"context_tokens": 0}}}),
            // Rates moved to the profile; the old location is no longer accepted.
            serde_json::json!({"version": 1, "models": {"demo": {
                "input_usd_per_million": 1.0,
                "output_usd_per_million": 1.0
            }}}),
        ] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("tui.json");
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(Settings::load(&path).is_err());
        }
    }

    #[test]
    fn duplicate_keys_and_json_overflow_are_rejected() {
        let directory = tempdir().unwrap();
        let duplicate = directory.path().join("duplicate.json");
        std::fs::write(&duplicate, br#"{"version":1,"version":1}"#).unwrap();
        assert!(Settings::load(&duplicate).is_err());

        let overflow = directory.path().join("overflow.json");
        std::fs::write(
            &overflow,
            br#"{"version":1,"models":{"demo":{"context_tokens":1e999}}}"#,
        )
        .unwrap();
        assert!(Settings::load(&overflow).is_err());
    }

    #[test]
    fn missing_settings_are_default_without_writing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("missing.json");
        let settings = Settings::load(&path).unwrap();
        assert_eq!(settings, Settings::default());
        assert!(!path.exists());
    }
}
