//! Portable, checked tool execution values. Files and processes stay in the host.
use crate::argv::{Argv, InputMode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The tools lh has under any profile, beside the profile's shells: a tool
/// of any other name is a shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Builtin {
    Mcp,
    Agent,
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
    /// Deadline in seconds; `0` means no limit.
    pub timeout: u32,
    /// Configured maximum timeout in seconds; `0` means no limit.
    pub max_timeout: u32,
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
