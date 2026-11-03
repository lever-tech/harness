//! Portable, checked tool execution values. Files and processes stay in the host.
use crate::argv::Argv;

/// One shell call, decoded before policy runs. It and the turn's variables
/// stay fixed while awaiting approval.
#[derive(Clone)]
pub struct ShellCall {
    pub tool_call_id: String,
    pub command: String,
    /// What the command runs through: it is the last argument, never
    /// parsed here.
    pub environment: Argv,
    pub timeout: u32,
    /// Stdout is a file for the model to look at, and stderr the text.
    pub view: bool,
    /// The name of the saved output that is stdin; without one, stdin is
    /// empty. The host opens it when the call runs.
    pub input: Option<String>,
    /// The name the output is saved under; the model then reads only its size.
    pub output: Option<String>,
}
