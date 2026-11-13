//! The configuration on disk: the files a configuration reads, the prompts
//! its fields name, and the host's variables.
//! What the text says is `lh-config`'s; this module reads the files, names
//! them in its errors, and writes the default with `lh init`.
use crate::clock::Clock;
use crate::{
    error::PathLabel,
    executor::Variables,
    file::{self, absolute, read},
};
use lh_config::{
    document::{Document, base, resolve},
    layer::DEFAULT,
    prompts::{self, AGENT, INSTRUCTIONS, MCP, Prompts, SHELL},
    settings::{self, File, LIMIT},
};
use lh_core::argv::Argv;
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

/// One selected profile and the shared settings, as `lh-config` merged them
/// from the files read here, with the host's variables beside them.
#[derive(Clone)]
pub struct Config {
    settings: settings::Config,
    /// The host's variables, which every child process gets whole.
    pub variables: Arc<Variables>,
    /// The saved shell, or the profile's command resolved for a new session.
    pub shell: Option<lh_core::argv::Argv>,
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
    /// The file at `path`, merged, with `profile` or else the one the file
    /// picks; any error names the file.
    pub fn load(path: &Path, profile: Option<&str>) -> Result<Self> {
        let path = absolute(path)?;
        let documents = documents(&path)?;
        Self::parse(&path, profile, &documents)
    }

    /// Merge the documents with their resolved prompts and the host environment.
    fn parse(path: &Path, profile: Option<&str>, documents: &[Document]) -> Result<Self> {
        let settings = settings::Config::parse(path, documents, profile, read_prompts)
            .map_err(|error| error.path(path))?;
        Ok(Self {
            settings,
            variables: Arc::new(Variables::new(std::env::vars_os().collect())),
            shell: None,
        })
    }

    /// The settings without a profile, with `ca_file` resolved, for a
    /// command that needs none.
    pub fn file(path: &Path) -> Result<File> {
        let path = absolute(path)?;
        let file = documents(&path).and_then(|documents| File::shared(&documents));
        file.map_err(|error| error.path(&path))
    }

    pub fn names(path: &Path) -> Result<Vec<String>> {
        let path = absolute(path)?;
        let names = documents(&path).map(|documents| settings::Config::names(&documents));
        names.map_err(|error| error.path(&path))
    }

    /// The settings that apply with `profile`, else as `run` picks them, as
    /// a config file lh loads, each line saying where its value comes from.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let path = absolute(path)?;
        let documents = documents(&path)?;
        let cfg = Self::parse(&path, profile, &documents)?;
        lh_config::show::show(&cfg, &documents, crate::error::home)
    }
}

/// The shell a new session starts with: what the profile's `shell` command
/// prints, one word per line, run in `directory` with the configuration's
/// variables. A failure, or words a session cannot keep, names the field.
pub fn shell(cfg: &Config, directory: &Path, clock: &Clock) -> Result<Argv> {
    let located = |error: Error| {
        (error.with(lh_core::error::Fact::Detail("profile", cfg.name.clone())))
            .field("shell")
            .path(&cfg.path)
    };
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    let flag = crate::cancel::Flag::new(false);
    let bytes = crate::auth::printed(
        &cfg.profile.shell,
        directory,
        &cfg.variables,
        (2 * lh_core::argv::LAUNCHER_LIMIT, timeout),
        "ShellFailed",
        (&flag, clock),
    )
    .map_err(located)?;
    let text = String::from_utf8(bytes).map_err(|_| located(Error::new("ShellFailed")))?;
    Argv::read(&text).map_err(located)
}

/// The prompts the shared settings name, each from its files, else built in.
fn read_prompts(file: &File) -> Result<Prompts> {
    let joined = |paths: &Option<Vec<PathBuf>>, field, built: &str| match paths {
        Some(paths) => prompt(paths, field),
        None => Ok(built.to_owned()),
    };
    let tools = &file.tool_descriptions;
    let tool = |path: &Option<PathBuf>, built: &str| match path {
        Some(path) => prompt(std::slice::from_ref(path), "tool_descriptions"),
        None => Ok(built.to_owned()),
    };
    let prompts = Prompts {
        instructions: joined(&file.rules, "rules", INSTRUCTIONS)?,
        compact: joined(&file.compact, "compact", COMPACT)?,
        shell: tool(&tools.shell, SHELL)?,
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
        if mount.model != lh_config::layer::ModelAccess::Read {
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
                    return Err(Error::new("MountLimit"));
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
                (file::regular(&path)?)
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

/// Write the default configuration to `path`, and whether it did: one
/// there as written is kept. One that differs fails, or with
/// `force` moves to `NAME.old`, which must not exist yet; it is replaced
/// only once its old bytes are on disk there, and a failed write leaves it
/// as it was.
pub fn init(path: &Path, force: bool) -> Result<bool> {
    let dir = base(path)?;
    let old = match file::missing(file::read_bytes(path, LIMIT))? {
        Some(old) if old == DEFAULT.as_bytes() => return Ok(false),
        Some(_) if !force => return Err(Error::new(Error::PATH_ALREADY_EXISTS).path(path)),
        old => old,
    };
    file::create_dir(dir)?;
    let Some(old) = old else {
        durable(path, DEFAULT.as_bytes())?;
        sync(dir)?;
        return Ok(true);
    };
    let mut saved = path.to_owned().into_os_string();
    saved.push(".old");
    let saved = PathBuf::from(saved);
    if saved.symlink_metadata().is_ok() {
        return Err(Error::new(Error::PATH_ALREADY_EXISTS).path(&saved));
    }
    durable(&saved, &old)?;
    let mut temporary = path.to_owned().into_os_string();
    temporary.push(format!("-{}.tmp", file::random()?));
    let temporary = PathBuf::from(temporary);
    let replaced = durable(&temporary, DEFAULT.as_bytes())
        .and_then(|()| sync(dir))
        .and_then(|()| std::fs::rename(&temporary, path).map_err(|e| Error::from(e).path(path)));
    if let Err(error) = replaced {
        // The file stays as it was: drop the copy and the temporary.
        let _ = std::fs::remove_file(&temporary);
        let _ = std::fs::remove_file(&saved);
        return Err(error);
    }
    sync(dir)?;
    Ok(true)
}
/// A new private file at `path` holding `bytes`, on disk once this returns;
/// one that fails partway is removed.
fn durable(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut options = std::fs::OpenOptions::new();
    let opened = options.write(true).create_new(true).mode(0o600).open(path);
    let mut created = opened.map_err(|error| Error::from(error).path(path))?;
    let written = created.write_all(bytes).and_then(|()| created.sync_all());
    written.map_err(|error| {
        let _ = std::fs::remove_file(path);
        Error::from(error).path(path)
    })
}
/// Put `dir`'s entries on disk: a rename after this cannot outlive the files
/// it depends on.
fn sync(dir: &Path) -> Result<()> {
    let synced = std::fs::File::open(dir).and_then(|dir| dir.sync_all());
    synced.map_err(|error| Error::from(error).path(dir))
}

/// The document in `source`, read from `path`, its errors naming the file.
fn parsed(path: PathBuf, source: String, recorded: bool) -> Result<Document> {
    Document::new(path.clone(), source, recorded).map_err(|error| error.path(&path))
}
fn document(path: &Path) -> Result<Document> {
    parsed(path.to_owned(), read(path, LIMIT)?, false)
}
/// The files a configuration applies, the one named last: what it includes
/// apply beneath it, a later file over an earlier one. Only the command-line
/// file includes, so there is no cycle to find.
fn documents(path: &Path) -> Result<Vec<Document>> {
    let root = document(path)?;
    let mut out = Vec::new();
    for name in root.includes().unwrap_or_default().to_vec() {
        let at = |error: Error| error.field("include");
        let path = resolve(base(&root.path)?, &name).map_err(at)?;
        let included = document(&path).map_err(at)?;
        if included.includes().is_some() {
            let error = Error::new("NestedInclude").path(&included.path);
            return Err(at(error));
        }
        out.push(included);
    }
    out.push(root);
    Ok(out)
}
#[cfg(test)]
mod tests {
    include!("config/tests_0.rs");
    include!("config/tests_1.rs");
}
