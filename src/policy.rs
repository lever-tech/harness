//! Ordered, caller-owned command-text rules. This gate is not a sandbox.
use crate::{
    config::valid_text,
    error::{Error, Result},
    json,
};
use regex_lite::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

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
pub fn skip_reason(
    action: Option<Action>,
    approval: Option<Approval>,
) -> Result<Option<&'static str>> {
    match (action, approval) {
        (Some(Action::Allow), None) | (Some(Action::Ask), Some(Approval::AllowOnce)) => Ok(None),
        (Some(Action::Deny), None) | (Some(Action::Ask), Some(Approval::Deny)) => {
            Ok(Some("denied"))
        }
        (None, None) | (Some(Action::Ask), Some(Approval::Cancelled)) => Ok(Some("not_executed")),
        (Some(Action::Ask), None) => Ok(Some("approval_required")),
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
pub struct Policy {
    document: Document,
    patterns: Vec<Regex>,
}

impl Policy {
    pub fn new(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 1024 * 1024 {
            return Err(Error::new("PolicyLimit"));
        }
        let document: Document = json::parse(bytes)?;
        if document.version != 1 {
            return Err(Error::new("UnsupportedVersion"));
        }
        if document.fragments.len() > 64
            || document
                .fragments
                .iter()
                .map(|f| f.rules.len())
                .sum::<usize>()
                > 256
        {
            return Err(Error::new("PolicyLimit"));
        }
        let mut names = HashSet::new();
        let mut patterns = Vec::new();
        for fragment in &document.fragments {
            if !valid_text(&fragment.name, 128) || !names.insert(&fragment.name) {
                return Err(Error::new("InvalidFragment"));
            }
            for rule in &fragment.rules {
                if rule.pattern.len() > 8192 {
                    return Err(Error::new("PatternLimit"));
                }
                patterns.push(
                    RegexBuilder::new(&rule.pattern)
                        .size_limit(128 * 1024)
                        .nest_limit(64)
                        .build()
                        .map_err(|_| Error::new("InvalidPattern"))?,
                );
            }
        }
        Ok(Self { document, patterns })
    }
    pub fn evaluate(&self, command: &str) -> Result<Decision> {
        if !valid_text(command, 8192) {
            return Err(Error::new("InvalidCommand"));
        }
        let mut patterns = self.patterns.iter();
        for fragment in &self.document.fragments {
            for (index, rule) in fragment.rules.iter().enumerate() {
                if patterns
                    .next()
                    .expect("one compiled pattern per rule")
                    .is_match(command)
                {
                    return Ok(Decision {
                        action: rule.action,
                        fragment: Some(fragment.name.clone()),
                        rule: Some(index),
                        pattern: Some(rule.pattern.clone()),
                    });
                }
            }
        }
        Ok(Decision {
            action: self.document.fallback,
            fragment: None,
            rule: None,
            pattern: None,
        })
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
            Some("denied")
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Cancelled)).unwrap(),
            Some("not_executed")
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), None).unwrap(),
            Some("approval_required")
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
}
