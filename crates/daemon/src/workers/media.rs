//! Durable viewed files and request-local encoding. No bytes survive a request.
use super::Settings;
use lh_core::{
    conversation::{Message, Status, ToolResult},
    error::{Error, Fact, Result},
    media::{FILE_LIMIT, Media, Urls},
    time::Moment,
    tool::ShellCall,
    value::{Kind as ValueKind, Ref, VALUE_LIMIT},
};
use lh_host::{executor::Run, file, media, objects::Objects};
use std::collections::HashSet;

/// Publishes a whole, permitted file into `objects/` before returning the
/// message that names it. Preserves `result.value` when `<= VALUE_LIMIT`.
pub(super) fn attach(
    settings: &Settings,
    objects: &Objects,
    call: &ShellCall,
    mut run: Run,
    bytes: &[u8],
    started: Moment,
    number: usize,
) -> Result<(ToolResult, String, Option<Media>)> {
    if run.error == Some("OutputLimit") {
        run.error = Some("FileLimit");
    }
    let success = run.status == Status::Exited && run.exit.is_some_and(|exit| exit.success());
    let detected = if success {
        if bytes.is_empty() {
            Err("stdout was empty".into())
        } else {
            media::detect(bytes, &settings.config.profile.media, "stdout")
        }
    } else {
        Err(match run.status {
            Status::Exited => "the command failed",
            Status::Timeout => "the command timed out",
            _ => "the command stopped",
        }
        .into())
    };
    let (media, value, refusal, note) = match detected {
        Ok(media) => {
            let stored = objects.put(bytes, FILE_LIMIT as u64, ValueKind::Bytes)?;
            let value = (stored.bytes <= VALUE_LIMIT).then(|| Ref {
                media: Some(media.kind().mime().into()),
                ..stored
            });
            let note = format!("attached: {}", media.label());
            (Some(media), value, None, note)
        }
        Err(why) => {
            let preview = if bytes.is_empty() {
                String::new()
            } else {
                format!(
                    "; it starts \"{}\"",
                    bytes[..bytes.len().min(4096)].escape_ascii()
                )
            };
            let note = format!("no file attached: {why}{preview}");
            (None, None, success.then_some(why), note)
        }
    };
    run.head.clear();
    run.tail.clear();
    run.total = 0;
    run.lines = 0;
    run.elapsed_ms = settings.clock.since_moment(started);
    let started_ms = settings.clock.wall().before(run.elapsed_ms);
    let (mut result, text) = run.report((None, call.timeout), number, Some(&note));
    result.started_ms = Some(started_ms);
    if let Some(value) = value {
        result.output_bytes = value.bytes as usize;
        result.value = Some(value);
    }
    if refusal.is_some() {
        result.error = refusal;
    }
    Ok((result, text, media))
}

/// Checks all metadata before allocating encoded files, then reads each once.
pub(super) fn urls(settings: &Settings, messages: &[Message]) -> Result<Urls> {
    let mut urls = Urls::default();
    if !messages.iter().any(|message| !message.files().is_empty()) {
        return Ok(urls);
    }
    let mut seen = HashSet::new();
    let mut opened = Vec::new();
    let mut encoded_size = 0u64;
    let objects = Objects::open(&settings.directory)?;
    for media in messages.iter().flat_map(|message| message.files()) {
        let id = media.id();
        let path = objects.path(id);
        if !settings.config.profile.media.contains(&media.kind()) {
            return Err(Error::new("UnsupportedMedia")
                .with(Fact::Path(path.display().to_string()))
                .with(Fact::Detail(
                    "hint",
                    "edit context to drop `-- files:` or switch to a profile that takes this media"
                        .into(),
                )));
        }
        let file = objects.open_id(id)?.ok_or_else(|| {
            Error::new("MissingMedia").with(Fact::Path(path.display().to_string()))
        })?;
        let size = file.metadata()?.len();
        if size > FILE_LIMIT as u64 {
            return Err(Error::new("FileLimit").with(Fact::Path(path.display().to_string())));
        }
        // Each place that sends the file adds its bytes to the body; the
        // file is read once.
        encoded_size =
            encoded_size.saturating_add(size.max(media.bytes() as u64).div_ceil(3) * 4 + 64);
        if encoded_size > lh_wire::BODY_LIMIT as u64 {
            return Err(Error::new("RequestLimit"));
        }
        if seen.insert(media.id()) {
            opened.push((media, file, path));
        }
    }
    for (media, file, path) in opened {
        let bytes = file::read_all(file, FILE_LIMIT)?;
        let read = lh_core::value::Id::of(&file::sha256(&bytes));
        if bytes.len() != media.bytes() || read != *media.id() {
            return Err(Error::new("MediaChanged").with(Fact::Path(path.display().to_string())));
        }
        urls.insert(
            media.id().clone(),
            format!(
                "data:{};base64,{}",
                media.kind().mime(),
                lh_core::base64::standard(&bytes)
            ),
        );
    }
    Ok(urls)
}

/// Concise count and size of attached media currently in context.
pub(super) fn summary<'a>(messages: impl Iterator<Item = &'a Message>) -> Option<String> {
    let mut files = std::collections::HashMap::new();
    for media in messages.flat_map(|message| message.files()) {
        files.entry(media.id()).or_insert(media.bytes());
    }
    (!files.is_empty()).then(|| {
        format!(
            "the conversation holds {} file(s), {} bytes",
            files.len(),
            files.values().sum::<usize>()
        )
    })
}

pub(super) fn annotate(error: Error, summary: Option<&str>) -> Error {
    let eligible = matches!(
        error.name(),
        "MissingMedia"
            | "MediaChanged"
            | "UnsupportedMedia"
            | "FileLimit"
            | "JsonLimit"
            | "RequestLimit"
            | "ContextTooLarge"
    ) || (error.name() == "HttpStatus"
        && error
            .facts()
            .iter()
            .any(|fact| matches!(fact, Fact::Status(400 | 413 | 422))));
    match summary.filter(|_| eligible) {
        Some(summary) => error.with(Fact::Detail("files", summary.into())),
        None => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::ToolMessage;
    use lh_host::{clock::Clock, config::Config, mcp::Servers};
    use serde_json::json;
    use std::fs;

    fn settings(path: &std::path::Path) -> Settings {
        let config_path = path.join("config");
        let mut profile = lh_testkit::profile("fixture", "https://fixture.invalid/model");
        profile["model"]["media"] = json!(["application/pdf"]);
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

    fn message(media: Media) -> Message {
        let mut message = ToolMessage::new(
            "file".into(),
            ToolResult::new(Status::Exited),
            String::new(),
        );
        message.files.push(media);
        message.into()
    }

    fn refused(settings: &Settings, messages: &[Message], expected: &str) {
        let error = urls(settings, messages).err().expect("refused");
        assert_eq!(error.name(), expected, "{}", error.report(false));
    }

    #[test]
    fn view_limit_never_attaches_partial_bytes_and_bounds_the_preview() {
        let tmp = lh_testkit::tempdir();
        let settings = settings(tmp.path());
        let call = ShellCall {
            name: "shell".into(),
            tool_call_id: "file".into(),
            command: Some("fixture".into()),
            shell: lh_core::argv::Argv::read("sh\n-c").unwrap(),
            cwd: None,
            input: lh_core::argv::InputMode::Arg,
            env: std::collections::BTreeMap::new(),
            timeout: 1,
            max_timeout: 86_400,
            view: true,
            load: Vec::new(),
            store: None,
            output_bytes: 32768,
        };
        let bytes = vec![b'x'; 5000];
        // Exercise the same result boundary without allocating 384 MiB.
        let run = Run::of((Status::Exited, None, None), &bytes, (4999, 0));
        let objects = Objects::open(tmp.path()).unwrap();
        let (result, text, media) = attach(
            &settings,
            &objects,
            &call,
            run,
            &bytes[..4999],
            settings.clock.moment(),
            0,
        )
        .unwrap();
        assert_eq!(result.error.as_deref(), Some("FileLimit"));
        assert!(
            text.starts_with("stopped: the file passed 384 MiB"),
            "{text}"
        );
        assert!(text.contains("no file attached: the command stopped"));
        assert!(text.len() < 4300);
        assert!(media.is_none() && result.value.is_none());
    }

    #[test]
    fn each_build_verifies_bytes_and_does_not_cache_across_requests() {
        let tmp = lh_testkit::tempdir();
        let mut settings = settings(tmp.path());
        let objects = Objects::open(tmp.path()).unwrap();
        let bytes = b"%PDF-1.7\nbody\n%%EOF";
        let media = media::detect(bytes, &[lh_core::media::Kind::Pdf], "stdout").unwrap();
        objects
            .put(bytes, FILE_LIMIT as u64, ValueKind::Bytes)
            .unwrap();
        let id = media.id().clone();
        let messages = [message(media.clone())];
        let expected = format!(
            "data:application/pdf;base64,{}",
            lh_core::base64::standard(bytes)
        );
        assert_eq!(
            urls(&settings, &messages).unwrap().url(media.id()),
            expected
        );
        // Same length, different hash: no metadata-only or request-global cache.
        fs::write(objects.path(&id), b"%PDF-1.7\nBODY\n%%EOF").unwrap();
        refused(&settings, &messages, "MediaChanged");
        fs::remove_file(objects.path(&id)).unwrap();
        refused(&settings, &messages, "MissingMedia");
        settings.config.profile.media.clear();
        refused(&settings, &messages, "UnsupportedMedia");
    }

    #[test]
    fn preflight_bounds_individual_and_combined_files_before_reading() {
        let tmp = lh_testkit::tempdir();
        let settings = settings(tmp.path());
        let media = media::detect(
            b"%PDF-1.7\nbody\n%%EOF",
            &[lh_core::media::Kind::Pdf],
            "stdout",
        )
        .unwrap();
        let objects = Objects::open(tmp.path()).unwrap();
        let path = objects.path(media.id());
        fs::File::create(&path)
            .unwrap()
            .set_len(FILE_LIMIT as u64 + 1)
            .unwrap();
        refused(&settings, &[message(media.clone())], "FileLimit");
        fs::File::create(&path)
            .unwrap()
            .set_len(300 * 1024 * 1024)
            .unwrap();
        let first = message(media.clone());
        let other = lh_core::value::Id::try_from("a".repeat(64)).unwrap();
        let media = Media::new(media.kind(), media.bytes(), None, other).unwrap();
        fs::File::create(objects.path(media.id()))
            .unwrap()
            .set_len(300 * 1024 * 1024)
            .unwrap();
        refused(&settings, &[first, message(media)], "RequestLimit");
    }

    #[test]
    fn a_file_sent_in_two_places_is_read_once_and_given_to_each() {
        let tmp = lh_testkit::tempdir();
        let settings = settings(tmp.path());
        let objects = Objects::open(tmp.path()).unwrap();
        let bytes = b"%PDF-1.7\nbody\n%%EOF";
        let media = media::detect(bytes, &[lh_core::media::Kind::Pdf], "stdout").unwrap();
        objects
            .put(bytes, FILE_LIMIT as u64, ValueKind::Bytes)
            .unwrap();

        let urls = urls(&settings, &[message(media.clone()), message(media.clone())]).unwrap();
        assert_eq!(urls.url(media.id()), urls.url(media.id()));
        assert!(
            urls.url(media.id())
                .starts_with("data:application/pdf;base64,")
        );
    }

    #[test]
    fn provider_overflow_reports_count_and_size_without_an_unimplemented_hint() {
        let media = media::detect(
            b"%PDF-1.7\nbody\n%%EOF",
            &[lh_core::media::Kind::Pdf],
            "stdout",
        )
        .unwrap();
        let messages = [message(media)];
        let summary = summary(messages.iter()).unwrap();
        for status in [400, 413, 422] {
            let report = annotate(
                Error::new("HttpStatus").with(Fact::Status(status)),
                Some(&summary),
            )
            .report(false);
            assert!(
                report.contains("the conversation holds 1 file(s), 19 bytes"),
                "{report}"
            );
            assert!(!report.contains("Esc"));
        }
        assert!(
            annotate(
                Error::new("ContextTooLarge").with(Fact::Status(400)),
                Some(&summary)
            )
            .report(false)
            .contains(&summary)
        );
        assert_eq!(
            annotate(Error::new("Unrelated"), Some(&summary)).report(false),
            "Unrelated"
        );
    }

    #[test]
    fn urls_with_no_files_does_not_create_objects_directory() {
        let tmp = lh_testkit::tempdir();
        let settings = settings(tmp.path());
        let plain = Message::user("hello".into());
        let urls = urls(&settings, &[plain]).unwrap();
        assert!(!tmp.path().join("objects").exists());
        drop(urls);
    }

    #[test]
    fn view_over_value_limit_attaches_media_with_no_result_value() {
        let tmp = lh_testkit::tempdir();
        let mut settings = settings(tmp.path());
        settings.config.profile.media = vec![lh_core::media::Kind::Pdf];
        let objects = Objects::open(tmp.path()).unwrap();
        let call = ShellCall {
            name: "shell".into(),
            tool_call_id: "big".into(),
            command: Some("fixture".into()),
            shell: lh_core::argv::Argv::read("sh\n-c").unwrap(),
            cwd: None,
            input: lh_core::argv::InputMode::Arg,
            env: std::collections::BTreeMap::new(),
            timeout: 1,
            max_timeout: 86_400,
            view: true,
            load: Vec::new(),
            store: None,
            output_bytes: 32768,
        };
        // Valid PDF just over VALUE_LIMIT (16 MiB + 1 byte).
        let mut bytes = Vec::with_capacity(VALUE_LIMIT as usize + 16);
        bytes.extend_from_slice(b"%PDF-1.7\n");
        bytes.resize(VALUE_LIMIT as usize + 1, b'x');
        bytes.extend_from_slice(b"\n%%EOF");
        let ok = <std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(0);
        let run = Run::of((Status::Exited, None, Some(ok)), &[], (FILE_LIMIT, 0));
        let (result, _text, media) = attach(
            &settings,
            &objects,
            &call,
            run,
            &bytes,
            settings.clock.moment(),
            0,
        )
        .unwrap();
        let media = media.expect("oversized PDF within FILE_LIMIT still attaches");
        assert!(
            result.value.is_none(),
            "must not set result.value > VALUE_LIMIT"
        );
        assert_eq!(media.bytes(), bytes.len());
        assert_eq!(
            fs::metadata(objects.path(media.id())).unwrap().len(),
            bytes.len() as u64
        );
    }
}
