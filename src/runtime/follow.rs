//! The shared rules for projecting authority updates into a view. Delivery,
//! editor snapshots and scripted log fences remain the receiving view's job.
use super::{Finished, Frame, Question};
use crate::{session::Record, turn::Event};
use std::collections::BTreeMap;

impl Frame {
    /// Records at the cutoff are already shown; transient events at equality
    /// belong to the live reply after that record. Check when applying, not
    /// polling: the receiving view may have reread its log in the meantime.
    pub(crate) fn after(&self, cutoff: u64) -> bool {
        self.log_end.is_none_or(|end| match self.event {
            Event::Record(_) => end > cutoff,
            _ => end >= cutoff,
        })
    }
}

impl Finished {
    /// A transient terminal disposition only. Durable Done comes from the
    /// log; a preflight failure or unwind must not invent a durable record.
    pub(crate) fn done_record(&self) -> Option<Record> {
        (!self.recorded).then(|| {
            self.done.clone().unwrap_or_else(|| Record::Done {
                outcome: self.outcome,
                error: self.error.clone(),
                detail: None,
                at: None,
                ms: 0,
                at_ms: None,
            })
        })
    }
}

impl Question {
    /// Replace a complete snapshot. Resolve removed/replaced questions before
    /// presenting the added IDs. A run change never reuses the old target.
    /// Keys sort by global question ID, then run, preserving authority order.
    /// Keep delivery and answers out of this fold: views are not approvers.
    pub(crate) fn replace(
        current: &mut BTreeMap<(u64, u64), Self>,
        questions: Vec<Self>,
    ) -> (Vec<Self>, Vec<(u64, u64)>) {
        let next: BTreeMap<_, _> = questions.into_iter().map(|q| ((q.id, q.run), q)).collect();
        let added = next
            .keys()
            .filter(|id| !current.contains_key(*id))
            .copied()
            .collect();
        let resolved = std::mem::replace(current, next)
            .into_iter()
            .filter_map(|(id, old)| (!current.contains_key(&id)).then_some(old))
            .collect();
        (resolved, added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Outcome;

    #[test]
    fn cutoff_keeps_live_deltas_at_equality_but_never_repeats_a_record() {
        for record in [false, true] {
            for end in [None, Some(9), Some(10), Some(11)] {
                let event = if record {
                    Event::Record(Record::Done {
                        outcome: None,
                        error: None,
                        detail: None,
                        at: None,
                        ms: 0,
                        at_ms: None,
                    })
                } else {
                    Event::Warning {
                        content: "live".into(),
                    }
                };
                let frame = Frame {
                    run: Some(1),
                    log_end: end,
                    event,
                };
                assert_eq!(
                    frame.after(10),
                    end.is_none_or(|end| end > 10 || (!record && end == 10))
                );
            }
        }
    }

    #[test]
    fn completion_preserves_original_details_and_does_not_duplicate_durable_done() {
        let mut finished = Finished {
            run: 1,
            recorded: false,
            done: None,
            diagnostic: None,
            outcome: Some(Outcome::Completed),
            error: Some("failure".into()),
            log_end: None,
            sequence: 1,
        };
        assert!(
            matches!(finished.done_record(), Some(Record::Done { error: Some(error), .. }) if error == "failure")
        );
        let original = Record::Done {
            outcome: None,
            error: Some("refused".into()),
            detail: Some("exact detail".into()),
            at: Some("source:42".into()),
            ms: 17,
            at_ms: Some(23),
        };
        finished.done = Some(original.clone());
        assert_eq!(
            serde_json::to_value(finished.done_record().unwrap()).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        finished.recorded = true;
        assert!(finished.done_record().is_none());
    }

    fn question(id: u64, run: u64) -> Question {
        Question {
            id,
            run,
            tool_call_id: format!("call-{id}"),
            call: "true".into(),
            description: String::new(),
            details: String::new(),
            child: Some("child".into()),
            why: "ask".into(),
        }
    }

    #[test]
    fn mixed_run_snapshots_and_replay_preserve_global_question_order() {
        let mut current = BTreeMap::new();
        let (_, added) = Question::replace(&mut current, vec![question(10, 2), question(11, 1)]);
        let additions: Vec<_> = added.into_iter().map(|key| current[&key].id).collect();
        assert_eq!(additions, [10, 11]);
        assert_eq!(
            current
                .values()
                .map(|question| question.id)
                .collect::<Vec<_>>(),
            [10, 11],
            "browser replay must use the same order as fresh presentation"
        );
    }

    #[test]
    fn snapshots_resolve_exact_targets_before_adding_replacements() {
        let mut current = BTreeMap::new();
        let (resolved, added) =
            Question::replace(&mut current, vec![question(1, 1), question(2, 1)]);
        assert!(resolved.is_empty());
        assert_eq!(added, [(1, 1), (2, 1)]);
        let (resolved, added) =
            Question::replace(&mut current, vec![question(1, 1), question(2, 1)]);
        assert!(resolved.is_empty() && added.is_empty());
        let (resolved, added) = Question::replace(&mut current, vec![question(1, 2)]);
        assert_eq!(
            resolved.iter().map(|q| (q.run, q.id)).collect::<Vec<_>>(),
            [(1, 1), (1, 2)]
        );
        assert_eq!(added, [(1, 2)]);
        assert_eq!(current[&(1, 2)].run, 2);
        let (resolved, added) =
            Question::replace(&mut current, vec![question(1, 2), question(1, 3)]);
        assert!(resolved.is_empty());
        assert_eq!(added, [(1, 3)]);
        assert_eq!(current.len(), 2, "a call id alone is not a target");
        let (resolved, added) = Question::replace(&mut current, vec![]);
        assert_eq!(resolved[0].child.as_deref(), Some("child"));
        assert_eq!(resolved[0].tool_call_id, "call-1");
        assert!(added.is_empty() && current.is_empty());
    }
}
