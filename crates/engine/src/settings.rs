//! What the engine runs by: the shared settings, the selected profile and
//! the prompts, taken from a parsed configuration (M11F1).
use lh_config::{
    prompts::Prompts,
    settings::{Config, File, Profile},
};

#[derive(Clone)]
pub struct EngineSettings {
    pub name: String,
    pub auto: bool,
    pub file: File,
    pub profile: Profile,
    pub prompts: Prompts,
}
impl EngineSettings {
    pub fn of(cfg: &Config) -> Self {
        Self {
            name: cfg.name.clone(),
            auto: cfg.auto,
            file: cfg.file.clone(),
            profile: cfg.profile.clone(),
            prompts: cfg.prompts.clone(),
        }
    }
}
