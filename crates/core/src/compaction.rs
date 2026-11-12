//! Pure compaction policy: whole-atom tails, optional user preservation and
//! output masking. Selection is independent of providers and log addresses.
use crate::{
    conversation::{Message, Prompt, Role, Transcript},
    error::{Error, Result},
    text,
};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Provider-only checkpoint framing, never part of the stored summary.
pub const CHECKPOINT: &str = "Checkpoint from earlier work. Continue the user's task using this summary and the verbatim messages that follow; do not summarize again.";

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
            tail_tokens: 20_000,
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
    pub fn tail_start(&self, messages: &[Message]) -> Result<usize> {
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
                .filter(|index| messages[*index].prompt != Some(Prompt::Checkpoint)),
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
        let framing = if message.prompt == Some(Prompt::Checkpoint) {
            (CHECKPOINT.len() as u64).div_ceil(3)
        } else {
            0
        };
        total.saturating_add(bytes.div_ceil(3).saturating_add(8).saturating_add(framing))
    })
}

/// Offline policy-to-context evaluation, shared by the native JSON entry point
/// and fixtures. It performs no provider request and changes no history.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluation {
    pub policy: Policy,
    pub messages: Vec<Message>,
    pub summary: String,
}
#[derive(Serialize)]
pub struct Projection {
    pub tokens: [u64; 2],
    pub kept: Vec<usize>,
    pub context: Vec<Message>,
    pub summary_input: Vec<Message>,
}
impl Evaluation {
    pub fn project(self) -> Result<Projection> {
        self.policy.check()?;
        if !text::valid(&self.summary, crate::conversation::TEXT_LIMIT)
            || self.summary.trim().is_empty()
        {
            return Err(Error::new("InvalidSummary"));
        }
        let kept = self.policy.kept(&self.messages)?;
        let mut checkpoint = Message::text(Role::Assistant, self.summary);
        checkpoint.prompt = Some(Prompt::Checkpoint);
        let mut context = vec![self.messages[0].clone(), checkpoint];
        context.extend(kept.iter().map(|index| self.messages[*index].clone()));
        Transcript::sendable(context[1..].iter())?;
        let tokens = [estimate(&self.messages), estimate(&context)];
        let summary_input = self.policy.input(&self.messages, false)?;
        Ok(Projection {
            tokens,
            kept,
            context,
            summary_input,
        })
    }
}

fn mask(message: &mut Message) {
    if message.role != Role::Tool {
        return;
    }
    let Some(result) = &message.result else {
        return;
    };
    let Some(artifact) = &result.artifact else {
        return;
    };
    let envelope = serde_json::to_string(result).expect("serializable result");
    let content = format!("Output stored as {artifact}; use load to read it. Result: {envelope}");
    if !message.files.is_empty()
        || message
            .content
            .as_ref()
            .is_some_and(|old| old.len() > content.len())
    {
        message.content = Some(content);
        message.files.clear();
    }
}

fn atoms(messages: &[Message]) -> Result<Vec<Range<usize>>> {
    if messages
        .first()
        .is_none_or(|message| message.role != Role::System)
    {
        return Err(Error::new("InvalidCompactionContext"));
    }
    let mut transcript = Transcript::default();
    let mut atoms = Vec::new();
    let mut start = 1;
    for (index, message) in messages.iter().enumerate().skip(1) {
        transcript.check(message)?;
        transcript.commit(message);
        let thinking = message.role == Role::Assistant
            && message.tool_calls.is_empty()
            && message
                .content
                .as_deref()
                .is_none_or(|text| text.trim().is_empty());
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
    use crate::conversation::{Call, Status, ToolResult};

    fn text(role: Role, content: &str) -> Message {
        Message::text(role, content.into())
    }
    fn conversation() -> Vec<Message> {
        vec![
            text(Role::System, "rules"),
            text(Role::User, "old request"),
            text(Role::Assistant, &"old answer".repeat(1000)),
            text(Role::User, "latest request"),
            Message {
                tool_calls: vec![Call::shell("one".into(), "{}".into())],
                ..text(Role::Assistant, "")
            },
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

    #[test]
    fn optional_users_and_masking_are_bounded_and_leave_input_unchanged() {
        let mut messages = conversation();
        messages[5].result.as_mut().unwrap().artifact = Some("outputs/1".into());
        messages.push(text(Role::User, "new work"));
        let policy = Policy {
            tail_tokens: 0,
            keep_user_tokens: estimate(&messages[3..4]) as u32,
            mask_outputs: true,
            ..Policy::default()
        };
        assert_eq!(policy.kept(&messages).unwrap(), [3, 7]);
        let input = policy.input(&messages, false).unwrap();
        assert!(input[5].content.as_ref().unwrap().contains("load"));
        assert_eq!(input[5].result, messages[5].result);
        assert!(messages[5].content.as_ref().unwrap().len() > 1000);
        let reduced = policy.input(&messages, true).unwrap();
        assert!(estimate(&reduced) < estimate(&messages));
        assert_eq!(reduced.last().unwrap(), messages.last().unwrap());
        assert!(Transcript::sendable(reduced[1..].iter()).is_ok());
    }

    #[test]
    fn checkpoint_is_summary_only_and_offline_json_variants_preserve_source_messages() {
        let messages = conversation();
        for budget in [0, 100, 20_000] {
            let input = serde_json::json!({"policy": {"tail_tokens": budget},
                "messages": messages, "summary": "checkpoint only"});
            let evaluation: Evaluation = serde_json::from_value(input).unwrap();
            let projection = evaluation.project().unwrap();
            assert_eq!(
                projection.context[1].content.as_deref(),
                Some("checkpoint only")
            );
            assert_eq!(projection.context[1].prompt, Some(Prompt::Checkpoint));
            assert!(projection.kept.contains(&3));
            for (index, source) in projection.kept.iter().enumerate() {
                assert_eq!(projection.context[index + 2], messages[*source]);
            }
            assert!(Transcript::sendable(projection.context[1..].iter()).is_ok());
            assert!(serde_json::to_value(projection).unwrap()["context"].is_array());
        }
    }

    #[test]
    fn reasoning_and_a_batch_are_never_cut_and_old_checkpoints_do_not_accumulate() {
        let mut messages = conversation();
        let mut thinking = Message::text(Role::Assistant, String::new());
        thinking.reasoning = Some("reasoning".repeat(100));
        messages.insert(4, thinking);
        assert!(atoms(&messages).unwrap().contains(&(4..7)));
        let mut checkpoint = Message::text(Role::Assistant, "old checkpoint".into());
        checkpoint.prompt = Some(Prompt::Checkpoint);
        messages.insert(1, checkpoint);
        let kept = Policy::default().kept(&messages).unwrap();
        assert!(!kept.contains(&1));
        assert!(kept.contains(&4));
        assert!(Policy::default().input(&messages[..7], false).is_err());
    }

    #[test]
    fn policy_roundtrip_defaults_and_limits() {
        let policy: Policy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, Policy::default());
        assert_eq!(policy.tail_tokens, 20_000);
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
}
