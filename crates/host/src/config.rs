//! The configuration on disk: the files a configuration reads, the prompts
//! its fields name, and the host's variables.
//! What the text says is `lh-config`'s; this module reads the files, names
//! them in its errors. It never writes one: the file is the person's.
use crate::{
    error::PathLabel,
    executor::Variables,
    file::{self, absolute},
};
use lh_config::{
    layer::ShellSpec,
    prompts::{self, AGENT, INSTRUCTIONS, MCP, Prompts},
    settings::{self, LIMIT, Profile},
    tree::{Source, Tree},
};
use lh_core::conversation::PROMPT_LIMIT;
use lh_core::error::{Error, Result};
use lh_core::{
    argv::{Argv, Shell},
    usage::Billings,
};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Read,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::Arc,
};

/// The compaction prompt and the prompt after a mid-turn compaction, each of
/// which a field may replace: the engine's, not the configuration's.
pub const COMPACT: &str = include_str!("prompts/compact.md");

/// What a file says of a client: how it looks, how much of a session it
/// shows, whether it notifies, the keys it binds, and what the status bar
/// says of a session.
pub struct Looks {
    pub theme: lh_front::theme::Theme,
    pub status: lh_front::border::Status,
    pub notify: bool,
    pub keys: BTreeMap<String, String>,
    pub zoom: lh_front::zoom::Zoom,
}

/// Maximum number of files and directories tracked for configuration freshness.
/// When a configuration references more than this, `LoadedFiles::changed`
/// conservatively reports changed so edits are never silently missed.
pub const LOADED_FILES_LIMIT: usize = 512;

/// File metadata of one loaded configuration file or mount directory, used to
/// detect edits on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;

        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }

    fn of(path: &Path) -> std::io::Result<Self> {
        std::fs::metadata(path).map(|meta| Self::from_metadata(&meta))
    }
}

/// The files and mount directories read when a configuration was loaded, with
/// their metadata at load time, so a live session can tell whether any of them
/// changed on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedFiles {
    entries: BTreeMap<PathBuf, FileStamp>,
    overflow: bool,
}

impl LoadedFiles {
    fn insert(&mut self, path: PathBuf, stamp: FileStamp) {
        if self.entries.contains_key(&path) || self.entries.len() < LOADED_FILES_LIMIT {
            self.entries.insert(path, stamp);
        } else {
            self.overflow = true;
        }
    }

    fn record_dir(&mut self, path: &Path) -> std::io::Result<()> {
        let stamp = FileStamp::of(path)?;
        self.insert(path.to_owned(), stamp);
        Ok(())
    }

    /// True when tracking overflowed `LOADED_FILES_LIMIT`, or when any
    /// recorded file or directory is missing, unreadable, or has different
    /// metadata on disk than when it was loaded.
    pub fn changed(&self) -> bool {
        self.overflow
            || self
                .entries
                .iter()
                .any(|(path, stamp)| FileStamp::of(path).ok().as_ref() != Some(stamp))
    }
}

/// One selected profile and the shared settings, as `lh-config` resolved them
/// from the files read here, with the host's variables beside them.
#[derive(Clone)]
pub struct Config {
    settings: settings::Config,
    /// The host's variables, which every child process gets whole.
    pub variables: Arc<Variables>,
    /// The configuration and prompt files read to build this configuration.
    files: LoadedFiles,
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
    /// picks, and the model `model` names for this run or else the one the
    /// profile names; any error names the file.
    pub fn load(path: &Path, profile: Option<&str>, model: Option<&str>) -> Result<Self> {
        let path = absolute(path)?;
        let (tree, files) = tree(&path)?;
        Self::parse(&path, profile, model, &tree, files)
    }

    /// The configuration and prompt files read to build this configuration.
    pub fn loaded_files(&self) -> &LoadedFiles {
        &self.files
    }

    /// Resolve settings and prompts, retaining the host environment.
    fn parse(
        path: &Path,
        profile: Option<&str>,
        model: Option<&str>,
        tree: &Tree,
        mut files: LoadedFiles,
    ) -> Result<Self> {
        let settings = settings::Config::parse(path, tree, profile, model, |file| {
            read_prompts(file, &mut files)
        })
        .map_err(|error| root_place(error, path))?;
        Ok(Self {
            settings,
            variables: Arc::new(Variables::new(std::env::vars_os().collect())),
            files,
        })
    }

    /// The default profile's host settings, without reading prompts or requiring
    /// its model to be usable yet; authentication can precede model setup.
    pub fn authentication(path: &Path) -> Result<(Option<PathBuf>, bool)> {
        let path = absolute(path)?;
        settings::authentication(&tree(&path)?.0, confined)
    }

    /// How every provider and model the file at `path` holds bills, keyed by
    /// the endpoint and the model id a session log keeps: `lh stats` reads
    /// logs it already has, and can only ask the file what those mean now.
    pub fn billings(path: &Path) -> Result<Billings> {
        let path = absolute(path)?;
        let (tree, _) = tree(&path)?;

        lh_config::billing::billings(&tree).map_err(|error| root_place(error, &path))
    }

    /// Every listed profile from `path`, parsing the configuration tree once.
    pub fn load_listed(path: &Path) -> Result<Vec<Self>> {
        let path = absolute(path)?;
        let (tree, files) = tree(&path)?;
        let names = settings::Config::names(&tree).map_err(|error| root_place(error, &path))?;
        names
            .iter()
            .map(|name| Self::parse(&path, Some(name), None, &tree, files.clone()))
            .collect()
    }

    /// The canonical id of the model `name` names in the file at `path`.
    pub fn canonical_model_id(path: &Path, name: &str) -> Result<String> {
        let path = absolute(path)?;
        settings::Config::canonical_model_id(&tree(&path)?.0, name)
    }

    /// The listed profiles, the default first.
    pub fn offered(path: &Path) -> Result<Vec<String>> {
        let path = absolute(path)?;
        settings::Config::offered(&tree(&path)?.0)
    }

    /// The models the file's root `models` map holds, in written order.
    pub fn models(path: &Path) -> Result<Vec<String>> {
        let path = absolute(path)?;
        settings::Config::model_names(&tree(&path)?.0)
    }

    /// How the file at `path` says a client looks, how much of a session it
    /// shows and whether it notifies, the keys it binds, and what the
    /// status bar says of a session.
    pub fn looks(path: &Path) -> Result<Looks> {
        let path = absolute(path)?;
        let looks = tree(&path).and_then(|(tree, _)| {
            let theme = lh_config::theme::theme(&tree)?;
            let status = lh_config::border::status(&tree)?;
            let notify = lh_config::notify::notify(&tree)?;
            let keys = lh_config::keys::keys(&tree)?;
            let zoom = lh_config::zoom::zoom(&tree)?;

            Ok(Looks {
                theme,
                status,
                notify,
                keys,
                zoom,
            })
        });

        looks.map_err(|error| root_place(error, &path))
    }

    /// Read all listed and reachable profiles and prompts, aggregating failures.
    /// Loading and checking never run a shell, key command or server.
    pub fn check(path: &Path) -> Result<lh_config::check::Check> {
        Self::check_with(path, |_| Ok(()))
    }

    /// As [`Self::check`], also running `validate_keys` on any parsed `keys`
    /// map in the same pass so its error shares the file and field context.
    pub fn check_with(
        path: &Path,
        validate_keys: impl FnOnce(&BTreeMap<String, String>) -> Result<()>,
    ) -> Result<lh_config::check::Check> {
        let path = absolute(path)?;
        let checked = tree(&path).and_then(|(tree, _)| {
            lh_config::check::check(&path, &tree, |file| {
                read_prompts(file, &mut LoadedFiles::default())
            })
        });
        let mut checked = match checked {
            Ok(checked) => checked,
            Err(error) if error.name() == Error::FILE_NOT_FOUND && !path.exists() => {
                return Err(error);
            }
            Err(error) => lh_config::check::Check::failed(error),
        };
        if !checked.keys.is_empty()
            && let Err(error) = validate_keys(&checked.keys)
        {
            checked.errors.push(error.field("keys"));
        }
        for error in &mut checked.errors {
            *error = root_place(error.clone(), &path);
        }
        Ok(checked)
    }

    /// The settings that apply with `profile`, else as `run` picks them, as
    /// an inspection view, each field saying where its value comes from.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let path = absolute(path)?;
        let (tree, files) = tree(&path)?;
        let cfg = Self::parse(&path, profile, None, &tree, files)?;
        lh_config::show::show(&cfg, &tree, crate::error::home)
    }
}

/// Where a shell runs: where lh itself runs, as the profile writes it.
const PWD: &str = "$PWD";
/// The directory of a shell that runs where its target does.
const TARGET: &str = "$target";
/// A target naming the directory the shell ran in before.
const PREVIOUS: &str = "-";

/// The shell `spec` of the profile, resolved against this host: what its
/// commands run through, where and how, without running anything. `target`
/// names where the shell runs, over the record's for this session alone;
/// `base_dir` is what `$PWD` and a relative directory are read from, and
/// `previous_cwd` the directory a target `-` goes back to.
pub fn resolve_shell(
    cfg: &Config,
    spec: &ShellSpec,
    target: Option<&str>,
    base_dir: &Path,
    previous_cwd: Option<&Path>,
) -> Result<Shell> {
    resolved(cfg, spec, target, base_dir, previous_cwd)
        .map_err(|error| shell_error(cfg, &spec.name, error))
}

/// The shell's record resolved: each failure names the profile and the shell.
fn resolved(
    cfg: &Config,
    spec: &ShellSpec,
    target: Option<&str>,
    base_dir: &Path,
    previous_cwd: Option<&Path>,
) -> Result<Shell> {
    let target = target_of(target.or(spec.target.as_deref()), base_dir)?;
    let cwd = match spec.cwd.as_deref() {
        None => None,
        Some(TARGET) => Some(target_directory(
            cfg,
            target.as_deref(),
            previous_cwd,
            base_dir,
        )?),
        Some(directory) => Some(directory_of(cfg, Path::new(directory), base_dir)?),
    };
    // A shell that runs where its target does runs the command where that
    // directory turned out to be: the canonical path, not the text it began as.
    let launcher_target = match spec.cwd.as_deref() {
        Some(TARGET) => Some(directory_text(cwd.as_deref())?),
        _ => target.as_deref(),
    };
    let launcher = launcher_of(&spec.command, launcher_target)?;

    Ok(Shell {
        name: spec.name.clone(),
        launcher,
        cwd,
        input: spec.input,
        env: spec.env.clone(),
    })
}

/// The shell `name` of the profile, resolved: `target` overrides the record's
/// for this session alone, and the directory the session's shell already runs
/// in is what `$PWD` and its relative directories are read from, `launch_dir`
/// until it has one. `previous_cwd` is the directory a target `-` goes back
/// to.
pub fn shell_for(
    cfg: &Config,
    name: &str,
    target: Option<&str>,
    current_cwd: Option<&Path>,
    previous_cwd: Option<&Path>,
    launch_dir: &Path,
) -> Result<Shell> {
    let named = |spec: &&ShellSpec| spec.name == name;
    let spec = (cfg.profile.shells.iter())
        .find(named)
        .ok_or_else(|| shell_error(cfg, name, Error::new("UnknownShell")))?;
    let base_dir = current_cwd.unwrap_or(launch_dir);

    movable(cfg, spec, target)?;
    resolve_shell(cfg, spec, target, base_dir, previous_cwd)
}

/// Whether the record of `spec` takes a target: where its commands run is
/// read from `$target`, or one of the words it runs is.
pub fn moves(spec: &ShellSpec) -> bool {
    let target = TARGET;
    if spec.cwd.as_deref() == Some(target) {
        return true;
    }
    let program = spec.command.program.as_os_str();
    let words = std::iter::once(program).chain((spec.command.args.iter()).map(OsStr::new));

    words.into_iter().any(|word| word == OsStr::new(target))
}

/// Refuses a target named for a shell whose record takes none: it runs where
/// its record says, and a where that changes nothing is said, not recorded.
fn movable(cfg: &Config, spec: &ShellSpec, target: Option<&str>) -> Result<()> {
    if target.is_some() && !moves(spec) {
        return Err(shell_error(
            cfg,
            &spec.name,
            Error::new("ShellUnchangeable"),
        ));
    }

    Ok(())
}

/// The shells of a session of the profile, in the profile's order: a shell an
/// override names runs where the override says, one the session already has
/// keeps what it had, and a new one runs where its record says, in
/// `directory`. An override names a shell by the name of its tool, and the
/// one that names none is the first shell's.
pub fn shells(
    cfg: &Config,
    kept: &[Shell],
    overrides: &[(Option<String>, String)],
    directory: &Path,
) -> Result<Vec<Shell>> {
    for (name, _) in overrides {
        known(cfg, name.as_deref())?;
    }

    let mut found = Vec::new();
    for (index, spec) in (cfg.profile.shells.iter()).enumerate() {
        let given = override_for(overrides, index, &spec.name);
        let shell = match (given, kept_of(kept, &spec.name)) {
            (Some(target), _) => {
                movable(cfg, spec, Some(target))?;
                resolve_shell(cfg, spec, Some(target), directory, None)?
            }
            (None, Some(shell)) => shell.clone(),
            (None, None) => resolve_shell(cfg, spec, None, directory, None)?,
        };
        found.push(shell);
    }
    Ok(found)
}

/// That an override names a shell the profile has: by its name, or with no
/// name the first shell's, which a profile with no shell does not have.
fn known(cfg: &Config, name: Option<&str>) -> Result<()> {
    let unknown = |shell: &str| shell_error(cfg, shell, Error::new("UnknownShell"));
    let Some(name) = name else {
        return match cfg.profile.shells.is_empty() {
            true => Err(unknown(lh_core::argv::SHELL_NAME)),
            false => Ok(()),
        };
    };
    let known = |spec: &ShellSpec| spec.name == name;

    match (cfg.profile.shells.iter()).any(known) {
        true => Ok(()),
        false => Err(unknown(name)),
    }
}

/// What the last override of the shell at `index` says, for the shell named
/// `name`, or the one with no name for the first shell.
fn override_for<'a>(
    overrides: &'a [(Option<String>, String)],
    index: usize,
    name: &str,
) -> Option<&'a str> {
    let names = |(given, _): &&(Option<String>, String)| match given {
        Some(given) => given == name,
        None => index == 0,
    };
    let last = (overrides.iter()).rev().find(names)?;

    Some(last.1.as_str())
}

/// What the session keeps of the shell `name`, when it has one.
fn kept_of<'a>(kept: &'a [Shell], name: &str) -> Option<&'a Shell> {
    (kept.iter()).find(|shell| shell.name == name)
}

/// The target the shell runs on: the override's, else its record's, with
/// `$PWD` read as where lh itself runs.
fn target_of(target: Option<&str>, base_dir: &Path) -> Result<Option<String>> {
    let Some(target) = target else {
        return Ok(None);
    };
    if target != PWD {
        return Ok(Some(target.to_owned()));
    }
    let here = (base_dir.to_str()).ok_or(Error::new("InvalidTarget"))?;

    Ok(Some(here.to_owned()))
}

/// The directory of a shell whose `cwd` is `$target`: where its target runs,
/// or with `-` the directory the shell ran in before.
fn target_directory(
    cfg: &Config,
    target: Option<&str>,
    previous_cwd: Option<&Path>,
    base_dir: &Path,
) -> Result<PathBuf> {
    let target = target.ok_or(Error::new("MissingTarget"))?;
    let path = match target {
        PREVIOUS => previous_cwd.ok_or(Error::new("MissingPrevious"))?,
        _ => Path::new(target),
    };

    directory_of(cfg, path, base_dir)
}

/// The directory `path` names: a leading `~` is the host's home, a relative
/// path is read from `base_dir`, and what it leads to must be a directory.
fn directory_of(cfg: &Config, path: &Path, base_dir: &Path) -> Result<PathBuf> {
    let path = home(cfg, path)?;
    let path = match path.is_absolute() {
        true => path,
        false => base_dir.join(path),
    };
    let real = std::fs::canonicalize(&path).map_err(|error| Error::from(error).path(&path))?;
    if !real.is_dir() {
        let not_a_directory = std::io::Error::from_raw_os_error(libc::ENOTDIR);

        return Err(Error::from(not_a_directory).path(&real));
    }
    Ok(real)
}

/// `path` with a leading `~` or `~/` read as the home directory the
/// configuration's variables name.
fn home(cfg: &Config, path: &Path) -> Result<PathBuf> {
    let Some(text) = path.to_str() else {
        return Ok(path.to_owned());
    };
    let Some(rest) = text.strip_prefix('~') else {
        return Ok(path.to_owned());
    };
    // Only `~` and `~/…` are the home directory: `~user` is another one.
    if !rest.is_empty() && !rest.starts_with('/') {
        return Ok(path.to_owned());
    }
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let named = (cfg.variables.iter()).find(|(name, _)| name == "HOME");
    let home = named
        .map(|(_, value)| PathBuf::from(value))
        .ok_or(Error::new("MissingHome"))?;

    Ok(match rest.is_empty() {
        true => home,
        false => home.join(rest),
    })
}

/// A directory as a launcher's word, which a shell that runs in one has.
fn directory_text(cwd: Option<&Path>) -> Result<&str> {
    let cwd = cwd.ok_or(Error::new("MissingTarget"))?;

    (cwd.to_str()).ok_or(Error::new("InvalidTarget"))
}

/// What the shell's commands run through: the record's argv, with a
/// whole-word `$target` read as where the shell runs.
fn launcher_of(command: &Argv, target: Option<&str>) -> Result<Argv> {
    let substitute = |word: &str| -> Result<String> {
        if word != TARGET {
            return Ok(word.to_owned());
        }

        target.map(str::to_owned).ok_or(Error::new("MissingTarget"))
    };
    let program = (command.program.to_str()).ok_or(Error::new("InvalidArgv"))?;
    let mut words = vec![substitute(program)?];
    for arg in &command.args {
        words.push(substitute(arg)?);
    }
    let launcher = Argv::try_from(words)?;
    launcher.shell()?;

    Ok(launcher)
}

/// `error` naming the profile and the shell it is about, and the field.
fn shell_error(cfg: &Config, name: &str, error: Error) -> Error {
    (error.with(lh_core::error::Fact::Detail("profile", cfg.name.clone())))
        .with(lh_core::error::Fact::Detail("shell", name.to_owned()))
        .field("shells")
        .path(&cfg.path)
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

/// The prompts the shared settings name, each from its files, else built in,
/// recording each prompt file's metadata before reading it.
fn read_prompts(file: &Profile, files: &mut LoadedFiles) -> Result<Prompts> {
    confined(&file.confined)?;

    let read_joined = |paths: &Option<Vec<PathBuf>>,
                       field: &'static str,
                       built: &str,
                       files: &mut LoadedFiles| match paths {
        Some(paths) => prompt_tracked(paths, field, files),
        None => Ok(built.to_owned()),
    };
    let tools = &file.tool_descriptions;
    let read_tool = |path: &Option<PathBuf>, built: &str, files: &mut LoadedFiles| match path {
        Some(path) => prompt_tracked(std::slice::from_ref(path), "tool_descriptions", files),
        None => Ok(built.to_owned()),
    };
    // A shell describes itself by its record's `description`; the others
    // read as the shell prompt the version brings.
    let mut shells = BTreeMap::new();
    for spec in &file.shells {
        let Some(path) = &spec.description else {
            continue;
        };
        shells.insert(
            spec.name.clone(),
            prompt_tracked(std::slice::from_ref(path), "shells", files)?,
        );
    }
    let prompts = Prompts {
        instructions: read_joined(&file.rules, "rules", INSTRUCTIONS, files)?,
        compact: read_joined(&file.compact, "compact", COMPACT, files)?,
        shells,
        mcp: read_tool(&tools.mcp, MCP, files)?,
        agent: read_tool(&tools.agent, AGENT, files)?,
        mounts: mounted(&file.mounts, !file.shells.is_empty(), files)?,
    };
    prompts.check()?;
    Ok(prompts)
}
/// The model-readable mounts and the entries that describe themselves.
fn mounted(
    mounts: &BTreeMap<String, lh_config::layer::Mount>,
    scan_skills: bool,
    files: &mut LoadedFiles,
) -> Result<String> {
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
        if !scan_skills {
            continue;
        }
        let root = &mount.dir;
        files
            .record_dir(root)
            .map_err(|error| Error::from(error).field("mounts").path(root))?;
        let scan = |files: &mut LoadedFiles| -> Result<Vec<PathBuf>> {
            let mut found = Vec::new();
            for (n, entry) in std::fs::read_dir(root)?.enumerate() {
                if n == crate::mounts::ENTRY_LIMIT {
                    let limit = crate::mounts::ENTRY_LIMIT;
                    let reason = format!("a mount's directory holds at most {limit} entries");
                    return Err(Error::new("MountLimit").with(lh_core::error::Fact::Reason(reason)));
                }
                let entry = entry?;
                let entry_path = entry.path();
                if entry_path.is_dir() {
                    files.record_dir(&entry_path)?;
                }
                if let Some(path) = crate::mounts::entry(&entry_path)
                    && (path.file_name().is_some_and(|n| n == "SKILL.md")
                        || path.extension().is_some_and(|ext| ext == "md"))
                {
                    found.push(path);
                }
            }
            found.sort();
            Ok(found)
        };
        for path in scan(files).map_err(|error| error.field("mounts").path(root))? {
            let mut read = || -> Result<Option<(String, String)>> {
                let relative = path.strip_prefix(root).expect("mount entry");
                let named = format!("{name}/{}", relative.display());
                let file = file::within(root, relative)?;
                let stamp = FileStamp::from_metadata(&file.metadata()?);
                files.insert(path.clone(), stamp);
                let mut head = Vec::new();
                file.take(prompts::SKILL_HEAD as u64)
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
/// Reads a regular UTF-8 file of at most `limit` bytes, returning both its
/// text and the metadata of the exact opened file descriptor.
fn read_stamped(path: &Path, limit: usize) -> Result<(String, FileStamp)> {
    let file = file::regular(path)?;
    let meta = file
        .metadata()
        .map_err(|error| Error::from(error).path(path))?;
    let stamp = FileStamp::from_metadata(&meta);
    let bytes = file::read_all(file, limit).map_err(|error| error.path(path))?;
    let text = String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8").path(path))?;
    Ok((text, stamp))
}

/// The files at `paths`, joined byte for byte, recording each opened file's
/// metadata without a separate stat.
fn prompt_tracked(
    paths: &[PathBuf],
    field: &'static str,
    files: &mut LoadedFiles,
) -> Result<String> {
    let mut text = String::new();
    for path in paths {
        let (part, stamp) = read_stamped(path, PROMPT_LIMIT).map_err(|error| error.field(field))?;
        files.insert(path.clone(), stamp);
        text += &part;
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

/// The host reader follows links and reports the canonical file identity,
/// recording the metadata of every opened file in the tree under both its
/// canonical and its entry path, so symlink retargets are detected without
/// a stat/open race.
fn tree(path: &Path) -> Result<(Tree, LoadedFiles)> {
    let mut files = LoadedFiles::default();
    let tree = Tree::load(path, &mut |path| {
        let entry = if path.is_dir() {
            path.join("config.yaml")
        } else {
            path.to_owned()
        };
        let canonical =
            std::fs::canonicalize(&entry).map_err(|error| Error::from(error).path(&entry))?;
        let (text, stamp) = read_stamped(&canonical, LIMIT)?;
        files.insert(canonical.clone(), stamp.clone());
        if entry != canonical {
            files.insert(entry, stamp);
        }
        Ok(Source {
            label: crate::error::home(&canonical),
            text,
            path: canonical,
        })
    })?;
    Ok((tree, files))
}

#[cfg(test)]
mod tests {
    include!("config/tests_0.rs");
    include!("config/tests_1.rs");
}

#[cfg(test)]
#[path = "config/closed_tests.rs"]
mod closed_tests;
