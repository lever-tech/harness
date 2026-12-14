//! A configuration as one tree of closed files: each file's root keys, the
//! files its includes bring in, and the names that point through them. A
//! file sees only its own root and its declared inputs; `include` is the one
//! operation, and nothing merges two maps. No schema lives here: `read`
//! types what a name finds. The rules are in `crates/config/src/config.md`,
//! the manual `lh config help` prints.
use crate::path::resolve;
use lh_core::error::{Error, Fact, Result};
use lh_yaml::{Limits, Mark, Node, Value};
use std::path::{Path, PathBuf};

/// Files one configuration may bring in, counting each include apart.
pub const INSTANCES: usize = 64;
/// How deep includes nest, and how many times a name may be handed on.
pub const DEPTH: usize = 8;

/// What the host read for an include: the file itself (a directory's
/// `config.yaml`, links followed), how errors name it, and its text.
pub struct Source {
    pub path: PathBuf,
    pub label: String,
    pub text: String,
}

/// The host's side of an include. Its error names the path.
pub type Read<'a> = dyn FnMut(&Path) -> Result<Source> + 'a;

pub struct Tree {
    instances: Vec<Instance>,
}

/// One file as one include brought it in. The same file included twice is
/// two of these.
struct Instance {
    path: PathBuf,
    label: String,
    /// The keys from the person's root to this file's root; empty at the root.
    prefix: String,
    slots: Vec<(String, Mark, Slot)>,
    inputs: Vec<String>,
    /// What the includer gave, written in `parent`.
    with: Vec<(String, Node)>,
    replace: Vec<(String, Node)>,
    parent: usize,
    /// A foreign tree's directory: its paths and includes stay inside it.
    confine: Option<PathBuf>,
}

enum Slot {
    Value(Node),
    Include(usize),
}

/// A value and the file it was written in: its names, relative paths and
/// inputs are that file's.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub node: &'a Node,
    scope: usize,
}

impl<'a> At<'a> {
    /// A value inside this one: written in the same file.
    pub fn inside(self, node: &'a Node) -> Self {
        Self { node, ..self }
    }
}

/// What a name points at, and its path from the person's root.
pub struct Found<'a> {
    pub at: At<'a>,
    pub id: String,
}

/// A key of the person's own file: its name, where it was written, and what
/// it holds, or `None` when a file is what it brings.
pub struct Root<'a> {
    pub name: &'a str,
    pub mark: Mark,
    pub at: Option<At<'a>>,
}
impl Root<'_> {
    /// Whether the key brings a file in, rather than holding entries.
    pub fn include(&self) -> bool {
        self.at.is_none()
    }
}

/// Every string `node` holds, in written order.
fn strings<'a>(node: &'a Node, out: &mut Vec<&'a str>) {
    match &node.value {
        Value::Scalar { text, .. } => out.push(text),
        Value::List(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Map(members) => members
            .iter()
            .flat_map(|(key, value)| [key, value])
            .for_each(|node| strings(node, out)),
    }
}

struct Includer {
    scope: usize,
    prefix: String,
    mark: Mark,
    with: Vec<(String, Node)>,
    replace: Vec<(String, Node)>,
    confine: Option<PathBuf>,
    foreign: bool,
}

impl Tree {
    /// The person's root file at `root` and everything it includes.
    pub fn load(root: &Path, read: &mut Read<'_>) -> Result<Self> {
        let mut tree = Self {
            instances: Vec::new(),
        };
        tree.instance(root, None, &mut Vec::new(), read)?;

        Ok(tree)
    }

    fn instance(
        &mut self,
        path: &Path,
        includer: Option<Includer>,
        chain: &mut Vec<PathBuf>,
        read: &mut Read<'_>,
    ) -> Result<usize> {
        let source = read(path)?;
        let label = source.label.clone();
        let fail = |mark, name, reason: &str| located(&label, mark, name, reason);
        // What is wrong with the include is the includer's line.
        let from = includer.as_ref().map_or(START, |includer| includer.mark);
        let outer = includer
            .as_ref()
            .map(|i| self.instances[i.scope].label.clone());
        let outer = outer.unwrap_or_else(|| label.clone());
        let refuse = |name, reason: &str| located(&outer, from, name, reason);

        if let Some(dir) = includer
            .as_ref()
            .and_then(|includer| includer.confine.as_ref())
            && !source.path.starts_with(dir)
        {
            return Err(refuse(
                "PathEscapes",
                "an included tree's files stay inside its directory",
            ));
        }

        if chain.contains(&source.path) {
            return Err(refuse("IncludeCycle", "a file includes itself"));
        }
        if chain.len() == DEPTH || self.instances.len() == INSTANCES {
            let reason = format!("at most {INSTANCES} includes, {DEPTH} deep");
            return Err(refuse("IncludeLimit", &reason));
        }

        let node = lh_yaml::read(&source.text, &Limits::default())
            .map_err(|error| fail(error.mark, error.name, &error.message))?;
        let members = match node.value {
            Value::Map(members) => members,
            Value::Scalar { text, .. } if text.is_empty() => Vec::new(),
            _ => return Err(fail(node.mark, "InvalidConfig", "a file is a map of keys")),
        };

        let directory = source.path.parent().ok_or(Error::new("InvalidPath"))?;
        let confine = includer.as_ref().and_then(|includer| {
            let root = self.instances[0].path.parent().unwrap_or(Path::new("/"));
            let foreign = includer.foreign || !source.path.starts_with(root);
            let own = foreign.then(|| directory.to_owned());
            includer.confine.clone().or(own)
        });
        let index = self.instances.len();
        let prefix = includer
            .as_ref()
            .map_or(String::new(), |i| i.prefix.clone());
        self.instances.push(Instance {
            path: source.path.clone(),
            label: label.clone(),
            prefix: prefix.clone(),
            slots: Vec::new(),
            inputs: Vec::new(),
            with: Vec::new(),
            replace: Vec::new(),
            parent: includer.as_ref().map_or(0, |includer| includer.scope),
            confine: confine.clone(),
        });
        chain.push(source.path.clone());

        let mut slots = Vec::new();
        let mut inputs = Vec::new();
        for (key, value) in members {
            let name = scalar(&key).unwrap_or_default().to_owned();
            if name == "inputs" {
                inputs = declared(&value).map_err(|mark| {
                    fail(
                        mark,
                        "InvalidInputs",
                        "a list of names, none inside another",
                    )
                })?;
                continue;
            }
            if name == "include" {
                let reason = if index == 0 {
                    "`include` is a key of the old configuration format, which this version does not read: start from `lh config default`, and `lh config help` shows how a file includes another now"
                } else {
                    "include is not a key: a value includes a file, as NAME: {include: PATH}"
                };

                return Err(fail(key.mark, "InvalidKey", reason));
            }
            if !component(&name) {
                return Err(fail(key.mark, "InvalidKey", "a key here is a plain name"));
            }

            let slot = match descriptor(&value) {
                None => Slot::Value(value),
                Some(parts) => {
                    let parts = parts.map_err(|mark| {
                        let reason = "an include is {include: PATH, with: {..}, replace: {..}}";
                        fail(mark, "InvalidInclude", reason)
                    })?;
                    let target = resolve(directory, Path::new(parts.path))
                        .map_err(|error| error.with(line(value.mark)))?;
                    if confine.as_ref().is_some_and(|dir| !target.starts_with(dir)) {
                        let reason = "an included tree stays inside its directory";
                        return Err(fail(value.mark, "PathEscapes", reason));
                    }

                    let own = self.instances[0].path.parent().unwrap_or(Path::new("/"));
                    let child = Includer {
                        scope: index,
                        prefix: join(&prefix, &name),
                        mark: value.mark,
                        with: parts.with,
                        replace: parts.replace,
                        confine: confine.clone(),
                        foreign: !target.starts_with(own),
                    };
                    Slot::Include(self.instance(&target, Some(child), chain, read)?)
                }
            };
            slots.push((name, key.mark, slot));
        }
        chain.pop();

        let (with, replace) = includer.map_or_else(Default::default, |i| (i.with, i.replace));
        let given = |input: &String| with.iter().any(|(name, _)| name == input);
        if !inputs.iter().all(given) || with.len() != inputs.len() {
            let reason = format!("`with` gives exactly this file's inputs: {inputs:?}");
            return Err(refuse("InputMismatch", &reason));
        }

        let instance = &mut self.instances[index];
        instance.slots = slots;
        instance.inputs = inputs;
        instance.with = with;
        instance.replace = replace;
        self.closed(index)
            .map_err(|(name, reason)| refuse(name, &reason))?;

        Ok(index)
    }

    /// A file defines nothing at an input's path, and a replacement names a
    /// whole entry the file itself defines.
    fn closed(&self, index: usize) -> std::result::Result<(), (&'static str, String)> {
        let instance = &self.instances[index];

        for input in &instance.inputs {
            if self.own(index, input).is_some() {
                let reason = format!("`{input}` is an input and a key of the same file");
                return Err(("InputDefined", reason));
            }
        }

        for (path, _) in &instance.replace {
            let input = instance
                .inputs
                .iter()
                .any(|input| below(path, input).is_some());
            if input || nested(path) || self.own(index, path).is_none() {
                let reason = format!("`{path}` is not an entry the included file defines");
                return Err(("InvalidReplace", reason));
            }
        }

        Ok(())
    }

    /// What `path` is in the file's own text: no input, no include crossed.
    fn own(&self, scope: usize, path: &str) -> Option<&Node> {
        let (head, rest) = split(path);
        let slots = &self.instances[scope].slots;
        let (.., slot) = slots.iter().find(|(key, ..)| key == head)?;
        let Slot::Value(node) = slot else {
            return None;
        };

        rest.map_or(Some(node), |rest| member(node, rest))
    }

    /// What the name written at `at` points at, in the file it was written in.
    pub fn name<'a>(&'a self, at: At<'a>) -> Result<Found<'a>> {
        let unknown = |reason: &str| self.fail(at, "UnknownName", reason);
        let path = scalar(at.node).ok_or_else(|| unknown("a name is a string"))?;

        if nested(path) {
            return Err(unknown(
                "entries do not nest: give what is shared its own key",
            ));
        }
        let found = self
            .walk(at.scope, path, 0)
            .map_err(|error| error.with(self.place(at)))?;

        found.ok_or_else(|| {
            let included = |(key, _, slot): &(String, Mark, Slot)| {
                key == path && matches!(slot, Slot::Include(_))
            };

            let reason = match self.instances[at.scope].slots.iter().any(included) {
                true => format!(
                    "`{path}` is an included file, and a file is a namespace: name an entry of it, as `{path}/ENTRY`"
                ),
                false => {
                    format!("`{path}` is neither a key of this file nor one of its inputs")
                }
            };
            unknown(&reason)
        })
    }

    /// A profile named at `at`: an entry path, or a listed short name in
    /// the writing file. Short names omit the `profiles` map component.
    pub fn profile<'a>(&'a self, at: At<'a>) -> Result<Found<'a>> {
        match self.name(at) {
            Ok(found) => Ok(found),
            Err(error) if error.name() == "UnknownName" => {
                let path = scalar(at.node).unwrap_or_default();
                if nested(path) {
                    return Err(error);
                }
                let (prefix, name) = path.rsplit_once('/').unwrap_or(("", path));
                let path = join(&join(prefix, "profiles"), name);
                self.walk(at.scope, &path, 0)?.ok_or(error)
            }
            Err(error) => Err(error),
        }
    }

    /// What `path` points at, counted from the person's root. An include
    /// there is refused: a file is a namespace, and what is asked for is a
    /// value.
    pub fn find(&self, path: &str) -> Result<Option<Found<'_>>> {
        let root = &self.instances[0];
        let include = |(key, _, slot): &&(String, Mark, Slot)| {
            key == path && matches!(slot, Slot::Include(_))
        };

        if let Some((_, mark, _)) = root.slots.iter().find(include) {
            let reason = format!(
                "`{path}` is a value, and an included file is a namespace: include the file under a key of yours and name an entry of it, as `{path}: KEY/ENTRY`"
            );
            return Err(located(&root.label, *mark, "InvalidInclude", &reason));
        }

        self.walk(0, path, 0)
    }

    /// What `path` points at, read from the file `at` is written in: the scope
    /// a name there is looked up in, not the person's root.
    pub(crate) fn find_from(&self, at: At<'_>, path: &str) -> Result<Option<Found<'_>>> {
        self.walk(at.scope, path, 0)
    }

    fn walk(&self, scope: usize, path: &str, hops: usize) -> Result<Option<Found<'_>>> {
        if hops > 4 * DEPTH {
            return Err(Error::new("NameCycle"));
        }
        let instance = &self.instances[scope];

        let input = |input: &&String| below(path, input).is_some();
        if let Some(input) = instance.inputs.iter().find(input) {
            let node = &instance
                .with
                .iter()
                .find(|(name, _)| name == input)
                .expect("checked")
                .1;
            let at = At {
                node,
                scope: instance.parent,
            };
            let bound = self.given(at, join(&instance.prefix, input), hops)?;

            return Ok(descend(bound, below(path, input).flatten()));
        }

        if let Some((key, node)) = instance
            .replace
            .iter()
            .find(|(key, _)| below(path, key).is_some())
        {
            let at = At {
                node,
                scope: instance.parent,
            };
            let bound = self.given(at, join(&instance.prefix, key), hops)?;
            return Ok(descend(bound, below(path, key).flatten()));
        }

        let (head, rest) = split(path);
        let Some((.., slot)) = instance.slots.iter().find(|(key, ..)| key == head) else {
            return Ok(None);
        };
        let child = match slot {
            Slot::Value(node) => {
                let at = At { node, scope };
                let id = join(&instance.prefix, head);

                return Ok(descend(Found { at, id }, rest));
            }
            Slot::Include(child) => *child,
        };

        // An include is a namespace: only what is below it has a name.
        let Some(rest) = rest else {
            return Ok(None);
        };
        self.walk(child, rest, hops + 1)
    }

    /// A value the includer gave: the entry it names in the includer's file
    /// when it names one, else the value as written.
    fn given<'a>(&'a self, at: At<'a>, id: String, hops: usize) -> Result<Found<'a>> {
        if let Some(path) = scalar(at.node)
            && let Some(found) = self.walk(at.scope, path, hops + 1)?
        {
            return Ok(found);
        }

        Ok(Found { at, id })
    }

    /// `at`, or the value its file was given when `at` is exactly the name of
    /// one of that file's inputs.
    pub fn input<'a>(&'a self, mut at: At<'a>) -> Result<At<'a>> {
        for _ in 0..=4 * DEPTH {
            let instance = &self.instances[at.scope];
            let named = scalar(at.node).and_then(|text| {
                let given = instance.with.iter().find(|(name, _)| name == text)?;
                Some((given, text))
            });
            let Some(((_, node), text)) = named else {
                return Ok(at);
            };

            let scope = instance.parent;
            at = self.given(At { node, scope }, text.to_owned(), 0)?.at;
        }

        Err(Error::new("NameCycle"))
    }

    /// The person's own file's root keys, in written order: what lh reads, a
    /// file it brings in, or a namespace a name reaches.
    pub fn roots(&self) -> Vec<Root<'_>> {
        let instance = &self.instances[0];

        instance
            .slots
            .iter()
            .map(|(name, mark, slot)| match slot {
                Slot::Value(node) => Root {
                    name,
                    mark: node.mark,
                    at: Some(At { node, scope: 0 }),
                },
                Slot::Include(_) => Root {
                    name,
                    mark: *mark,
                    at: None,
                },
            })
            .collect()
    }

    /// Every string the person's own file writes, includes aside: what a
    /// root key's name is written as.
    pub fn written(&self) -> Vec<&str> {
        let instance = &self.instances[0];
        let mut written = Vec::new();
        for (_, _, slot) in &instance.slots {
            if let Slot::Value(node) = slot {
                strings(node, &mut written);
            }
        }
        for (_, node) in instance.with.iter().chain(&instance.replace) {
            strings(node, &mut written);
        }

        written
    }

    /// Every profile a person can start: the members of each file's
    /// `profiles`, named by their path without the `profiles` keys.
    pub fn profiles(&self) -> Result<Vec<(String, Found<'_>)>> {
        let mut ids = Vec::new();
        self.list(0, &mut ids)?;

        let mut listed: Vec<(String, Found<'_>)> = Vec::new();
        for id in ids {
            let found = self.find(&id)?.expect("listed from the tree");
            let short = short(&id);
            if let Some((_, other)) = listed.iter().find(|(name, _)| *name == short) {
                let reason = format!("`{id}` and `{}` are both `{short}`", other.id);
                return Err(self.fail(found.at, "ProfileNameTaken", &reason));
            }
            listed.push((short, found));
        }

        Ok(listed)
    }

    fn list(&self, scope: usize, ids: &mut Vec<String>) -> Result<()> {
        let instance = &self.instances[scope];

        for (key, mark, slot) in &instance.slots {
            let under = join(&instance.prefix, key);
            match (key == "profiles", slot) {
                (true, Slot::Value(node)) => {
                    let Value::Map(members) = &node.value else {
                        let reason = "`profiles` maps names to profiles";
                        return Err(located(&instance.label, *mark, "InvalidConfig", reason));
                    };
                    let names = members.iter().filter_map(|(key, _)| scalar(key));
                    ids.extend(names.map(|name| join(&under, name)));
                }
                (true, Slot::Include(child)) => {
                    for (name, _, slot) in &self.instances[*child].slots {
                        match slot {
                            Slot::Value(_) => ids.push(join(&under, name)),
                            Slot::Include(deeper) => self.list(*deeper, ids)?,
                        }
                    }
                }
                (false, Slot::Include(child)) => self.list(*child, ids)?,
                (false, Slot::Value(_)) => {}
            }
        }

        Ok(())
    }

    /// The directory confining a value's writing file, if it is foreign.
    pub fn reach(&self, at: At<'_>) -> Option<&Path> {
        self.instances[at.scope].confine.as_deref()
    }

    /// The file a path written at `at` names: relative to the file it was
    /// written in, and inside its directory when that file is foreign.
    pub fn path(&self, at: At<'_>) -> Result<PathBuf> {
        let instance = &self.instances[at.scope];
        let written = scalar(at.node).ok_or_else(|| self.fail(at, "InvalidPath", "a path"))?;
        let base = instance.path.parent().ok_or(Error::new("InvalidPath"))?;
        let path = resolve(base, Path::new(written)).map_err(|error| error.with(self.place(at)))?;

        if instance
            .confine
            .as_ref()
            .is_some_and(|dir| !path.starts_with(dir))
        {
            let reason = "an included tree's files stay inside its directory";
            return Err(self.fail(at, "PathEscapes", reason));
        }

        Ok(path)
    }

    /// Where `at` was written: the file as the host names it, and the line.
    pub fn origin(&self, at: At<'_>) -> (&str, Mark) {
        (&self.instances[at.scope].label, at.node.mark)
    }

    /// Canonical source identity of `at` across repeated includes of the same file.
    pub(crate) fn source_key(&self, at: At<'_>) -> (&Path, u32, u32) {
        (
            &self.instances[at.scope].path,
            at.node.mark.line,
            at.node.mark.column,
        )
    }

    /// An error at `at`.
    pub fn fail(&self, at: At<'_>, name: &'static str, reason: &str) -> Error {
        let (label, mark) = self.origin(at);

        located(label, mark, name, reason)
    }

    fn place(&self, at: At<'_>) -> Fact {
        line(at.node.mark)
    }

    /// The members of the map at `at`, by key, in written order.
    pub fn members<'a>(&'a self, at: At<'a>) -> Result<Vec<(&'a Node, At<'a>)>> {
        let at = self.input(at)?;
        let Value::Map(members) = &at.node.value else {
            return Err(self.fail(at, "InvalidConfig", "a map of keys"));
        };

        Ok(members
            .iter()
            .map(|(key, value)| (key, at.inside(value)))
            .collect())
    }

    /// The items of the list at `at`, each what its file was given when it
    /// names an input.
    pub fn items<'a>(&'a self, at: At<'a>) -> Result<Vec<At<'a>>> {
        let at = self.input(at)?;
        let Value::List(items) = &at.node.value else {
            return Err(self.fail(at, "InvalidConfig", "a list"));
        };

        items
            .iter()
            .map(|item| self.input(at.inside(item)))
            .collect()
    }
}

const START: Mark = Mark { line: 1, column: 1 };

fn line(mark: Mark) -> Fact {
    Fact::Line {
        line: mark.line as usize,
        column: mark.column as usize,
    }
}

fn located(label: &str, mark: Mark, name: &'static str, reason: &str) -> Error {
    Error::new(name)
        .with(Fact::Reason(reason.to_owned()))
        .with(line(mark))
        .with(Fact::Path(label.to_owned()))
}

pub(crate) fn scalar(node: &Node) -> Option<&str> {
    match &node.value {
        Value::Scalar { text, .. } => Some(text),
        _ => None,
    }
}

/// A key on the way to an entry: not empty, not `.` or `..`, no `/`.
fn component(name: &str) -> bool {
    !(name.is_empty() || name == "." || name == ".." || name.contains('/'))
}

fn join(prefix: &str, name: &str) -> String {
    match prefix {
        "" => name.to_owned(),
        _ => format!("{prefix}/{name}"),
    }
}

fn split(path: &str) -> (&str, Option<&str>) {
    match path.split_once('/') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    }
}

/// `Some(rest)` when `path` is `name` or below it.
fn below<'a>(path: &'a str, name: &str) -> Option<Option<&'a str>> {
    let rest = path.strip_prefix(name)?;

    match rest {
        "" => Some(None),
        _ => rest.strip_prefix('/').map(Some),
    }
}

/// A path into a member of a `profiles` map: a profile is an entry, and
/// entries do not nest.
fn nested(path: &str) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    let profiles = parts.iter().position(|part| *part == "profiles");

    profiles.is_some_and(|index| parts.len() > index + 2)
}

/// A profile's path without the `profiles` keys on the way to it.
fn short(id: &str) -> String {
    let (way, name) = id.rsplit_once('/').unwrap_or(("", id));
    let mut parts: Vec<_> = way
        .split('/')
        .filter(|part| !part.is_empty() && *part != "profiles")
        .collect();
    parts.push(name);

    parts.join("/")
}

fn member<'a>(node: &'a Node, path: &str) -> Option<&'a Node> {
    let mut node = node;
    for part in path.split('/') {
        let Value::Map(members) = &node.value else {
            return None;
        };
        node = &members.iter().find(|(key, _)| scalar(key) == Some(part))?.1;
    }

    Some(node)
}

fn descend<'a>(found: Found<'a>, rest: Option<&str>) -> Option<Found<'a>> {
    let Some(rest) = rest else {
        return Some(found);
    };
    let node = member(found.at.node, rest)?;
    let scope = found.at.scope;

    Some(Found {
        at: At { node, scope },
        id: join(&found.id, rest),
    })
}

fn declared(node: &Node) -> std::result::Result<Vec<String>, Mark> {
    let Value::List(items) = &node.value else {
        return Err(node.mark);
    };

    let mut inputs: Vec<String> = Vec::new();
    for item in items {
        let name = scalar(item).filter(|name| name.split('/').all(component));
        let name = name.ok_or(item.mark)?;
        let clash = |other: &String| below(name, other).is_some() || below(other, name).is_some();
        if inputs.iter().any(clash) {
            return Err(item.mark);
        }
        inputs.push(name.to_owned());
    }

    Ok(inputs)
}

struct Parts<'a> {
    path: &'a str,
    with: Vec<(String, Node)>,
    replace: Vec<(String, Node)>,
}

/// The include a root key's value writes, if it has an `include` key.
fn descriptor(node: &Node) -> Option<std::result::Result<Parts<'_>, Mark>> {
    let Value::Map(members) = &node.value else {
        return None;
    };
    members
        .iter()
        .find(|(key, _)| scalar(key) == Some("include"))?;

    let mut parts = Parts {
        path: "",
        with: Vec::new(),
        replace: Vec::new(),
    };
    let paths = |node: &Node| {
        let Value::Map(members) = &node.value else {
            return Err(node.mark);
        };
        let pair = |(key, value): &(Node, Node)| {
            let path = scalar(key).filter(|path| path.split('/').all(component));
            Ok((path.ok_or(key.mark)?.to_owned(), value.clone()))
        };

        members.iter().map(pair).collect()
    };

    for (key, value) in members {
        match scalar(key) {
            Some("include") => match scalar(value) {
                Some(path) if !path.is_empty() => parts.path = path,
                _ => return Some(Err(value.mark)),
            },
            Some("with") => match paths(value) {
                Ok(with) => parts.with = with,
                Err(mark) => return Some(Err(mark)),
            },
            Some("replace") => match paths(value) {
                Ok(replace) => parts.replace = replace,
                Err(mark) => return Some(Err(mark)),
            },
            _ => return Some(Err(key.mark)),
        }
    }

    Some(Ok(parts))
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;
