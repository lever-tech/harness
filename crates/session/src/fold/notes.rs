//! What a conversation is told of what its session works with.
//!
//! No tool's description says where a shell's commands run, which MCP
//! servers there are or which profiles a child may run with: a description
//! is its profile's alone. A note says it in the conversation, a user
//! message nobody sent: all of it where a context begins, and what changed
//! since it was said. What a context says is what its notes told, so an
//! edit or a rewind that drops a note leaves it to be said again.
use super::State;
use crate::record::Source;
use lh_core::{argv::Shell, conversation::told, tool::Builtin};
use std::collections::BTreeMap;

/// What a note says of the shell `shell`: how it shows itself, and the
/// names of the variables it adds. A value is never said, as it may hold a
/// credential; the names are, so that a shell changed in nothing else is
/// noticed and said too.
fn shown(shell: &Shell) -> String {
    // The directory is told whole: a fold knows no host's home.
    let mut line = shell.display(None);

    if !shell.env.is_empty() {
        let names: Vec<&str> = (shell.env.keys()).map(String::as_str).collect();

        line.push_str(&format!(" (env: {})", names.join(", ")));
    }

    line
}

impl State {
    /// What the conversation has of the tool `tool`, `mcp` or `agent`: the
    /// servers or the profiles its grant holds, but for those the person
    /// turned off.
    pub fn has(&self, tool: Builtin) -> Option<Vec<&str>> {
        let held = self.grant.as_ref()?.held(tool);
        let on = |name: &&str| !self.off(tool, name);

        Some(held.into_iter().filter(on).collect())
    }

    /// Whether the person turned `name` of `tool` off for this conversation.
    pub fn off(&self, tool: Builtin, name: &str) -> bool {
        let settings = self.settings.as_ref();

        settings.is_some_and(|settings| settings.off(tool, name))
    }

    /// What the session works with now that no description says, by the
    /// tool it is of, for each tool the frame offers: what a shell's
    /// commands run through and where, and the MCP servers and the
    /// profiles for an agent that the conversation has.
    fn standing(&self) -> Vec<(&str, String)> {
        let tools = self.frame().into_iter().flat_map(|frame| &frame.tools);
        let names = tools.filter_map(|tool| tool["name"].as_str());
        let listed = |names: Vec<&str>| match names.as_slice() {
            [] => "none".into(),
            names => names.join(", "),
        };

        let mut facts = Vec::new();

        for name in names {
            let now = match Builtin::named(name) {
                Some(tool @ Builtin::Mcp) => self.has(tool).map(listed),
                Some(tool @ Builtin::Agent) => {
                    self.has(tool).map(|names| self.agents_listed(names))
                }
                None => self.shell(name).map(shown),
            };

            facts.extend(now.map(|now| (name, now)));
        }

        facts
    }

    fn agents_listed(&self, names: Vec<&str>) -> String {
        if names.is_empty() {
            return "none".into();
        }
        let descriptions = self
            .settings
            .as_ref()
            .map(|settings| &settings.agent_descriptions);
        let item = |name: &str| match descriptions.and_then(|map| map.get(name)) {
            Some(desc) => format!("{name} ({desc})"),
            None => name.to_owned(),
        };

        names.into_iter().map(item).collect::<Vec<_>>().join(", ")
    }

    /// What a context of `sources` says of each tool: what the last note
    /// in it that spoke of the tool told.
    fn said(&self, sources: impl IntoIterator<Item = Source>) -> BTreeMap<&str, &str> {
        let sources = sources.into_iter();
        let notes = sources.filter_map(|source| self.notes.get(&source));
        let facts = notes.flatten();

        facts
            .map(|(tool, told)| (tool.as_str(), told.as_str()))
            .collect()
    }

    /// What a context of `sources` does not say of what the session works
    /// with: each such tool, what the context says of it, and what holds
    /// now. A context says nothing where it begins, and after a change
    /// says what was so before.
    fn untold(
        &self,
        sources: impl IntoIterator<Item = Source>,
    ) -> Vec<(&str, Option<&str>, String)> {
        let said = self.said(sources);
        let mut untold = Vec::new();

        for (tool, now) in self.standing() {
            let before = said.get(tool).copied();

            if before != Some(now.as_str()) {
                untold.push((tool, before, now));
            }
        }

        untold
    }

    /// The note that brings a context of `sources` up to date, when it is
    /// not: a line for each tool it does not say the truth of.
    pub fn note_in(&self, sources: impl IntoIterator<Item = Source>) -> Option<String> {
        let line = |(tool, before, now): &(&str, Option<&str>, String)| told(tool, *before, now);
        let lines: Vec<_> = self.untold(sources).iter().map(line).collect();

        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The note that brings the conversation up to date, when it is not.
    pub fn note(&self) -> Option<String> {
        self.note_in(self.sources())
    }

    fn sources(&self) -> impl Iterator<Item = Source> {
        self.context().iter().map(|slot| slot.source)
    }

    /// A note says all that its context does not: the context as it is
    /// without what this note says.
    pub(super) fn noted(&mut self, source: Source) {
        let told = |(tool, _, now): (&str, _, String)| (tool.to_owned(), now);
        let facts = self.untold(self.sources()).into_iter().map(told).collect();

        self.notes.insert(source, facts);
    }
}
