//! The prompts a configuration gives: the system message and the tools'
//! descriptions built in, and the checks every prompt passes.
use lh_core::{
    conversation::PROMPT_LIMIT,
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};

/// The built-in prompts, each of which a field may replace: unset, the one
/// built in applies, so a new version's prompts reach every config that
/// left them alone. The compaction prompts are the engine's, not these.
pub const INSTRUCTIONS: &str = include_str!("prompts/instructions.md");
pub const SHELL: &str = include_str!("prompts/shell.md");
pub const MCP: &str = include_str!("prompts/mcp.md");
pub const AGENT: &str = include_str!("prompts/agent.md");

/// The prompts, each from the files its field names, else built in: the
/// host reads the files.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompts {
    /// The system message.
    pub instructions: String,
    pub compact: String,
    pub resume: String,
    /// The tools' own descriptions.
    pub shell: String,
    pub mcp: String,
    pub agent: String,
}
impl Prompts {
    /// Refuse a prompt too long or holding NUL, and a compaction that asks
    /// for nothing or does not say how to go on.
    pub fn check(&self) -> Result<()> {
        for (field, text) in [
            ("rules", &self.instructions),
            ("compact", &self.compact),
            ("resume", &self.resume),
            ("shell", &self.shell),
            ("mcp", &self.mcp),
            ("agent", &self.agent),
        ] {
            if text.len() > PROMPT_LIMIT || text.contains('\0') {
                return Err(Error::new("InvalidPrompt").field(field));
            }
        }
        // A compaction must ask for something, and say how to go on.
        for (field, text) in [("compact", &self.compact), ("resume", &self.resume)] {
            if text.trim().is_empty() {
                return Err(Error::new("InvalidPrompt").field(field));
            }
        }
        Ok(())
    }
}
