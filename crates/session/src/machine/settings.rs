//! Field-wise settings intent. Changes apply immediately when idle or waiting to
//! retry a reply, and otherwise at the next step before the next request.
use super::{Config, Effect, Machine, Stage, request::RequestMode};
use crate::{protocol::PendingGlance, record::Record};
use lh_core::{
    argv::Shell,
    error::{Error, Fact, Result},
    grant::Grant,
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
    /// The model the session runs on, by the name the configuration gives
    /// it: empty is the one its profile names.
    pub model: Option<String>,
    pub effort: Option<Option<Effort>>,
    pub shell: Option<(String, Vec<String>)>,
    pub shells: Option<Vec<Shell>>,
    pub switch: Option<Switch>,
    pub agent_descriptions: Option<BTreeMap<String, String>>,
    pub agent_model: Option<String>,
    pub agent_effort: Option<Option<Effort>>,
    pub agent_max: Option<Option<u32>>,
    pub frame: Option<Frame>,
    pub config: Option<Config>,
}

/// Deferred settings intent accumulated while a request or call is active.
#[derive(Clone, Default)]
pub(super) struct PendingSettings {
    change: SettingsChange,
    /// Merged switches accumulated while deferred, deduplicated by `(tool, name)`.
    switches: Vec<Switch>,
}

impl PendingSettings {
    pub(super) fn config(&self) -> Option<&Config> {
        self.change.config.as_ref()
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.change.frame.as_ref()
    }

    fn empty(&self) -> bool {
        self.change.name.is_none()
            && self.change.profile.is_none()
            && self.change.model.is_none()
            && self.change.effort.is_none()
            && self.change.shell.is_none()
            && self.change.shells.is_none()
            && self.change.switch.is_none()
            && self.switches.is_empty()
            && self.change.agent_descriptions.is_none()
            && self.change.agent_model.is_none()
            && self.change.agent_effort.is_none()
            && self.change.agent_max.is_none()
            && self.change.frame.is_none()
            && self.change.config.is_none()
    }

    fn all_switches(&self) -> impl Iterator<Item = &Switch> {
        self.switches.iter().chain(self.change.switch.iter())
    }

    fn push_switch(&mut self, switch: Switch) {
        if let Some(existing) = self
            .switches
            .iter_mut()
            .find(|existing| existing.tool == switch.tool && existing.name == switch.name)
        {
            existing.on = switch.on;
        } else {
            self.switches.push(switch);
        }
    }

    fn merge(&mut self, next: SettingsChange) {
        if next.name.is_some() {
            self.change.name = next.name;
        }

        if next.profile.is_some() {
            self.change.profile = next.profile;
        }

        if next.model.is_some() {
            self.change.model = next.model;
        }

        if next.effort.is_some() {
            self.change.effort = next.effort;
        }

        if next.shell.is_some() {
            self.change.shell = next.shell;
        }

        if next.shells.is_some() {
            self.change.shells = next.shells;
        }

        if next.agent_descriptions.is_some() {
            self.change.agent_descriptions = next.agent_descriptions;
        }

        if next.agent_model.is_some() {
            self.change.agent_model = next.agent_model;
        }

        if next.agent_effort.is_some() {
            self.change.agent_effort = next.agent_effort;
        }

        if next.agent_max.is_some() {
            self.change.agent_max = next.agent_max;
        }

        if next.frame.is_some() {
            self.change.frame = next.frame;
        }

        if let Some(config) = next.config {
            // Drop any previously deferred switches that the new profile's
            // grant no longer holds.
            self.prune_switches(&config.grant);
            self.change.config = Some(config);
        }

        if let Some(switch) = self.change.switch.take() {
            self.push_switch(switch);
        }
        if let Some(switch) = next.switch {
            self.push_switch(switch);
        }
    }

    pub(super) fn prune_switches(&mut self, grant: &Grant) {
        let held = |switch: &Switch| {
            grant
                .held(&switch.tool)
                .is_some_and(|held| held.contains(&switch.name.as_str()))
        };

        self.switches.retain(held);

        if self
            .change
            .switch
            .as_ref()
            .is_some_and(|switch| !held(switch))
        {
            self.change.switch = None;
        }
    }

    pub(super) fn glance(&self, compact: bool) -> PendingGlance {
        PendingGlance {
            profile: self.change.profile.clone(),
            effort: self.change.effort,
            shells: self.change.shells.clone(),
            switches: self.all_switches().cloned().collect(),
            agent_model: self.change.agent_model.clone(),
            agent_effort: self.change.agent_effort,
            agent_max: self.change.agent_max,
            compact,
        }
    }

    fn apply(&self, settings: &mut Settings) {
        if let Some(name) = &self.change.name {
            settings.name.clone_from(name);
        }

        if let Some(profile) = &self.change.profile {
            settings.profile.clone_from(profile);
        }

        // The model the session runs on, by the name the configuration gives
        // it: empty is the profile's own. The daemon read the record already.
        if let Some(model) = &self.change.model {
            settings.model = (!model.is_empty()).then(|| model.clone());
        }

        if let Some(effort) = self.change.effort {
            settings.effort = effort;
        }

        if let Some(shells) = &self.change.shells {
            settings.shells = Some(shells.clone());
        }

        for switch in self.all_switches() {
            settings.switch(switch);
        }

        if let Some(agent_descriptions) = &self.change.agent_descriptions {
            settings.agent_descriptions.clone_from(agent_descriptions);
        }

        if let Some(model) = &self.change.agent_model {
            settings.agent_model = (!model.is_empty()).then(|| model.clone());
        }

        if let Some(effort) = self.change.agent_effort {
            settings.agent_effort = effort;
        }

        if let Some(max) = self.change.agent_max {
            settings.agent_max = max;
        }
    }
}

impl From<SettingsChange> for PendingSettings {
    fn from(change: SettingsChange) -> Self {
        Self {
            change,
            switches: Vec::new(),
        }
    }
}

impl Machine {
    /// Deferred intent is live state, not a durable settings record.
    pub fn settings_pending(&self) -> bool {
        !self.pending_settings.empty()
    }

    /// The model the session runs on, by the name the configuration gives
    /// it, once what it has taken is in force: none is its profile's own.
    /// A change it refused was never taken, and says nothing here.
    pub fn model(&self) -> Option<&str> {
        let model = match &self.pending_settings.change.model {
            Some(model) => Some(model.as_str()),
            None => (self.state.settings()).and_then(|settings| settings.model.as_deref()),
        };

        model.filter(|model| !model.is_empty())
    }

    /// The shells in force, taking any validated deferred shell change into
    /// account so a follow-up shell launch resolves against it.
    pub fn effective_shells(&self) -> &[Shell] {
        self.pending_settings
            .change
            .shells
            .as_deref()
            .unwrap_or_else(|| self.state.shells())
    }

    /// Settings apply right away whenever no request or tool call is active
    /// and no summary is waiting to retry.
    pub(super) fn can_apply_settings_now(&self) -> bool {
        match &self.stage {
            Stage::Idle => true,
            Stage::Backoff(backoff) => matches!(backoff.call.mode, RequestMode::Reply),
            _ => false,
        }
    }

    pub(super) fn settings(&mut self, change: SettingsChange) -> Result<()> {
        if let Err(error) = Self::check_resolved(&change) {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        let mut merged = self.pending_settings.clone();
        merged.merge(change);

        if let Err(error) = self.settings_plan(&merged) {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        if !self.can_apply_settings_now() {
            let immediate_name = merged.change.name.take();
            self.pending_settings = merged;

            if let Some(name) = immediate_name {
                let name_only = PendingSettings::from(SettingsChange {
                    name: Some(name),
                    ..SettingsChange::default()
                });
                self.write_settings(name_only)?;
            }

            return Ok(());
        }

        self.pending_settings = PendingSettings::default();
        self.write_settings(merged)
    }

    /// Checks per-change invariants that require host resolution before merging
    /// into any previously deferred change.
    fn check_resolved(change: &SettingsChange) -> Result<()> {
        // A shell is asked for by name: what it runs through is the host's
        // to find, before the change comes here.
        if change.shell.is_some() && change.shells.is_none() {
            return Err(Error::new("InvalidSettings"));
        }

        // A profile and a model are read by the host before they come here:
        // what it resolved for them is the frame and the configuration.
        if (change.profile.is_some() || change.model.is_some())
            && (change.frame.is_none() || change.config.is_none())
        {
            return Err(Error::new("InvalidSettings"));
        }

        Ok(())
    }

    fn settings_plan(&self, pending: &PendingSettings) -> Result<(Settings, Option<Frame>)> {
        let change = &pending.change;
        Self::check_resolved(change)?;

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
            model: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        });
        pending.apply(&mut settings);

        // Only what the effective grant holds is the person's to turn off or
        // on: a switch widens nothing.
        let grant = change
            .config
            .as_ref()
            .map(|config| &config.grant)
            .unwrap_or_else(|| self.grant().as_ref());
        for Switch { tool, name, .. } in pending.all_switches() {
            let held = grant.held(tool).unwrap_or_default();

            if !held.contains(&name.as_str()) {
                let held = Fact::Detail("held", held.join(", "));

                return Err(Error::new("NotHeld").with(held));
            }
        }

        if !settings.valid() {
            return Err(Error::new("InvalidSettings"));
        }

        if let Some(config) = &change.config
            && let Some(focus) = &self.pending_compact
        {
            Self::check_compact_instruction(config.compact_prompt.as_deref(), focus.as_deref())?;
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

    /// The machine with what the profile names now in force. The owner read
    /// the profile again: each of the frame, the shells and what is said of
    /// the agents that differs from the log becomes a line of it. The effects
    /// are those lines; a machine that could not take one is not returned,
    /// since its log would lack what it holds.
    pub fn reprofiled(
        mut self,
        frame: Frame,
        fallback_effort: Option<Effort>,
        shells: Vec<Shell>,
        agent_descriptions: BTreeMap<String, String>,
    ) -> Result<(Self, Vec<Effect>)> {
        debug_assert!(self.effects.is_empty(), "effects nobody took");

        self.reframe(frame, fallback_effort)?;
        self.reshell(shells)?;
        self.redescribe(agent_descriptions)?;
        let effects = std::mem::take(&mut self.effects);

        Ok((self, effects))
    }

    /// Makes `frame` the one in force, as a line of the log, unless it is:
    /// the session goes on with the model, the prompts and the tools the
    /// profile names now, and falls back to `fallback_effort` if the saved
    /// effort is no longer offered.
    fn reframe(&mut self, frame: Frame, fallback_effort: Option<Effort>) -> Result<()> {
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

        self.write_settings(
            SettingsChange {
                effort,
                frame,
                ..SettingsChange::default()
            }
            .into(),
        )
    }

    /// Makes `shells` the ones in force, as a line of the log, unless they
    /// are: the profile may have a shell the session lacks, and lack one the
    /// session has.
    fn reshell(&mut self, shells: Vec<Shell>) -> Result<()> {
        if self.state.shells() == shells {
            return Ok(());
        }

        self.write_settings(
            SettingsChange {
                shells: Some(shells),
                ..SettingsChange::default()
            }
            .into(),
        )
    }

    /// Makes `agent_descriptions` the ones in force, as a line of the log,
    /// unless they are.
    fn redescribe(&mut self, agent_descriptions: BTreeMap<String, String>) -> Result<()> {
        if self
            .state
            .settings()
            .is_some_and(|settings| settings.agent_descriptions == agent_descriptions)
        {
            return Ok(());
        }

        self.write_settings(
            SettingsChange {
                agent_descriptions: Some(agent_descriptions),
                ..SettingsChange::default()
            }
            .into(),
        )
    }

    /// Drops deferred switches no longer held by the effective grant.
    pub(super) fn prune_pending_switches(&mut self) {
        if self.pending_settings.change.config.is_some() {
            return;
        }

        let grant = self.grant().clone();
        self.pending_settings.prune_switches(&grant);
    }

    pub(super) fn settle_settings(&mut self) -> Result<()> {
        if self.pending_settings.empty() {
            return Ok(());
        }

        let mut pending = std::mem::take(&mut self.pending_settings);
        let grant = pending
            .change
            .config
            .as_ref()
            .map(|config| config.grant.clone())
            .unwrap_or_else(|| (**self.grant()).clone());
        pending.prune_switches(&grant);

        if pending.empty() {
            return Ok(());
        }

        self.write_settings(pending)
    }

    fn write_settings(&mut self, pending: PendingSettings) -> Result<()> {
        if pending.empty() {
            self.effects.push(Effect::Sync);
            return Ok(());
        }

        let (settings, frame) = self.settings_plan(&pending)?;
        let agent_max = pending.change.agent_max;

        if self.state.settings() != Some(&settings) {
            self.append(Record::Settings(settings))?;
        }

        if let Some(frame) = frame
            && self.state.frame() != Some(&frame)
        {
            self.append(Record::Frame(frame))?;
        }

        let adopted = pending.change.config.is_some();
        if let Some(config) = pending.change.config {
            self.adopt(config.grant.clone())?;
            self.config = config;
        }

        // Only an explicit sub-agent cap changes the tree's running limit;
        // a profile reload keeps the tree it already has, and a child never
        // replaces its parent's tree with its own profile's cap.
        if let Some(max) = agent_max {
            let cap = max.unwrap_or_else(|| self.config.max_running_agents.unwrap_or(32));
            if self.grant().tree.running != cap {
                let mut grant = self.grant().as_ref().clone();
                grant.tree.running = cap;
                self.adopt(grant)?;
            }
        }

        self.effects.push(Effect::Sync);
        if adopted {
            self.effects.push(Effect::Adopt);
        }

        Ok(())
    }
}
