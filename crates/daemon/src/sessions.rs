//! Configured session actors, started by the registry and joined after it closes.
use crate::{
    actor::{Actor, Handle},
    log::{self, Log},
    open,
    registry::{Host as RegistryHost, Start},
    workers,
};
use lh_client::{
    protocol::{Loadable, Offer},
    record::Record,
};
use lh_core::{
    error::{Error, Result},
    model::Effort,
};
use lh_host::{clock::Clock, config::Config};
use lh_session::{fold::State, machine::Now};
use std::{
    path::{Path, PathBuf},
    thread::JoinHandle,
};

/// Where the commands of a new session's shells run.
fn place(directory: Option<&Path>) -> Result<PathBuf> {
    match directory {
        // Nobody said: a session made inside the owner's own process.
        None => Ok(std::env::current_dir()?),

        Some(path) if path.as_os_str().is_empty() => std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or(Error::new("HomeUnavailable")),

        Some(path) if path.is_absolute() => Ok(path.into()),

        Some(_) => Err(Error::new("InvalidDirectory")),
    }
}

/// Idle actors above this budget are retired by the registry.
pub const LIVE_BUDGET: usize = 32;

/// Invocation overrides apply to one root only, never to its children's profiles.
#[derive(Default)]
pub struct Options {
    pub profile: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub name: Option<String>,
    pub auto: bool,
    /// A person answers what the tree asks.
    pub attended: bool,
}

pub struct Host {
    path: PathBuf,
    clock: Clock,
    root: Option<(String, Options)>,
    threads: Vec<JoinHandle<()>>,
}

impl Host {
    /// Shares only a config source and clock; every start resolves its own profile.
    pub fn new(path: &Path, clock: Clock) -> Self {
        Self {
            path: path.into(),
            clock,
            root: None,
            threads: vec![],
        }
    }

    /// Attaches headless overrides to the named root, including future restarts.
    pub fn with_root(mut self, id: String, options: Options) -> Self {
        self.root = Some((id, options));
        self
    }

    /// What a session of the profile `name` would start with, read as its
    /// machine reads it: the efforts the profile lists, else those its wire
    /// takes, and the window compaction counts against. A profile that does
    /// not load now is offered by name alone; making a session of it fails
    /// with the reason.
    fn offer(&self, name: String) -> Offer {
        let Ok(config) = Config::load(&self.path, Some(&name), None) else {
            return Offer::named(name);
        };
        let profile = &config.profile;

        let efforts = profile
            .efforts
            .clone()
            .unwrap_or_else(|| profile.wire.efforts().to_vec());

        Offer {
            shells: (profile.shells.iter())
                .map(|spec| spec.name.clone())
                .collect(),
            moving_shells: Some(
                (profile.shells.iter())
                    .filter(|spec| lh_host::config::moves(spec))
                    .map(|spec| spec.name.clone())
                    .collect(),
            ),
            name,
            efforts: Some(efforts),
            effort: profile.effort,
            context_tokens: profile
                .compact_threshold
                .map(|value| u64::from(value.get())),
        }
    }
}

impl RegistryHost for Host {
    fn profiles(&self) -> Result<Vec<Offer>> {
        let names = Config::offered(&self.path)?;

        Ok(names.into_iter().map(|name| self.offer(name)).collect())
    }

    fn models(&self) -> Result<Vec<String>> {
        Config::models(&self.path)
    }

    fn loadable(&self, profile: &str) -> Result<Vec<Loadable>> {
        let profile = Some(profile).filter(|profile| !profile.is_empty());
        let config = Config::load(&self.path, profile, None)?;

        let files = lh_host::mounts::list(&config.profile.mounts);
        let loadable = |(name, about)| Loadable { name, about };

        Ok(files.into_iter().map(loadable).collect())
    }

    /// Opens a log once, recovers its machine, and starts its watched actor.
    fn start(&mut self, start: Start<'_>) -> Result<Handle> {
        // Retired actors have no resources left to keep until process shutdown.
        let mut live = Vec::new();
        for thread in self.threads.drain(..) {
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                live.push(thread);
            }
        }
        self.threads = live;

        let existing = if start.dir.path().join(log::NAME).try_exists()? {
            Some(Log::open(start.dir)?)
        } else if start.dir.path().join(log::DRAFT).try_exists()? {
            Some(Log::open_draft(start.dir)?)
        } else {
            None
        };
        let existing = existing
            .map(|(log, records)| -> Result<_> {
                let state = State::replay(&records)?;
                let born = records
                    .into_iter()
                    .next()
                    .ok_or(Error::new("InvalidSession"))?;
                Ok((log, born, state))
            })
            .transpose()?;
        let saved = existing.as_ref().map(|(_, _, state)| state);
        let saved_settings = saved.and_then(State::settings);
        let options = self
            .root
            .as_ref()
            .filter(|(id, _)| id == start.id)
            .map(|(_, options)| options);
        let profile = options
            .and_then(|options| options.profile.as_deref())
            .or_else(|| saved_settings.map(|settings| settings.profile.as_str()))
            .or_else(|| start.birth.map(|birth| birth.profile.as_str()))
            // A client that names none means the configuration's default.
            .filter(|profile| !profile.is_empty());
        // The model the session runs on, else its profile's own: a client
        // naming one now, then the one the session kept, then its birth's.
        // Empty is none. The whole record is the model's, so the provider,
        // the window and the rates are the paired model's. A child's model is
        // fixed for life: a client's is never its source, and one it names
        // differently is refused below.
        let child = start.id.contains('/');
        let named = options
            .filter(|_| !child)
            .and_then(|options| options.model.as_deref())
            .filter(|model| !model.is_empty());
        let model = named
            .or_else(|| saved_settings.and_then(|settings| settings.model.as_deref()))
            .or_else(|| start.birth.and_then(|birth| birth.model.as_deref()))
            .filter(|model| !model.is_empty());
        let mut config = Config::load(&self.path, profile, model)?;
        if let Some(settings) = saved_settings {
            if settings.profile != config.name {
                return Err(Error::new("SettingsChanged"));
            }
            if options
                .and_then(|options| options.name.as_deref())
                .is_some_and(|name| settings.name.as_deref() != Some(name))
            {
                return Err(Error::new("SettingsChanged"));
            }
            if options
                .and_then(|options| options.effort)
                .is_some_and(|effort| settings.effort != Some(effort))
            {
                return Err(Error::new("SettingsChanged"));
            }
            // A child's model is fixed: a different model named for it is
            // refused. `config` runs on what the child keeps, or its birth's,
            // or its profile's own, and both sides are canonical ids, since a
            // client may name the same model another way.
            if child
                && let Some(asked) = options
                    .and_then(|options| options.model.as_deref())
                    .filter(|model| !model.is_empty())
                && config.model_id.as_deref()
                    != Some(Config::canonical_model_id(&self.path, asked)?.as_str())
            {
                return Err(Error::new("SettingsChanged"));
            }
        }
        // A root that names a model other than the one it runs on is switched
        // to it, through the same settings change as the in-session switch.
        // A reopen naming the same model, or none, switches nothing.
        let switch = match named {
            Some(name) if saved_settings.is_some() => {
                let kept = match saved_settings
                    .and_then(|settings| settings.model.as_deref())
                    .filter(|model| !model.is_empty())
                {
                    Some(kept) => Some(Config::canonical_model_id(&self.path, kept)?),
                    None => Config::load(&self.path, profile, None)?.model_id.clone(),
                };
                let asked = Config::canonical_model_id(&self.path, name)?;
                (kept.as_deref() != Some(asked.as_str())).then(|| name.to_owned())
            }
            _ => None,
        };
        if let Some(options) = options {
            config.auto = options.auto;
            if let Some(effort) = options.effort {
                config.set_effort(effort)?;
            }
        }
        // A birth may carry the efforts its maker prefers, a child's those of
        // its `agents` entry and a root's the one the person chose:
        // the first its model offers wins, ahead of the one its profile
        // resolved to. A child already made keeps the effort it has.
        let entry = start
            .birth
            .and_then(|birth| birth.effort.as_deref())
            .and_then(|efforts| {
                let offered = config.efforts();
                efforts
                    .iter()
                    .find(|effort| offered.contains(effort))
                    .copied()
            });
        if let Some(effort) = entry {
            config.set_effort(effort)?;
        }
        // A session keeps the shells it has: one it had keeps what it had,
        // and a shell the profile has got since runs where its record says.
        let directory = match saved {
            Some(state) => state.directory().map(PathBuf::from),
            None => Some(place(
                start.birth.and_then(|birth| birth.directory.as_deref()),
            )?),
        };
        let directory = directory.ok_or(Error::new("InvalidSession"))?;
        let kept = saved.map(State::shells).unwrap_or_default();
        // Where each shell runs, as whoever started the session asked; a
        // child has none of its own.
        let overrides = start
            .birth
            .map(|birth| birth.shells.as_slice())
            .unwrap_or_default();
        let shells = lh_host::config::shells(&config, kept, overrides, &directory)?;

        let place = (shells.clone(), directory);
        let (mut opening, mut machine) = open::configured(&config, place, start.id, &self.clock);
        if let Some((auto, attended)) = start.birth.and_then(|birth| birth.tree) {
            machine.grant.tree.auto = auto;
            machine.grant.tree.attended = attended;
        } else {
            machine.grant.tree.attended = options.is_some_and(|options| options.attended);
        }
        let own = machine.grant.own.clone();
        machine.grant = match saved.and_then(State::grant) {
            Some(saved) => {
                // Keep the saved tree for roots too. Refresh only this profile layer;
                // a child receives its current ancestors with its next parent prompt.
                let mut grant = saved.as_ref().clone();
                grant.own = own;
                grant
            }
            _ => match start.birth.and_then(|birth| birth.grant.as_deref()) {
                Some(parent) => parent.carve(own).map_err(|why| {
                    Error::new("NotStartable").with(lh_core::error::Fact::Reason(why))
                })?,
                None => machine.grant,
            },
        };

        let [session, _, settings] = &mut opening[..] else {
            return Err(Error::new("InvalidSession"));
        };

        if let Record::Settings(opened) = settings {
            opened.name = saved_settings
                .and_then(|settings| settings.name.clone())
                .or_else(|| options.and_then(|options| options.name.clone()));
            opened.model = model.map(str::to_owned);
        }
        let born = match &existing {
            Some((_, born, _)) => born,
            None => &*session,
        };
        let workers = workers::Host::new(config, start.dir.path(), born, self.clock.clone())
            .with_registry(start.id.into(), start.registry);
        let now = Now {
            at: self.clock.moment(),
            wall: self.clock.wall(),
        };
        let (mut actor, mailbox) = match existing {
            // A session read back goes on with what its profile asks for now.
            Some((log, _, replayed)) => {
                let mut frame = None;
                let mut agent_descriptions = std::collections::BTreeMap::new();
                let mut default_effort = None;
                for record in opening {
                    match record {
                        Record::Frame(found) => frame = Some(found),
                        Record::Settings(settings) => {
                            agent_descriptions = settings.agent_descriptions;
                            default_effort = settings.effort;
                        }
                        _ => {}
                    }
                }
                let profile = frame.map(|frame| crate::actor::ResumedProfile {
                    frame,
                    shells,
                    agent_descriptions,
                    default_effort,
                    model: switch,
                });

                Actor::resume(log, replayed, machine, profile, workers, now)?
            }
            None => Actor::draft(start.dir, &opening, machine, workers, now)?,
        };
        actor.session(start.id);
        actor.watch(start.watcher, now);
        let handle = actor.handle();
        let clock = self.clock.clone();
        let thread = std::thread::Builder::new()
            .name(format!("session:{}", start.id))
            .spawn(move || {
                let cap = (!clock.runs()).then_some(std::time::Duration::from_millis(2));
                actor.run_paced(mailbox, cap, || Now {
                    at: clock.moment(),
                    wall: clock.wall(),
                });
            })?;
        self.threads.push(thread);
        Ok(handle)
    }
}

impl Drop for Host {
    /// The registry has closed its actors before releasing its host.
    fn drop(&mut self) {
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
