//! Portable, checked tool execution values. Files and processes stay in the host.
use crate::argv::{Argv, InputMode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

/// The tools lh has under any profile, beside the profile's shells: a tool
/// of any other name is a shell.
///
/// They are in the order of their names, which is the order a map keyed by
/// them is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Builtin {
    Agent,
    Mcp,
}
impl Builtin {
    pub const ALL: [Self; 2] = [Self::Mcp, Self::Agent];
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Agent => "agent",
        }
    }
    /// The one `name` is the name of.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }
}

/// How long a shell's call may run: some whole seconds, or as long as it
/// takes. A config and a call write the second as `0`, and so do the
/// conversions to and from a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timeout {
    Unlimited,
    Seconds(NonZeroU32),
}
impl Timeout {
    /// Whether a call may run for `asked` where `self` is the most one
    /// may: no limit is within no other.
    pub fn allows(self, asked: Self) -> bool {
        match (self, asked) {
            (Self::Unlimited, _) => true,
            (Self::Seconds(_), Self::Unlimited) => false,
            (Self::Seconds(most), Self::Seconds(asked)) => asked <= most,
        }
    }
    /// The time after which a call is stopped, when there is one.
    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::Unlimited => None,
            Self::Seconds(seconds) => Some(Duration::from_secs(seconds.get().into())),
        }
    }
}
impl From<u32> for Timeout {
    fn from(seconds: u32) -> Self {
        NonZeroU32::new(seconds).map_or(Self::Unlimited, Self::Seconds)
    }
}
impl From<Timeout> for u32 {
    fn from(timeout: Timeout) -> Self {
        match timeout {
            Timeout::Unlimited => 0,
            Timeout::Seconds(seconds) => seconds.get(),
        }
    }
}

/// One shell call, decoded before policy runs. It and the turn's variables
/// stay fixed while awaiting approval.
#[derive(Clone)]
pub struct ShellCall {
    pub tool_call_id: String,
    /// The shell called, by the name of its tool: the one its rules are of.
    pub name: String,
    pub command: Option<String>,
    /// What the command runs through: the command is its last argument, as
    /// `input` says, and it is never parsed here.
    pub shell: Argv,
    /// The directory the command runs in; the host's own when it names none.
    pub cwd: Option<PathBuf>,
    /// Where the command goes: the launcher's last argument, or its stdin.
    pub input: InputMode,
    /// Variables the command gets besides lh's own.
    pub env: BTreeMap<String, String>,
    /// How long it may run.
    pub timeout: Timeout,
    /// The most a call of its shell may ask for.
    pub max_timeout: Timeout,
    /// Stdout is a file for the model to look at, and stderr the text.
    pub view: bool,
    /// What stdin reads: stored outputs, attachments or mounted files, in
    /// order; without any, stdin is empty. The host opens them when the call
    /// runs.
    pub load: Vec<String>,
    /// The name the output is stored under; the model then reads only its size.
    pub store: Option<String>,
    /// Bytes of the call's output the model reads at most.
    pub output_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_is_written_as_its_seconds_and_no_limit_as_zero() {
        for seconds in [0, 1, 60, u32::MAX] {
            assert_eq!(u32::from(Timeout::from(seconds)), seconds);
        }
        assert_eq!(Timeout::from(0), Timeout::Unlimited);
        assert_eq!(Timeout::from(0).duration(), None);
        assert_eq!(Timeout::from(90).duration(), Some(Duration::from_secs(90)));
    }

    #[test]
    fn the_most_a_call_may_ask_for_allows_what_is_within_it() {
        let (none, short, long) = (Timeout::Unlimited, Timeout::from(5), Timeout::from(60));

        // With no most, a call asks for what it likes, no limit too.
        assert!(none.allows(none) && none.allows(short) && none.allows(long));
        // With one, a call asks for that or less, and never for no limit.
        assert!(long.allows(short) && long.allows(long));
        assert!(!short.allows(long) && !short.allows(none) && !long.allows(none));
    }

    #[test]
    fn a_tool_of_any_other_name_is_none_of_lhs_own() {
        for tool in Builtin::ALL {
            assert_eq!(Builtin::named(tool.name()), Some(tool));
        }
        assert_eq!(Builtin::named("shell"), None);
        assert_eq!(Builtin::named("Mcp"), None);
    }
}
