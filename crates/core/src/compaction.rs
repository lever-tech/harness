//! What a context counts before a provider has measured it, and the
//! framing of a checkpoint: what a model's summary of a context was sent
//! under before a refresh wrote the record instead. Logs hold checkpoints
//! still, and a context one begins is sent as it was.
use crate::conversation::Message;

/// Provider-only checkpoint framing, never part of the stored summary.
///
/// Its last sentence is measured (X113, arm R): no summary of 26 kept the
/// number of an output, and asked after a compaction for a value an
/// earlier output held, 5 of 10 runs found it without the sentence and 10
/// of 10 with it, nine of them by the list.
pub const CHECKPOINT: &str = "Checkpoint from earlier work. Continue the user's task using this summary and the verbatim messages that follow; do not summarize again. Outputs of earlier calls remain stored: `read` of `/` lists them.";

/// Definitions are sent beside messages and must count even before a provider
/// has measured this projection.
pub fn overhead(frame: &crate::record::Frame) -> u64 {
    serde_json::to_vec(&frame.tools).map_or(u64::MAX, |bytes| (bytes.len() as u64).div_ceil(3))
}

/// A local estimate, not provider usage: UTF-8 bytes / 3 plus message framing.
/// Calls, reasoning, opaque replay and media references all count. Saturation
/// makes an enormous projection full rather than wrapping it back to empty.
pub fn estimate(messages: &[Message]) -> u64 {
    messages.iter().fold(0_u64, |total, message| {
        let bytes = serde_json::to_vec(message).map_or(u64::MAX, |bytes| bytes.len() as u64);
        let framing = match message {
            Message::Checkpoint(_) => (CHECKPOINT.len() as u64).div_ceil(3),
            _ => 0,
        };
        let media = media_tokens(message.files());
        total.saturating_add(
            bytes
                .div_ceil(3)
                .saturating_add(8)
                .saturating_add(framing)
                .saturating_add(media),
        )
    })
}

/// Bounded token estimate for attached images and documents so compaction
/// budgets do not treat multi-image messages as tiny JSON metadata.
fn media_tokens(files: &[crate::media::Media]) -> u64 {
    files.iter().fold(0_u64, |total, file| {
        let cost = match file.pixels() {
            Some((width, height)) => {
                let pixels = u64::from(width) * u64::from(height);
                pixels.div_ceil(750).clamp(256, 2_048)
            }
            None => (file.bytes() as u64).div_ceil(128).clamp(512, 32_768),
        };
        total.saturating_add(cost)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::User;

    fn user(message: &mut Message) -> &mut User {
        match message {
            Message::User(user) => user,
            other => unreachable!("{other:?}"),
        }
    }

    /// What the checkpoint says lists the stored outputs is a parameter the
    /// shell has: a parameter that gets another name takes this text along.
    #[test]
    fn the_checkpoint_names_a_parameter_of_the_shell() {
        let mode = crate::argv::InputMode::Arg;
        let shell =
            crate::conversation::shell_schema("shell", "", 60.into(), 86_400.into(), &[], "", mode);
        let named = CHECKPOINT.split('`').nth(1).unwrap();

        assert!(
            shell["parameters"]["properties"].get(named).is_some(),
            "{named}"
        );
    }

    #[test]
    fn estimate_counts_attached_media() {
        let shot = crate::media::Media::new(
            crate::media::Kind::Png,
            412 * 1024,
            Some((1600, 900)),
            crate::value::Id::try_from("ab".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("clip-1.png".into())
        .unwrap();
        let pdf = crate::media::Media::new(
            crate::media::Kind::Pdf,
            256 * 1024,
            None,
            crate::value::Id::try_from("cd".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("spec.pdf".into())
        .unwrap();

        let plain = Message::user("check this".into());
        let mut with_image = plain.clone();
        user(&mut with_image).files.push(shot);
        let mut with_pdf = plain.clone();
        user(&mut with_pdf).files.push(pdf);

        assert!(
            estimate(std::slice::from_ref(&with_image))
                >= estimate(std::slice::from_ref(&plain)) + 1_500
        );
        assert!(
            estimate(std::slice::from_ref(&with_pdf))
                >= estimate(std::slice::from_ref(&plain)) + 1_500
        );
    }
}
