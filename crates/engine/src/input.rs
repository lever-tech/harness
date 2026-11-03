//! Accepted input and run transitions. Text is never an identity. Force is
//! permission for one follow-up, not a cancellation that survives a stop.
use lh_core::{
    error::{Error, Result},
    record::Outcome,
};
use std::collections::VecDeque;

pub type Id = lh_core::input::Key;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Accepted {
    pub id: Id,
    pub text: String,
}
impl AsRef<str> for Accepted {
    fn as_ref(&self) -> &str {
        &self.text
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Intent {
    #[default]
    Run,
    Stop,
    Force,
}

/// The journal's answer, not merely an observed Done event.
#[derive(Clone)]
pub struct Completion {
    pub result: Result<Outcome>,
    pub done: lh_core::record::Record,
    pub recorded: bool,
}
/// The serving engine's sole follow-up predicate. Native publication may
/// revoke a racing stop, never invent another continuation.
pub fn eligible(end: &Completion, intent: Intent, close: bool) -> bool {
    if close || !end.recorded {
        return false;
    }
    match intent {
        Intent::Stop => false,
        Intent::Run => end.result == Ok(Outcome::Completed),
        Intent::Force => {
            end.result == Ok(Outcome::Completed)
                || end
                    .result
                    .as_ref()
                    .is_err_and(|e| e.name() == Error::CANCELLED)
        }
    }
}
/// A run's bounded selection of ledger identities, never another prompt store.
/// The ledger owns all accepted bytes and retires them on Message/Acked.
#[derive(Debug, Default)]
pub(crate) struct Input {
    pending: VecDeque<u64>,
    deferred: bool,
}
impl Input {
    pub(crate) fn accept(&mut self, inputs: Vec<u64>) -> Result<()> {
        let mut added = Vec::new();
        for input in inputs {
            if input == 0 {
                return Err(Error::new("InvalidInputIdentity"));
            }
            if !self.pending.contains(&input) && !added.contains(&input) {
                if self.pending.len() + added.len() == lh_core::input::PENDING_LIMIT {
                    return Err(Error::new("InputPendingLimit"));
                }
                added.push(input);
            }
        }
        self.pending.extend(added);
        Ok(())
    }
    pub(crate) fn take(&mut self) -> Vec<u64> {
        self.pending.drain(..).collect()
    }
    pub(crate) fn first(&self) -> Option<u64> {
        self.pending.front().copied()
    }
    pub(crate) fn consumed(&mut self) {
        self.pending.pop_front().expect("accepted input");
    }
    pub(crate) fn defer(&mut self) {
        self.deferred = true;
    }
    pub(crate) fn take_deferred(&mut self) -> bool {
        std::mem::take(&mut self.deferred)
    }
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn end(result: Result<Outcome>, recorded: bool) -> Completion {
        Completion {
            done: lh_core::record::Record::done(&result, 0),
            result,
            recorded,
        }
    }
    #[test]
    fn force_is_not_stop_and_only_a_recorded_done_can_authorize_a_follow_up() {
        for recorded in [false, true] {
            for result in [
                Ok(Outcome::Completed),
                Ok(Outcome::ApprovalRequired),
                Err(Error::new(Error::CANCELLED)),
                Err(Error::new("Failed")),
            ] {
                let completion = end(result.clone(), recorded);
                assert!(!eligible(&completion, Intent::Stop, false));
                assert!(!eligible(&completion, Intent::Force, true));
                assert_eq!(
                    eligible(&completion, Intent::Run, false),
                    recorded && result == Ok(Outcome::Completed)
                );
                assert_eq!(
                    eligible(&completion, Intent::Force, false),
                    recorded
                        && (result == Ok(Outcome::Completed)
                            || result.as_ref().is_err_and(|e| e.name() == Error::CANCELLED))
                );
            }
        }
    }
    #[test]
    fn selection_keeps_only_ordered_identities_and_one_shot_deferral() {
        let mut input = Input::default();
        input.accept(vec![1, 2, 1]).unwrap();
        assert_eq!(input.first(), Some(1));
        input.consumed();
        assert_eq!(input.first(), Some(2));
        input.defer();
        assert!(input.take_deferred());
        assert!(!input.take_deferred());
        input.consumed();
        assert!(input.first().is_none());
    }
    #[test]
    fn invalid_or_oversized_selection_is_transactional() {
        let mut input = Input::default();
        input.accept(vec![1]).unwrap();
        assert!(input.accept(vec![2, 0]).is_err());
        assert_eq!(input.take(), [1]);
        input
            .accept((1..=lh_core::input::PENDING_LIMIT as u64).collect())
            .unwrap();
        assert!(input.accept(vec![129]).is_err());
        assert_eq!(input.pending.len(), lh_core::input::PENDING_LIMIT);
        input.accept(vec![128]).unwrap();
    }
}
