//! What the engine runs by: the shared settings, the selected profile and
//! the prompts, taken from a parsed configuration (M11F1).
use lh_config::{
    prompts::Prompts,
    settings::{Config, File, Profile},
};
use lh_core::usage::Cost;

#[derive(Clone)]
pub struct EngineSettings {
    pub file: File,
    pub profile: Profile,
    pub prompts: Prompts,
}
impl EngineSettings {
    pub fn of(cfg: &Config) -> Self {
        Self {
            file: cfg.file.clone(),
            profile: cfg.profile.clone(),
            prompts: cfg.prompts.clone(),
        }
    }
}

/// The profile's rates, when they price `model`: a price belongs to the model
/// the request goes to, not to a profile edited or picked since.
pub fn rates(profile: &Profile, model: &str) -> Option<Cost> {
    profile.cost.filter(|_| profile.model == model)
}
