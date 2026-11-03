//! One file of a configuration as the host read it: its text parsed as
//! strict YAML into a layer, removed settings refused, and its relative paths
//! resolved against its directory.
use crate::{layer::Layer, yaml};
use lh_core::error::{Error, Fact, Result};
use std::path::{Component, Path, PathBuf};

/// Settings lh no longer reads. A file that still sets one is refused at its
/// line, and never rewritten; a session's recorded file drops them.
const REMOVED: [&str; 3] = ["command_descriptions", "retry_max", "idle_timeout_s"];
/// One file a configuration reads: its text, its layer with that file's
/// relative paths resolved, and where it was.
pub struct Document {
    pub path: PathBuf,
    pub source: String,
    layer: Layer,
}
impl Document {
    /// The document in `source`, named `path`. A mistake quotes its line:
    /// configuration holds no secret. A `recorded` one is a session's copy,
    /// which may still set what lh no longer reads. An error does not name
    /// the file: the host that read it does.
    pub fn new(path: PathBuf, source: String, recorded: bool) -> Result<Self> {
        let mut layer = parse(&source, recorded)?;
        layer.resolve(base(&path)?)?;
        Ok(Self {
            path,
            source,
            layer,
        })
    }
    /// The files this one includes, as written: an include must name none.
    pub fn includes(&self) -> Option<&[PathBuf]> {
        self.layer.include.as_deref()
    }
}
/// The layer the documents give: each over the ones before it.
pub(crate) fn fold(documents: &[Document]) -> Layer {
    let mut layer: Option<Layer> = None;
    for document in documents {
        let next = document.layer.clone();
        layer = Some(match layer {
            None => next,
            Some(under) => next.over(under),
        });
    }
    layer.expect("the file's own document")
}
fn parse(source: &str, recorded: bool) -> Result<Layer> {
    let bytes = source.as_bytes();
    let layer: Layer = match recorded {
        false => yaml::document(bytes).map_err(|error| removed(error).quote(bytes))?,
        true => {
            let mut value = yaml::value(bytes)?;
            forget(&mut value);
            yaml::typed(value)?
        }
    };
    // Only a profile may set `hidden`, and a profile holds no profile.
    if layer.hidden.is_some() {
        return Err(Error::new("InvalidConfig").field("hidden"));
    }
    let nested = |layer: &Layer| {
        layer
            .profiles
            .as_ref()
            .is_some_and(|profiles| (profiles.values()).any(|profile| profile.profiles.is_some()))
    };
    if nested(&layer) {
        return Err(Error::new("InvalidConfig").field("profiles"));
    }
    Ok(layer)
}
/// A removed setting the parser found unknown, as the refusal that names it
/// and says what to do: the file is the user's to edit.
fn removed(error: Error) -> Error {
    let key = error.facts().iter().find_map(|fact| match fact {
        Fact::Reason(reason) => {
            (REMOVED.into_iter()).find(|key| reason.contains(&format!("unknown field `{key}`")))
        }
        _ => None,
    });
    let Some(key) = key else {
        return error;
    };
    let mut refused = Error::new("RemovedSetting")
        .with(Fact::Reason(format!("lh no longer reads `{key}`")))
        .field(key);
    if let Some(&Fact::Line { line, column }) =
        (error.facts().iter()).find(|fact| matches!(fact, Fact::Line { .. }))
    {
        refused = refused.with(Fact::Line { line, column });
    }
    refused.with(Fact::Detail("fix", "delete this line".into()))
}
/// A recorded document without the removed settings, its own and each
/// profile's.
fn forget(value: &mut yaml::Value) {
    let Some(map) = value.as_mapping_mut() else {
        return;
    };
    for key in REMOVED {
        map.remove(key);
    }
    for profile in (map
        .get_mut("profiles")
        .and_then(yaml::Value::as_mapping_mut))
    .into_iter()
    .flat_map(|profiles| profiles.values_mut())
    {
        forget(profile);
    }
}
/// The directory of the file at `path`, which its relative paths resolve
/// against.
pub fn base(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::new("InvalidPath"))
}

/// `path` against `base`, with `.` and `..` folded away lexically: no file
/// is read, so a link is not followed.
pub fn resolve(base: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new("InvalidPath"));
    }
    let mut result = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}
