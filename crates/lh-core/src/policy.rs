//! One call's policy decision: what the rules said, what the user answered,
//! and whether the call runs. The rules, their programs, and execution are the
//! host's.
use crate::{
    conversation::Skip,
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Allow,
    Ask,
    Deny,
}
/// A per-call human decision, never a reusable policy grant.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    AllowOnce,
    Deny,
    Cancelled,
}

/// Shared by execution and transcript validation. Approval cannot override deny.
pub fn skip_reason(action: Option<Action>, approval: Option<Approval>) -> Result<Option<Skip>> {
    match (action, approval) {
        (Some(Action::Allow), None) | (Some(Action::Ask), Some(Approval::AllowOnce)) => Ok(None),
        (Some(Action::Deny), None) => Ok(Some(Skip::Denied)),
        (Some(Action::Ask), Some(Approval::Deny)) => Ok(Some(Skip::Declined)),
        (None, None) | (Some(Action::Ask), Some(Approval::Cancelled)) => Ok(Some(Skip::NotRun)),
        (Some(Action::Ask), None) => Ok(Some(Skip::ApprovalRequired)),
        _ => Err(Error::new("InvalidApproval")),
    }
}

/// Rules per tool.
pub const RULES: usize = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_is_per_call_and_only_resolves_ask() {
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::AllowOnce)).unwrap(),
            None
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Deny)).unwrap(),
            Some(Skip::Declined)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Cancelled)).unwrap(),
            Some(Skip::NotRun)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), None).unwrap(),
            Some(Skip::ApprovalRequired)
        );
        for action in [None, Some(Action::Allow), Some(Action::Deny)] {
            for approval in [Approval::AllowOnce, Approval::Deny, Approval::Cancelled] {
                assert_eq!(
                    skip_reason(action, Some(approval)).unwrap_err().name(),
                    "InvalidApproval"
                );
            }
        }
    }
}
