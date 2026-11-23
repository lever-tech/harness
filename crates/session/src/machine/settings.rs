//! Field-wise settings intent. Only name and effort can wait for a turn to end.
use super::{Config, Effect, Machine};
use crate::record::Record;
use lh_core::{
    argv::Shell,
    error::{Error, Fact, Result},
    model::Effort,
    record::{Frame, Settings, Switch},
    text,
};
use std::collections::BTreeMap;

/// `None` leaves a field alone; `Some(None)` clears a nullable field.
/// Profiles and whole frames are resolved by the host, never loaded here.
/// So are the shells: `shell` names one and the words it is to run with, and
/// `shells` is all of them once the host resolved them.
/// A `switch` turns off, or on again, one thing the grant holds.
#[derive(Clone, Default)]
pub struct SettingsChange {
    pub name: Option<Option<String>>,
    pub profile: Option<String>,
    pub effort: Option<Option<Effort>>,
    pub shell: Option<(String, Vec<String>)>,
    pub shells: Option<Vec<Shell>>,
    pub switch: Option<Switch>,
    pub agent_descriptions: Option<BTreeMap<String, String>>,
    pub frame: Option<Frame>,
    pub config: Option<Config>,
}

impl SettingsChange {
    fn idle_only(&self) -> bool {
        self.profile.is_some()
            || self.shell.is_some()
            || self.shells.is_some()
            || self.switch.is_some()
            || self.agent_descriptions.is_some()
            || self.frame.is_some()
            || self.config.is_some()
    }

    fn empty(&self) -> bool {
        self.name.is_none() && self.effort.is_none() && !self.idle_only()
    }

    fn merge(&mut self, next: Self) {
        if next.name.is_some() {
            self.name = next.name;
        }

        if next.effort.is_some() {
            self.effort = next.effort;
        }
    }

    fn apply(&self, settings: &mut Settings) {
        if let Some(name) = &self.name {
            settings.name.clone_from(name);
        }

        if let Some(profile) = &self.profile {
            settings.profile.clone_from(profile);
        }

        if let Some(effort) = self.effort {
            settings.effort = effort;
        }

        if let Some(shells) = &self.shells {
            settings.shells = Some(shells.clone());
        }

        if let Some(switch) = &self.switch {
            settings.switch(switch);
        }

        if let Some(agent_descriptions) = &self.agent_descriptions {
            settings.agent_descriptions.clone_from(agent_descriptions);
        }
    }
}

impl Machine {
    /// Deferred intent is live state, not a durable settings record.
    pub fn settings_pending(&self) -> bool {
        !self.pending_settings.empty()
    }

    pub(super) fn settings(&mut self, change: SettingsChange) -> Result<()> {
        let validation = match !self.is_idle() && change.idle_only() {
            true => Err(Error::new("SessionBusy")),
            false => self.settings_plan(&change).map(|_| ()),
        };

        if let Err(error) = validation {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        if !self.is_idle() {
            self.pending_settings.merge(change);
            return Ok(());
        }

        self.write_settings(change)
    }

    fn settings_plan(&self, change: &SettingsChange) -> Result<(Settings, Option<Frame>)> {
        if change
            .name
            .as_ref()
            .is_some_and(|name| name.as_deref().is_some_and(|name| !text::valid_label(name)))
        {
            return Err(Error::new("InvalidName"));
        }

        let mut settings = self.state.settings().cloned().unwrap_or_else(|| Settings {
            name: None,
            profile: self.config.grant.own().profile.clone(),
            effort: self.config.default_effort,
            shells: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
        });
        change.apply(&mut settings);

        // Only what the grant holds is the person's to turn off or on: a
        // switch widens nothing.
        if let Some(Switch { tool, name, .. }) = &change.switch {
            let held = self.grant().held(tool).unwrap_or_default();

            if !held.contains(&name.as_str()) {
                let held = Fact::Detail("held", held.join(", "));

                return Err(Error::new("NotHeld").with(held));
            }
        }

        // A shell is asked for by name: what it runs through is the host's
        // to find, before the change comes here.
        if change.shell.is_some() && change.shells.is_none() {
            return Err(Error::new("InvalidSettings"));
        }

        if !settings.valid() {
            return Err(Error::new("InvalidSettings"));
        }

        if change.profile.is_some() && (change.frame.is_none() || change.config.is_none()) {
            return Err(Error::new("InvalidSettings"));
        }

        if change
            .config
            .as_ref()
            .is_some_and(|config| config.grant.own().profile != settings.profile)
        {
            return Err(Error::new("InvalidSettings"));
        }

        let frame = change.frame.clone();

        if let Some(frame) = &frame
            && !frame.valid()
        {
            return Err(Error::new("InvalidRecord"));
        }

        if change.effort.is_some() || frame.is_some() {
            let effective = frame
                .as_ref()
                .or_else(|| self.state.frame())
                .ok_or(Error::new("InvalidSession"))?;
            // The profile the session goes on with says what it offers.
            let config = change.config.as_ref().unwrap_or(&self.config);
            let offered = config
                .efforts
                .as_deref()
                .unwrap_or(effective.wire.efforts());

            if settings
                .effort
                .is_some_and(|effort| !offered.contains(&effort))
            {
                let labels: Vec<_> = offered.iter().map(|effort| effort.label()).collect();
                let labels = labels.join(", ");

                return Err(Error::new("InvalidEffort").with(Fact::Detail("efforts", labels)));
            }
        }

        Ok((settings, frame))
    }

    /// Makes `frame` the one in force, as a line of the log, unless it is.
    /// The owner read the profile again: the session goes on with the
    /// model, the prompts and the tools the profile names now, and falls back
    /// to `fallback_effort` if the saved effort is no longer offered.
    pub fn reframe(&mut self, frame: Frame, fallback_effort: Option<Effort>) -> Result<()> {
        let offered = self
            .config
            .efforts
            .as_deref()
            .unwrap_or(frame.wire.efforts());
        let effort = self
            .state
            .settings()
            .and_then(|settings| settings.effort)
            .is_some_and(|effort| !offered.contains(&effort))
            .then_some(fallback_effort);
        let frame = (self.state.frame() != Some(&frame)).then_some(frame);

        if frame.is_none() && effort.is_none() {
            return Ok(());
        }

        self.write_settings(SettingsChange {
            effort,
            frame,
            ..SettingsChange::default()
        })
    }

    /// Makes `shells` the ones in force, as a line of the log, unless they
    /// are. The owner read the profile again: it may have a shell the
    /// session lacks, and lack one the session has.
    pub fn reshell(&mut self, shells: Vec<Shell>) -> Result<()> {
        if self.state.shells() == shells {
            return Ok(());
        }

        self.write_settings(SettingsChange {
            shells: Some(shells),
            ..SettingsChange::default()
        })
    }

    /// Makes `agent_descriptions` the ones in force, as a line of the log,
    /// unless they are.
    pub fn redescribe(&mut self, agent_descriptions: BTreeMap<String, String>) -> Result<()> {
        if self
            .state
            .settings()
            .is_some_and(|settings| settings.agent_descriptions == agent_descriptions)
        {
            return Ok(());
        }

        self.write_settings(SettingsChange {
            agent_descriptions: Some(agent_descriptions),
            ..SettingsChange::default()
        })
    }

    pub(super) fn settle_settings(&mut self) -> Result<()> {
        if self.pending_settings.empty() {
            return Ok(());
        }

        let change = std::mem::take(&mut self.pending_settings);
        self.write_settings(change)
    }

    fn write_settings(&mut self, change: SettingsChange) -> Result<()> {
        if change.empty() {
            self.effects.push(Effect::Sync);
            return Ok(());
        }

        let (settings, frame) = self.settings_plan(&change)?;

        if self.state.settings() != Some(&settings) {
            self.append(Record::Settings(settings))?;
        }

        if let Some(frame) = frame
            && self.state.frame() != Some(&frame)
        {
            self.append(Record::Frame(frame))?;
        }

        if let Some(config) = change.config {
            self.adopt(config.grant.clone())?;
            self.config = config;
        }

        self.effects.push(Effect::Sync);

        Ok(())
    }
}
