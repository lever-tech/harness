//! One field-wise settings policy and frame decision for every native view.
//! Decisions borrow the engine's fold; a view supplies intent, never a writer.
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    history::History,
    record::{Frame, Settings},
    wire::Effort,
};
use lh_host::{client::Reframe, config::Config};

/// One bounded field-wise patch, not a queue of stale whole settings. Later
/// views replace only the fields they explicitly changed from their base.
#[derive(Clone, Default)]
pub(crate) struct SettingsChange {
    pub(crate) name: Option<Option<String>>,
    pub(crate) profile: Option<String>,
    pub(crate) effort: Option<Option<Effort>>,
    pub(crate) environment: Option<Option<Argv>>,
    pub(crate) frame_effort: Option<Effort>,
}
impl SettingsChange {
    pub(crate) fn new(
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<Self> {
        if !lh_core::text::valid_label(&now.profile)
            || now
                .name
                .as_deref()
                .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        Ok(Self {
            name: base
                .is_none_or(|base| base.name != now.name)
                .then(|| now.name.clone()),
            profile: base
                .is_none_or(|base| base.profile != now.profile)
                .then(|| now.profile.clone()),
            effort: base
                .is_none_or(|base| base.effort != now.effort)
                .then_some(now.effort),
            environment: base
                .is_none_or(|base| base.environment != now.environment)
                .then(|| now.environment.clone()),
            frame_effort: effort,
        })
    }
    pub(crate) fn empty(&self) -> bool {
        self.name.is_none()
            && self.profile.is_none()
            && self.effort.is_none()
            && self.environment.is_none()
            && self.frame_effort.is_none()
    }
    pub(crate) fn merge(&mut self, next: Self) {
        if next.name.is_some() {
            self.name = next.name;
        }
        if next.profile.is_some() {
            self.profile = next.profile;
        }
        if next.effort.is_some() {
            self.effort = next.effort;
        }
        if next.environment.is_some() {
            self.environment = next.environment;
        }
        if next.frame_effort.is_some() {
            self.frame_effort = next.frame_effort;
        }
    }
    pub(crate) fn apply(&self, now: &mut Settings) {
        if let Some(name) = &self.name {
            now.name.clone_from(name);
        }
        if let Some(profile) = &self.profile {
            now.profile.clone_from(profile);
        }
        if let Some(effort) = self.effort {
            now.effort = effort;
        }
        if let Some(environment) = &self.environment {
            now.environment.clone_from(environment);
        }
    }
}

pub(crate) fn reframe(history: &History, change: Reframe) -> Result<(Settings, Frame)> {
    let cfg = change.launch.load()?;
    if change.now.profile != cfg.name {
        return Err(Error::new("InvalidSettings"));
    }
    let patch = SettingsChange::new(change.base.as_ref(), &change.now, None)?;
    let mut settings = history.settings.clone().unwrap_or(change.now);
    patch.apply(&mut settings);
    let frame = change.draft.frame(
        &cfg,
        history.used_mcp,
        history.used_agent,
        history.frame.clone(),
    );
    if !frame.valid() {
        return Err(Error::new("InvalidRecord"));
    }
    if let Some(effort) = frame.effort
        && !frame.wire.efforts().contains(&effort)
    {
        return Err(lh_config::settings::invalid_effort(frame.wire.efforts()));
    }
    Ok((settings, frame))
}
/// A run records config/effort while retaining the launcher's explicit log authority.
pub(crate) fn continued(history: &History, cfg: &Config, name: Option<&str>) -> Settings {
    let logged = history.settings.as_ref();
    Settings {
        name: name
            .map(str::to_owned)
            .or_else(|| logged.and_then(|s| s.name.clone())),
        profile: cfg.name.clone(),
        effort: cfg.effort,
        environment: logged.and_then(|s| s.environment.clone()),
    }
}
