//! The prompts a configuration gives: the system message and the tools'
//! descriptions built in, and the checks every prompt passes.
use crate::yaml;
use lh_core::{
    conversation::PROMPT_LIMIT,
    error::{Error, Fact, Result},
    text,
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
    /// What the shell tool's description adds of the mounts: their names and
    /// each skill's file and description, read with the rest; empty without
    /// mounts.
    pub mounts: String,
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
            ("mounts", &self.mounts),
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

/// Bytes of a `SKILL.md` read for its front matter.
pub const SKILL_HEAD: usize = 8 * 1024;
/// Characters of a skill's description, as Agent Skills bounds it.
const DESCRIPTION_LIMIT: usize = 1024;
/// Bytes of what the mounts add to the shell tool's description: past it,
/// the configuration is refused rather than any skill left out.
pub const MOUNTED_LIMIT: usize = 64 * 1024;

/// The `description` of the YAML front matter that `head`, a `SKILL.md`'s
/// start, opens with, on one line: what the model reads to choose the skill.
pub fn description(head: &[u8]) -> Result<String> {
    let invalid = || Error::new("InvalidSkill");
    // The head may end inside a character the front matter never reaches.
    let head = match std::str::from_utf8(head) {
        Ok(head) => head,
        Err(error) => std::str::from_utf8(&head[..error.valid_up_to()]).map_err(|_| invalid())?,
    };
    let rest = (head.strip_prefix("---\n"))
        .or_else(|| head.strip_prefix("---\r\n"))
        .ok_or_else(invalid)?;
    let end = rest.find("\n---").ok_or_else(invalid)?;
    let front = yaml::value(&rest.as_bytes()[..end])?;
    let description = (front.get("description"))
        .and_then(yaml::Value::as_str)
        .ok_or_else(invalid)?;
    let line = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() || line.chars().count() > DESCRIPTION_LIMIT || line.chars().any(text::moves)
    {
        return Err(invalid());
    }
    Ok(line)
}

/// What the mounts add to the shell tool's description: their names, then
/// each skill's `SKILL.md`, as `load` spells it, and its description. Empty
/// without mounts.
pub fn mounted(names: &[&str], skills: &[(String, String)]) -> Result<String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut text = format!("Mounts for `load` as MOUNT/PATH: {}.", names.join(", "));
    if !skills.is_empty() {
        text += "\nSkills (load the file before a task it covers):";

        for (path, description) in skills {
            text += &format!("\n- {path}: {description}");
        }
    }
    if text.len() > MOUNTED_LIMIT {
        let limit = Fact::Detail("bytes", MOUNTED_LIMIT.to_string());
        return Err(Error::new("SkillLimit").with(limit));
    }
    Ok(text)
}
