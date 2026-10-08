//! Ordered, caller-owned command-text rules. This gate is not a sandbox.
use crate::{
    conversation::{self, Status},
    error::{Error, Result},
    file, json, text,
};
use regex_lite::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path};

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
pub fn skip_reason(action: Option<Action>, approval: Option<Approval>) -> Result<Option<Status>> {
    match (action, approval) {
        (Some(Action::Allow), None) | (Some(Action::Ask), Some(Approval::AllowOnce)) => Ok(None),
        (Some(Action::Deny), None) => Ok(Some(Status::Denied)),
        (Some(Action::Ask), Some(Approval::Deny)) => Ok(Some(Status::Declined)),
        (None, None) | (Some(Action::Ask), Some(Approval::Cancelled)) => Ok(Some(Status::NotRun)),
        (Some(Action::Ask), None) => Ok(Some(Status::ApprovalRequired)),
        _ => Err(Error::new("InvalidApproval")),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    pattern: String,
    action: Action,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fragment {
    name: String,
    rules: Vec<Rule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    fallback: Action,
    fragments: Vec<Fragment>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub action: Action,
    pub fragment: Option<String>,
    pub rule: Option<usize>,
    pub pattern: Option<String>,
}
/// Bytes of a policy file.
const LIMIT: usize = 1024 * 1024;
/// Rules in order, each with the decision it gives when its pattern matches.
pub struct Policy {
    fallback: Action,
    rules: Vec<(Regex, Decision)>,
}

impl Policy {
    /// A mistake quotes its line: a policy holds no secret.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = file::read(path, LIMIT)?;
        Self::new(&bytes).map_err(|error| error.quote(&bytes).path(path))
    }
    pub fn new(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > LIMIT {
            return Err(Error::new("PolicyLimit"));
        }
        let document: Document = json::document(bytes)?;
        if document.version != 1 {
            return Err(Error::new("UnsupportedVersion"));
        }
        let rules: usize = document.fragments.iter().map(|f| f.rules.len()).sum();
        if document.fragments.len() > 64 || rules > 256 {
            return Err(Error::new("PolicyLimit"));
        }
        let mut names = HashSet::new();
        let mut rules = Vec::new();
        for fragment in &document.fragments {
            if !text::valid(&fragment.name, 128) || !names.insert(&fragment.name) {
                return Err(Error::new("InvalidFragment"));
            }
            for (index, rule) in fragment.rules.iter().enumerate() {
                if rule.pattern.len() > 8192 {
                    return Err(Error::new("PatternLimit"));
                }
                let regex = RegexBuilder::new(&rule.pattern)
                    .size_limit(128 * 1024)
                    .nest_limit(64)
                    .build()
                    .map_err(|_| Error::new("InvalidPattern"))?;
                let decision = Decision {
                    action: rule.action,
                    fragment: Some(fragment.name.clone()),
                    rule: Some(index),
                    pattern: Some(rule.pattern.clone()),
                };
                rules.push((regex, decision));
            }
        }
        Ok(Self {
            fallback: document.fallback,
            rules,
        })
    }
    pub fn evaluate(&self, command: &str) -> Result<Decision> {
        if !text::valid(command, conversation::COMMAND_LIMIT) {
            return Err(Error::new("InvalidCommand"));
        }
        let matched = self.rules.iter().find(|(regex, _)| regex.is_match(command));
        Ok(matched.map_or_else(
            || Decision {
                action: self.fallback,
                fragment: None,
                rule: None,
                pattern: None,
            },
            |(_, decision)| decision.clone(),
        ))
    }
}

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
            Some(Status::Declined)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Cancelled)).unwrap(),
            Some(Status::NotRun)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), None).unwrap(),
            Some(Status::ApprovalRequired)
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
    #[test]
    fn policy_is_strict_and_ordered() {
        let policy = Policy::new(br#"{"version":1,"fallback":"ask","fragments":[{"name":"one","rules":[{"pattern":"\\Apwd\\z","action":"allow"},{"pattern":"pwd","action":"deny"}]}]}"#).unwrap();
        assert_eq!(policy.evaluate("pwd").unwrap().action, Action::Allow);
        assert_eq!(policy.evaluate("pwd\n").unwrap().action, Action::Deny);
        assert_eq!(policy.evaluate("ls").unwrap().action, Action::Ask);
        assert!(policy.evaluate("").is_err());
        assert!(
            Policy::new(br#"{"version":1,"version":1,"fallback":"allow","fragments":[]}"#).is_err()
        );
        for pattern in [r"(a)\1", "(?=pwd)", "a{100000000}", "("] {
            let bytes = serde_json::to_vec(&serde_json::json!({"version":1,"fallback":"allow","fragments":[{"name":"x","rules":[{"pattern":pattern,"action":"deny"}]}]})).unwrap();
            assert!(Policy::new(&bytes).is_err());
        }
    }
    #[test]
    fn policy_limits_hold() {
        let error = |fragments: serde_json::Value| {
            let document = serde_json::json!({"version":1,"fallback":"ask","fragments":fragments});
            let bytes = serde_json::to_vec(&document).unwrap();
            Policy::new(&bytes).err().map(|e| e.name())
        };
        let rule = serde_json::json!({"pattern":"a","action":"allow"});
        let fragment = |name: String, rules: usize| serde_json::json!({"name":name,"rules":vec![rule.clone(); rules]});
        let fragments = |count: usize, rules: usize| {
            (0..count)
                .map(|i| fragment(i.to_string(), rules))
                .collect::<Vec<_>>()
        };
        assert_eq!(error(fragments(64, 4).into()), None);
        assert_eq!(error(fragments(65, 0).into()), Some("PolicyLimit"));
        assert_eq!(error(fragments(2, 129).into()), Some("PolicyLimit"));
        let named = |name: &str| fragment(name.into(), 1);
        assert_eq!(
            error(vec![named("a"), named("a")].into()),
            Some("InvalidFragment")
        );
        assert_eq!(error(vec![named("")].into()), Some("InvalidFragment"));
        let long = serde_json::json!([{"name":"x","rules":[{"pattern":"a".repeat(8193),"action":"deny"}]}]);
        assert_eq!(error(long), Some("PatternLimit"));
        let padded = [b" ".repeat(LIMIT), b"{}".to_vec()].concat();
        assert_eq!(
            Policy::new(&padded).err().map(|e| e.name()),
            Some("PolicyLimit")
        );
    }
}
