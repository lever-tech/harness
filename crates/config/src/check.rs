//! Whole-configuration diagnostics, kept as ordinary errors until presentation.
use crate::{
    prompts::Prompts,
    read,
    schema::{self, Record},
    settings::Profile,
    tree::Tree,
};
use lh_core::error::{Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub struct Check {
    pub errors: Vec<Error>,
    checked: usize,
    listed: usize,
}

impl Check {
    pub fn failed(error: Error) -> Self {
        Self {
            errors: vec![error],
            checked: 0,
            listed: 0,
        }
    }

    pub fn report(&self, debug: bool) -> String {
        let mut out = self
            .errors
            .iter()
            .map(|error| format!("lh: {}", error.report(debug)))
            .collect::<Vec<_>>()
            .join("\n\n");
        if !out.is_empty() {
            out += "\n\n";
        }
        let count = |n, name| format!("{n} {name}{}", if n == 1 { "" } else { "s" });
        out += &format!(
            "Checked {} ({} listed): {}.\n",
            count(self.checked, "profile"),
            self.listed,
            count(self.errors.len(), "error")
        );
        out
    }
}

pub fn check(
    path: &Path,
    tree: &Tree,
    prompts: impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Check> {
    let profiles = tree.profiles()?;
    let listed: BTreeMap<_, _> = profiles
        .iter()
        .map(|(name, found)| (found.id.clone(), name.clone()))
        .collect();
    let mut result = Check {
        errors: Vec::new(),
        checked: 0,
        listed: profiles.len(),
    };
    let mut reported = BTreeSet::new();
    let mut record = |error: Error| {
        if reported.insert(error.report(false)) {
            result.errors.push(error);
        }
    };
    let mut checked = BTreeSet::new();
    let mut todo = Vec::new();
    for (name, found) in profiles.iter().rev() {
        todo.push((name.clone(), found.at, found.id.clone()));
    }
    while let Some((name, at, id)) = todo.pop() {
        if !checked.insert(id) {
            continue;
        }
        if let Err(error) = read::inspect(path, tree, &name, at, &listed, &prompts) {
            record(error);
        }
        if let Ok(profile) = Record::read(tree, at, schema::PROFILE)
            && let Some(agents) = profile.get("agents")
        {
            match tree.input(agents) {
                Ok(agents) => {
                    if let lh_yaml::Value::List(items) = &agents.node.value {
                        for node in items.iter().rev() {
                            match tree.profile(agents.inside(node)) {
                                Ok(found) => {
                                    let name = listed
                                        .get(&found.id)
                                        .cloned()
                                        .unwrap_or_else(|| found.id.clone());
                                    todo.push((name, found.at, found.id));
                                }
                                Err(error) => record(error),
                            }
                        }
                    }
                }
                Err(error) => record(error),
            }
        }
    }
    if let Some((_, first)) = profiles.first() {
        if let Err(error) = read::graph(tree, first, &listed, true) {
            record(error);
        }
    } else {
        record(Error::new("MissingProfile"));
    }
    if let Err(error) = crate::theme::theme(tree) {
        record(error);
    }
    if tree.find("default")?.is_some()
        && let Err(error) = read::select(tree, None)
    {
        record(error);
    }
    result.checked = checked.len();
    Ok(result)
}
