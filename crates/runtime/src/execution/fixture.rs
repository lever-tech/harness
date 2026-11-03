//! Direct, deterministic native acceptance inputs; never a production API.
use super::*;
pub(crate) struct Fixture<'a> {
    pub(crate) mailbox: Option<&'a mut crate::Mailbox>,
    pub(crate) input: Option<lh_engine::input::Id>,
    /// Set when this turn faulted the session's log: a write or sync failed,
    /// so no follow-up may start before the session is reopened.
    pub(crate) faulted: bool,
    /// Parent dispatch identity, independent of this child's tracing setting.
    pub(crate) origin: Option<Origin>,
    pub(crate) registry: Option<Arc<Registry>>,
    pub(crate) parent: Option<Parent>,
    pub(crate) emit: &'a mut dyn FnMut(Event) -> Result<()>,
    /// The turn's live lines, which a reader that joined mid-turn follows.
    /// Every reported event that the log does not hold is added here.
    pub(crate) live: Option<Live>,
    pub(crate) run: u64,
    /// The MCP servers this lh process started; they outlive the turn.
    pub(crate) servers: &'a Servers,
    /// The sessions root, if known: a child's id names its parent only
    /// under it.
    pub(crate) sessions: Option<&'a Path>,
    #[cfg(test)]
    pub(crate) commands: Option<&'a FixtureCommands>,
    /// The log length the user last saw, so a turn never answers what they
    /// did not see: a log of another length, or one gone, fails with
    /// `SessionChanged` before anything is written. Direct offline or
    /// library callers may omit it.
    pub(crate) seen: Option<u64>,
    /// Where the log ends after the turn's Done, when the log took it and
    /// made it durable.
    pub(crate) done_at: Option<u64>,
    /// Where the log ends after each record the turn reports, for whoever
    /// publishes those records.
    pub(crate) end: Option<&'a std::sync::atomic::AtomicU64>,
}

impl<'b> Fixture<'b> {
    /// A fixture that reports to `emit` and holds nothing else; a test
    /// names only the fields it sets.
    pub(crate) fn new(emit: &'b mut dyn FnMut(Event) -> Result<()>, servers: &'b Servers) -> Self {
        Self {
            mailbox: None,
            input: None,
            faulted: false,
            origin: None,
            registry: None,
            parent: None,
            emit,
            live: None,
            run: 0,
            servers,
            sessions: None,
            commands: None,
            seen: None,
            done_at: None,
            end: None,
        }
    }
    fn start(&self) -> RunStart {
        RunStart {
            input: self.input.clone(),
            origin: self.origin.clone(),
            registry: self.registry.clone(),
            parent: self.parent.clone(),
            live: self.live.clone(),
            run: self.run,
            seen: self.seen,
        }
    }
    fn channels(&mut self) -> Channels<'_, 'b> {
        Channels {
            mailbox: self.mailbox.as_deref_mut(),
            emit: &mut *self.emit,
            servers: self.servers,
            sessions: self.sessions,
            end: self.end,
            commands: self.commands,
        }
    }
    pub(crate) fn report(&mut self, event: Event) -> Result<()> {
        channels::report(self.live.as_ref(), self.emit, event)
    }
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_fixture(
    cfg: &Config,
    task: &Task,
    path: &Path,
    host: &mut NativeHost,
    name: Option<&str>,
    fixture: &mut Fixture<'_>,
    flag: &Flag,
    clock: &Clock,
) -> Result<Outcome> {
    let start = fixture.start();
    let ended = run(
        cfg,
        task,
        path,
        host,
        name,
        &mut fixture.channels(),
        start,
        flag,
        clock,
    );
    fixture.faulted = ended.faulted;
    fixture.done_at = ended.done_at;
    ended.result
}
impl<'a, 'b: 'scope, 'scope> Turn<'a, 'b, 'scope> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn fixture(
        cfg: &'a Config,
        task: &Task,
        path: &Path,
        host: &'a mut NativeHost,
        fixture: &'a mut Fixture<'b>,
        flag: &'scope Flag,
        clock: &Clock,
        effects: &'a effects::Effects<'scope>,
    ) -> Result<Self> {
        let start = fixture.start();
        Self::open(
            cfg,
            task,
            path,
            host,
            fixture.channels(),
            &start,
            flag,
            clock,
            effects,
        )
    }
}
