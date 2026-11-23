//! Files whose text or media ends a prompt: what a model loads for a child,
//! and what a person sends along.
use super::Settings;
use lh_core::{
    conversation::{PROMPT_LIMIT, mounted},
    error::{Error, Fact, Result},
    media::{FILE_LIMIT, FILES_LIMIT, Kind as MediaKind, Media},
    text,
    value::Kind as ValueKind,
};
use lh_host::{file, media, objects::Objects};
use lh_session::protocol::LOAD_LIMIT;
use std::{fs::File, io::Read, path::Path};

/// Ends `prompt` with what `input` holds, an empty line before it. The
/// file's size is asked before it is read, and no more is read than fits.
pub(super) fn append(
    prompt: &mut String,
    input: File,
    name: &str,
) -> std::result::Result<(), String> {
    let over = || over_prompt(name);

    let left = PROMPT_LIMIT
        .checked_sub(prompt.len())
        .and_then(|n| n.checked_sub(2))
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

    prompt.push_str("\n\n");
    prompt.push_str(&text);

    if !text::valid(prompt, PROMPT_LIMIT) {
        return Err(over());
    }
    Ok(())
}

struct Opened<'a> {
    name: &'a str,
    path: &'a str,
    input: File,
    len: u64,
    head: [u8; 12],
    head_len: usize,
    magic: Option<MediaKind>,
}

/// Ends `prompt` with the files a person sends along, in their order. UTF-8
/// text is appended to `prompt`; non-UTF-8 media (and PDFs when permitted) is
/// detected against `profile.media`, stored in `objects/`, and attached to
/// `files`. Any mount of the profile gives them, including `private_mounts`.
pub(super) fn along(
    settings: &Settings,
    prompt: &mut String,
    files: &mut Vec<Media>,
    load: &[String],
) -> Result<()> {
    if load.len() > LOAD_LIMIT {
        return Err(invalid(over_loads()));
    }

    let allowed = &settings.config.profile.media;

    // Pass 1: validate mounts, open files, inspect leading bytes, and enforce
    // `FILE_LIMIT`, `FILES_LIMIT`, and `profile.media` allowlists before
    // reading large payloads or writing any object to disk.
    let mut opened = Vec::with_capacity(load.len());
    let mut predicted_files = files.len();

    for name in load {
        let unknown = |reason: String| Error::new("UnknownMount").with(Fact::Reason(reason));

        let (mount, path) =
            mounted(name).ok_or_else(|| unknown(format!("{name:?} is not MOUNT/PATH")))?;

        let root = (settings.config.profile.mounts.get(mount))
            .ok_or_else(|| unknown(format!("no mount is named {mount:?}")))?;

        let mut input = file::within(&root.dir, path.as_ref())
            .map_err(|error| error.with(Fact::Reason(format!("load {name:?} cannot be read"))))?;

        let len = input
            .metadata()
            .map_err(|error| invalid(error.to_string()))?
            .len();

        let mut head = [0u8; 12];
        let mut head_len = 0;
        while head_len < head.len() {
            match input.read(&mut head[head_len..]) {
                Ok(0) => break,
                Ok(n) => head_len += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(invalid(error.to_string())),
            }
        }
        let prefix = &head[..head_len];
        let kind = media::magic(prefix);

        if let Some(kind) = kind
            && !allowed.is_empty()
        {
            if !allowed.contains(&kind) {
                return Err(invalid(media::detect(prefix, allowed, name).unwrap_err()));
            }
            if len > FILE_LIMIT as u64 {
                return Err(invalid(over_file(name)));
            }
            if predicted_files >= FILES_LIMIT {
                return Err(invalid(over_files()));
            }
            predicted_files += 1;
        }

        opened.push(Opened {
            name,
            path,
            input,
            len,
            head,
            head_len,
            magic: kind,
        });
    }

    // Pass 2: read text or full media payloads, detect structure, and publish
    // media to `objects/`. Content-addressed objects are immutable and
    // idempotent if a later file fails structural detection.
    let mut whole = prompt.clone();
    let mut attached = Vec::new();
    let mut objects: Option<Objects> = None;

    for mut item in opened {
        let prefix = &item.head[..item.head_len];
        let left = PROMPT_LIMIT
            .checked_sub(whole.len())
            .and_then(|n| n.checked_sub(2));

        if let Some(left) = left
            && item.len <= left as u64
        {
            let mut bytes = prefix.to_vec();
            if item.head_len <= left {
                let extra = left.saturating_sub(item.head_len);
                (&mut item.input)
                    .take(extra as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|error| invalid(error.to_string()))?;
            }

            if bytes.len() > left {
                if let Some(kind) = media::magic(&bytes)
                    && !allowed.is_empty()
                {
                    preflight_media(
                        kind,
                        allowed,
                        files.len() + attached.len(),
                        &bytes,
                        item.name,
                    )?;
                    let rest = read_more(bytes, item.input, item.name)?;
                    attach_media(
                        settings,
                        &mut objects,
                        files.len() + attached.len(),
                        &rest,
                        item.name,
                        item.path,
                        &mut attached,
                    )?;
                    continue;
                }
                return Err(invalid(over_prompt(item.name)));
            }

            let is_pdf = item.magic == Some(MediaKind::Pdf);
            if !is_pdf
                && let Ok(text) = std::str::from_utf8(&bytes)
                && text::valid(text, left)
            {
                whole.push_str("\n\n");
                whole.push_str(text);
                if !text::valid(&whole, PROMPT_LIMIT) {
                    return Err(invalid(over_prompt(item.name)));
                }
                continue;
            }

            if allowed.is_empty() {
                return Err(invalid(format!("load {:?} is not text", item.name)));
            }

            attach_media(
                settings,
                &mut objects,
                files.len() + attached.len(),
                &bytes,
                item.name,
                item.path,
                &mut attached,
            )?;
            continue;
        }

        if let Some(kind) = item.magic
            && !allowed.is_empty()
        {
            preflight_media(
                kind,
                allowed,
                files.len() + attached.len(),
                prefix,
                item.name,
            )?;
            if item.len > FILE_LIMIT as u64 {
                return Err(invalid(over_file(item.name)));
            }

            let bytes = read_more(prefix.to_vec(), item.input, item.name)?;
            attach_media(
                settings,
                &mut objects,
                files.len() + attached.len(),
                &bytes,
                item.name,
                item.path,
                &mut attached,
            )?;
            continue;
        }

        return Err(invalid(over_prompt(item.name)));
    }

    *prompt = whole;
    files.extend(attached);
    Ok(())
}

fn preflight_media(
    kind: MediaKind,
    allowed: &[MediaKind],
    count: usize,
    prefix: &[u8],
    name: &str,
) -> Result<()> {
    if !allowed.contains(&kind) {
        return Err(invalid(media::detect(prefix, allowed, name).unwrap_err()));
    }
    if count >= FILES_LIMIT {
        return Err(invalid(over_files()));
    }
    Ok(())
}

fn read_more(mut bytes: Vec<u8>, input: File, name: &str) -> Result<Vec<u8>> {
    let remaining = FILE_LIMIT.saturating_sub(bytes.len());
    input
        .take(remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| invalid(error.to_string()))?;

    if bytes.len() > FILE_LIMIT {
        return Err(invalid(over_file(name)));
    }
    Ok(bytes)
}

fn attach_media(
    settings: &Settings,
    objects: &mut Option<Objects>,
    count: usize,
    bytes: &[u8],
    name: &str,
    path: &str,
    attached: &mut Vec<Media>,
) -> Result<()> {
    if count >= FILES_LIMIT {
        return Err(invalid(over_files()));
    }

    let mut media = media::detect(bytes, &settings.config.profile.media, name).map_err(invalid)?;

    media.name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| lh_core::media::name(n))
        .map(str::to_owned);

    let store = match objects {
        Some(store) => store,
        None => objects.insert(Objects::open(&settings.directory)?),
    };
    store.put(bytes, FILE_LIMIT as u64, ValueKind::Bytes)?;

    attached.push(media);
    Ok(())
}

fn over_prompt(name: &str) -> String {
    format!(
        "load {name:?} makes the prompt over {} KiB",
        PROMPT_LIMIT / 1024
    )
}

fn over_file(name: &str) -> String {
    format!("load {name:?} is over {} MiB", FILE_LIMIT / (1024 * 1024))
}

fn over_files() -> String {
    format!("at most {FILES_LIMIT} files can be attached to a prompt")
}

fn over_loads() -> String {
    format!("at most {LOAD_LIMIT} files can be loaded with a prompt")
}

fn invalid(reason: String) -> Error {
    Error::new("InvalidPrompt").with(Fact::Reason(reason))
}
