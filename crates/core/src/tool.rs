//! Portable, checked tool execution values. Files and processes stay in the host.
use crate::argv::{Argv, InputMode};
use std::collections::BTreeMap;
use std::path::PathBuf;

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
