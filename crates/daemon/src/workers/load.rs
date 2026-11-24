//! Files whose text or media ends a prompt: what a model loads for a child,
//! and what a person sends along.
use super::{Settings, output::put};
use lh_core::{
    conversation::{PROMPT_LIMIT, mounted},
    error::{Error, Fact, Result},
    media::{FILE_LIMIT, FILES_LIMIT, Media},
    text,
};
use lh_host::{file, media};
use lh_session::protocol::LOAD_LIMIT;
use std::{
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

/// Ends `prompt` with the files a person sends along, in their order: text
/// is appended, media is stored in `objects/` and attached to `files` when
/// `profile.media` takes it. `prompt` and `files` change all or not at all,
/// though objects of earlier files may remain: they are content-addressed.
/// Any mount of the profile gives them, including `private_mounts`.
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
    let mut whole = prompt.clone();
    let mut attached = Vec::new();
    let mut objects = None;

    for name in load {
        let unknown = |reason: String| Error::new("UnknownMount").with(Fact::Reason(reason));

        let (mount, path) =
            mounted(name).ok_or_else(|| unknown(format!("{name:?} is not MOUNT/PATH")))?;

        let root = (settings.config.profile.mounts.get(mount))
            .ok_or_else(|| unknown(format!("no mount is named {mount:?}")))?;

        let reason = || Fact::Reason(format!("load {name:?} cannot be read"));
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
                let why = if allowed.is_empty() {
                    format!("load {name:?} is not text")
                } else {
                    media::detect(&bytes, allowed, name).unwrap_err()
                };
                return Err(invalid(why));
            }
            Some(_) => {}
        }

        if input.metadata().map_err(unreadable)?.len() > FILE_LIMIT as u64 {
            return Err(invalid(over_file(name)));
        }
        if files.len() + attached.len() >= FILES_LIMIT {
            return Err(invalid(over_files()));
        }

        input
            .take((FILE_LIMIT + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;
        if bytes.len() > FILE_LIMIT {
            return Err(invalid(over_file(name)));
        }

        let mut media = media::detect(&bytes, allowed, name).map_err(invalid)?;
        media.name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| lh_core::media::name(n))
            .map(str::to_owned);

        put(&mut objects, &settings.directory, &bytes, FILE_LIMIT as u64)?;
        attached.push(media);
    }

    *prompt = whole;
    files.extend(attached);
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
