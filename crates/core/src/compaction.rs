//! Pure compaction policy: whole-atom tails, optional user preservation and
//! output masking. Selection is independent of providers and log addresses.
use crate::{
    conversation::{Message, Role, Status, Transcript},
    error::{Error, Result},
    text,
};
use serde::{Deserialize, Serialize};
use std::ops::Range;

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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub tail_tokens: u32,
    pub keep_user_tokens: u32,
    pub mask_outputs: bool,
    /// A model on the same endpoint and wire; unset uses the session model.
    pub summary_model: Option<String>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            tail_tokens: 8_000,
            keep_user_tokens: 0,
            mask_outputs: false,
            summary_model: None,
        }
    }
}
impl Policy {
    pub fn check(&self) -> Result<()> {
        if self.tail_tokens > 1_000_000_000
            || self.keep_user_tokens > 1_000_000_000
            || self
                .summary_model
                .as_deref()
                .is_some_and(|model| !text::valid(model, 256))
        {
            return Err(Error::new("InvalidCompactionPolicy"));
        }
        Ok(())
    }

    /// The suffix of whole atoms, preferring a user turn boundary within the
    /// budget. `kept` preserves the latest user separately if it precedes it.
    pub(crate) fn tail_start(&self, messages: &[Message]) -> Result<usize> {
        let atoms = atoms(messages)?;
        let mut start = messages.len();
        let mut tokens = 0_u64;
        for atom in atoms.iter().rev() {
            let cost = estimate(&messages[atom.clone()]);
            if tokens.saturating_add(cost) > u64::from(self.tail_tokens) {
                break;
            }
            tokens = tokens.saturating_add(cost);
            start = atom.start;
        }
        if let Some(turn) = atoms
            .iter()
            .find(|atom| atom.start >= start && messages[atom.start].typed())
        {
            start = turn.start;
        }
        Ok(start.max(1).min(messages.len()))
    }

    /// Original indices in their original order. Extra user preservation is
    /// bounded separately and never duplicates a message already in the tail.
    pub fn kept(&self, messages: &[Message]) -> Result<Vec<usize>> {
        self.check()?;
        let tail = self.tail_start(messages)?;
        let mut budget = u64::from(self.keep_user_tokens);
        let mut kept = Vec::new();
        let latest = messages.iter().rposition(Message::typed);
        for index in (1..tail).rev() {
            let message = &messages[index];
            let tokens = estimate(std::slice::from_ref(message));
            if Some(index) == latest {
                kept.push(index);
            } else if message.typed() && tokens <= budget {
                kept.push(index);
                budget -= tokens;
            }
        }
        kept.reverse();
        kept.extend(
            (tail..messages.len())
                .filter(|index| !matches!(messages[*index], Message::Checkpoint(_))),
        );
        Ok(kept)
    }

    /// The summary request's data, never a replacement of the active context.
    /// Overflow recovery masks stored outputs, then drops oldest whole atoms
    /// until the estimate halves. There is only one such recovery request.
    pub fn input(&self, messages: &[Message], reduced: bool) -> Result<Vec<Message>> {
        let mut input = messages.to_vec();
        let tail = self.tail_start(messages)?;
        if self.mask_outputs || reduced {
            let end = if reduced { input.len() } else { tail };
            for message in &mut input[1..end] {
                mask(message);
            }
        }
        // A separate summary model may lack vision and shares no prompt cache
        // with the session model, so strip all remaining media from its input.
        if self.summary_model.is_some() {
            for message in &mut input[1..] {
                strip_media(message);
            }
        }
        if reduced {
            let target = estimate(messages) / 2;
            let mut start = 1;
            let mut tokens = estimate(&input[1..]);
            let latest = input.iter().rposition(Message::typed).unwrap_or(1);
            for atom in atoms(&input)? {
                if tokens <= target || atom.end > latest {
                    break;
                }
                tokens = tokens.saturating_sub(estimate(&input[atom.clone()]));
                start = atom.end;
            }
            input.drain(1..start);
        }
        Ok(input)
    }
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

const MASK_STATUS_LIMIT: usize = 64;
const MASK_BOUND_LIMIT: usize = 64;

fn one_line(raw: &str, limit: usize) -> String {
    let flat: String = raw.chars().map(text::blank).collect();
    text::prefix(&flat, limit).trim().to_owned()
}

fn strip_media(message: &mut Message) {
    let Some((content, files)) = message.attached_mut() else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let notes: Vec<String> = files
        .drain(..)
        .map(|file| format!("[attached: {}]", file.label()))
        .collect();
    let suffix = notes.join("\n");
    if content.trim().is_empty() {
        *content = suffix;
    } else {
        *content = format!("{content}\n{suffix}");
    }
}

fn mask(message: &mut Message) {
    let tool = match message {
        Message::User(_) => return strip_media(message),
        Message::Tool(tool) => tool,
        _ => return,
    };
    let result = &tool.result;

    let status = match (result.status, result.exit_code) {
        (Status::Exited, None) => "exited".into(),
        _ => one_line(&result.headline(), MASK_STATUS_LIMIT),
    };

    let Some(value) = &result.value else {
        if !tool.files.is_empty() {
            let content = format!("[media omitted] ({status})");
            if tool.content.len() > content.len() {
                tool.content = content;
            }
            tool.files.clear();
        }
        return;
    };

    let bytes = if result.output_bytes > 0 {
        result.output_bytes as u64
    } else {
        value.bytes
    };
    let bound = result
        .bound
        .as_deref()
        .map(|name| one_line(name, MASK_BOUND_LIMIT))
        .filter(|name| !name.is_empty());
    let location = match bound {
        Some(name) => format!("stored as \"{name}\""),
        None => "stored".into(),
    };
    let content = format!("[{location}] ({status}, {bytes} bytes)");

    if tool.content.len() > content.len() {
        tool.content = content;
    }
    tool.files.clear();
}

fn atoms(messages: &[Message]) -> Result<Vec<Range<usize>>> {
    if messages
        .first()
        .is_none_or(|message| !matches!(message, Message::System(_)))
    {
        return Err(Error::new("InvalidCompactionContext"));
    }
    let mut transcript = Transcript::default();
    let mut atoms = Vec::new();
    let mut start = 1;
    for (index, message) in messages.iter().enumerate().skip(1) {
        transcript.check(message)?;
        transcript.commit(message);
        let thinking = message.role() == Role::Assistant
            && message.tool_calls().is_empty()
            && message.content().is_none_or(|text| text.trim().is_empty());
        if transcript.pending().is_empty() && !thinking {
            atoms.push(start..index + 1);
            start = index + 1;
        }
    }
    if !transcript.pending().is_empty() {
        return Err(Error::new("UnfinishedCompactionBatch"));
    }
    if start < messages.len() {
        if let Some(last) = atoms.last_mut() {
            last.end = messages.len();
        } else {
            atoms.push(start..messages.len());
        }
    }
    Ok(atoms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Assistant, Call, Status, ToolMessage, ToolResult, User};

    fn text(role: Role, content: &str) -> Message {
        match role {
            Role::System => Message::system(content.into()),
            Role::User => Message::user(content.into()),
            Role::Assistant => Message::assistant(content.into()),
            Role::Tool => unreachable!("a result is made of its call"),
        }
    }
    /// The one result `conversation` has, to change.
    fn tool(messages: &mut [Message]) -> &mut ToolMessage {
        match &mut messages[5] {
            Message::Tool(tool) => tool,
            other => unreachable!("{other:?}"),
        }
    }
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
        let shell = crate::conversation::shell_schema("shell", "", 60, 86_400, &[], "", mode);
        let named = CHECKPOINT.split('`').nth(1).unwrap();

        assert!(
            shell["parameters"]["properties"].get(named).is_some(),
            "{named}"
        );
    }
    fn conversation() -> Vec<Message> {
        vec![
            text(Role::System, "rules"),
            text(Role::User, "old request"),
            text(Role::Assistant, &"old answer".repeat(1000)),
            text(Role::User, "latest request"),
            Message::Assistant(Assistant {
                tool_calls: vec![Call::shell("one".into(), "{}".into())],
                ..Assistant::text(String::new())
            }),
            Message::tool(
                "one".into(),
                ToolResult::new(Status::Exited),
                "output".repeat(1000),
            ),
            text(Role::Assistant, "answer"),
        ]
    }

    #[test]
    fn latest_request_survives_a_tail_too_small_for_its_batch() {
        let messages = conversation();
        let policy = Policy {
            tail_tokens: 0,
            ..Policy::default()
        };
        assert_eq!(policy.tail_start(&messages).unwrap(), 7);
        assert_eq!(policy.kept(&messages).unwrap(), [3]);
        let policy = Policy {
            tail_tokens: 1_000_000,
            ..policy
        };
        assert_eq!(policy.tail_start(&messages).unwrap(), 1);
        assert_eq!(atoms(&messages).unwrap(), [1..2, 2..3, 3..4, 4..6, 6..7]);
        assert!(policy.tail_start(&messages[..5]).is_err());
    }

    #[test]
    fn a_turn_boundary_in_budget_is_preferred_to_an_old_assistant_suffix() {
        let messages = conversation();
        let policy = Policy {
            tail_tokens: estimate(&messages[2..]) as u32,
            ..Policy::default()
        };
        assert_eq!(policy.tail_start(&messages).unwrap(), 3);
        let no_new_user = &messages[..3];
        assert_eq!(policy.kept(no_new_user).unwrap().first(), Some(&1));
    }

    fn stored_ref(bytes: u64) -> crate::value::Ref {
        crate::value::Ref {
            id: crate::value::Id::of(&[0xab; 32]),
            bytes,
            kind: crate::value::Kind::Bytes,
            media: None,
            partial: false,
            lines: None,
        }
    }

    #[test]
    fn optional_users_and_masking_are_bounded_and_leave_input_unchanged() {
        let mut messages = conversation();
        let result = &mut tool(&mut messages).result;
        result.exit_code = Some(0);
        result.output_bytes = 6000;
        result.value = Some(stored_ref(6000));
        messages.push(text(Role::User, "new work"));
        let policy = Policy {
            tail_tokens: 0,
            keep_user_tokens: estimate(&messages[3..4]) as u32,
            mask_outputs: true,
            ..Policy::default()
        };
        assert_eq!(policy.kept(&messages).unwrap(), [3, 7]);
        let input = policy.input(&messages, false).unwrap();
        assert!(input[5].content().unwrap().contains("[stored]"));
        assert_eq!(input[5].result(), messages[5].result());
        assert!(messages[5].content().unwrap().len() > 1000);
        let reduced = policy.input(&messages, true).unwrap();
        assert!(estimate(&reduced) < estimate(&messages));
        assert_eq!(reduced.last().unwrap(), messages.last().unwrap());
        assert!(Transcript::sendable(reduced[1..].iter()).is_ok());
    }

    #[test]
    fn reasoning_and_a_batch_are_never_cut_and_old_checkpoints_do_not_accumulate() {
        let mut messages = conversation();
        let thinking = Assistant {
            reasoning: Some("reasoning".repeat(100)),
            ..Assistant::text(String::new())
        };
        messages.insert(4, thinking.into());
        assert!(atoms(&messages).unwrap().contains(&(4..7)));
        messages.insert(1, Message::Checkpoint("old checkpoint".into()));
        let kept = Policy::default().kept(&messages).unwrap();
        assert!(!kept.contains(&1));
        assert!(kept.contains(&4));
        assert!(Policy::default().input(&messages[..7], false).is_err());
    }

    #[test]
    fn policy_roundtrip_defaults_and_limits() {
        let policy: Policy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, Policy::default());
        assert_eq!(policy.tail_tokens, 8_000);
        assert!(!policy.mask_outputs);
        assert_eq!(policy.keep_user_tokens, 0);
        assert!(
            Policy {
                tail_tokens: 1_000_000_001,
                ..policy.clone()
            }
            .check()
            .is_err()
        );
        assert!(
            Policy {
                summary_model: Some(String::new()),
                ..policy
            }
            .check()
            .is_err()
        );
    }

    #[test]
    fn masking_uses_compact_summary_strips_files_and_skips_unstored_values() {
        let mut messages = conversation();
        let result = &mut tool(&mut messages).result;
        result.exit_code = Some(0);
        result.output_bytes = 6000;
        result.value = Some(stored_ref(6000));
        result.bound = Some("report".into());
        result.parts = (0..4)
            .map(|i| crate::value::Part {
                name: format!("part{i}"),
                value: stored_ref(1024),
            })
            .collect();
        tool(&mut messages).files.push(
            crate::media::Media::new(
                crate::media::Kind::Png,
                4096,
                Some((100, 100)),
                crate::value::Id::try_from("cd".repeat(32)).unwrap(),
            )
            .unwrap(),
        );
        messages.push(text(Role::User, "next"));

        let policy = Policy {
            tail_tokens: 0,
            mask_outputs: true,
            ..Policy::default()
        };
        let input = policy.input(&messages, false).unwrap();
        let masked = input[5].content().unwrap();
        assert!(masked.contains("report"));
        assert!(masked.contains("exit 0"));
        assert!(masked.contains("6000 bytes"));
        assert!(!masked.contains(&"ab".repeat(32)));
        assert!(!masked.contains("part0"));
        assert!(masked.len() < 120);
        assert!(input[5].files().is_empty());
        assert!(!messages[5].files().is_empty());

        // Without `value`, masking leaves the tool message untouched.
        let mut unstored = conversation();
        unstored.push(text(Role::User, "next"));
        let kept = policy.input(&unstored, false).unwrap();
        assert_eq!(kept[5].content(), unstored[5].content());
    }

    #[test]
    fn masking_strips_media_without_value_handles_defaults_and_bounds_summary() {
        let png = crate::media::Media::new(
            crate::media::Kind::Png,
            4096,
            Some((100, 100)),
            crate::value::Id::try_from("cd".repeat(32)).unwrap(),
        )
        .unwrap();
        let policy = Policy {
            tail_tokens: 0,
            mask_outputs: true,
            ..Policy::default()
        };

        // 1. `view: true` shell attachment: `files` non-empty, `value: None`.
        let mut media_only = conversation();
        tool(&mut media_only).result.exit_code = Some(0);
        tool(&mut media_only).content = "exit 0\nattached: image/png".into();
        tool(&mut media_only).files.push(png.clone());
        media_only.push(text(Role::User, "next"));
        let masked = policy.input(&media_only, false).unwrap();
        assert!(masked[5].files().is_empty());
        assert_eq!(masked[5].content(), Some("[media omitted] (exit 0)"));
        assert!(!masked[5].content().unwrap().contains("[stored"));

        // 2. Unbound value with `output_bytes = 0` and `exit_code = None`.
        let mut unbound = conversation();
        tool(&mut unbound).result.value = Some(stored_ref(4321));
        unbound.push(text(Role::User, "next"));
        let masked = policy.input(&unbound, false).unwrap();
        assert_eq!(masked[5].content(), Some("[stored] (exited, 4321 bytes)"));

        // 3. Short content without files is never bloated.
        let mut short = conversation();
        tool(&mut short).result.value = Some(stored_ref(2));
        tool(&mut short).content = "ok".into();
        short.push(text(Role::User, "next"));
        let masked = policy.input(&short, false).unwrap();
        assert_eq!(masked[5].content(), Some("ok"));

        // 4. Multi-line / oversized error and bound are flattened and bounded,
        //    and short content with files is not grown when files are cleared.
        let mut noisy = conversation();
        let res = &mut tool(&mut noisy).result;
        res.status = Status::Failed;
        res.error = Some(format!("line1\nline2\n{}", "x".repeat(500)));
        res.value = Some(stored_ref(9000));
        res.bound = Some(format!("bad\nname\t{}", "y".repeat(200)));
        noisy.push(text(Role::User, "next"));
        let masked = policy.input(&noisy, false).unwrap();
        let line = masked[5].content().unwrap();
        assert!(!line.contains('\n') && !line.contains('\t'));
        assert!(line.len() < 260, "len={}", line.len());

        let mut short_with_file = conversation();
        let res = &mut tool(&mut short_with_file).result;
        res.status = Status::Failed;
        res.error = Some("x".repeat(500));
        res.value = Some(stored_ref(9000));
        tool(&mut short_with_file).content = "ok".into();
        tool(&mut short_with_file).files.push(png);
        short_with_file.push(text(Role::User, "next"));
        let masked = policy.input(&short_with_file, false).unwrap();
        assert!(masked[5].files().is_empty());
        assert_eq!(masked[5].content(), Some("ok"));
    }

    #[test]
    fn estimate_counts_attached_media_and_summary_strips_user_files() {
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

        let plain = text(Role::User, "check this");
        let mut with_image = plain.clone();
        user(&mut with_image).files.push(shot.clone());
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

        let mut messages = conversation();
        user(&mut messages[1]).files.push(shot.clone());
        user(&mut messages[3]).content = String::new();
        user(&mut messages[3]).files.push(shot);

        // Forced reduced recovery strips user media and keeps readable labels.
        let reduced = Policy::default().input(&messages, true).unwrap();
        assert!(reduced.iter().all(|m| m.files().is_empty()));
        assert!(reduced.iter().any(|m| {
            m.content()
                .is_some_and(|c| c.contains("[attached: clip-1.png, image/png 1600x900, 412 KiB]"))
        }));
        assert!(Transcript::sendable(reduced[1..].iter()).is_ok());

        // Separate summary_model strips media even when mask_outputs is false.
        let summary_only = Policy {
            summary_model: Some("small-text-model".into()),
            ..Policy::default()
        };
        let input = summary_only.input(&messages, false).unwrap();
        assert!(input.iter().all(|m| m.files().is_empty()));
        assert!(
            input[1]
                .content()
                .unwrap()
                .contains("[attached: clip-1.png, image/png 1600x900, 412 KiB]")
        );
        assert_eq!(
            input[3].content(),
            Some("[attached: clip-1.png, image/png 1600x900, 412 KiB]")
        );
        assert!(Transcript::sendable(input[1..].iter()).is_ok());
    }
}
