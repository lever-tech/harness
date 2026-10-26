//! The user's policy: for each tool, rules whose regex matches the whole text
//! of a call. The last rule that matches decides; a call no rule matches
//! asks. A rule may name a program that decides. This gate is not a sandbox.
use crate::{
    cancel::Flag,
    clock::Clock,
    conversation::{REASON_LIMIT, Skip, Status},
    error::{Error, Fact, Result},
    executor::{self, Argv, Streams},
    file::{self, Directory, Open},
    text,
};
use regex_lite::{Regex, RegexBuilder};
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, SeqAccess, Unexpected, Visitor},
};
use serde_json::Value;
use std::{
    ffi::OsString,
    fmt,
    io::{Seek, Write},
    process::Command,
    time::Duration,
};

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
pub const KEY_LIMIT: usize = 4096;
/// Bytes one compiled regex may take, and how deeply its groups may nest.
pub const SIZE_LIMIT: usize = 256 * 1024;
pub const NEST_LIMIT: u32 = 32;
/// How long a program rule may take to decide.
pub const PROGRAM_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes of a program's stderr lh reads; past them, it asks.
const STDERR_LIMIT: usize = 64 * 1024;

/// The rules for each tool. A tool it leaves out asks for every call.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Policy {
    pub shell: Rules,
    pub mcp: Rules,
    pub agent: Rules,
}
impl Policy {
    /// The rules of the tool `name`: `shell`, `mcp` or `agent`.
    pub fn rules(&self, name: &str) -> Option<&Rules> {
        match name {
            "shell" => Some(&self.shell),
            "mcp" => Some(&self.mcp),
            "agent" => Some(&self.agent),
            _ => None,
        }
    }
    /// The program rules, whose paths a config resolves.
    pub fn programs(&mut self) -> impl Iterator<Item = &mut Argv> {
        let rules = self.shell.0.iter_mut().chain(&mut self.mcp.0);
        rules
            .chain(&mut self.agent.0)
            .filter_map(|rule| match &mut rule.verdict {
                Verdict::Program(argv) => Some(argv),
                Verdict::Action(_) => None,
            })
    }
    /// As JSON, each tool's rules in the order lh read them; `serde_json`
    /// would sort them.
    pub fn json(&self) -> String {
        let tools = [
            ("shell", &self.shell),
            ("mcp", &self.mcp),
            ("agent", &self.agent),
        ];
        let tools = tools.iter().filter(|(_, rules)| !rules.0.is_empty());
        let tools = tools.map(|(name, rules)| format!("{name:?}: {}", rules.json()));
        format!("{{{}}}", tools.collect::<Vec<_>>().join(", "))
    }
}

/// One tool's rules, in the order the file gives them.
#[derive(Clone, Debug, Default)]
pub struct Rules(Vec<Rule>);
/// One rule: a regex that must match the whole text, and what to do then.
/// Without a regex, it is the one rule for every call of its tool.
#[derive(Clone, Debug)]
pub struct Rule {
    pub regex: Option<String>,
    compiled: Option<Regex>,
    pub verdict: Verdict,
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

impl Rules {
    /// The rule that decides `text`: the last that matches, with its number
    /// from 1.
    pub fn decide(&self, text: &str) -> Option<(usize, &Rule)> {
        (self.0.iter().enumerate().rev())
            .find(|(_, rule)| rule.compiled.as_ref().is_none_or(|re| re.is_match(text)))
            .map(|(index, rule)| (index + 1, rule))
    }
    /// What `decide` found does: a call no rule matches asks.
    pub fn verdict(decided: Option<(usize, &Rule)>) -> &Verdict {
        decided.map_or(&ASK, |(_, rule)| &rule.verdict)
    }
    fn json(&self) -> String {
        let quote = |text: &str| serde_json::to_string(text).expect("a string encodes");
        match self.0.as_slice() {
            [
                Rule {
                    regex: None,
                    verdict,
                    ..
                },
            ] => verdict.json(),
            rules => {
                let rules = rules.iter().map(|rule| {
                    let regex = rule.regex.as_deref().unwrap_or_default();
                    format!("{}: {}", quote(regex), rule.verdict.json())
                });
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

/// The rule that decided, as approvals and `lh policy check` name it:
/// `shell rule 3 "git push.*": ask`.
pub fn describe(tool: &str, decided: Option<(usize, &Rule)>) -> String {
    match decided {
        None => format!("no {tool} rule matches: ask"),
        Some((
            _,
            Rule {
                regex: None,
                verdict,
                ..
            },
        )) => {
            format!("{tool} rule for every call: {verdict}")
        }
        Some((number, rule)) => {
            let regex = rule.regex.as_deref().unwrap_or_default();
            format!("{tool} rule {number} {regex:?}: {}", rule.verdict)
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
        Ok(Rules::every(VerdictVisitor.visit_str(text)?))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Rules, A::Error> {
        Ok(Rules::every(VerdictVisitor.visit_seq(seq)?))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Rules, A::Error> {
        let mut rules: Vec<Rule> = Vec::new();
        while let Some(regex) = map.next_key::<String>()? {
            if rules.iter().any(|rule| rule.regex.as_ref() == Some(&regex)) {
                return Err(de::Error::custom(format!("duplicate rule {regex:?}")));
            }
            if rules.len() == RULES {
                let limit = Fact::Detail("rules", RULES.to_string());
                return Err(de::Error::custom(Error::new("RuleLimit").with(limit)));
            }
            let compiled = compile(&regex).map_err(de::Error::custom)?;
            rules.push(Rule {
                regex: Some(regex),
                compiled: Some(compiled),
                verdict: map.next_value()?,
            });
        }
        Ok(Rules(rules))
    }
}
impl Rules {
    fn every(verdict: Verdict) -> Self {
        Self(vec![Rule {
            regex: None,
            compiled: None,
            verdict,
        }])
    }
}
impl<'de> Deserialize<'de> for Rules {
    fn deserialize<D: de::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(RulesVisitor)
    }
}

/// What a program rule decided about one call, and why when it did not
/// allow it: the program's reason for a deny, else lh's for an ask.
pub struct Ruling {
    pub action: Action,
    pub why: Option<String>,
}
/// Asks `program` about a call: `input` on its stdin, in `dir` with only
/// `variables`. Exit 0 allows and 2 denies, with the start of stderr as the
/// reason; anything else asks, as does a program that does not start, dies,
/// or takes longer than `PROGRAM_TIMEOUT`. Its stdout is ignored.
pub fn consult(
    program: &Argv,
    input: &Value,
    (dir, variables): (&Directory, &[(OsString, OsString)]),
    flag: &Flag,
    clock: &Clock,
) -> Result<Ruling> {
    // Bounded upstream: a call's arguments are at most ARGUMENT_LIMIT bytes.
    // Stdin is a file, so a program that reads none of it is never waited
    // on; it is gone from the directory before the program starts.
    let name = format!("policy-{}.json", file::random()?);
    let mut stdin = dir.file(&name, Open::New)?;
    let written = (serde_json::to_writer(&mut stdin, input).map_err(Error::from)).and_then(|()| {
        stdin
            .flush()
            .and_then(|()| stdin.rewind())
            .map_err(Error::from)
    });
    dir.remove(&name)?;
    written?;
    let mut command = Command::new(&program.program);
    command
        .args(&program.args)
        .current_dir(dir.path())
        .env_clear()
        .envs(variables.iter().cloned());
    let run = executor::supervise(
        (command, Some(stdin)),
        Streams::Stderr,
        &mut std::io::sink(),
        (STDERR_LIMIT, 4 * REASON_LIMIT),
        PROGRAM_TIMEOUT,
        flag,
        clock,
    )?;
    let ask = |why: String| Ruling {
        action: Action::Ask,
        why: Some(format!("its program {why}")),
    };
    let code = run.exit.and_then(|exit| exit.code());
    Ok(match (run.status, code) {
        (Status::Exited, Some(0)) => Ruling {
            action: Action::Allow,
            why: None,
        },
        (Status::Exited, Some(2)) => {
            // A log holds no NUL, so the reason holds none either.
            let reason = String::from_utf8_lossy(&run.head).replace('\0', "\u{fffd}");
            let reason = text::prefix(reason.trim(), REASON_LIMIT).trim_end();
            Ruling {
                action: Action::Deny,
                why: (!reason.is_empty()).then(|| reason.into()),
            }
        }
        (Status::Exited, Some(code)) => ask(format!("exited {code}")),
        (Status::Cancelled, _) => return Err(Error::new("Cancelled")),
        (Status::Timeout, _) => ask(format!(
            "did not decide within {}s",
            PROGRAM_TIMEOUT.as_secs()
        )),
        (Status::Limit, _) => ask(format!(
            "wrote more than {} KiB to stderr",
            STDERR_LIMIT / 1024
        )),
        (Status::Failed, _) if run.spawn_error.is_some() => ask(format!(
            "{} did not start: {}",
            program.program.display(),
            run.spawn_error.unwrap_or_default()
        )),
        _ => ask("died".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cancel::Flag,
        test_support::{fuzz, tempdir},
    };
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

    /// The policy in `text`, read as a config reads it.
    fn policy(text: &str) -> Result<Policy> {
        crate::yaml::document(text.as_bytes())
    }
    /// What the shell rules of `policy` do with `command`, and which rule
    /// decided.
    fn shell(policy: &Policy, command: &str) -> (String, Option<usize>) {
        let decided = policy.shell.decide(command);
        (Rules::verdict(decided).to_string(), decided.map(|(n, _)| n))
    }
    /// USAGE.md's safe argument class, as a regex.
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
            describe("shell", read.shell.decide("git push")),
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
        assert_eq!(
            shell(&policy, "rm -rf ~\nx $(y)"),
            ("allow".into(), Some(1))
        );
        let decided = policy.mcp.decide("github get_me");
        assert_eq!(
            Rules::verdict(decided).to_string(),
            r#"program ["lh-policy","-x"]"#
        );
        assert_eq!(
            describe("mcp", decided),
            r#"mcp rule for every call: program ["lh-policy","-x"]"#
        );
        assert_eq!(
            policy.json(),
            r#"{"shell": "allow", "mcp": ["lh-policy","-x"]}"#
        );
        let empty = Policy::default();
        assert_eq!(shell(&empty, "ls"), ("ask".into(), None));
        assert_eq!(
            describe("shell", empty.shell.decide("ls")),
            "no shell rule matches: ask"
        );
        assert_eq!(empty.json(), "{}");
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
            (r#"{"browser": "ask"}"#, "unknown field `browser`"),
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
        // One rule a line: a key may be as long as `KEY_LIMIT` allows, which
        // a flow mapping reads as an implicit key and so refuses.
        let rules = |count: usize, regex: &dyn Fn(usize) -> String| {
            let mut text = String::from("shell:\n");
            for n in 0..count {
                let key = serde_json::to_string(&regex(n)).unwrap();
                text += &format!("  {key}: allow\n");
            }
            policy(&text)
        };
        let numbered = |n: usize| format!("r{n}");
        assert!(rules(RULES, &numbered).is_ok());
        let error = rules(RULES + 1, &numbered).unwrap_err();
        assert!(error.to_string().contains("RuleLimit"), "{error}");
        // A key past `KEY_LIMIT`: YAML reads an implicit key only up to 1024
        // characters, so a rule this long is written in the explicit form.
        let key = serde_json::to_string(&"a".repeat(KEY_LIMIT + 1)).unwrap();
        let error = policy(&format!("shell:\n  ? {key}\n  : allow\n")).unwrap_err();
        assert!(error.to_string().contains("RuleLimit"), "{error}");
        let deep = |_| format!("{}a{}", "(".repeat(40), ")".repeat(40));
        let error = rules(1, &deep).unwrap_err();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
        let big = |_| "a{1000}{1000}".to_owned();
        let error = rules(1, &big).unwrap_err();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
        // USAGE.md's safe argument class fits, many times over.
        let safe = |n| format!("(git|ls|rg|cat|head|tail|wc|grep|x{n}){SAFE}");
        assert!(rules(RULES, &safe).is_ok());
    }
    #[test]
    fn regexes_never_panic_and_match_in_linear_time() {
        fuzz(300, |rng| {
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

    /// A program rule running `script` with `sh`, and the session-like
    /// directory it runs in.
    fn consulted(script: &str, clock: &Clock) -> Ruling {
        let dir = tempdir();
        let program = Argv::try_from(["/bin/sh", "-c", script].map(String::from).to_vec());
        let input = serde_json::json!({"tool": "shell", "text": "ls", "profile": "fixture"});
        let variables = [("PATH".into(), "/bin:/usr/bin".into())];
        let open = Directory::open(dir.path()).unwrap();
        let ruling = consult(
            &program.unwrap(),
            &input,
            (&open, &variables),
            &Flag::default(),
            clock,
        );
        // The input is gone before the program starts.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        ruling.unwrap()
    }
    #[test]
    fn a_program_rule_decides_by_its_exit() {
        let clock = Clock::test(None);
        let ruling = consulted(
            r#"read -r line; case $line in *'"text":"ls"'*) exit 0;; esac; exit 1"#,
            &clock,
        );
        assert_eq!((ruling.action, ruling.why), (Action::Allow, None));
        let reason = "x".repeat(2000);
        let ruling = consulted(&format!("echo out; echo '  {reason}' >&2; exit 2"), &clock);
        assert_eq!(ruling.action, Action::Deny);
        // The reason is the first KiB of stderr, trimmed.
        assert_eq!(ruling.why.unwrap(), "x".repeat(REASON_LIMIT - 2));
        let ruling = consulted("exit 2", &clock);
        assert_eq!((ruling.action, ruling.why), (Action::Deny, None));
        let ruling = consulted(r"printf 'a\000b' >&2; exit 2", &clock);
        assert_eq!(ruling.why.unwrap(), "a\u{fffd}b");
        let ruling = consulted("exit 1", &clock);
        assert_eq!(ruling.action, Action::Ask);
        assert_eq!(ruling.why.unwrap(), "its program exited 1");
        let ruling = consulted("kill -KILL $$", &clock);
        assert_eq!(
            (ruling.action, ruling.why.unwrap().as_str()),
            (Action::Ask, "its program died")
        );
        let missing = Argv::try_from(vec!["/nonexistent/lh-policy".to_owned()]).unwrap();
        let dir = tempdir();
        let open = Directory::open(dir.path()).unwrap();
        let ruling = consult(
            &missing,
            &Value::Null,
            (&open, &[]),
            &Flag::default(),
            &clock,
        )
        .unwrap();
        assert_eq!(ruling.action, Action::Ask);
        assert!(
            ruling
                .why
                .unwrap()
                .contains("/nonexistent/lh-policy did not start")
        );
    }
    #[test]
    fn a_program_that_takes_too_long_asks() {
        // The program moves the test clock past the limit, then spins in the
        // shell: it looks nothing up, so no host's PATH decides the outcome.
        let dir = tempdir();
        let file = dir.path().join("clock");
        let clock = Clock::test(Some(file.clone()));
        let late = format!(
            "echo {} > '{}'; while :; do :; done",
            PROGRAM_TIMEOUT.as_millis() + 1000,
            file.display()
        );
        let ruling = consulted(&late, &clock);
        assert_eq!(ruling.action, Action::Ask);
        assert_eq!(ruling.why.unwrap(), "its program did not decide within 10s");
    }
}
