//! Whole-configuration diagnostics, kept as ordinary errors until presentation.
use crate::{
    prompts::Prompts,
    read,
    schema::{self, Record},
    settings::Profile,
    tree::{At, Found, Tree},
};
use lh_core::error::{Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub struct Check {
    pub errors: Vec<Error>,
    pub keys: BTreeMap<String, String>,
    checked: usize,
    listed: usize,
}

impl Check {
    pub fn failed(error: Error) -> Self {
        Self {
            errors: vec![error],
            keys: BTreeMap::new(),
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
    // A hidden profile is checked as any other; only the count says how many
    // a person is offered.
    let profiles = tree.profiles()?;
    let listed: BTreeMap<_, _> = profiles
        .iter()
        .map(|(name, found)| (found.id.clone(), name.clone()))
        .collect();
    let shown = profiles
        .iter()
        .filter(|(_, found)| !read::hidden(tree, found.at))
        .count();

    // What is wrong in one place is said once, however many reach it.
    let mut errors = Vec::new();
    let mut reported = BTreeSet::new();
    let mut record = |error: Error| {
        if reported.insert(error.report(false)) {
            errors.push(error);
        }
    };

    // Each profile, a hidden one too, then every agent they reach, once, in
    // the order written.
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

        for agent in agents(tree, at).into_iter().rev() {
            match agent {
                Ok(found) => {
                    let name = listed.get(&found.id).unwrap_or(&found.id).clone();

                    todo.push((name, found.at, found.id));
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
    if let Err(error) = crate::border::border(tree) {
        record(error);
    }
    if let Err(error) = crate::notify::notify(tree) {
        record(error);
    }
    let keys = match crate::keys::keys(tree) {
        Ok(keys) => keys,
        Err(error) => {
            record(error);
            BTreeMap::new()
        }
    };

    if tree.find("default")?.is_some()
        && let Err(error) = read::select(tree, None)
    {
        record(error);
    }

    Ok(Check {
        errors,
        keys,
        checked: checked.len(),
        listed: shown,
    })
}

/// The profiles the one at `at` names as its agents, as written. A
/// profile that does not read as one names none here: inspecting it said
/// why.
fn agents<'a>(tree: &'a Tree, at: At<'a>) -> Vec<Result<Found<'a>>> {
    let Ok(profile) = Record::read(tree, at, schema::PROFILE) else {
        return Vec::new();
    };
    let Some(agents) = profile.get("agents") else {
        return Vec::new();
    };

    let agents = match tree.input(agents) {
        Ok(agents) => agents,
        Err(error) => return vec![Err(error)],
    };
    let lh_yaml::Value::List(items) = &agents.node.value else {
        return Vec::new();
    };
    let named = items.iter().map(|node| tree.profile(agents.inside(node)));

    named.collect()
}
