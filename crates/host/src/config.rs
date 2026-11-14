//! The configuration on disk: the files a configuration reads, the prompts
//! its fields name, and the host's variables.
//! What the text says is `lh-config`'s; this module reads the files, names
//! them in its errors. It never writes one: the file is the person's.
use crate::clock::Clock;
use crate::{
    error::PathLabel,
    executor::Variables,
    file::{self, absolute, read},
};
use lh_config::{
    prompts::{self, AGENT, INSTRUCTIONS, MCP, Prompts},
    settings::{self, LIMIT, Profile},
    tree::{Source, Tree},
};
use lh_core::argv::{Argv, Shell};
use lh_core::conversation::PROMPT_LIMIT;
use lh_core::error::{Error, Result};
use std::{
    collections::BTreeMap,
    io::Read,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::Arc,
};

/// The compaction prompt and the prompt after a mid-turn compaction, each of
/// which a field may replace: the engine's, not the configuration's.
pub const COMPACT: &str = include_str!("prompts/compact.md");

/// What a file says of a client: how it looks, and what the border of the
/// draft says of a session.
pub struct Looks {
    pub theme: lh_front::theme::Theme,
    pub border: Vec<lh_front::border::Part>,
}

/// One selected profile and the shared settings, as `lh-config` resolved them
/// from the files read here, with the host's variables beside them.
#[derive(Clone)]
pub struct Config {
    settings: settings::Config,
    /// The host's variables, which every child process gets whole.
    pub variables: Arc<Variables>,
}
/// A configuration is its settings: the host adds only its variables.
impl Deref for Config {
    type Target = settings::Config;
    fn deref(&self) -> &settings::Config {
        &self.settings
    }
}
impl DerefMut for Config {
    fn deref_mut(&mut self) -> &mut settings::Config {
        &mut self.settings
    }
}
impl Config {
    /// The tree at `path`, with `profile` or else the one the file
    /// picks; any error names the file.
    pub fn load(path: &Path, profile: Option<&str>) -> Result<Self> {
        let path = absolute(path)?;
        let tree = tree(&path)?;
        Self::parse(&path, profile, &tree)
    }

    /// Resolve settings and prompts, retaining the host environment.
    fn parse(path: &Path, profile: Option<&str>, tree: &Tree) -> Result<Self> {
        let settings = settings::Config::parse(path, tree, profile, read_prompts)
            .map_err(|error| root_place(error, path))?;
        Ok(Self {
            settings,
            variables: Arc::new(Variables::new(std::env::vars_os().collect())),
        })
    }

    /// The default profile's host settings, without reading prompts or requiring
    /// its model to be usable yet; authentication can precede model setup.
    pub fn authentication(path: &Path) -> Result<(Option<PathBuf>, bool)> {
        let path = absolute(path)?;
        settings::authentication(&tree(&path)?, confined)
    }

    pub fn names(path: &Path) -> Result<Vec<String>> {
        let path = absolute(path)?;
        settings::Config::names(&tree(&path)?)
    }

    /// The listed profiles, the default first.
    pub fn offered(path: &Path) -> Result<Vec<String>> {
        let path = absolute(path)?;
        settings::Config::offered(&tree(&path)?)
    }

    /// How the file at `path` says a client looks, and what the border of
    /// the draft says of a session.
    pub fn looks(path: &Path) -> Result<Looks> {
        let path = absolute(path)?;
        let looks = tree(&path).and_then(|tree| {
            let theme = lh_config::theme::theme(&tree)?;
            let border = lh_config::border::border(&tree)?;

            Ok(Looks { theme, border })
        });

        looks.map_err(|error| root_place(error, &path))
    }

    /// Read all listed and reachable profiles and prompts, aggregating failures.
    /// Loading and checking never run a shell, key command or server.
    pub fn check(path: &Path) -> Result<lh_config::check::Check> {
        let path = absolute(path)?;
        let checked =
            tree(&path).and_then(|tree| lh_config::check::check(&path, &tree, read_prompts));
        let mut checked = match checked {
            Ok(checked) => checked,
            Err(error) if error.name() == Error::FILE_NOT_FOUND && !path.exists() => {
                return Err(error);
            }
            Err(error) => lh_config::check::Check::failed(error),
        };
        for error in &mut checked.errors {
            *error = root_place(error.clone(), &path);
        }
        Ok(checked)
    }

    /// The settings that apply with `profile`, else as `run` picks them, as
    /// an inspection view, each field saying where its value comes from.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let path = absolute(path)?;
        let tree = tree(&path)?;
        let cfg = Self::parse(&path, profile, &tree)?;
        lh_config::show::show(&cfg, &tree, crate::error::home)
    }
}

/// What the commands of the profile's shell `name` run through: what its
/// line prints, one word per line, run in `directory` with the
/// configuration's variables and with `words` as its arguments. A failure,
/// or words a session cannot keep, names the shell; a line that failed
/// gives the last line of its stderr as the reason.
pub fn launcher(
    cfg: &Config,
    name: &str,
    words: &[String],
    directory: &Path,
    clock: &Clock,
) -> Result<Argv> {
    let located = |error: Error| {
        (error.with(lh_core::error::Fact::Detail("profile", cfg.name.clone())))
            .with(lh_core::error::Fact::Detail("shell", name.to_owned()))
            .field("shells")
            .path(&cfg.path)
    };
    let line = (cfg.profile.shells.iter()).find(|(shell, _)| shell == name);
    let (_, line) = line.ok_or_else(|| located(Error::new("UnknownShell")))?;

    let timeout = std::time::Duration::from_secs(cfg.profile.command_timeout_s.0.into());
    let flag = crate::cancel::Flag::new(false);
    let bytes = crate::auth::printed(
        (line, words),
        directory,
        &cfg.variables,
        (2 * lh_core::argv::LAUNCHER_LIMIT, timeout),
        ("ShellFailed", true),
        (&flag, clock),
    )
    .map_err(located)?;
    let text = String::from_utf8(bytes).map_err(|_| located(Error::new("ShellFailed")))?;

    Argv::read(&text).map_err(located)
}

/// The shells of a session of the profile, in the profile's order: each
/// runs through what `kept` has under its name, else what its line prints
/// in `directory`. So a line is run once for a session, and again only
/// when a person asks.
pub fn shells(cfg: &Config, kept: &[Shell], directory: &Path, clock: &Clock) -> Result<Vec<Shell>> {
    let shell = |(name, _): &(String, String)| {
        let launcher = match kept.iter().find(|shell| shell.name == *name) {
            Some(kept) => kept.launcher.clone(),
            None => launcher(cfg, name, &[], directory, clock)?,
        };
        let name = name.clone();

        Ok(Shell { name, launcher })
    };

    cfg.profile.shells.iter().map(shell).collect()
}

/// A located error already names its writing file, not necessarily the root.
fn root_place(error: Error, path: &Path) -> Error {
    if error
        .facts()
        .iter()
        .any(|fact| matches!(fact, lh_core::error::Fact::Line { .. }))
    {
        error
    } else {
        error.path(path)
    }
}

/// Check every confined target before any prompt or mount is read. The stored
/// paths keep the giver's reach through inputs and replacements.
fn confined(paths: &[(PathBuf, PathBuf)]) -> Result<()> {
    for (path, reach) in paths {
        let real = std::fs::canonicalize(path).map_err(|error| Error::from(error).path(path))?;
        if !real.starts_with(reach) {
            return Err(Error::new("PathEscapes")
                .path(path)
                .with(lh_core::error::Fact::Detail(
                    "directory",
                    crate::error::home(reach),
                )));
        }
    }
    Ok(())
}

/// The prompts the shared settings name, each from its files, else built in.
fn read_prompts(file: &Profile) -> Result<Prompts> {
    confined(&file.confined)?;

    let joined = |paths: &Option<Vec<PathBuf>>, field, built: &str| match paths {
        Some(paths) => prompt(paths, field),
        None => Ok(built.to_owned()),
    };
    let tools = &file.tool_descriptions;
    let described = |path: &PathBuf| prompt(std::slice::from_ref(path), "tool_descriptions");
    let tool = |path: &Option<PathBuf>, built: &str| match path {
        Some(path) => described(path),
        None => Ok(built.to_owned()),
    };
    let shell = |(name, path): (&String, &PathBuf)| Ok((name.clone(), described(path)?));
    let prompts = Prompts {
        instructions: joined(&file.rules, "rules", INSTRUCTIONS)?,
        compact: joined(&file.compact, "compact", COMPACT)?,
        shells: tools.shells.iter().map(shell).collect::<Result<_>>()?,
        mcp: tool(&tools.mcp, MCP)?,
        agent: tool(&tools.agent, AGENT)?,
        mounts: mounted(&file.mounts)?,
    };
    prompts.check()?;
    Ok(prompts)
}
/// The model-readable mounts and the entries that describe themselves.
fn mounted(mounts: &BTreeMap<String, lh_config::layer::Mount>) -> Result<String> {
    let mut skills = Vec::new();
    let mut names = Vec::new();
    // Bound retained discovery data before rendering, across mounts too.
    let mut bytes = 0;
    let size = |bytes: usize| -> Result<()> {
        if bytes > prompts::MOUNTED_LIMIT {
            return Err(Error::new("SkillLimit").field("mounts").with(
                lh_core::error::Fact::Detail("bytes", prompts::MOUNTED_LIMIT.to_string()),
            ));
        }
        Ok(())
    };
    for (name, mount) in mounts {
        if mount.private {
            continue;
        }
        bytes += name.len() + 2;
        size(bytes)?;
        names.push(name.as_str());
        let root = &mount.dir;
        let scan = || -> Result<Vec<PathBuf>> {
            let mut found = Vec::new();
            for (n, entry) in std::fs::read_dir(root)?.enumerate() {
                if n == crate::mounts::ENTRY_LIMIT {
                    let limit = crate::mounts::ENTRY_LIMIT;
                    let reason = format!("a mount's directory holds at most {limit} entries");
                    return Err(Error::new("MountLimit").with(lh_core::error::Fact::Reason(reason)));
                }
                let entry = entry?;
                if let Some(path) = crate::mounts::entry(&entry.path())
                    && (path.file_name().is_some_and(|n| n == "SKILL.md")
                        || path.extension().is_some_and(|ext| ext == "md"))
                {
                    found.push(path);
                }
            }
            found.sort();
            Ok(found)
        };
        for path in scan().map_err(|error| error.field("mounts").path(root))? {
            let read = || -> Result<Option<(String, String)>> {
                let relative = path.strip_prefix(root).expect("mount entry");
                let named = format!("{name}/{}", relative.display());
                let mut head = Vec::new();
                (file::within(root, relative)?)
                    .take(prompts::SKILL_HEAD as u64)
                    .read_to_end(&mut head)?;
                let description = prompts::description(&head)?;
                if description.is_none() && relative.components().count() > 1 {
                    return Err(Error::new("InvalidSkill"));
                }
                if description.is_some() && lh_core::conversation::mounted(&named).is_none() {
                    return Err(Error::new("InvalidSkill"));
                }
                Ok(description.map(|description| (named, description)))
            };
            if let Some(skill) = read().map_err(|error| error.field("mounts").path(&path))? {
                bytes += skill.0.len() + skill.1.len() + 4;
                size(bytes)?;
                skills.push(skill);
            }
        }
    }
    prompts::mounted(&names, &skills).map_err(|error| error.field("mounts"))
}
/// The files at `paths`, joined byte for byte.
fn prompt(paths: &[PathBuf], field: &'static str) -> Result<String> {
    let mut text = String::new();
    for path in paths {
        text += &read(path, PROMPT_LIMIT).map_err(|error| error.field(field))?;
        if text.len() > PROMPT_LIMIT {
            return Err(Error::new("InvalidPrompt").field(field).path(path));
        }
    }
    Ok(text)
}

/// The state directory, independent of whether a config location is available.
/// Relative XDG/HOME values are ignored; discovering paths creates nothing.
pub fn state_root() -> Result<PathBuf> {
    state_root_from(
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}
fn state_root_from(state: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf> {
    state
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .map(|root| root.join("lh"))
        .ok_or(Error::new("StatePathUnavailable"))
}

/// Where the interactive commands keep their files, from the XDG variables or
/// else `HOME`. Relative values are ignored, as the XDG spec requires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config: PathBuf,
    pub sessions: PathBuf,
    /// The ChatGPT login `auth` uses without `--auth-dir`.
    pub auth: PathBuf,
}
impl Paths {
    pub fn discover() -> Result<Self> {
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        Self::from(var("XDG_CONFIG_HOME"), var("XDG_STATE_HOME"), var("HOME"))
    }
    fn from(
        config: Option<PathBuf>,
        state: Option<PathBuf>,
        home: Option<PathBuf>,
    ) -> Result<Self> {
        let home = home.filter(|path| path.is_absolute());
        let config = config
            .filter(|path| path.is_absolute())
            .or_else(|| home.as_ref().map(|home| home.join(".config")))
            .ok_or(Error::new("ConfigPathUnavailable"))?;
        let state = state_root_from(state, home)?;
        Ok(Self {
            config: config.join("lh").join("config.yaml"),
            sessions: state.join("sessions"),
            auth: state.join("chatgpt"),
        })
    }
}

/// The host reader follows links and reports the canonical file identity.
fn tree(path: &Path) -> Result<Tree> {
    Tree::load(path, &mut |path| {
        let path = if path.is_dir() {
            path.join("config.yaml")
        } else {
            path.to_owned()
        };
        let path = std::fs::canonicalize(&path).map_err(|error| Error::from(error).path(&path))?;
        Ok(Source {
            label: crate::error::home(&path),
            text: read(&path, LIMIT)?,
            path,
        })
    })
}

#[cfg(test)]
mod tests {
    include!("config/tests_0.rs");
    include!("config/tests_1.rs");
}

#[cfg(test)]
#[path = "config/closed_tests.rs"]
mod closed_tests;
