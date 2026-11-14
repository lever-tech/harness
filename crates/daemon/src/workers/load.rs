//! Files whose text ends a prompt: what a model loads for a child, and
//! what a person sends along.
use super::Settings;
use lh_core::{
    conversation::{PROMPT_LIMIT, mounted},
    error::{Error, Fact, Result},
    text,
};
use lh_host::file;
use std::{fs::File, io::Read};

/// Ends `prompt` with what `input` holds, an empty line before it. The
/// file's size is asked before it is read, and no more is read than fits.
pub(super) fn append(
    prompt: &mut String,
    input: File,
    name: &str,
) -> std::result::Result<(), String> {
    let over = || {
        format!(
            "load {name:?} makes the prompt over {} KiB",
            PROMPT_LIMIT / 1024
        )
    };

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

/// Ends `prompt` with the files a person sends along, in their order. Any
/// mount of the profile gives them, also one the model does not read: it
/// is the person who reads here.
pub(super) fn along(settings: &Settings, prompt: &mut String, load: &[String]) -> Result<()> {
    let mut whole = prompt.clone();

    for name in load {
        let unknown = |reason: String| Error::new("UnknownMount").with(Fact::Reason(reason));

        let (mount, path) =
            mounted(name).ok_or_else(|| unknown(format!("{name:?} is not MOUNT/PATH")))?;

        let root = (settings.config.profile.mounts.get(mount))
            .ok_or_else(|| unknown(format!("no mount is named {mount:?}")))?;

        let input = file::within(&root.dir, path.as_ref())
            .map_err(|error| error.with(Fact::Reason(format!("load {name:?} cannot be read"))))?;

        append(&mut whole, input, name)
            .map_err(|reason| Error::new("InvalidPrompt").with(Fact::Reason(reason)))?;
    }

    *prompt = whole;
    Ok(())
}
