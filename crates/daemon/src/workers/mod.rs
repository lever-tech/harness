//! Stateless effect runners. One request and one ordered batch effect may run
//! per host. A child call has one short preparation thread, then only a registry
//! callback; its wait holds neither a thread nor an object descriptor. Completed workers release all I/O before posting their terminal input.
//! A request owns one HTTP exchange (plus bounded HTTP lookup helpers); a shell
//! owns an object writer, frozen input, process pipes and the executor's bounded
//! supervisor; a consultation owns its temporary stdin and stderr pipes.
mod agent;
mod consult;
mod freeze;
mod limits;
mod load;
mod mcp;
mod media;
pub mod meter;
mod output;
mod request;
mod shell;

use crate::{
    actor::{Handle, Remade, Workers},
    open,
    registry::Post,
};
use lh_core::{
    argv::{Argv, Shell},
    error::{Error, Fact, Result},
    grant::Grant,
};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    config::{Config, LoadedFiles},
    http::Client,
    mcp::Servers,
};
use lh_session::{
    fold::State,
    machine::{Input, Job as CallJob, Outside, Request, ToolRequest},
    protocol::{Attached, Uploaded},
    record::Record,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

pub struct Host {
    settings: Arc<Settings>,
    /// Metadata of the configuration and prompt files last checked or loaded.
    files: LoadedFiles,
    /// Launch-time `--model` override, preserved across config refreshes and
    /// cleared on an explicit `/profile` switch.
    model_override: Option<String>,
    /// What a change of profile read during the current resolution, before
    /// the machine accepts or refuses it.
    remade: Option<Arc<Settings>>,
    /// A validated profile remake waiting for `Effect::Adopt` at the next step.
    pending: Option<Arc<Settings>>,
    request: Option<Job<u64>>,
    /// Where the last request went: what a probe asks a route to.
    endpoint: String,
    effect: Option<Job<String>>,
    agent: Option<Job<String>>,
    registry: Option<Registry>,
    meter: Option<meter::MeterSnapshot>,
}

struct Registry {
    parent: String,
    inbox: Sender<Post>,
}

struct Settings {
    config: Config,
    directory: PathBuf,
    /// What the session's requests are named by to a provider's cache.
    key: String,
    clock: Clock,
    servers: Arc<Servers>,
    /// Private, transient ChatGPT routing state. Never logged or persisted.
    affinity: Mutex<Option<String>>,
    /// When the declared `limits` command last ran, by the wall.
    limits: limits::Runs,
}

impl Settings {
    fn client(&self) -> Result<Arc<Client>> {
        self.servers.client()
    }
}

pub(super) enum Finish {
    Pending,
    Spawned(JoinHandle<()>),
    Closed,
}

struct Job<K> {
    key: K,
    cancel: Arc<Flag>,
    completed: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    finish: Option<Arc<Mutex<Finish>>>,
}

impl<K> Job<K> {
    fn join(self) {
        let _ = self.thread.join();
        if let Some(slot) = self.finish {
            let handle = match std::mem::replace(&mut *lh_core::lock(&slot), Finish::Closed) {
                Finish::Spawned(handle) => Some(handle),
                Finish::Pending | Finish::Closed => None,
            };
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
    }
}

/// Spawns one worker thread with a cancellation flag, completion marker, and
/// guaranteed terminal reply on panic or spawn failure.
fn spawn_job<K: Clone + Send + 'static>(
    name: &'static str,
    key: K,
    back: Handle,
    work: impl FnOnce(K, &Flag, &Handle) -> Input + Send + 'static,
    failed: fn(K, Error) -> Input,
) -> Option<Job<K>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = key.clone();
    let reply = back.clone();
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let input = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(id.clone(), &flag, &reply)
            })) {
                Ok(input) => input,
                Err(_) => failed(id, Error::new("WorkerPanicked")),
            };
            done.store(true, Ordering::Release);
            reply.send(input);
        });
    match spawned {
        Ok(thread) => Some(Job {
            key,
            cancel,
            completed,
            thread,
            finish: None,
        }),
        Err(error) => {
            back.send(failed(key, Error::from(error)));
            None
        }
    }
}

impl Host {
    /// Binds effects to immutable resolved configuration, a session
    /// directory, and the record the session's log begins with.
    pub fn new(config: Config, directory: &Path, born: &Record, clock: Clock) -> Self {
        let files = config.loaded_files().clone();
        let servers = Arc::new(Servers::configured(clock.clone(), &config));
        Self {
            settings: Arc::new(Settings {
                config,
                directory: directory.into(),
                key: request::key(born),
                servers,
                clock,
                affinity: Mutex::new(None),
                limits: limits::Runs::default(),
            }),
            files,
            model_override: None,
            remade: None,
            pending: None,
            request: None,
            endpoint: String::new(),
            effect: None,
            agent: None,
            registry: None,
            meter: None,
        }
    }

    fn is_child(&self) -> bool {
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.parent.contains('/'))
    }

    /// Resolves `config` against the session's current directory, shells, and
    /// grant without installing it yet.
    fn resolve(&self, config: &Config, state: &State) -> Result<Remade> {
        let directory = state.directory().ok_or(Error::new("InvalidSession"))?;
        // A profile is read again for a session at rest: only the shells
        // the profile has got since run where its record says, and no
        // override of the session's start is read again.
        let shells = lh_host::config::shells(config, state.shells(), &[], directory)?;

        // A profile change is not a new session: its retries keep the
        // spread of its own id.
        let id = self
            .registry
            .as_ref()
            .map(|registry| registry.parent.as_str())
            .unwrap_or_default();
        let (frame, mut machine) = open::framed(config, id);

        // The tree and whatever binds the session from above stay: only
        // its own layer is the profile's.
        let mut grant = state
            .grant()
            .ok_or(Error::new("InvalidSession"))?
            .as_ref()
            .clone();
        grant.layers[0] = machine.grant.own().clone();
        machine.grant = grant;

        Ok(Remade {
            frame,
            config: machine,
            effort: config.effort(),
            shells,
            agent_descriptions: config.profile.agent_descriptions.clone(),
        })
    }

    /// Preserves a launch-time `--model` override across config refreshes.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model_override = model;
        self
    }

    fn stage(&mut self, config: Config) {
        let old = &self.settings;
        // Reuse live MCP servers and HTTP client whenever server definitions
        // and transport settings are unchanged.
        let same_servers = old.config.profile.mcp_servers == config.profile.mcp_servers
            && old.config.profile.ca_file == config.profile.ca_file
            && old.config.profile.proxy_env == config.profile.proxy_env;
        let servers = if same_servers {
            old.servers.clone()
        } else {
            Arc::new(Servers::configured(old.clock.clone(), &config))
        };
        self.remade = Some(Arc::new(Settings {
            config,
            directory: old.directory.clone(),
            key: old.key.clone(),
            clock: old.clock.clone(),
            servers,
            affinity: Mutex::new(None),
            // The provider may be another: its interval begins again.
            limits: limits::Runs::default(),
        }));
    }
    /// Gives asynchronous child calls the registry that owns this session.
    pub fn with_registry(mut self, parent: String, inbox: Sender<Post>) -> Self {
        self.registry = Some(Registry { parent, inbox });
        self
    }
}

/// Reclaims a worker only after its I/O and user code have finished.
fn available<K>(slot: &mut Option<Job<K>>) -> bool {
    if slot
        .as_ref()
        .is_some_and(|job| job.completed.load(Ordering::Acquire))
    {
        let job = slot.take().expect("completed worker");
        job.join();
    }
    slot.is_none()
}

impl Workers for Host {
    fn is_child_session(&self) -> bool {
        self.is_child()
    }

    fn resolve_agent_model(&self, name: &str) -> Result<String> {
        let models = Config::models(&self.settings.config.path)?;
        let short = name.strip_prefix("models/").unwrap_or(name);
        if models.iter().any(|model| model == short) {
            return Ok(short.to_owned());
        }
        Err(Error::new("UnknownModel")
            .with(Fact::Detail("models", models.join(", ")))
            .field("model"))
    }

    /// Starts exactly one exchange, or reports the exhausted request slot.
    fn request(&mut self, id: u64, request: Request, back: Handle) {
        if !available(&mut self.request) {
            back.send(request::failed(id, Error::new("WorkerLimit")));
            return;
        }
        self.endpoint.clone_from(&request.frame.endpoint);
        self.request = request::start(self.settings.clone(), id, request, back);
    }

    /// Cancels only the exchange with this identity.
    fn abort(&mut self, id: u64) {
        if let Some(job) = self.request.as_ref().filter(|job| job.key == id) {
            job.cancel.store(true, Ordering::Release);
        }
    }

    /// Starts one policy program in the ordered batch's effect slot.
    fn consult(&mut self, call: String, program: Argv, input: Value, back: Handle) {
        if !available(&mut self.effect) {
            back.send(Input::Ruled {
                call,
                ruling: Err(Error::new("WorkerLimit")),
            });
            return;
        }
        self.effect = consult::start(self.settings.clone(), call, program, input, back);
    }

    /// Snapshots outside files before a policy or target sees them.
    fn freeze(&mut self, call: String, sources: Vec<Outside>, grant: Arc<Grant>, back: Handle) {
        if !available(&mut self.effect) {
            back.send(Input::Frozen {
                call,
                frozen: Err("WorkerLimit".into()),
            });
            return;
        }
        self.effect = freeze::start(self.settings.clone(), call, sources, grant, back);
    }

    fn set_meter(&mut self, snapshot: meter::MeterSnapshot) {
        self.meter = Some(snapshot);
    }

    /// Starts shell/MCP in the ordered effect slot, or hands a child wait to the registry.
    fn run(&mut self, job: CallJob, back: Handle) {
        let CallJob {
            request,
            ordinal,
            loads,
            grant,
        } = job;
        let call = request.call().to_owned();
        if let ToolRequest::Agent(request) = request {
            if !available(&mut self.agent) {
                back.send(Input::Ran {
                    call,
                    ran: Err("WorkerLimit".into()),
                });
                return;
            }
            let Some(registry) = &self.registry else {
                back.send(Input::Ran {
                    call,
                    ran: Err("RegistryUnavailable".into()),
                });
                return;
            };
            self.agent = agent::start(
                self.settings.clone(),
                registry,
                request,
                ordinal,
                loads,
                grant,
                back,
            );
            return;
        }
        if !available(&mut self.effect) {
            back.send(Input::Ran {
                call,
                ran: Err("WorkerLimit".into()),
            });
            return;
        }
        match request {
            ToolRequest::Shell(mut shell) => {
                // The session a command runs for, where its shell's argv
                // asks for it: an agent's is its own, under its parent's.
                if let Some(registry) = &self.registry {
                    shell.shell = shell.shell.for_session(&registry.parent);
                }
                let meter = self
                    .settings
                    .config
                    .profile
                    .meter
                    .is_some()
                    .then(|| self.meter.clone())
                    .flatten();
                self.effect =
                    shell::start(self.settings.clone(), shell, ordinal, loads, meter, back);
            }
            ToolRequest::Mcp(call) => {
                let meter = self
                    .settings
                    .config
                    .profile
                    .meter
                    .is_some()
                    .then(|| self.meter.clone())
                    .flatten();
                self.effect = mcp::start(
                    self.settings.clone(),
                    call,
                    ordinal,
                    loads,
                    grant,
                    meter,
                    back,
                );
            }
            ToolRequest::Agent(_) => unreachable!("agent routed before the effect slot"),
        }
    }

    /// Cancels only the batch effect with this call identity.
    fn kill(&mut self, call: &str) {
        if let Some(job) = self.agent.as_ref().filter(|job| job.key == call) {
            job.cancel.store(true, Ordering::Release);
            if let Some(registry) = &self.registry {
                let _ = registry.inbox.send(Post::Kill {
                    parent: registry.parent.clone(),
                    call: call.into(),
                });
            }
        }
        if let Some(job) = self.effect.as_ref().filter(|job| job.key == call) {
            job.cancel.store(true, Ordering::Release);
        }
    }

    /// Only the registry knows how the agents stand. Without one there
    /// are none to rest for.
    fn rest(&mut self, key: u64, back: Handle) {
        let asked = self.registry.as_ref().is_some_and(|registry| {
            let parent = registry.parent.clone();

            registry.inbox.send(Post::Rest { parent, key }).is_ok()
        });

        if !asked {
            back.send(Input::Rested { key });
        }
    }

    /// Reads the configuration again, for `profile` and the model `model`
    /// names. What the person set for the whole tree stays. A name is the
    /// model the session runs on from now on, the empty name is the
    /// profile's own again, and none is the one in force.
    fn remake(&mut self, profile: &str, model: Option<&str>, state: &State) -> Result<Remade> {
        // An agent is carved out of the session that started it, which
        // alone says what profile it is of.
        if self.is_child() {
            let why = "only a session a person began changes its profile or its model";
            return Err(Error::new("NotARootSession").with(Fact::Reason(why.into())));
        }

        if let Some(model) = model {
            self.model_override = Some(model)
                .filter(|model| !model.is_empty())
                .map(str::to_owned);
        }
        let profile = Some(profile).filter(|profile| !profile.is_empty());
        let path = &self.settings.config.path;
        let model = self.model_override.as_deref();
        let mut config = Config::load(path, profile, model)?;
        config.auto = self.settings.config.auto;

        let remade = self.resolve(&config, state)?;
        self.stage(config);

        Ok(remade)
    }

    /// Checks whether any loaded configuration file changed on disk and, if
    /// this root session's effective configuration changed, stages the updated
    /// profile for adoption. Editing unrelated profiles, theme, or keys is a
    /// no-op that keeps live MCP servers and avoids duplicate frames.
    ///
    /// As with `remake` and session resume, shells the session already has
    /// keep their resolved launch target/cwd (`lh_host::config::shells`), while
    /// added or removed shells take effect immediately.
    fn refresh(&mut self, state: &State) -> Result<Option<Remade>> {
        if self.is_child() || !self.files.changed() {
            return Ok(None);
        }

        let old = &self.settings;
        let profile = state
            .settings()
            .map(|settings| settings.profile.as_str())
            .filter(|profile| !profile.is_empty());

        let model = self.model_override.as_deref();
        let mut config = Config::load(&old.config.path, profile, model)?;
        config.auto = old.config.auto;

        // Preserve `--effort`, `/effort <level>`, and `/effort off` overrides
        // across repeated edits as long as the updated profile still offers
        // that effort.
        let current_effort = state.settings().and_then(|settings| settings.effort);
        let effort_overridden =
            old.config.effort.is_some() || current_effort != old.config.profile.effort;
        let desired_effort = if effort_overridden {
            match current_effort {
                Some(effort) if config.set_effort(effort).is_ok() => Some(effort),
                None => None,
                Some(_) => config.profile.effort,
            }
        } else {
            config.profile.effort
        };

        let mut remade = self.resolve(&config, state)?;
        remade.effort = desired_effort;

        let same_frame = state.frame() == Some(&remade.frame);
        let same_grant = state.grant().map(Arc::as_ref) == Some(&remade.config.grant);
        let same_shells = state.shells() == remade.shells;
        let same_effort = current_effort == remade.effort;
        let same_agent_descriptions = state
            .settings()
            .map(|settings| &settings.agent_descriptions)
            == Some(&remade.agent_descriptions);
        let same_profile = old.config.name == config.name
            && old.config.profile == config.profile
            && old.config.prompts == config.prompts;

        if same_frame
            && same_grant
            && same_shells
            && same_effort
            && same_agent_descriptions
            && same_profile
        {
            self.files = config.loaded_files().clone();
            return Ok(None);
        }

        self.stage(config);
        Ok(Some(remade))
    }

    /// The shell `name` of the profile, resolved where the session already
    /// has it, with what the person named as its target where they named
    /// one: the words are the target, joined.
    fn launch(
        &mut self,
        name: &str,
        words: &[String],
        current_cwd: Option<&Path>,
        previous_cwd: Option<&Path>,
        state: &State,
    ) -> Result<Shell> {
        let settings = self
            .remade
            .as_ref()
            .or(self.pending.as_ref())
            .unwrap_or(&self.settings);
        let launch_dir = state.directory().ok_or(Error::new("InvalidSession"))?;
        let target = match words.is_empty() {
            true => None,
            false => Some(words.join(" ")),
        };

        lh_host::config::shell_for(
            &settings.config,
            name,
            target.as_deref(),
            current_cwd,
            previous_cwd,
            launch_dir,
        )
    }

    fn loaded(
        &mut self,
        prompt: &mut String,
        files: &mut Vec<lh_core::media::Media>,
        load: &[String],
        attached: &[Attached],
    ) -> Result<()> {
        load::along(&self.settings, prompt, files, load, attached)
    }

    fn upload(&mut self, name: &str, bytes: &[u8]) -> Result<Uploaded> {
        load::upload(&self.settings, name, bytes)
    }

    /// Moves a validated remake into `pending` for adoption, or discards an
    /// invalid one without touching any previously accepted remake.
    fn accept_remake(&mut self, accepted: bool) {
        if let Some(remade) = self.remade.take()
            && accepted
        {
            self.pending = Some(remade);
        }
    }

    /// Calls and requests that begin from now on are the new profile's.
    fn adopt(&mut self) {
        if let Some(settings) = self.pending.take() {
            self.files = settings.config.loaded_files().clone();
            self.settings = settings;
        }
    }

    fn reachable(&mut self) -> bool {
        let client = self.settings.client().ok();

        lh_host::network::reachable(client.and_then(|client| client.peer(&self.endpoint)))
    }
}

impl Drop for Host {
    /// Cancels before joining, so no worker outlives the session owner.
    fn drop(&mut self) {
        if let Some(job) = &self.agent {
            let key = job.key.clone();
            self.kill(&key);
        }
        for flag in self
            .request
            .as_ref()
            .map(|job| &job.cancel)
            .into_iter()
            .chain(self.effect.as_ref().map(|job| &job.cancel))
        {
            flag.store(true, Ordering::Release);
        }
        if let Some(job) = self.request.take() {
            job.join();
        }
        if let Some(job) = self.effect.take() {
            job.join();
        }
        if let Some(job) = self.agent.take() {
            job.join();
        }
    }
}
