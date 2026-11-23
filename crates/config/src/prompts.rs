//! The prompts a configuration gives: the system message and the tools'
//! descriptions built in, and the checks every prompt passes.
use lh_core::{
    conversation::PROMPT_LIMIT,
    error::{Error, Fact, Result},
    text,
};
use lh_yaml::{Limits, Value};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The built-in prompts, each of which a field may replace: unset, the one
/// built in applies, so a new version's prompts reach every config that
/// left them alone. The compaction prompts are the engine's, not these.
pub const INSTRUCTIONS: &str = include_str!("prompts/instructions.md");
pub const SHELL: &str = include_str!("prompts/shell.md");
pub const SHELL_STDIN: &str = include_str!("prompts/shell_stdin.md");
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
    /// The tools' own descriptions: a shell's by its name, and the
    /// built-in one for a shell that is not here.
    pub shells: BTreeMap<String, String>,
    pub mcp: String,
    pub agent: String,
    /// What the description of the first tool that `load`s adds of the mounts:
    /// their names and each skill's file and description, read with the rest;
    /// empty without mounts.
    pub mounts: String,
}
impl Prompts {
    /// Refuse a prompt too long or holding NUL, and a compaction that asks
    /// for nothing or does not say how to go on.
    pub fn check(&self) -> Result<()> {
        let own = [
            ("rules", &self.instructions),
            ("compact", &self.compact),
            ("tool_descriptions", &self.mcp),
            ("tool_descriptions", &self.agent),
            ("mounts", &self.mounts),
        ];
        let shells = self.shells.values().map(|text| ("shells", text));

        for (field, text) in own.into_iter().chain(shells) {
            if text.len() > PROMPT_LIMIT || text.contains('\0') {
                return Err(Error::new("InvalidPrompt").field(field));
            }
        }
        if self.compact.trim().is_empty() {
            return Err(Error::new("InvalidPrompt").field("compact"));
        }
        Ok(())
    }
}

/// Bytes of a `SKILL.md` read for its front matter.
pub const SKILL_HEAD: usize = 8 * 1024;
/// Bytes of what the mounts add to a tool's description: past it, the
/// configuration is refused rather than any skill left out.
pub const MOUNTED_LIMIT: usize = 64 * 1024;

/// Parse and normalize a one-line YAML string description (skill or profile),
/// rejecting plain non-string scalars (`null`, `~`, booleans, numbers), empty
/// text, over-long text, or control/bidi characters.
pub(crate) fn parse_description(value: &Value) -> Option<String> {
    let Value::Scalar { text, plain } = value else {
        return None;
    };
    if *plain
        && (matches!(text.as_str(), "null" | "~" | "true" | "false") || text.parse::<f64>().is_ok())
    {
        return None;
    }
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text::valid_description(&line).then_some(line)
}

/// The `description` of the YAML front matter that `head`, a `SKILL.md`'s
/// start, opens with, on one line: what the model reads to choose the skill.
pub fn description(head: &[u8]) -> Result<Option<String>> {
    let invalid = || Error::new("InvalidSkill");
    // The head may end inside a character the front matter never reaches.
    let head = match std::str::from_utf8(head) {
        Ok(head) => head,
        Err(error) => std::str::from_utf8(&head[..error.valid_up_to()]).map_err(|_| invalid())?,
    };
    let head = head.strip_prefix('\u{feff}').unwrap_or(head);
    let Some(rest) = head
        .strip_prefix("---\n")
        .or_else(|| head.strip_prefix("---\r\n"))
    else {
        return Ok(None);
    };
    let end: usize = rest
        .split_inclusive('\n')
        .take_while(|line| !matches!(*line, "---\n" | "---\r\n" | "---"))
        .map(str::len)
        .sum();
    if end == rest.len() {
        return Ok(None);
    }
    let Ok(front) = lh_yaml::read(&rest[..end], &Limits::default()) else {
        return Ok(None);
    };
    let Value::Map(members) = &front.value else {
        return Ok(None);
    };
    let Some((_, description)) = members
        .iter()
        .find(|(key, _)| crate::tree::scalar(key) == Some("description"))
    else {
        return Ok(None);
    };
    parse_description(&description.value)
        .map(Some)
        .ok_or_else(invalid)
}

/// What the mounts add to a tool's description: their names, then each
/// skill's `SKILL.md`, as `load` spells it, and its description. Empty
/// without mounts.
pub fn mounted(names: &[&str], skills: &[(String, String)]) -> Result<String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut text = format!("Mounts for `load` as MOUNT/PATH: {}.", names.join(", "));
    if !skills.is_empty() {
        text += "\nSkills (load the file before a task it covers; paths inside one are relative to its directory):";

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

/// What `load` with `/` lists: the names this session may read, which can be
/// fewer than the mounts its profile names.
pub(crate) const READABLE: &str = "`load` with `/` lists what this session may read.";

/// The mounts a tool's description names, then the note that `load` with `/`
/// lists what this session may read: a session's grant can be narrower than
/// its profile's mounts, so the names are not a promise that this one may
/// read them all.
pub(crate) fn readable(mounted: &str) -> String {
    match mounted.trim_end() {
        "" => String::new(),
        text => format!("{text}\n\n{READABLE}"),
    }
}

/// What `mounted` carries for a profile without a shell: the mount names
/// alone, without skills or the `/` listing that only a shell's bare `load`
/// can read.
pub(crate) fn mounts_only(mounted: &str) -> &str {
    mounted.lines().next().unwrap_or("").trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_needs_whole_fences_and_may_start_with_one_bom() {
        for head in [
            "---",
            "---\nname: plain",
            "---\nname: plain\n---\n",
            "---\ndescription: Not fenced.\n---oops\n",
            "---oops\ndescription: Not front matter.\n---\n",
            "---\nname: [unfinished\n---\n",
            "\u{feff}\u{feff}---\ndescription: Not one BOM.\n---\n",
        ] {
            assert_eq!(description(head.as_bytes()).unwrap(), None, "{head:?}");
        }
        for head in [
            "---\ndescription: >\n  Plans a\n  task.\n---\n",
            "\u{feff}---\r\ndescription: >\r\n  Plans a\r\n  task.\r\n---\r\n",
            "---\ndescription: Plans a task.\n---",
        ] {
            assert_eq!(
                description(head.as_bytes()).unwrap().as_deref(),
                Some("Plans a task.")
            );
        }
        assert!(description(b"---\ndescription: []\n---\n").is_err());
    }

    #[test]
    fn readable_names_the_session_list_after_the_mounts() {
        assert_eq!(readable(""), "");
        assert_eq!(
            readable("Mounts for `load` as MOUNT/PATH: docs.\n"),
            format!("Mounts for `load` as MOUNT/PATH: docs.\n\n{READABLE}")
        );
        assert_eq!(mounts_only(""), "");
        assert_eq!(
            mounts_only("Mounts for `load` as MOUNT/PATH: docs.\nSkills:\n- docs/a/SKILL.md: A."),
            "Mounts for `load` as MOUNT/PATH: docs."
        );
    }

    #[test]
    fn catalog_size_boundary_and_optional_descriptions() {
        let base = mounted(&["skills"], &[("skills/a.md".into(), "x".into())]).unwrap();
        let description = "x".repeat(MOUNTED_LIMIT - base.len() + 1);
        assert_eq!(
            mounted(&["skills"], &[("skills/a.md".into(), description.clone())])
                .unwrap()
                .len(),
            MOUNTED_LIMIT
        );
        assert_eq!(
            mounted(&["skills"], &[("skills/a.md".into(), description + "x")])
                .unwrap_err()
                .name(),
            "SkillLimit"
        );
        assert_eq!(self::description(b"plain file").unwrap(), None);
        assert_eq!(self::description(b"---\nname: plain\n---\n").unwrap(), None);
        assert!(self::description(b"---\ndescription: []\n---\n").is_err());
        let boundary = format!("---\ndescription: {}\n---\n", "x".repeat(1024));
        assert_eq!(
            self::description(boundary.as_bytes())
                .unwrap()
                .unwrap()
                .len(),
            1024
        );
    }
}
