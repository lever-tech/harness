//! Resolved input files and the executor's common non-streaming result envelope.
use super::Settings;
use lh_core::{
    conversation::{Message, Status},
    error::{Error, Result},
    time::Moment,
    value::{Kind, Load, Ref, VALUE_LIMIT},
};
use lh_host::{
    executor,
    objects::{Objects, Writer},
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::ExitStatus,
};

/// Bytes of a non-shell tool's answer (MCP) the model reads at most before
/// middle-cutting: what a shell that names no `output_bytes` reads.
pub(super) const OUTPUT_BYTES: usize = lh_core::argv::SHELL_OUTPUT_BYTES as usize;

/// Formats an `agent` call's result as a plain tool result: the registry has
/// already done the work, and no child answer is stored here.
pub(super) fn agent(
    settings: &Settings,
    id: String,
    started: Moment,
    given: std::result::Result<String, String>,
) -> Message {
    let (code, text) = match given {
        Ok(text) => (0, text),
        Err(error) => (1, error),
    };
    let elapsed = settings.clock.since_moment(started);
    let result = lh_core::conversation::ToolResult {
        output_bytes: 0,
        exit_code: Some(code),
        elapsed_ms: Some(elapsed),
        started_ms: Some(settings.clock.wall_ms().saturating_sub(elapsed)),
        ..lh_core::conversation::ToolResult::new(Status::Exited)
    };
    Message::tool(id, result, text)
}

/// Stores `bytes` in the session's `objects/`, opened on first use.
pub(super) fn put(
    objects: &mut Option<Objects>,
    directory: &Path,
    bytes: &[u8],
    limit: u64,
) -> Result<Ref> {
    let store = match objects {
        Some(store) => store,
        None => objects.insert(Objects::open(directory)?),
    };
    store.put(bytes, limit, Kind::Bytes)
}

fn run(text: &str, keep: usize) -> executor::Run {
    executor::Run::of(
        (Status::Exited, None, None),
        text.as_bytes(),
        (text.len(), keep),
    )
}

/// Renders a bounded middle-cut view of `text` referencing `reference`.
pub(super) fn view(text: &str, keep: usize, reference: &str) -> String {
    run(text, keep).view(reference)
}

/// A non-streaming effect's output, opened before the effect and synced before publication.
pub(super) struct Capture<'a> {
    settings: &'a Settings,
    writer: Writer<'a>,
    number: usize,
    id: String,
    store: Option<String>,
    timeout: u32,
    started: Moment,
}

impl<'a> Capture<'a> {
    /// Reserves this call's one object before issuing its effect.
    pub(super) fn new(
        settings: &'a Settings,
        objects: &'a Objects,
        number: usize,
        id: String,
        store: Option<&str>,
        timeout: u32,
        started: Moment,
    ) -> Result<Self> {
        let writer = objects.writer(VALUE_LIMIT)?;
        Ok(Self {
            settings,
            writer,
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
        let keep = OUTPUT_BYTES;
        let run = executor::capture(&mut self.writer, end, bytes, keep)?;
        let (result, text) = report(
            self.settings,
            run,
            self.writer,
            (self.started, self.number),
            (self.store.as_deref(), self.timeout),
            note,
        )?;
        Ok(Message::tool(self.id, result, text))
    }
}

/// Opens only the immutable values the machine gave this job.
pub(super) fn input(
    settings: &Settings,
    loads: &[Load],
    slot: &str,
) -> Result<Option<File>> {
    let Some(load) = loads.iter().find(|load| load.slot == slot) else {
        return Ok(None);
    };
    if load.value.bytes > VALUE_LIMIT {
        return Err(Error::new("ValueLimit"));
    }
    let objects = Objects::open(&settings.directory)?;
    objects.verify(&load.value)?;
    objects.read(&load.value).map(Some)
}

/// Opens what a shell call reads on stdin: none, one object as it is, or
/// several concatenated in order behind a label each in one unlinked spool.
pub(super) fn shell_input(settings: &Settings, loads: &[Load]) -> Result<Option<File>> {
    if loads.is_empty() {
        return Ok(None);
    }
    for load in loads {
        if load.value.bytes > VALUE_LIMIT {
            return Err(Error::new("ValueLimit"));
        }
    }

    let objects = Objects::open(&settings.directory)?;
    for load in loads {
        objects.verify(&load.value)?;
    }
    if let [load] = loads {
        return objects.read(&load.value).map(Some);
    }

    let dir = std::env::temp_dir();
    let name = format!("lh-load-{}", lh_host::file::random()?);
    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600);
    let mut file = options.open(&path).map_err(Error::from)?;
    std::fs::remove_file(&path).map_err(Error::from)?;

    let mut chunk = [0_u8; 64 * 1024];
    for load in loads {
        let header = format!(
            "===== load {:?} ({} bytes) =====\n",
            load.name, load.value.bytes
        );
        file.write_all(header.as_bytes())?;

        let mut source = objects.read(&load.value)?;
        let mut last = None;
        loop {
            let read = source.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            file.write_all(&chunk[..read])?;
            last = Some(chunk[read - 1]);
        }
        if last != Some(b'\n') {
            file.write_all(b"\n")?;
        }
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(Some(file))
}

/// Publishes the object before returning any result that names it.
pub(super) fn report(
    settings: &Settings,
    mut run: executor::Run,
    writer: Writer<'_>,
    (started, number): (Moment, usize),
    store: (Option<&str>, u32),
    note: Option<&str>,
) -> Result<(lh_core::conversation::ToolResult, String)> {
    run.elapsed_ms = settings.clock.since_moment(started);
    let partial = matches!(
        run.status,
        Status::Limit | Status::Timeout | Status::Cancelled | Status::Signaled | Status::Failed
    ) || run.escaped;
    let started_ms = settings.clock.wall_ms().saturating_sub(run.elapsed_ms);
    let value = writer.finish(Kind::Bytes, None, partial)?;
    let (mut result, text) = run.report(store, number, note);
    result.value = Some(value);
    result.started_ms = Some(started_ms);

    Ok((result, text))
}


#[cfg(test)]
mod tests {
    use super::*;
    use lh_host::{clock::Clock, config::Config, mcp::Servers};
    use std::os::unix::fs::MetadataExt;

    fn settings(path: &Path) -> Settings {
        let config_path = path.join("config");
        let profile = lh_testkit::profile("fixture", "https://fixture.invalid/model");
        lh_testkit::write(&config_path, lh_testkit::single(profile));
        let config = Config::load(&config_path, None, None).unwrap();
        let clock = Clock::test(None);
        Settings {
            servers: std::sync::Arc::new(Servers::configured(clock.clone(), &config)),
            config,
            clock,
            directory: path.into(),
            key: String::new(),
            affinity: std::sync::Mutex::new(None),
            limits: crate::workers::limits::Runs::default(),
        }
    }

    fn load(slot: &str, name: &str, value: Ref) -> Load {
        Load {
            slot: slot.into(),
            name: name.into(),
            value,
        }
    }

    #[test]
    fn one_load_is_the_stored_object_as_it_is() {
        let root = lh_testkit::tempdir();
        let settings = settings(root.path());
        let objects = Objects::open(&settings.directory).unwrap();
        let value = objects.put(b"one value", VALUE_LIMIT, Kind::Bytes).unwrap();

        let mut file = shell_input(&settings, &[load("stdin", "notes", value.clone())])
            .unwrap()
            .expect("one load");
        let expected = std::fs::metadata(objects.path(&value.id)).unwrap();
        assert_eq!(file.metadata().unwrap().ino(), expected.ino());
        let mut got = String::new();
        file.read_to_string(&mut got).unwrap();
        assert_eq!(got, "one value");
    }

    #[test]
    fn several_loads_are_one_private_unlinked_spool_in_order() {
        let root = lh_testkit::tempdir();
        let settings = settings(root.path());
        let objects = Objects::open(&settings.directory).unwrap();
        let one = objects.put(b"one", VALUE_LIMIT, Kind::Bytes).unwrap();
        let two = objects.put(b"two\n", VALUE_LIMIT, Kind::Bytes).unwrap();
        let three = objects.put(b"three", VALUE_LIMIT, Kind::Bytes).unwrap();
        let loads = [
            load("stdin", "one", one),
            load("stdin/2", "two", two),
            load("stdin/3", "three", three),
        ];

        let mut file = shell_input(&settings, &loads).unwrap().expect("a spool");
        let meta = file.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 0, "the spool is already unlinked");
        let mut got = String::new();
        file.read_to_string(&mut got).unwrap();
        assert_eq!(
            got,
            "===== load \"one\" (3 bytes) =====\none\n\
             ===== load \"two\" (4 bytes) =====\ntwo\n\
             ===== load \"three\" (5 bytes) =====\nthree\n"
        );
        assert!(!got.contains(&std::env::temp_dir().to_string_lossy().to_string()));
        assert!(!got.contains("objects"));
    }

    #[test]
    fn empty_loads_are_none_and_bad_loads_are_refused_before_spooling() {
        let root = lh_testkit::tempdir();
        let settings = settings(root.path());
        let objects = Objects::open(&settings.directory).unwrap();
        let value = objects.put(b"x", VALUE_LIMIT, Kind::Bytes).unwrap();

        assert!(shell_input(&settings, &[]).unwrap().is_none());

        let mut oversized = value.clone();
        oversized.bytes = VALUE_LIMIT + 1;
        let error = shell_input(&settings, &[load("stdin", "big", oversized)])
            .err()
            .expect("over the value limit");
        assert_eq!(error.name(), "ValueLimit");

        std::fs::remove_file(objects.path(&value.id)).unwrap();
        let error = shell_input(
            &settings,
            &[
                load("stdin", "gone", value.clone()),
                load("stdin/2", "also", value),
            ],
        )
        .err()
        .expect("a missing object");
        assert_eq!(error.name(), "ValueLost");
    }
}
