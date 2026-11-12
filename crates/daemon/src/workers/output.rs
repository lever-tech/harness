//! Resolved input files and the executor's common non-streaming result envelope.
use super::Settings;
use lh_core::{
    conversation::{self, Message, Status},
    error::{Error, Fact, Result},
    time::Moment,
};
use lh_host::{
    executor,
    file::{self, Directory, Open},
};
use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

/// Saves an asynchronous tool's answer with the shell's limits, store and truncation path.
pub(super) fn text(
    settings: &Settings,
    number: usize,
    id: String,
    store: Option<&str>,
    started: Moment,
    given: std::result::Result<String, String>,
) -> Result<Message> {
    let capture = Capture::new(
        settings,
        number,
        id,
        store,
        settings.config.file.command_timeout_s.0,
        started,
    )?;
    let (code, text) = match given {
        Ok(text) => (0, text),
        Err(error) => (1, error),
    };
    let end = (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
    capture.finish(end, text.as_bytes(), None)
}

/// A non-streaming effect's output, opened before the effect and synced before publication.
pub(super) struct Capture<'a> {
    settings: &'a Settings,
    dir: Directory,
    file: std::fs::File,
    number: usize,
    id: String,
    store: Option<String>,
    timeout: u32,
    started: Moment,
}

impl<'a> Capture<'a> {
    /// Reserves this call's one artifact before issuing its effect.
    pub(super) fn new(
        settings: &'a Settings,
        number: usize,
        id: String,
        store: Option<&str>,
        timeout: u32,
        started: Moment,
    ) -> Result<Self> {
        let dir = Directory::open(&settings.directory)?;
        let file = dir.file(&conversation::artifact(number), Open::New)?;
        Ok(Self {
            settings,
            dir,
            file,
            number,
            id,
            store: store.map(str::to_owned),
            timeout,
            started,
        })
    }

    /// Uses exactly the executor's capture limit, envelope, truncation and store rendering.
    pub(super) fn finish(
        mut self,
        end: (Status, Option<&'static str>, Option<ExitStatus>),
        bytes: &[u8],
        note: Option<&str>,
    ) -> Result<Message> {
        let keep = self.settings.config.profile.command_output_bytes.0 as usize;
        let mut run = executor::capture(&mut self.file, end, bytes, keep)?;
        run.elapsed_ms = self.settings.clock.since_moment(self.started);
        file::sync(&self.file)?;
        self.dir.sync()?;
        let (result, text) = run.report((self.store.as_deref(), self.timeout), self.number, note);
        Ok(Message::tool(self.id, result, text))
    }
}

/// Opens only a fold-resolved output/attachment or a readable mounted file.
pub(super) fn input(
    settings: &Settings,
    dir: &Directory,
    name: Option<&str>,
    artifact: Option<&str>,
) -> Result<Option<std::fs::File>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let unreadable =
        |error: Error| error.with(Fact::Reason(format!("load {name:?} cannot be read")));
    if let Some((mount, path)) = conversation::mounted(name) {
        let root = settings
            .config
            .file
            .mounts
            .get(mount)
            .filter(|mount| mount.model == lh_config::layer::ModelAccess::Read)
            .ok_or_else(|| {
                Error::new("UnknownMount")
                    .with(Fact::Reason(format!("no mount is named {mount:?}")))
            })?;
        return file::regular(&root.dir.join(path))
            .map(Some)
            .map_err(unreadable);
    }
    let artifact = artifact.ok_or_else(|| {
        Error::new("UnknownLoad").with(Fact::Reason(format!("nothing to load is named {name:?}")))
    })?;
    dir.file(artifact, Open::Read).map(Some).map_err(unreadable)
}
