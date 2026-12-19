//! The user's policy: for each tool, rules whose regex matches the whole text
//! of a call. The last rule that matches decides; a call no rule matches
//! asks. A rule may name a program that decides, which the host runs. Also
//! one call's decision: what the rules said, what the user answered, and
//! whether the call runs. This gate is not a sandbox.
use crate::{
    argv::Argv,
    conversation::{Skip, server_named},
    error::{Error, Fact, Result},
    text,
};
use regex_lite::{Regex, RegexBuilder};
use serde::{
    Deserialize, Serialize, Serializer,
    de::{self, MapAccess, SeqAccess, Unexpected, Visitor},
    ser::SerializeMap,
};
use std::{collections::BTreeMap, fmt};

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

/// Bytes of one rule's regex, as written.
pub(crate) const KEY_LIMIT: usize = 4096;
/// Bytes one compiled regex may take, and how deeply its groups may nest.
pub(crate) const SIZE_LIMIT: usize = 256 * 1024;
pub(crate) const NEST_LIMIT: u32 = 32;

/// The rules for each tool, by its name: `mcp`, `agent`, or a shell's. A
/// tool it leaves out asks for every call. The name may be of a tool the
/// profile lacks: its rules bind the agents it starts, which may have it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "BTreeMap<String, Rules>")]
pub struct Policy(BTreeMap<String, Rules>);

impl TryFrom<BTreeMap<String, Rules>> for Policy {
    type Error = Error;

    fn try_from(mut tools: BTreeMap<String, Rules>) -> Result<Self> {
        if !tools.keys().all(|name| server_named(name)) {
            let reason = "a policy's keys are tool names: mcp, agent, or a shell's";
            return Err(Error::new("InvalidRule").with(Fact::Reason(reason.into())));
        }
        tools.retain(|_, rules| !rules.is_empty());

        Ok(Self(tools))
    }
}

impl Policy {
    /// The rules of the tool `name`: none, for a tool it leaves out.
    pub fn rules(&self, name: &str) -> &Rules {
        static NONE: Rules = Rules::Each(Vec::new());

        self.0.get(name).unwrap_or(&NONE)
    }
    /// The tools it has rules for, by name.
    pub fn tools(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
    /// The program rules of the tool `name`, whose paths a config resolves.
    pub fn programs(&mut self, name: &str) -> impl Iterator<Item = &mut Argv> {
        let rules = self.0.get_mut(name).into_iter();

        (rules.flat_map(Rules::verdicts)).filter_map(|verdict| match verdict {
            Verdict::Program(argv) => Some(argv),
            Verdict::Action(_) => None,
        })
    }
    /// As JSON, each tool's rules in the order lh read them; `serde_json`
    /// would sort them. The tools go by name.
    pub fn json(&self) -> String {
        let tools = self.0.iter();
        let tools = tools.map(|(name, rules)| format!("{name:?}: {}", rules.json()));

        format!("{{{}}}", tools.collect::<Vec<_>>().join(", "))
    }
}

/// One tool's rules: one verdict for every call, or rules in the order the
/// file gives them.
#[derive(Clone, Debug, PartialEq)]
pub enum Rules {
    Every(Verdict),
    Each(Vec<Rule>),
}
impl Default for Rules {
    fn default() -> Self {
        Self::Each(Vec::new())
    }
}
/// One rule: a regex that must match the whole text, and what to do then.
#[derive(Clone, Debug)]
pub struct Rule {
    regex: String,
    compiled: Regex,
    verdict: Verdict,
}
/// A rule is its text: the compiled regex follows from it.
impl PartialEq for Rule {
    fn eq(&self, other: &Self) -> bool {
        self.regex == other.regex && self.verdict == other.verdict
    }
}
/// What a rule does with a call it matches: an action, or a program that
/// picks one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Action(Action),
    Program(Argv),
}
/// A call no rule matches asks.
static ASK: Verdict = Verdict::Action(Action::Ask);

/// What decides a call's text among one tool's rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decided<'a> {
    /// No rule matches: the call asks.
    Unmatched,
    /// The tool's one verdict for every call.
    Every(&'a Verdict),
    /// The last rule that matches, with its number from 1.
    Rule {
        number: usize,
        regex: &'a str,
        verdict: &'a Verdict,
    },
}
impl<'a> Decided<'a> {
    pub fn verdict(self) -> &'a Verdict {
        match self {
            Self::Unmatched => &ASK,
            Self::Every(verdict) | Self::Rule { verdict, .. } => verdict,
        }
    }
    /// Whether a rule decided, and not the lack of one.
    pub fn matched(self) -> bool {
        self != Self::Unmatched
    }
    /// The number a record keeps for the rule that decided: a verdict for
    /// every call is the first and only rule of its tool.
    pub fn number(self) -> Option<usize> {
        match self {
            Self::Unmatched => None,
            Self::Every(_) => Some(1),
            Self::Rule { number, .. } => Some(number),
        }
    }
    pub fn regex(self) -> Option<&'a str> {
        match self {
            Self::Unmatched | Self::Every(_) => None,
            Self::Rule { regex, .. } => Some(regex),
        }
    }
    /// The rule that decided, as approvals and `lh policy check` name it:
    /// `shell rule 3 "git push.*": ask`.
    pub fn describe(self, tool: &str) -> String {
        match self {
            Self::Unmatched => format!("no {tool} rule matches: ask"),
            Self::Every(verdict) => format!("{tool} rule for every call: {verdict}"),
            Self::Rule {
                number,
                regex,
                verdict,
            } => format!("{tool} rule {number} {regex:?}: {verdict}"),
        }
    }
}

impl Rules {
    /// What decides `text`: the last rule that matches.
    pub fn decide(&self, text: &str) -> Decided<'_> {
        let rules = match self {
            Self::Every(verdict) => return Decided::Every(verdict),
            Self::Each(rules) => rules,
        };
        let last = (rules.iter().enumerate().rev()).find(|(_, rule)| rule.compiled.is_match(text));

        last.map_or(Decided::Unmatched, |(index, rule)| Decided::Rule {
            number: index + 1,
            regex: &rule.regex,
            verdict: &rule.verdict,
        })
    }
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Each(rules) if rules.is_empty())
    }
    fn verdicts(&mut self) -> impl Iterator<Item = &mut Verdict> {
        let (every, each) = match self {
            Self::Every(verdict) => (Some(verdict), None),
            Self::Each(rules) => (None, Some(rules)),
        };
        let each = each.into_iter().flatten().map(|rule| &mut rule.verdict);

        every.into_iter().chain(each)
    }
    fn json(&self) -> String {
        let quote = |text: &str| serde_json::to_string(text).expect("a string encodes");
        match self {
            Self::Every(verdict) => verdict.json(),
            Self::Each(rules) => {
                let rules = rules
                    .iter()
                    .map(|rule| format!("{}: {}", quote(&rule.regex), rule.verdict.json()));
                format!("{{{}}}", rules.collect::<Vec<_>>().join(", "))
            }
        }
    }
}
impl Verdict {
    fn json(&self) -> String {
        match self {
            Self::Action(action) => serde_json::to_string(action),
            Self::Program(argv) => serde_json::to_string(&argv.words()),
        }
        .expect("a verdict encodes")
    }
}
impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Action(Action::Allow) => f.write_str("allow"),
            Self::Action(Action::Ask) => f.write_str("ask"),
            Self::Action(Action::Deny) => f.write_str("deny"),
            Self::Program(_) => write!(f, "program {}", self.json()),
        }
    }
}

/// `regex`, matching only the whole text. It compiles alone first: one that
/// closes the group around it fails there.
fn compile(regex: &str) -> Result<Regex> {
    if regex.len() > KEY_LIMIT {
        return Err(Error::new("RuleLimit").with(Fact::Detail("bytes", KEY_LIMIT.to_string())));
    }
    let build = |regex: &str| {
        RegexBuilder::new(regex)
            .size_limit(SIZE_LIMIT)
            .nest_limit(NEST_LIMIT)
            .build()
    };
    let invalid = |error: regex_lite::Error| {
        let because = text::prefix(&error.to_string(), 256).to_owned();
        Error::new("InvalidRule").with(Fact::Detail("because", because))
    };
    build(regex).map_err(invalid)?;
    build(&format!("^(?:{regex})$")).map_err(invalid)
}

/// Reads `"allow"`, `"ask"`, `"deny"`, or a program as an array of strings.
struct VerdictVisitor;
impl<'de> Visitor<'de> for VerdictVisitor {
    type Value = Verdict;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("\"allow\", \"ask\", \"deny\", or a program as an array of strings")
    }
    fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Verdict, E> {
        match text {
            "allow" => Ok(Verdict::Action(Action::Allow)),
            "ask" => Ok(Verdict::Action(Action::Ask)),
            "deny" => Ok(Verdict::Action(Action::Deny)),
            _ => Err(E::invalid_value(Unexpected::Str(text), &self)),
        }
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Verdict, A::Error> {
        let argv = Argv::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
        Ok(Verdict::Program(argv))
    }
}
impl<'de> Deserialize<'de> for Verdict {
    fn deserialize<D: de::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(VerdictVisitor)
    }
}
/// Reads one tool's rules: an object of regex to verdict, kept in file
/// order, or one verdict for every call. A key twice fails.
struct RulesVisitor;
impl<'de> Visitor<'de> for RulesVisitor {
    type Value = Rules;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an object of rules, each a regex and its action, or one action")
    }
    fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Rules, E> {
        Ok(Rules::Every(VerdictVisitor.visit_str(text)?))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Rules, A::Error> {
        Ok(Rules::Every(VerdictVisitor.visit_seq(seq)?))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Rules, A::Error> {
        let mut rules: Vec<Rule> = Vec::new();
        while let Some(regex) = map.next_key::<String>()? {
            if rules.iter().any(|rule| rule.regex == regex) {
                return Err(de::Error::custom(format!("duplicate rule {regex:?}")));
            }
            if rules.len() == RULES {
                let limit = Fact::Detail("rules", RULES.to_string());
                return Err(de::Error::custom(Error::new("RuleLimit").with(limit)));
            }
            let compiled = compile(&regex).map_err(de::Error::custom)?;
            rules.push(Rule {
                regex,
                compiled,
                verdict: map.next_value()?,
            });
        }
        Ok(Rules::Each(rules))
    }
}

/// Written as read, the rules in their order: a log keeps a policy so.
impl Serialize for Verdict {
    fn serialize<S: Serializer>(&self, encoder: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Action(action) => action.serialize(encoder),
            Self::Program(argv) => argv.serialize(encoder),
        }
    }
}

impl Serialize for Rules {
    fn serialize<S: Serializer>(&self, encoder: S) -> std::result::Result<S::Ok, S::Error> {
        let rules = match self {
            Self::Every(verdict) => return verdict.serialize(encoder),
            Self::Each(rules) => rules,
        };

        let mut map = encoder.serialize_map(Some(rules.len()))?;
        for rule in rules {
            map.serialize_entry(&rule.regex, &rule.verdict)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Rules {
    fn deserialize<D: de::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(RulesVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_is_per_call_and_only_resolves_ask() {
        for (approval, skip) in [
            (Some(Approval::AllowOnce), None),
            (Some(Approval::Deny), Some(Skip::Declined)),
            (Some(Approval::Cancelled), Some(Skip::NotRun)),
            (None, Some(Skip::ApprovalRequired)),
        ] {
            assert_eq!(skip_reason(Some(Action::Ask), approval).unwrap(), skip);
        }
        for action in [None, Some(Action::Allow), Some(Action::Deny)] {
            for approval in [Approval::AllowOnce, Approval::Deny, Approval::Cancelled] {
                let error = skip_reason(action, Some(approval)).unwrap_err();
                assert_eq!(error.name(), "InvalidApproval");
            }
        }
    }

    use lh_testkit::fuzz;
    /// The policy in `text`, as JSON.
    fn policy(text: &str) -> std::result::Result<Policy, serde_json::Error> {
        serde_json::from_str(text)
    }
    #[test]
    fn a_rule_that_names_a_server_decides_its_list_and_describe() {
        let rules = policy(r#"{"mcp": {"files": "deny", "git": "allow"}}"#).unwrap();
        // A list is decided on the server alone, a describe and a call on
        // server and tool: a rule for the server reaches no describe.
        assert!(rules.rules("mcp").decide("files").matched());
        assert!(rules.rules("mcp").decide("git").matched());
        assert!(!rules.rules("mcp").decide("other").matched());
        assert!(!rules.rules("mcp").decide("files read").matched());
        assert!(!rules.rules("mcp").decide("git log").matched());
        assert_eq!(
            rules.rules("mcp").decide("files").verdict().to_string(),
            "deny"
        );
        assert_eq!(
            rules.rules("mcp").decide("git").verdict().to_string(),
            "allow"
        );
        // A rule that names the tool reaches the describe and the call.
        let named = policy(r#"{"mcp": {"git .*": "ask"}}"#).unwrap();
        assert!(named.rules("mcp").decide("git log").matched());
        assert!(!named.rules("mcp").decide("git").matched());
    }

    /// What the shell rules of `policy` do with `command`, and which rule
    /// decided.
    fn shell(policy: &Policy, command: &str) -> (String, Option<usize>) {
        let decided = policy.rules("shell").decide(command);
        (decided.verdict().to_string(), decided.number())
    }
    /// A safe argument class: arguments free of shell metacharacters, as a regex.
    const SAFE: &str = r"( [^;&|<>$`()\n]*)?";
    /// `regex` as a JSON key.
    fn key(regex: &str) -> String {
        serde_json::to_string(regex).unwrap()
    }

    #[test]
    fn the_last_matching_rule_decides_in_file_order() {
        let (ls, push) = (
            key(&format!("(git|ls){SAFE}")),
            key(&format!("git push{SAFE}")),
        );
        let text = format!(
            r#"{{"shell": {{{ls}: "allow", {push}: "ask", "rm .*": "deny", "z": "allow"}}}}"#
        );
        let read = policy(&text).unwrap();
        for (command, verdict, rule) in [
            ("ls", "allow", Some(1)),
            ("git status --short", "allow", Some(1)),
            ("git push origin", "ask", Some(2)),
            ("rm -rf x", "deny", Some(3)),
            // Nothing matches: ask, by no rule.
            ("cargo test", "ask", None),
            ("ls; rm x", "ask", None),
            ("ls $(rm x)", "ask", None),
            ("git status\nrm x", "ask", None),
        ] {
            assert_eq!(shell(&read, command), (verdict.into(), rule), "{command:?}");
        }
        assert_eq!(
            read.rules("shell").decide("git push").describe("shell"),
            format!("shell rule 2 {:?}: ask", format!("git push{SAFE}"))
        );
        // Rules print as the file gives them, not sorted.
        assert_eq!(
            read.json(),
            format!(r#"{{"shell": {}}}"#, &text[10..text.len() - 1])
        );
        // Order is the file's: a later rule wins.
        let read = policy(r#"{"shell": {"z.*": "deny", "a.*|z.*": "allow"}}"#).unwrap();
        assert_eq!(shell(&read, "zed"), ("allow".into(), Some(2)));
        let read = policy(r#"{"shell": {"a.*|z.*": "allow", "z.*": "deny"}}"#).unwrap();
        assert_eq!(shell(&read, "zed"), ("deny".into(), Some(2)));
    }
    #[test]
    fn a_regex_matches_the_whole_text_and_no_newline_by_dot() {
        let policy = policy(r#"{"shell": {"a|b": "allow", "c.*": "deny", "(?s)d.*": "deny"}}"#);
        let policy = policy.unwrap();
        for (command, verdict) in [
            ("a", "allow"),
            ("b", "allow"),
            ("ab", "ask"),
            ("xa", "ask"),
            ("bx", "ask"),
            ("c x", "deny"),
            // `.` stops at a newline unless `(?s)` says otherwise.
            ("c\nx", "ask"),
            ("d\nx", "deny"),
        ] {
            assert_eq!(shell(&policy, command).0, verdict, "{command:?}");
        }
        // A regex that closes the group lh wraps it in fails alone.
        let error = super::tests::policy(r#"{"shell": {"a)|(b": "allow"}}"#).unwrap_err();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
    }
    #[test]
    fn one_action_decides_every_call_of_a_tool() {
        let policy = policy(r#"{"shell": "allow", "mcp": ["lh-policy", "-x"]}"#).unwrap();
        let every = shell(&policy, "rm -rf ~\nx $(y)");
        assert_eq!(every, ("allow".into(), Some(1)));
        let decided = policy.rules("mcp").decide("github get_me");
        let program = r#"program ["lh-policy","-x"]"#;
        assert_eq!(decided.verdict().to_string(), program);
        let described = decided.describe("mcp");
        assert_eq!((decided.number(), decided.regex()), (Some(1), None));
        assert_eq!(described, format!("mcp rule for every call: {program}"));
        let json = r#"{"mcp": ["lh-policy","-x"], "shell": "allow"}"#;
        assert_eq!(policy.json(), json);
        let empty = Policy::default();
        assert_eq!(shell(&empty, "ls"), ("ask".into(), None));
        let none = empty.rules("shell").decide("ls").describe("shell");
        assert_eq!(none, "no shell rule matches: ask");
        assert_eq!(empty.json(), "{}");

        // A tool is any name: a shell's, also of a profile this one starts.
        // One without rules is one it leaves out.
        let named = super::tests::policy(r#"{"db": {"select .*": "allow"}, "bash": {}}"#).unwrap();
        assert_eq!(named.tools().collect::<Vec<_>>(), ["db"]);
        assert_eq!(shell(&named, "ls"), ("ask".into(), None));
        assert!(named.rules("db").decide("select 1").matched());
    }
    #[test]
    fn a_policy_is_written_as_it_was_read_with_its_rules_in_their_order() {
        // A verdict for every call, a program for every call, and rules; one
        // of them an empty regex, which is a rule and no verdict for every call.
        let text = concat!(
            r#"{"db":["lh-policy","-x"],"mcp":"deny","#,
            r#""shell":{"z":"allow","a.*":["/bin/judge"],"":"ask"}}"#
        );
        let read = policy(text).unwrap();
        let written = serde_json::to_string(&read).unwrap();
        assert_eq!(written, text);
        assert_eq!(policy(&written).unwrap(), read);

        let shell = read.rules("shell");
        assert_eq!(shell.decide("").number(), Some(3));
        assert_eq!(shell.decide("").regex(), Some(""));
        assert_eq!(
            shell.decide("abc").verdict().to_string(),
            r#"program ["/bin/judge"]"#
        );
        assert!(!shell.decide("b").matched());
        assert_eq!(
            read.rules("mcp").decide("b"),
            Decided::Every(&Verdict::Action(Action::Deny))
        );

        let mut resolved = read.clone();
        let programs: Vec<String> = ["db", "mcp", "shell"]
            .iter()
            .flat_map(|tool| {
                resolved
                    .programs(tool)
                    .map(|argv| argv.line())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(programs, ["lh-policy -x", "/bin/judge"]);
    }
    #[test]
    fn bad_rules_fail_to_load() {
        for (text, error) in [
            (r#"{"shell": {"(": "allow"}}"#, "InvalidRule"),
            (r#"{"shell": {"a": "maybe"}}"#, "invalid value"),
            (r#"{"shell": {"a": []}}"#, "InvalidArgv"),
            (r#"{"shell": {"a": [""]}}"#, "InvalidArgv"),
            (r#"{"shell": "yes"}"#, "invalid value"),
            (r#"{"shell": 1}"#, "an object of rules"),
            (r#"{"my shell": "ask"}"#, "a policy's keys are tool names"),
            (r#"{"shell": {"a": "allow", "a": "deny"}}"#, "duplicate"),
        ] {
            let failed = policy(text).unwrap_err();
            assert!(failed.to_string().contains(error), "{text}: {failed}");
        }
        // The visitor itself refuses a key twice, whatever parser feeds it.
        let mut decoder = serde_json::Deserializer::from_str(r#"{"a": "allow", "a": "deny"}"#);
        let twice = Rules::deserialize(&mut decoder).unwrap_err();
        assert!(
            twice.to_string().contains("duplicate rule \"a\""),
            "{twice}"
        );
    }
    #[test]
    fn limits_bound_each_rule_and_each_tool() {
        let rules = |count: usize, regex: &dyn Fn(usize) -> String| {
            let keys = (0..count).map(|n| format!("{}: \"allow\"", key(&regex(n))));
            policy(&format!(
                r#"{{"shell": {{{}}}}}"#,
                keys.collect::<Vec<_>>().join(", ")
            ))
        };
        let numbered = |n: usize| format!("r{n}");
        assert!(rules(RULES, &numbered).is_ok());
        let long = |_| "a".repeat(KEY_LIMIT);
        assert!(rules(1, &long).is_ok());
        let longer = |_| "a".repeat(KEY_LIMIT + 1);
        let deep = |_| format!("{}a{}", "(".repeat(40), ")".repeat(40));
        let big = |_| "a{1000}{1000}".to_owned();
        for (read, name) in [
            (rules(RULES + 1, &numbered), "RuleLimit"),
            (rules(1, &longer), "RuleLimit"),
            (rules(1, &deep), "InvalidRule"),
            (rules(1, &big), "InvalidRule"),
        ] {
            let error = read.unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
        // The safe argument class fits, many times over.
        let safe = |n| format!("(git|ls|rg|cat|head|tail|wc|grep|x{n}){SAFE}");
        assert!(rules(RULES, &safe).is_ok());
    }
    /// Any pattern compiles or is refused, and any text then matches or not:
    /// none panics. Linear time is regex-lite's own guarantee, not this test's.
    #[test]
    fn regexes_never_panic_on_any_pattern_or_text() {
        fuzz!(300, |rng| {
            let parts = [
                "a", ".", "*", "+", "?", "(", ")", "|", "[", "]", "\\", "{2}", "^", "$", "(?s)",
                "\n",
            ];
            let regex: String = (0..rng.range(0..=12)).map(|_| *rng.pick(&parts)).collect();
            if let Ok(re) = compile(&regex) {
                let text: String = (0..rng.range(0..=64))
                    .map(|_| *rng.pick(&["a", "b", "\n"]))
                    .collect();
                let _ = re.is_match(&text);
            }
        });
    }
}
