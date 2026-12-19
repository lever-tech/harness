//! Files whose text or media ends a prompt: what a model loads for a child,
//! and what a person sends along.
use super::{Settings, output::put};
use lh_core::{
    conversation::{PROMPT_LIMIT, mounted},
    error::{Error, Fact, Result},
    media::{FILE_LIMIT, FILES_LIMIT, Kind, Media},
    text,
};
use lh_host::{file, media, objects::Objects};
use lh_session::protocol::{Attached, LOAD_LIMIT, UPLOAD_LIMIT, Uploaded, UploadedKind};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek},
    path::Path,
};

/// Ends `prompt` with what `input` holds, an empty line before it. The
/// file's size is asked before it is read, and no more is read than fits.
pub(super) fn append(
    prompt: &mut String,
    input: File,
    name: &str,
) -> std::result::Result<(), String> {
    let over = || over_prompt(name);

    let sep = if prompt.is_empty() { 0 } else { 2 };
    let left = PROMPT_LIMIT
        .checked_sub(prompt.len())
        .and_then(|n| n.checked_sub(sep))
        .ok_or_else(over)?;

    if input.metadata().map_err(|error| error.to_string())?.len() > left as u64 {
        return Err(over());
    }

    let mut text = String::new();
    input
        .take(left as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("load {name:?} is not text"))?;

    if text.len() > left {
        return Err(over());
    }

    if sep > 0 {
        prompt.push_str("\n\n");
    }
    prompt.push_str(&text);

    if !text::valid(prompt, PROMPT_LIMIT) {
        return Err(over());
    }
    Ok(())
}

/// Ends `prompt` with the files a person sends along, in their order: text
/// is appended, media is stored in `objects/` and attached to `files` when
/// `profile.media` takes it. `prompt` and `files` change all or not at all,
/// though objects of earlier files may remain: they are content-addressed.
/// Any mount of the profile gives them, including `private_mounts`, and so
/// does `objects/` for the uploads `attached` names, which are re-derived
/// from their bytes: nothing a client said of them is trusted.
pub(super) fn along(
    settings: &Settings,
    prompt: &mut String,
    files: &mut Vec<Media>,
    load: &[String],
    attached: &[Attached],
) -> Result<()> {
    if load.len() > LOAD_LIMIT {
        return Err(invalid(format!(
            "at most {LOAD_LIMIT} files can be loaded with a prompt"
        )));
    }

    let allowed = &settings.config.profile.media;
    let mut whole = prompt.clone();
    let mut kept = Vec::new();
    let mut used: BTreeSet<String> = files
        .iter()
        .filter_map(|file| file.name().map(str::to_owned))
        .collect();
    let mut objects = None;

    for upload in attached {
        let (mut input, head) = uploaded(settings, &mut objects, upload)?;

        if media::magic(&head).is_none() {
            input.rewind().map_err(cannot_read(&upload.name))?;
            append(&mut whole, input, &upload.name).map_err(invalid)?;
            continue;
        }

        if files.len() + kept.len() >= FILES_LIMIT {
            return Err(invalid(format!(
                "at most {FILES_LIMIT} files can be attached to a prompt"
            )));
        }

        let bytes = whole_bytes(input, head, &upload.name)?;
        let media = takes(&bytes, allowed, &upload.name).map_err(invalid)?;
        let clean =
            lh_core::media::sanitize_name(&upload.name, "file", Some(media.kind().extension()));
        let unique = lh_core::media::unique_name(&clean, |n| used.contains(n));
        used.insert(unique.clone());
        kept.push(media.named(unique).map_err(|why| invalid(why.into()))?);
    }

    for name in load {
        let unknown = |reason: String| Error::new("UnknownMount").with(Fact::Reason(reason));

        let (mount, path) =
            mounted(name).ok_or_else(|| unknown(format!("{name:?} is not MOUNT/PATH")))?;

        let root = (settings.config.profile.mounts.get(mount))
            .ok_or_else(|| unknown(format!("no mount is named {mount:?}")))?;

        let reason = || Fact::Reason(format!("cannot read {name:?}"));
        let unreadable = |error: std::io::Error| Error::from(error).with(reason());

        let mut input =
            file::within(&root.dir, path.as_ref()).map_err(|error| error.with(reason()))?;

        let mut bytes = Vec::new();
        (&mut input)
            .take(12)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;

        match media::magic(&bytes) {
            None => {
                input.rewind().map_err(unreadable)?;
                append(&mut whole, input, name).map_err(invalid)?;
                continue;
            }
            Some(kind) if !allowed.contains(&kind) => {
                return Err(invalid(takes(&bytes, allowed, name).unwrap_err()));
            }
            Some(_) => {}
        }

        if input.metadata().map_err(unreadable)?.len() > FILE_LIMIT as u64 {
            return Err(invalid(over_file(name)));
        }
        if files.len() + kept.len() >= FILES_LIMIT {
            return Err(invalid(format!(
                "at most {FILES_LIMIT} files can be attached to a prompt"
            )));
        }

        input
            .take((FILE_LIMIT + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;
        if bytes.len() > FILE_LIMIT {
            return Err(invalid(over_file(name)));
        }

        let media = takes(&bytes, allowed, name).map_err(invalid)?;
        let raw_name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        let clean = lh_core::media::sanitize_name(raw_name, "file", Some(media.kind().extension()));
        let unique = lh_core::media::unique_name(&clean, |n| used.contains(n));
        used.insert(unique.clone());
        let media = media.named(unique).map_err(|why| invalid(why.into()))?;

        put(&mut objects, &settings.directory, &bytes, FILE_LIMIT as u64)?;
        kept.push(media);
    }

    *prompt = whole;
    files.extend(kept);
    Ok(())
}

/// The object `upload` names, opened for reading, and the first bytes of it
/// already read: which kind of file it is is decided from them.
fn uploaded(
    settings: &Settings,
    objects: &mut Option<Objects>,
    upload: &Attached,
) -> Result<(std::fs::File, Vec<u8>)> {
    let no = || invalid(format!("{:?} is not an uploaded file", upload.name));
    let hex = upload.id.len() == 64
        && upload
            .id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));

    if !hex || !lh_core::media::name(&upload.name) {
        return Err(no());
    }

    let id = lh_core::value::Id::try_from(upload.id.clone()).map_err(|_| no())?;

    let store = match objects {
        Some(store) => store,
        None => objects.insert(Objects::open(&settings.directory)?),
    };
    let missing = || invalid(format!("{:?} is not stored for this session", upload.name));
    let mut input = store.open_id(&id)?.ok_or_else(missing)?;

    let mut head = Vec::new();
    (&mut input)
        .take(12)
        .read_to_end(&mut head)
        .map_err(cannot_read(&upload.name))?;

    Ok((input, head))
}

/// The bytes of `input` with those of `head` before them, no more than an
/// upload may be.
pub(super) fn whole_bytes(input: std::fs::File, mut head: Vec<u8>, name: &str) -> Result<Vec<u8>> {
    // One byte past what an upload may be is read: one that is over is
    // known to be, and not taken for one that is just at the limit.
    let left = (UPLOAD_LIMIT + 1).saturating_sub(head.len());

    input
        .take(left as u64)
        .read_to_end(&mut head)
        .map_err(cannot_read(name))?;
    if head.len() > UPLOAD_LIMIT {
        return Err(invalid(over_upload(name)));
    }
    Ok(head)
}

fn cannot_read(name: &str) -> impl Fn(std::io::Error) -> Error + '_ {
    move |error| Error::from(error).with(Fact::Reason(format!("{name:?} cannot be read")))
}

fn over_upload(name: &str) -> String {
    format!(
        "upload {name:?} is over {} MiB",
        UPLOAD_LIMIT / (1024 * 1024)
    )
}

/// Stores the uploaded `bytes` of the file `name` in `objects/`: as media
/// the profile takes, its size and pixels read from the bytes, or as text a
/// prompt may follow. Answers what it was stored as.
pub(super) fn upload(settings: &Settings, name: &str, bytes: &[u8]) -> Result<Uploaded> {
    let mut objects = None;

    if !lh_core::media::name(name) {
        return Err(invalid(format!("{name:?} is not a file name")));
    }
    if bytes.len() > UPLOAD_LIMIT {
        return Err(invalid(over_upload(name)));
    }

    let (id, kind, clean_name) = match media::magic(bytes) {
        Some(detected) => {
            let allowed = &settings.config.profile.media;
            let media = takes(bytes, allowed, name).map_err(invalid)?;

            put(
                &mut objects,
                &settings.directory,
                bytes,
                UPLOAD_LIMIT as u64,
            )?;
            let clean = lh_core::media::sanitize_name(name, "file", Some(detected.extension()));
            (media.sha256().to_owned(), UploadedKind::Media, clean)
        }
        None => {
            let text = std::str::from_utf8(bytes).map_err(|_| invalid(not_text(name)))?;

            if text.len() > PROMPT_LIMIT {
                return Err(invalid(format!(
                    "upload {name:?} is over {} KiB",
                    PROMPT_LIMIT / 1024
                )));
            }
            if !lh_core::text::valid(text, PROMPT_LIMIT) {
                return Err(invalid(not_text(name)));
            }

            let file = put(
                &mut objects,
                &settings.directory,
                bytes,
                PROMPT_LIMIT as u64,
            )?;
            let clean = lh_core::media::sanitize_name(name, "file", None);

            (file.id.as_str().to_owned(), UploadedKind::Text, clean)
        }
    };

    Ok(Uploaded {
        id,
        name: clean_name,
        kind,
        bytes: bytes.len(),
    })
}

/// The media `bytes` is, when the profile's `allowed` takes it: its size and
/// pixels read from the bytes themselves. A profile that takes no media has
/// only text, and says so in the words every file is refused in.
fn takes(bytes: &[u8], allowed: &[Kind], name: &str) -> std::result::Result<Media, String> {
    if allowed.is_empty() {
        return Err(format!("{name:?} is not text"));
    }

    media::detect(bytes, allowed, name)
}

fn over_prompt(name: &str) -> String {
    format!(
        "load {name:?} makes the prompt over {} KiB",
        PROMPT_LIMIT / 1024
    )
}

fn not_text(name: &str) -> String {
    format!("upload {name:?} is not text")
}

fn over_file(name: &str) -> String {
    format!("load {name:?} is over {} MiB", FILE_LIMIT / (1024 * 1024))
}

fn invalid(reason: String) -> Error {
    Error::new("InvalidPrompt").with(Fact::Reason(reason))
}
