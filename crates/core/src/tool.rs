//! Portable, checked tool execution values. Files and processes stay in the host.
use crate::argv::Argv;

/// One shell call, decoded before policy runs. It and the turn's variables
/// stay fixed while awaiting approval.
#[derive(Clone)]
pub struct ShellCall {
    pub tool_call_id: String,
    /// The shell called, by the name of its tool: the one its rules are of.
    pub name: String,
    pub command: Option<String>,
    /// What the command runs through: it is the last argument, never
    /// parsed here.
    pub shell: Argv,
    pub timeout: u32,
    /// Stdout is a file for the model to look at, and stderr the text.
    pub view: bool,
    /// What stdin reads: a stored output, an attachment or a mounted file;
    /// without one, stdin is empty. The host opens it when the call runs.
    pub load: Option<String>,
    /// The name the output is stored under; the model then reads only its size.
    pub store: Option<String>,
}
