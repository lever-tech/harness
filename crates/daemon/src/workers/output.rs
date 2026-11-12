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
    let dir = Directory::open(&settings.directory)?;
    let artifact = conversation::artifact(number);
    let mut output = dir.file(&artifact, Open::New)?;
    let (code, text) = match given {
        Ok(text) => (0, text),
        Err(error) => (1, error),
    };
    let end = (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
    let keep = settings.config.profile.command_output_bytes.0 as usize;
    let mut run = executor::capture(&mut output, end, text.as_bytes(), keep)?;
    run.elapsed_ms = settings.clock.since_moment(started);
    file::sync(&output)?;
    dir.sync()?;
    let (result, text) = run.report(
        (store, settings.config.file.command_timeout_s.0),
        number,
        None,
    );
    Ok(Message::tool(id, result, text))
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
