//! Incremental execution ordinals and context-local load bindings.
use super::{Addresses, Slot};
use crate::record::Source;
use lh_core::conversation::{AgentAction, Call, Message, Tool, artifact_index, mounted, number};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default)]
struct Binding {
    output: Option<usize>,
    file: Option<String>,
    attachment: Option<String>,
}

struct Site {
    number: usize,
    load: Binding,
}

#[derive(Default)]
pub(super) struct Index {
    next: usize,
    sites: BTreeMap<(Source, usize), Site>,
    active: BTreeMap<String, (Source, usize)>,
    outputs: BTreeMap<usize, String>,
    artifacts: BTreeSet<String>,
    aliases: BTreeMap<String, Binding>,
    attachments: BTreeMap<String, String>,
    pending: BTreeMap<String, (Option<usize>, Option<String>)>,
}

impl Index {
    /// Refuses ordinal overflow before the fold changes any checked state.
    pub(super) fn fits(&self, message: &Message) -> bool {
        self.next.checked_add(message.tool_calls.len()).is_some()
    }

    /// Resolves a call's captured binding, including results of earlier calls
    /// in its batch that arrived after the declaration.
    pub(super) fn get(&self, call: &str) -> Option<Addresses> {
        let source = self.active.get(call)?;
        let site = self.sites.get(source)?;
        let output = site
            .load
            .output
            .and_then(|number| self.outputs.get(&number));
        let file = output.or(site.load.file.as_ref());
        let load = file.or(site.load.attachment.as_ref()).cloned();

        Some(Addresses {
            number: site.number,
            load,
        })
    }

    /// Adds an original message once; calls reserve ordinals even when invalid
    /// or denied, so every worker agrees on the artifact namespace.
    pub(super) fn message(&mut self, source: Source, message: &Message) {
        self.files(message);

        for (index, call) in message.tool_calls.iter().enumerate() {
            let number = self.next;
            self.next += 1;
            let load = load(call)
                .map(|name| self.binding(&name))
                .unwrap_or_default();
            let key = (source, index);
            self.sites.insert(key, Site { number, load });
            self.active.insert(call.id.clone(), key);
            self.declare(call, Some(number));
        }

        self.result(message, true);
    }

    /// Rebuilds only context-local aliases on edit or rewind. Original ordinals,
    /// output files and captured call bindings outlive every context replacement.
    pub(super) fn replace(&mut self, slots: &[Slot]) {
        self.active.clear();
        self.aliases.clear();
        self.attachments.clear();
        self.pending.clear();

        for slot in slots {
            let message = &slot.message;
            self.files(message);

            for (index, call) in message.tool_calls.iter().enumerate() {
                let key = (slot.source, index);
                let number = self.sites.get(&key).map(|site| site.number);

                if number.is_some() {
                    self.active.insert(call.id.clone(), key);
                }

                self.declare(call, number);
            }

            self.result(message, false);
        }
    }

    /// Captures the current alias and attachment fallback, never a future store.
    fn binding(&self, name: &str) -> Binding {
        if mounted(name).is_some() {
            return Binding::default();
        }

        let mut binding = if number(name) {
            let output = name.parse::<usize>().ok().filter(|number| {
                number.to_string() == name && *number < self.next.saturating_sub(1)
            });
            Binding {
                output,
                ..Binding::default()
            }
        } else {
            self.aliases.get(name).cloned().unwrap_or_default()
        };
        binding.attachment = self.attachments.get(name).cloned();

        binding
    }

    /// A later declaration shadows its name even when it eventually has no output.
    fn declare(&mut self, call: &Call, number: Option<usize>) {
        let store = call.store();

        if let Some(name) = &store {
            self.aliases.insert(
                name.clone(),
                Binding {
                    output: number,
                    ..Binding::default()
                },
            );
        }

        self.pending.insert(call.id.clone(), (number, store));
    }

    /// Only original results introduce files; authored results may refer to a
    /// recorded artifact, but cannot authorize an arbitrary session-relative path.
    fn result(&mut self, message: &Message, original: bool) {
        let Some(id) = &message.tool_call_id else {
            return;
        };
        let Some((number, store)) = self.pending.remove(id) else {
            return;
        };
        let artifact = message
            .result
            .as_ref()
            .and_then(|result| result.artifact.as_ref());
        let artifact = artifact.filter(|file| artifact_index(file).is_some());

        if original && let Some(file) = artifact {
            self.artifacts.insert(file.clone());

            if let Some(number) = number {
                self.outputs.insert(number, file.clone());
            }
        }

        if let Some(name) = store {
            let file = artifact
                .filter(|file| self.artifacts.contains(*file))
                .cloned();
            self.aliases.insert(
                name,
                Binding {
                    file,
                    ..Binding::default()
                },
            );
        }
    }

    /// The newest message wins an attachment name; within one message the first wins.
    fn files(&mut self, message: &Message) {
        for file in message.files.iter().rev() {
            if let Some(name) = &file.name {
                self.attachments.insert(name.clone(), file.file());
            }
        }
    }
}

/// Reads only parsed load arguments; malformed calls still reserve an ordinal.
fn load(call: &Call) -> Option<String> {
    match call.tool(true, true, true).ok()? {
        Tool::Shell(args) => args.load,
        Tool::Mcp(args) => args.load,
        Tool::Agent(args) => match args.action {
            AgentAction::Send { load, .. } => load,
            _ => None,
        },
    }
}
