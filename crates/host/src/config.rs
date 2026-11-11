//! The configuration on disk: the files a configuration reads, the prompts
//! its fields name, the host's variables, and a session's snapshot of them.
//! What the text says is `lh-config`'s; this module reads the files, names
//! them in its errors, and writes the default with `lh init`.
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
use lh_core::conversation::PROMPT_LIMIT;
use lh_core::error::{Error, Result};
use serde::{Deserialize, Serialize};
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
pub const RESUME: &str = include_str!("prompts/resume.md");

/// One selected profile and the shared settings, as `lh-config` merged them
/// from the files read here, with the host's variables beside them.
#[derive(Clone)]
pub struct Config {
    settings: settings::Config,
    /// The host's variables, which every child process gets whole. A shared
    /// runtime supplies the submitting view's.
    pub variables: Arc<Variables>,
    /// The shell a new session from this configuration starts with, once a
    /// view chose it: the session's it came from, or what `view::start` ran
    /// the profile's `shell` command for. None names no new session.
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
        Self::parse(&path, profile, &documents, None)
    }

    /// As `load`, with `profile`, else `last` while the file still has it,
    /// from one read and parse of the file (UX14).
    pub fn load_last(path: &Path, profile: Option<&str>, last: Option<&str>) -> Result<Self> {
        let path = absolute(path)?;
        let documents = documents(&path)?;
        let names = settings::Config::names(&documents);
        let last = last.filter(|last| names.iter().any(|name| name == last));
        Self::parse(&path, profile.or(last), &documents, None)
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            source: self.source().to_owned(),
            includes: (self.includes().iter())
                .map(|(path, source)| Include {
                    path: path.clone(),
                    source: source.to_string(),
                })
                .collect(),
            prompts: self.prompts.clone(),
        }
    }

    pub fn restore(
        path: &Path,
        profile: &str,
        snapshot: Snapshot,
        variables: Arc<Variables>,
    ) -> Result<Self> {
        snapshot.validate()?;
        let mut documents = Vec::new();
        for include in snapshot.includes {
            documents.push(parsed(include.path, include.source, true)?);
        }
        documents.push(parsed(path.to_owned(), snapshot.source, true)?);
        let restored = (snapshot.prompts, variables);
        Self::parse(path, Some(profile), &documents, Some(restored))
    }

    /// The documents merged: a restored session's prompts and variables, or
    /// else the prompts the fields name, read now, and this process's
    /// variables.
    fn parse(
        path: &Path,
        profile: Option<&str>,
        documents: &[Document],
        restored: Option<(Prompts, Arc<Variables>)>,
    ) -> Result<Self> {
        let (kept, variables) = restored.unzip();
        let settings = settings::Config::parse(path, documents, profile, |file| match kept {
            Some(prompts) => Ok(prompts),
            None => read_prompts(file),
        });
        let settings = settings.map_err(|error| error.path(path))?;
        let variables =
            variables.unwrap_or_else(|| Arc::new(Variables::new(std::env::vars_os().collect())));
        Ok(Self {
            settings,
            variables,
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

    /// The names of the profiles in the file at `path` that lh offers.
    /// `current` is always offered.
    pub fn shown(path: &Path, current: &str) -> Result<Vec<String>> {
        let path = absolute(path)?;
        let shown = documents(&path).map(|documents| settings::Config::shown(&documents, current));
        shown.map_err(|error| error.path(&path))
    }

    /// The settings that apply with `profile`, else as `run` picks them, as
    /// a config file lh loads, each line saying where its value comes from.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let path = absolute(path)?;
        let documents = documents(&path)?;
        let cfg = Self::parse(&path, profile, &documents, None)?;
        lh_config::show::show(&cfg, &documents, crate::error::home)
    }
}

/// A validated view's source and resolved prompts, not a second settings schema.
/// Re-merging uses the same parser, reopening no mutable prompt or config file.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    source: String,
    /// The files the configuration included, and where each was, in the
    /// order they applied.
    includes: Vec<Include>,
    prompts: Prompts,
}
/// One file a snapshot keeps: a config edit never changes a session past.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Include {
    path: PathBuf,
    source: String,
}
impl Snapshot {
    pub fn validate(&self) -> Result<()> {
        let long = |source: &str| source.len() > LIMIT;
        if long(&self.source) || (self.includes.iter()).any(|include| long(&include.source)) {
            return Err(Error::new("InputLimit"));
        }
        self.prompts.check()
    }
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
        resume: joined(&file.resume, "resume", RESUME)?,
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
    use super::*;
    use lh_config::settings::frame;
    use lh_config::{layer::PromptCache, settings::RETRY_MAX};
    use lh_core::{
        json::Int,
        warming,
        wire::{CacheTtl, Wire},
    };
    use lh_testkit::{TempDir, tempdir};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    /// A config from `source` as the loader reads it, holding no include.
    fn from_source(path: &Path, profile: Option<&str>, source: Arc<str>) -> Result<Config> {
        let document = parsed(path.to_owned(), source.to_string(), false)?;
        Config::parse(path, profile, &[document], None)
    }
    fn config(value: Value) -> Result<Config> {
        from_source(
            Path::new("/tmp/config.yaml"),
            None,
            value.to_string().into(),
        )
    }
    /// A profile on Anthropic's wire with `fields`.
    fn claude(fields: Value) -> Value {
        let mut profile = json!({"wire": "anthropic_messages", "max_tokens": 1000});
        profile
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        profile
    }
    fn error(value: Value) -> &'static str {
        config(value).err().unwrap().name()
    }
    /// A file with one profile `a`: a valid endpoint and model plus `fields`.
    fn profile(fields: Value) -> Value {
        let mut profile = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
        profile
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"profiles": {"a": profile}})
    }
    /// A temporary directory and its `config.yaml`, holding `file` unless null.
    fn dir(file: &Value) -> (TempDir, PathBuf) {
        let tmp = tempdir();
        let path = tmp.path().join("config.yaml");
        if !file.is_null() {
            put(&path, file);
        }
        (tmp, path)
    }
    fn put(path: &Path, text: impl ToString) {
        std::fs::write(path, text.to_string()).unwrap();
    }
    /// Asserts `result` failed as `name`, its report holding `text`.
    fn fails<T>(result: Result<T>, name: &str, text: &str) -> Error {
        let error = result.err().unwrap();
        let report = error.report(false);
        assert_eq!(error.name(), name, "{report}");
        assert!(report.contains(text), "{report}");
        error
    }
    fn prompts(p: &mut Prompts) -> [&mut String; 6] {
        [
            &mut p.instructions,
            &mut p.compact,
            &mut p.resume,
            &mut p.shell,
            &mut p.mcp,
            &mut p.agent,
        ]
    }

    #[test]
    fn prompt_fields_join_their_files_and_unset_ones_are_built_in() {
        let mut file = profile(json!({"rules": ["a.md", "b.md", "a.md"]}));
        file["compact"] = json!(["b.md"]);
        file["tool_descriptions"] = json!({"mcp": "a.md"});
        let (tmp, path) = dir(&file);
        put(&tmp.path().join("a.md"), "one\n");
        put(&tmp.path().join("b.md"), "two");
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.prompts.instructions, "one\ntwoone\n");
        assert_eq!(cfg.prompts.compact, "two");
        assert_eq!(cfg.prompts.mcp, "one\n");
        // A tool the field leaves out keeps its built-in description, as
        // does a prompt no field names.
        assert_eq!(cfg.prompts.shell, SHELL);
        assert_eq!(cfg.prompts.resume, RESUME);
        std::fs::remove_file(tmp.path().join("b.md")).unwrap();
        fails(Config::load(&path, None), "FileNotFound", "field `rules`");
        // Unset, every prompt is built in; a profile sets its own.
        let mut cfg = config(profile(json!({}))).unwrap();
        let built = [INSTRUCTIONS, COMPACT, RESUME, SHELL, MCP, AGENT];
        assert_eq!(prompts(&mut cfg.prompts).map(|p| p.clone()), built);
        let cfg = config(profile(json!({"rules": []}))).unwrap();
        assert_eq!(cfg.prompts.instructions, "");
        // An empty compaction or resume prompt fails, naming its field.
        for field in ["compact", "resume"] {
            fails(config(profile(json!({field: []}))), "InvalidPrompt", field);
        }
        let other = profile(json!({"tool_descriptions": {"other": "a.md"}}));
        assert_eq!(error(other), "InvalidYaml");
    }

    #[test]
    fn rules_are_a_profiles_own_and_never_the_files() {
        let (tmp, path) = dir(&Value::Null);
        put(&tmp.path().join("own.md"), "own\n");
        let body = "\x20 a:\n\
                      \x20\x20\x20 endpoint: 'https://p.invalid/x'\n\
                      \x20\x20\x20 model: m\n\
                      \x20\x20\x20 rules: [own.md]\n";
        put(&path, format!("profiles:\n{body}"));
        let cfg = Config::load(&path, Some("a")).unwrap();
        assert_eq!(cfg.prompts.instructions, "own\n");
        let shown = Config::show(&path, Some("a")).unwrap();
        assert!(shown.contains("own.md\"]  # profile"), "{shown}");
        // A file-level list would be a default no model wrote.
        put(&path, format!("rules: [own.md]\nprofiles:\n{body}"));
        fails(Config::load(&path, Some("a")), "InvalidConfig", "`rules`");
    }

    #[test]
    fn a_snapshot_uses_the_validated_source_and_all_resolved_prompts_without_reopening_files() {
        let (tmp, path) = dir(&profile(json!({
            "rules": ["prompt.txt"], "compact": ["prompt.txt"],
            "resume": ["prompt.txt"], "tool_descriptions": {
                "shell": "prompt.txt", "mcp": "prompt.txt", "agent": "prompt.txt"
            }, "command_timeout_s": 2,
        })));
        let prompt = tmp.path().join("prompt.txt");
        put(&prompt, "original custom prompt\n");
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.prompts.instructions = "instructions taken from the session frame".into();
        let snapshot = cfg.snapshot();
        put(&path, "invalid edited config");
        std::fs::remove_file(&prompt).unwrap();
        for _ in 0..2 {
            let variables = Arc::new(Variables::new(vec![("MARKER".into(), "view-B".into())]));
            let restored =
                Config::restore(&path, &cfg.name, snapshot.clone(), variables.clone()).unwrap();
            assert_eq!(restored.prompts, cfg.prompts);
            assert_eq!(restored.file.command_timeout_s, cfg.file.command_timeout_s);
            let (a, b) = (&restored.profile, &cfg.profile);
            assert_eq!(
                (&a.model, &a.endpoint, &a.shell),
                (&b.model, &b.endpoint, &b.shell)
            );
            assert_eq!(
                (&restored.name, &restored.profiles),
                (&cfg.name, &cfg.profiles)
            );
            assert!(Arc::ptr_eq(&restored.variables, &variables));
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn snapshot_source_and_prompt_bounds_and_required_compaction_text_are_rechecked() {
        let cfg = config(profile(json!({}))).unwrap();
        for length in [LIMIT - 1, LIMIT, LIMIT + 1] {
            let mut snapshot = cfg.snapshot();
            let pad = length - snapshot.source.len();
            snapshot.source.extend(std::iter::repeat_n(' ', pad));
            assert_eq!(snapshot.validate().is_ok(), length <= LIMIT);
        }
        for index in 0..6 {
            for length in [PROMPT_LIMIT - 1, PROMPT_LIMIT, PROMPT_LIMIT + 1] {
                let mut snapshot = cfg.snapshot();
                *prompts(&mut snapshot.prompts)
                    .into_iter()
                    .nth(index)
                    .unwrap() = "x".repeat(length);
                assert_eq!(snapshot.validate().is_ok(), length <= PROMPT_LIMIT);
            }
        }
        for compact in [true, false] {
            let mut snapshot = cfg.snapshot();
            if compact {
                snapshot.prompts.compact.clear();
            } else {
                snapshot.prompts.resume = " \n".into();
            }
            assert_eq!(snapshot.validate().unwrap_err().name(), "InvalidPrompt");
        }
    }

    #[test]
    fn launch_model_override_does_not_rebind_configured_rates_or_cache_lifetimes() {
        let mut cfg = config(profile(json!({
            "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0},
            "prompt_cache": {"short": 900}
        })))
        .unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        let configured = frame(&cfg, &[]);
        cfg.profile.model = "different-model".into();
        let requested = frame(&cfg, &[]);
        assert_eq!(requested.model, "different-model");
        assert!(cfg.profile.rates(&requested.model).is_none());
        assert_eq!(cfg.profile.prompt_cache_lifetime(&requested), None);
        assert!(cfg.profile.cost.is_some(), "keep the UI's price preference");
        let launched = crate::client::Launch::capture(&cfg)
            .unwrap()
            .load()
            .unwrap();
        for restored in [cfg.clone(), launched] {
            let profile = &restored.profile;
            assert_eq!(profile.model, "different-model");
            assert!(profile.rates(&requested.model).is_none());
            assert_eq!(profile.prompt_cache_lifetime(&requested), None);
            let rates = profile.rates(&configured.model).unwrap();
            assert_eq!(rates.input_usd_per_million, 1.0);
            assert_eq!(rates.output_usd_per_million, 2.0);
            assert_eq!(profile.prompt_cache_lifetime(&configured), Some(900));
            assert!(profile.cost.is_some());
        }
    }

    #[test]
    fn show_is_a_config_that_loads_and_names_where_each_value_comes_from() {
        let mut file = profile(json!({"policy": {"shell": {"ls": "allow"}}, "cost": null}));
        file["policy"] = json!({"shell": "deny"});
        file["notify"] = json!(false);
        file["keys"] = json!({"ctrl+d": []});
        file["default"] = json!("a");
        let (tmp, path) = dir(&file);
        let shown = Config::show(&path, None).unwrap();
        assert!(shown.starts_with("# profile \"a\" of "), "{shown}");
        for line in [
            "\ndefault: \"a\"  # selected\n",
            "\nprofiles:\n  \"a\":\n",
            "\n    model: \"m\"  # profile\n",
            "\n    policy: {\"shell\": {\"ls\": \"allow\"}}  # profile\n",
            "\n    notify: false  # file\n",
            // A null is unset, so the default applies and says so.
            "\n    command_timeout_s: 60  # default\n",
            "\n    shell: \"printf '%s\\\\n' env -C \\\"$PWD\\\" bash -c\"  # default\n",
        ] {
            assert!(shown.contains(line), "{line}{shown}");
        }
        // Every key, the file's over the built-in ones.
        let keys = shown
            .lines()
            .find(|line| line.starts_with("keys: "))
            .unwrap();
        assert!(
            keys.contains("\"ctrl+d\":[]") && keys.contains("\"esc\":["),
            "{keys}"
        );
        assert!(keys.ends_with("  # file"), "{keys}");
        assert!(!shown.contains("cost:"), "{shown}");
        assert!(!shown.contains("rules:"), "the built-in one: {shown}");
        // What it prints is a config that loads as the same settings.
        let copy = tmp.path().join("shown.yaml");
        put(&copy, &shown);
        let cfg = Config::load(&path, None).unwrap();
        let again = Config::load(&copy, None).unwrap();
        assert!(frame(&again, &[]) == frame(&cfg, &[]));
        assert_eq!(again.file.policy.json(), cfg.file.policy.json());
        assert!(!again.ui.notify);
        fails(
            Config::show(&path, Some("b")),
            "UnknownProfile",
            "profiles: a",
        );
        // Without a default, two profiles pick none, as `run` does.
        file["default"] = Value::Null;
        file["profiles"]["b"] = profile(json!({}))["profiles"]["a"].clone();
        put(&path, &file);
        fails(Config::show(&path, None), "MissingProfile", "");
        fails(Config::load(&path, None), "MissingProfile", "");
    }

    #[test]
    fn show_keeps_delegated_profiles_shared_settings_and_original_path_bases() {
        let tmp = tempdir();
        let source = tmp.path().join("original");
        let included = source.join("shared");
        let exported = tmp.path().join("exported");
        std::fs::create_dir_all(&included).unwrap();
        std::fs::create_dir(&exported).unwrap();
        let path = source.join("config.yaml");
        put(&included.join("child.md"), "child instructions");
        put(
            &included.join("base.yaml"),
            json!({
                "endpoint": "https://provider.invalid/x",
                "command_timeout_s": 17,
                "notify": false,
                "policy": {"shell": "deny"},
                "ca_file": "roots.pem",
                "mcp_servers": {"files": {
                    "command": ["./helpers/mcp", "--stdio"],
                    "timeout_s": 9

                }},
                "profiles": {
                    "parent": {
                        "model": "parent-model", "agents": ["child"],
                        "command_timeout_s": 11, "notify": true,
                        "policy": {"shell": {"ls": "allow", ".*": "ask"}}
                    },
                    "child": {
                        "model": "child-model", "agents": ["grandchild"],
                        "shell": "printf '%s\\n' ./child",
                        "rules": ["child.md"], "mcp": ["files"]
                    },
                    "grandchild": {"model": "grandchild-model", "agents": []},
                    "empty": {},
                    "nulls": {"model": null},
                    "unused": {"model": "MODEL", "rules": ["missing.md"], "hidden": true}
                }
            }),
        );
        put(
            &path,
            json!({"include": ["shared/base.yaml"], "default": "parent"}),
        );
        let shown = Config::show(&path, None).unwrap();
        for part in [
            "\n  \"unused\":\n",
            "missing.md",
            "\n  \"empty\": {}\n",
            "\n  \"nulls\": {}\n",
        ] {
            assert!(shown.contains(part), "{part}{shown}");
        }
        assert!(!shown.contains("include:"), "{shown}");
        let copy = exported.join("config.yaml");
        put(&copy, shown);
        for name in ["parent", "child", "grandchild"] {
            let original = Config::load(&path, Some(name)).unwrap();
            let again = Config::load(&copy, Some(name)).unwrap();
            assert_eq!(again.name, name);
            assert_eq!(again.profiles, original.profiles, "{name}");
            assert!(frame(&original, &[]) == frame(&again, &[]), "{name}");
            let (a, o) = (&again.profile, &original.profile);
            assert_eq!((&a.agents, &a.shell), (&o.agents, &o.shell), "{name}");
            let (a, o) = (&again.file, &original.file);
            assert_eq!(a.command_timeout_s, o.command_timeout_s, "{name}");
            assert_eq!(again.ui.notify, original.ui.notify, "{name}");
            assert_eq!(a.policy.json(), o.policy.json(), "{name}");
            assert_eq!(a.ca_file, o.ca_file, "{name}");
            assert_eq!(again.prompts, original.prompts, "{name}");
            let server = &a.mcp_servers["files"];
            assert_eq!(server.command.program, included.join("helpers/mcp"));
            assert_eq!(server.command.args, ["--stdio"]);
            // An exported file keeps the deadline the server sets.
            assert_eq!(server.timeout_s.map(|own| own.0), Some(9), "{name}");
        }
        let child = Config::load(&path, Some("child")).unwrap();
        assert_eq!(child.file.command_timeout_s.0, 17);
        assert!(!child.ui.notify);
        assert_eq!(child.profile.shell, "printf '%s\\n' ./child");
        assert_eq!(Config::load(&copy, None).unwrap().name, "parent");
    }

    #[test]
    fn show_does_not_resurrect_profiles_or_fields_replaced_by_a_newer_map() {
        let (tmp, path) = dir(&json!({
            "include": ["shared.yaml"],
            "profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "current"}}
        }));
        put(
            &tmp.path().join("shared.yaml"),
            json!({"profiles": {
                "a": {"model": "obsolete", "rules": ["missing.md"], "agents": ["old"]},
                "old": {"model": "obsolete"}
            }}),
        );
        let shown = Config::show(&path, None).unwrap();
        for part in ["obsolete", "missing.md", "\n  \"old\":"] {
            assert!(!shown.contains(part), "{part}{shown}");
        }
        let copy = tmp.path().join("shown.yaml");
        put(&copy, shown);
        let again = Config::load(&copy, None).unwrap();
        assert_eq!(again.profile.model, "current");
        assert!(again.profile.agents.is_empty());
        assert_eq!(again.prompts.instructions, INSTRUCTIONS);
    }

    #[test]
    fn a_removed_setting_is_refused_at_its_line_and_no_file_changes() {
        let (tmp, path) = dir(&Value::Null);
        let shared = tmp.path().join("shared.yaml");
        let body = "profiles:\n  a:\n    endpoint: https://p.invalid/x\n    model: m\n";
        for (file, include, key, line, at) in [
            (format!("{body}retry_max: 4\n"), "", "retry_max", 5, &path),
            (
                format!("{body}    command_descriptions: true\n"),
                "",
                "command_descriptions",
                5,
                &path,
            ),
            (
                format!("include: [shared.yaml]\n{body}"),
                "idle_timeout_s: 120\n",
                "idle_timeout_s",
                1,
                &shared,
            ),
        ] {
            put(&path, &file);
            put(&shared, include);
            let field = format!("field `{key}` of {}", crate::error::home(at));
            let error = fails(Config::load(&path, None), "RemovedSetting", &field);
            let report = error.report(false);
            assert!(report.contains("\n  fix: delete this line"), "{report}");
            assert!(report.contains(&format!("\n  {line} | ")), "{report}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
            assert_eq!(std::fs::read_to_string(&shared).unwrap(), include);
        }
        // A session's recorded copy still restores, without them.
        put(&path, body);
        let mut snapshot = Config::load(&path, None).unwrap().snapshot();
        snapshot.source = format!("{body}retry_max: 0\nidle_timeout_s: 1\n");
        let variables = Arc::new(Variables::new(Vec::new()));
        let restored = Config::restore(&path, "a", snapshot, variables).unwrap();
        assert_eq!(restored.file.retry_max, RETRY_MAX);
    }

    #[test]
    fn the_default_is_a_config_and_init_writes_it_alone() {
        let tmp = tempdir();
        let path = tmp.path().join("lh/config.yaml");
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        assert!(init(&path, false).unwrap());
        assert_eq!(std::fs::read_dir(tmp.path().join("lh")).unwrap().count(), 1);
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.name, "claude");
        assert_eq!(cfg.profiles, ["chatgpt", "claude", "openrouter"]);
        assert_eq!(cfg.prompts.instructions, INSTRUCTIONS);
        assert_eq!(cfg.profile.shell, lh_config::layer::SHELL);
        Config::load(&path, Some("openrouter")).unwrap();
        // ChatGPT ships without a model: the placeholder is refused.
        let error = Config::load(&path, Some("chatgpt")).err().unwrap();
        assert!(error.report(false).contains("model id"), "{error}");
        // The same file again is kept.
        assert!(!init(&path, false).unwrap());
        // A changed one is kept unless forced, and then saved once.
        put(&path, "mine");
        fails(init(&path, false), "PathAlreadyExists", "");
        assert!(init(&path, true).unwrap());
        assert_eq!(read(&tmp.path().join("lh/config.yaml.old")), "mine");
        assert_eq!(read(&path), DEFAULT);
        put(&path, "again");
        fails(init(&path, true), "PathAlreadyExists", "config.yaml.old");
        assert_eq!(read(&path), "again");
    }

    #[test]
    fn a_forced_init_that_fails_keeps_the_old_config_and_a_retry_saves_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        let (dir, path) = (tmp.path().join("lh"), tmp.path().join("lh/config.yaml"));
        init(&path, false).unwrap();
        put(&path, "{\"default\": \"mine\"}\n");
        // The config's directory takes no new file: saving the config fails
        // before it is touched.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&dir, mode(0o500)).unwrap();
        let failed = init(&path, true);
        std::fs::set_permissions(&dir, mode(0o700)).unwrap();
        assert!(failed.is_err());
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read("config.yaml"), "{\"default\": \"mine\"}\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A retry finishes, and the old config is saved.
        assert!(init(&path, true).unwrap());
        assert_eq!(read("config.yaml.old"), "{\"default\": \"mine\"}\n");
        Config::load(&path, None).unwrap();
    }

    #[test]
    fn only_a_profile_is_hidden() {
        let mut file = profile(json!({"hidden": true}));
        let (_tmp, path) = dir(&file);
        let show = Config::show(&path, Some("a")).unwrap();
        assert!(show.contains("\n    hidden: true  # profile\n"), "{show}");
        file["hidden"] = json!(false);
        put(&path, &file);
        fails(Config::load(&path, None), "InvalidConfig", "hidden");
        fails(Config::names(&path), "InvalidConfig", "hidden");
        fails(Config::file(&path), "InvalidConfig", "hidden");
        // Null is no value: the profile is offered.
        put(&path, profile(json!({"hidden": null})));
        assert_eq!(Config::shown(&path, "b").unwrap(), ["a"]);
    }

    #[test]
    fn cache_warming_file_reads_and_show_report_the_global_default_and_overrides() {
        let (_tmp, path) = dir(&Value::Null);
        for mode in [None, Some(warming::Mode::Off), Some(warming::Mode::Idle)] {
            let mut file = profile(json!({}));
            if let Some(mode) = mode {
                file["cache_warming"] = json!(mode);
            }
            put(&path, &file);
            let expected = mode.unwrap_or_default();
            assert_eq!(Config::file(&path).unwrap().cache_warming, expected);
            let source = if mode.is_some() { "file" } else { "default" };
            let line = format!("\ncache_warming: {}  # {source}\n", json!(expected));
            let shown = Config::show(&path, None).unwrap();
            assert!(shown.contains(&line), "{line}{shown}");
        }
    }

    #[test]
    fn explicit_cache_metadata_selects_only_the_recorded_tier_on_every_wire() {
        for wire in Wire::ALL {
            for (cache, short, long) in [
                (json!({"short": 900, "long": 7200}), Some(900), Some(7200)),
                (json!({"short": 900}), Some(900), None),
                (json!({"long": 7200}), None, Some(7200)),
                (json!({}), None, None),
            ] {
                let cfg = config(profile(json!({
                    "endpoint": "https://api.anthropic.com/v1/messages",
                    "wire": wire, "max_tokens": 10, "prompt_cache": cache,
                })))
                .unwrap();
                let mut frame = frame(&cfg, &[]);
                for (ttl, expected) in [
                    (None, short),
                    (Some(CacheTtl::FiveMinutes), short),
                    (Some(CacheTtl::OneHour), long),
                ] {
                    frame.cache_ttl = ttl;
                    let before = frame.clone();
                    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
                    assert_eq!(frame, before);
                }
                frame.model = "another-model".into();
                assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), None);
            }
        }
    }

    #[test]
    fn built_in_cache_lifetimes_follow_the_frame_not_profile_edits() {
        let endpoint = json!({"endpoint": "https://api.anthropic.com/v1/messages"});
        let mut cfg = config(profile(claude(endpoint))).unwrap();
        let mut frame = frame(&cfg, &[]);
        assert_eq!(frame.cache_ttl, Some(CacheTtl::OneHour));
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
        cfg.profile.endpoint = "https://gateway.invalid/messages".into();
        cfg.profile.wire = Wire::ChatCompletions;
        cfg.profile.model = "a-new-model".into();
        cfg.profile.cache_ttl = Some(CacheTtl::FiveMinutes);
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
        frame.cache_ttl = Some(CacheTtl::FiveMinutes);
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
        frame.cache_ttl = None;
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
        cfg.profile.prompt_cache = Some(PromptCache {
            short: Some(Int(42)),
            long: None,
        });
        // An effective-model override does not change the metadata's identity.
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(42));
        // Reconfiguring the source model really does name a different model,
        // so its explicit block suppresses fallback for the original frame.
        let fields = json!({"model": "a-new-model", "prompt_cache": {"short": 42}});
        let reconfigured = config(profile(claude(fields))).unwrap();
        assert_eq!(reconfigured.profile.prompt_cache_lifetime(&frame), None);
    }

    #[test]
    fn built_in_cache_lifetimes_require_direct_https_anthropic_messages() {
        let cfg = config(profile(claude(json!({})))).unwrap();
        let mut frame = frame(&cfg, &[]);
        for (endpoint, expected) in [
            ("https://api.anthropic.com/v1/messages", Some(3600)),
            ("https://api.anthropic.com:443/v1/messages", Some(3600)),
            ("https://API.ANTHROPIC.COM/v1/messages", Some(3600)),
            ("http://api.anthropic.com/v1/messages", None),
            ("https://api.anthropic.com:8443/v1/messages", None),
            ("https://api.us.anthropic.com/v1/messages", None),
            (
                "https://api.anthropic.com.gateway.invalid/v1/messages",
                None,
            ),
            ("https://api.anthropic.com./v1/messages", None),
            ("https://openrouter.ai/api/v1/chat/completions", None),
            ("https://api.anthropic.com@proxy.invalid/v1/messages", None),
            ("https://api.anthropic.com/v1/messages?route=other", None),
            ("https://api.anthropic.com/v1/messages#other", None),
            ("not-a-url", None),
        ] {
            frame.endpoint = endpoint.into();
            assert_eq!(
                cfg.profile.prompt_cache_lifetime(&frame),
                expected,
                "{endpoint}"
            );
        }
        frame.endpoint = "https://api.anthropic.com/v1/messages".into();
        for wire in Wire::ALL {
            frame.wire = wire;
            let expected = (wire == Wire::AnthropicMessages).then_some(3600);
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
        }
    }

    #[test]
    fn warming_config_and_metadata_never_change_generated_frames_or_history() {
        use lh_core::conversation::{Message, Role};
        let messages = vec![Message::text(Role::User, "unchanged history".into())];
        let before = messages.clone();
        for wire in Wire::ALL {
            let mut cfg = config(profile(json!({
                "wire": wire, "max_tokens": 10,
                "extra_body": {"provider_option": "unchanged"},
            })))
            .unwrap();
            let frame = frame(&cfg, &messages);
            let bytes = serde_json::to_vec(&frame).unwrap();
            cfg.file.cache_warming = warming::Mode::Idle;
            cfg.profile.prompt_cache = Some(PromptCache {
                short: Some(Int(900)),
                long: Some(Int(7200)),
            });
            let expected = if wire == Wire::AnthropicMessages {
                7200
            } else {
                900
            };
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(expected));
            assert_eq!(lh_config::settings::frame(&cfg, &messages), frame);
            assert_eq!(serde_json::to_vec(&frame).unwrap(), bytes);
            assert_eq!(messages, before);
            let fields = serde_json::to_value(&frame).unwrap();
            assert!(fields.get("prompt_cache").is_none());
            assert!(fields.get("cache_warming").is_none());
            assert_eq!(
                fields["extra_body"],
                json!({"provider_option": "unchanged"})
            );
        }
    }

    #[test]
    fn tracing_defaults_off_null_inherits_only_booleans_load_and_show_names_the_winning_layer() {
        let (_tmp, path) = dir(&Value::Null);
        let (t, f, n) = (Some(json!(true)), Some(json!(false)), Some(Value::Null));
        for (file_value, profile_value, expected, source) in [
            (None, None, false, "default"),
            (f.clone(), None, false, "file"),
            (t.clone(), None, true, "file"),
            (None, f.clone(), false, "profile"),
            (None, t.clone(), true, "profile"),
            (f.clone(), f.clone(), false, "profile"),
            (f.clone(), t.clone(), true, "profile"),
            (t.clone(), f.clone(), false, "profile"),
            (t.clone(), t.clone(), true, "profile"),
            // A null inherits the file or the built-in default.
            (n.clone(), n.clone(), false, "default"),
            (f.clone(), n.clone(), false, "file"),
            (t.clone(), n.clone(), true, "file"),
        ] {
            let mut file = profile(json!({}));
            if let Some(value) = &file_value {
                file["tracing"] = value.clone();
            }
            if let Some(value) = profile_value {
                file["profiles"]["a"]["tracing"] = value;
            }
            put(&path, &file);
            assert_eq!(
                Config::load(&path, None).unwrap().file.tracing,
                expected,
                "{file}"
            );
            let in_file = file_value.and_then(|v| v.as_bool()).unwrap_or(false);
            assert_eq!(Config::file(&path).unwrap().tracing, in_file, "{file}");
            let shown = Config::show(&path, None).unwrap();
            let line = format!("\n    tracing: {expected}  # {source}\n");
            assert!(shown.contains(&line), "{line}{shown}");
        }
        let values = [
            json!("true"),
            json!("false"),
            json!(0),
            json!(1),
            json!(1.5),
            json!([]),
            json!({}),
        ];
        for value in values {
            for in_profile in [false, true] {
                let mut file = profile(json!({}));
                let layer = if in_profile {
                    &mut file["profiles"]["a"]
                } else {
                    &mut file
                };
                layer["tracing"] = value.clone();
                put(&path, &file);
                fails(
                    Config::load(&path, None),
                    "InvalidYaml",
                    "expected a boolean",
                );
            }
        }
    }

    #[test]
    fn an_included_file_applies_beneath_the_one_that_names_it() {
        let (tmp, path) = dir(&Value::Null);
        put(
            &tmp.path().join("shared.yaml"),
            "command_timeout_s: 7\nnotify: false\n",
        );
        let file = "\
include: [shared.yaml]
default: a
command_timeout_s: 90
profiles:
  a:
    endpoint: https://provider.invalid/x
    model: m
";
        put(&path, file);
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(
            cfg.file.command_timeout_s.0, 90,
            "the file wins over its include"
        );
        assert!(!cfg.ui.notify, "the include applies");
        // A file it includes may not include: one level, so no cycle.
        put(&tmp.path().join("deep.yaml"), "include: [shared.yaml]\n");
        put(&path, "include: [deep.yaml]\n");
        fails(Config::load(&path, None), "NestedInclude", "deep.yaml");
    }

    #[test]
    fn transport_needs_no_profile() {
        let (tmp, path) = dir(&json!({"ca_file": "ca.pem", "proxy_env": true, "profiles": {}}));
        let file = Config::file(&path).unwrap();
        assert_eq!(file.ca_file, Some(tmp.path().join("ca.pem")));
        assert!(file.proxy_env);
    }

    #[test]
    fn a_profiles_shell_is_a_command_kept_as_written() {
        let shell = |cfg: Config| cfg.profile.shell.clone();
        let default = shell(config(profile(json!({}))).unwrap());
        assert_eq!(default, "printf '%s\\n' env -C \"$PWD\" bash -c");
        // A profile's wins whole, and two profiles keep two.
        let ssh = json!({"shell": "printf '%s\\n' ssh -T box"});
        let mut places = profile(ssh.clone());
        places["default"] = json!("a");
        places["profiles"]["b"] = profile(json!({"shell": "./pick"}))["profiles"]["a"].clone();
        assert_eq!(
            shell(config(places.clone()).unwrap()),
            "printf '%s\\n' ssh -T box"
        );
        let there = from_source(
            Path::new("/tmp/config.yaml"),
            Some("b"),
            places.to_string().into(),
        );
        assert_eq!(shell(there.unwrap()), "./pick");
        let long = "a".repeat(4097);
        for bad in ["", " \n", "a\0b", &long] {
            fails(
                config(profile(json!({"shell": bad}))),
                "InvalidConfig",
                "field `shell`",
            );
        }
        // A file-level shell is refused, since a session starts through one
        // profile's: in `run`'s load path and in a command's alike.
        let mut file = profile(json!({}));
        file["shell"] = json!("printf '%s\\n' ssh -T box");
        let field = "field `shell`";
        fails(config(file.clone()), "InvalidConfig", field);
        let (tmp, path) = dir(&file);
        fails(Config::load(&path, None), "InvalidConfig", field);
        fails(Config::file(&path), "InvalidConfig", field);
        // `config show` names the profile as where the shell came from.
        let own = tmp.path().join("own.yaml");
        put(&own, profile(ssh));
        let shown = Config::show(&own, None).unwrap();
        let line = shown.lines().find(|line| line.contains("shell: "));
        assert!(line.unwrap_or_default().ends_with("# profile"), "{shown}");
        // The old launcher field is unknown.
        put(&path, profile(json!({"environment": ["/bin/sh", "-c"]})));
        fails(
            Config::load(&path, None),
            "InvalidYaml",
            "unknown field `environment`",
        );
    }

    #[test]
    fn xdg_paths_win_over_home_relative_values_are_ignored_and_state_needs_no_config() {
        let path = |p: &str| Some(PathBuf::from(p));
        let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/config/lh/config.yaml"));
        assert_eq!(
            paths.sessions,
            Path::new("/home/t/.local/state/lh/sessions")
        );
        assert_eq!(paths.auth, Path::new("/home/t/.local/state/lh/chatgpt"));
        let paths = Paths::from(None, None, path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/home/t/.config/lh/config.yaml"));
        assert!(Paths::from(None, None, path("relative")).is_err());
        assert!(Paths::from(path("/c"), None, None).is_err());
        let state = |state, home| state_root_from(state, home).map_err(|e| e.name());
        assert_eq!(state(path("/xdg/state"), None), Ok("/xdg/state/lh".into()));
        assert_eq!(
            state(path("/xdg/state"), path("relative")),
            Ok("/xdg/state/lh".into())
        );
        assert_eq!(
            state(path("relative"), path("/home/t")),
            Ok("/home/t/.local/state/lh".into())
        );
        for root in [None, path("relative")] {
            assert_eq!(state(root, None), Err("StatePathUnavailable"));
        }
        assert_eq!(
            Paths::from(None, path("/xdg/state"), None)
                .unwrap_err()
                .name(),
            "ConfigPathUnavailable",
            "ordinary full discovery still requires a config location"
        );
    }

    #[test]
    fn a_mistake_names_the_file_and_quotes_its_line() {
        let (_tmp, path) = dir(&Value::Null);
        let shown = crate::error::home(&path);
        for (body, reason, line) in [
            ("\"version\": 1", "unknown field `version`", 3),
            (
                "\"command_output_bytes\": 17",
                "integer `17`, expected a whole number in 1024..=1048576",
                3,
            ),
            // A duplicate is the map's mistake, not the line's.
            ("\"profiles\": {}, \"profiles\": {}", "duplicate entry", 2),
            // The old name of `secondary` is no alias.
            (
                "\"profiles\": {\"a\": {\"colors\": {\"gray\": 8}}}",
                "unknown field `gray`",
                3,
            ),
        ] {
            put(&path, format!("# the old format\n{{\n  {body}\n}}\n"));
            let place = format!("\n  path: {shown}\n  line: {line}, column ");
            let report = fails(Config::load(&path, None), "InvalidYaml", &place).report(false);
            let head = report.lines().next().unwrap();
            assert!(head.starts_with("InvalidYaml: ") && head.contains(reason));
            assert!(report.contains(&format!("\n  {line} | ")), "{report}");
        }
    }

    #[test]
    fn mcp_servers_are_checked_as_the_file_loads() {
        let (tmp, path) = dir(&Value::Null);
        let load = |servers: &Value, mcp: Value| {
            let mut file = profile(json!({"mcp": mcp}));
            file["mcp_servers"] = servers.clone();
            put(&path, &file);
            Config::load(&path, None)
        };
        let head = |result: Result<Config>, reason: &str| {
            let report = fails(result, "InvalidYaml", "").report(false);
            assert!(report.lines().next().unwrap().contains(reason), "{report}");
            report
        };
        // A program with a slash is the config's; one without, `PATH`'s.
        let servers = json!({

            "files": {"command": ["./bin/files", "--root", "."]},
            "git_2": {"command": ["git-mcp"]},
        });
        let cfg = load(&servers, json!(["files"])).unwrap();
        let files = &cfg.file.mcp_servers["files"].command;
        assert_eq!(files.program, tmp.path().join("bin/files"));
        assert_eq!(files.args, ["--root", "."]);
        assert_eq!(
            cfg.file.mcp_servers["git_2"].command.program,
            Path::new("git-mcp")
        );
        assert_eq!(cfg.profile.mcp.len(), 1);
        // Without `mcp`, a profile has no server.
        let mut file = profile(json!({}));
        file["mcp_servers"] = servers.clone();
        put(&path, &file);
        assert!(Config::load(&path, None).unwrap().profile.mcp.is_empty());
        // A bad name, command, or field quotes its line.
        for (servers, reason) in [
            (json!({"a b": {"command": ["x"]}}), "InvalidServerName"),
            (
                json!({&"a".repeat(65): {"command": ["x"]}}),
                "InvalidServerName",
            ),
            (json!({"a": {"command": []}}), "InvalidArgv"),
            (json!({"a": {"command": [""]}}), "InvalidArgv"),
            (json!({"a": {"command": "x"}}), "expected a sequence"),
            (
                json!({"a": {"command": ["x"], "deny": []}}),
                "unknown field `deny`",
            ),
            (
                json!({"a": {"command": ["x"], "env": ["A"]}}),
                "unknown field `env`",
            ),
        ] {
            let report = head(load(&servers, json!([])), reason);
            assert!(report.contains("\n  1 | {"), "{report}");
        }
        // A profile names only servers the file has, each once.
        fails(
            load(&servers, json!(["files", "nope"])),
            "UnknownServer",
            "server: nope",
        );
        fails(
            load(&servers, json!(["files", "files"])),
            "InvalidConfig",
            "",
        );
        // `SERVER` is `SERVER *`.
        fails(
            load(&servers, json!(["files *", "files"])),
            "InvalidConfig",
            "",
        );
        // A bad entry quotes its line.
        for (entry, reason) in [
            ("files  x", "InvalidToolPattern"),
            ("files x y", "InvalidToolPattern"),
            ("a,b x", "InvalidServerName"),
            ("", "InvalidServerName"),
        ] {
            head(load(&servers, json!([entry])), reason);
        }
        // Entries for one server add up.
        let cfg = load(&servers, json!(["files get_*", "git_2", "files put"])).unwrap();
        let profile = &cfg.profile;
        assert_eq!(profile.servers(), ["files", "git_2"]);
        let shown = [("files", "get_x"), ("files", "put"), ("git_2", "any")];
        assert!(
            shown
                .iter()
                .all(|(server, tool)| profile.shows(server, tool))
        );
        let hidden = [("files", "put_x"), ("files", "ge"), ("other", "get_x")];
        assert!(
            !hidden
                .iter()
                .any(|(server, tool)| profile.shows(server, tool))
        );
    }

    #[test]
    fn invocation_variables_start_as_host_bytes_and_clones_share_the_snapshot() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let mut cfg = config(profile(json!({}))).unwrap();
        let current: BTreeMap<_, _> = std::env::vars_os().collect();
        let captured: BTreeMap<_, _> = cfg.variables.iter().cloned().collect();
        assert_eq!(captured, current);
        let bytes = OsString::from_vec(vec![b'v', 0xff]);
        cfg.variables = Arc::new(Variables::new(vec![("NON_UTF8".into(), bytes.clone())]));
        let mut cloned = cfg.clone();
        assert!(Arc::ptr_eq(&cfg.variables, &cloned.variables));
        assert_eq!(cloned.variables.as_slice()[0].1, bytes);
        cloned.variables = Arc::new(Variables::new(Vec::new()));
        assert_eq!(cfg.variables.as_slice().len(), 1);
    }

    #[test]
    fn mounts_list_their_skills_and_refuse_what_they_cannot_bound() {
        let (tmp, path) = dir(&Value::Null);
        let root = tmp.path().join("skills");
        let skill = |name: &str, text: &str| {
            std::fs::create_dir_all(root.join(name)).unwrap();
            put(&root.join(name).join("SKILL.md"), text);
        };
        skill(
            "b-review",
            "---\nname: b-review\ndescription: >\n  Reviews a diff\n  for bugs.\n---\nBody.\n",
        );
        skill("a-plan", "\u{feff}---\r\ndescription: Plans.\r\n---\r\n");
        // A directory without `SKILL.md`, or a file, is no skill.
        std::fs::create_dir_all(root.join("notes")).unwrap();
        put(&root.join("README.md"), "not a skill");
        put(
            &root.join("c-flat.md"),
            "---\nname: flat\nlicense: MIT\nallowed-tools: [shell]\ndisable-model-invocation: true\ndescription: Flat skill.\n---\nBody.",
        );
        put(
            &root.join("plain.md"),
            "---\nname: plain\n---\nNo description.",
        );
        let mut file = profile(json!({}));
        // A user-only mount is not even scanned: neither invalid skills nor a missing
        // directory in one prevents loading this configuration.
        file["mounts"] = json!({"skills": "skills", "notes": "skills/notes",
            "private": {"dir": "does-not-exist", "model": "none"}});
        put(&path, &file);
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.file.mounts["skills"].dir, root);
        let mounted = "Mounts for `load` as MOUNT/PATH: notes, skills.\n\
            Skills (load the file before a task it covers; paths inside one are relative to its directory):\n\
            - skills/a-plan/SKILL.md: Plans.\n\
            - skills/b-review/SKILL.md: Reviews a diff for bugs.\n\
            - skills/c-flat.md: Flat skill.";
        assert_eq!(cfg.prompts.mounts, mounted);
        let shell = &frame(&cfg, &[]).tools[0];
        let text = shell["description"].as_str().unwrap();
        assert!(text.contains(&format!("\n\n{mounted}\n\n")), "{text}");
        // Without mounts, the description is the built-in one.
        let plain = Config::load(&path, None).map(|mut cfg| {
            cfg.prompts.mounts.clear();
            frame(&cfg, &[]).tools[0].clone()
        });
        assert!(!plain.unwrap()["description"].to_string().contains("Mounts"));
        let mut refused = |mounts: Value, name: &str, text: &str| {
            file["mounts"] = mounts;
            put(&path, &file);
            let error = fails(Config::load(&path, None), name, text);
            assert!(error.report(false).contains("field `mounts`"), "{error}");
        };
        refused(json!({"a b": "skills"}), "InvalidMountName", "");
        refused(json!({"gone": "gone"}), "FileNotFound", "gone");
        for description in ["", "[]", "null", "' '"] {
            // Empty / non-string descriptions are invalid in either layout.
            put(
                &root.join("bad.md"),
                format!("---\ndescription: {description}\n---\n"),
            );
            refused(json!({"skills": "skills"}), "InvalidSkill", "bad.md");
        }
        put(
            &root.join("bad.md"),
            format!("---\ndescription: {}\n---\n", "d".repeat(1025)),
        );
        refused(json!({"skills": "skills"}), "InvalidSkill", "bad.md");
        std::fs::remove_file(root.join("bad.md")).unwrap();
        // A `SKILL.md` that describes nothing, or too much, is refused.
        skill("c-bare", "Just a body.\n");
        refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");
        let long = format!("---\ndescription: {}\n---\n", "d".repeat(1025));
        skill("c-bare", &long);
        refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");
        // A whole closing fence may end exactly at the 8 KiB read boundary.
        let prefix = "---\ndescription: At the boundary.\npadding: ";
        let tail = "\n---";
        let head = format!(
            "{prefix}{}{tail}",
            "x".repeat(prompts::SKILL_HEAD - prefix.len() - tail.len())
        );
        assert_eq!(head.len(), prompts::SKILL_HEAD);
        skill("c-bare", &head);
        assert!(
            Config::load(&path, None)
                .unwrap()
                .prompts
                .mounts
                .contains("At the boundary.")
        );
        // Only its first 8 KiB are read for the front matter.
        let deep = format!("---\ndescription: D.\nx: {}\n---\n", "x".repeat(8 * 1024));
        skill("c-bare", &deep);
        refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");

        std::fs::remove_dir_all(root.join("c-bare")).unwrap();
        // Past 64 KiB of listing, or 4096 entries, nothing is left out: the
        // configuration is refused.
        let wide = tmp.path().join("wide");
        for n in 0..64 {
            let dir = wide.join(format!("s{n:02}"));
            std::fs::create_dir_all(&dir).unwrap();
            let text = format!("---\ndescription: {}\n---\n", "w".repeat(1024));
            put(&dir.join("SKILL.md"), text);
        }
        refused(json!({"wide": "wide"}), "SkillLimit", "");
        let many = tmp.path().join("many");
        std::fs::create_dir_all(&many).unwrap();
        for n in 0..crate::mounts::ENTRY_LIMIT {
            std::fs::File::create(many.join(n.to_string())).unwrap();
        }
        let mut boundary = profile(json!({}));
        boundary["mounts"] = json!({"many":"many"});
        put(&path, &boundary);
        assert_eq!(
            Config::load(&path, None).unwrap().prompts.mounts,
            "Mounts for `load` as MOUNT/PATH: many."
        );
        std::fs::File::create(many.join("overflow")).unwrap();
        refused(json!({"many": "many"}), "MountLimit", "many");
    }

    #[test]
    fn flat_files_without_descriptions_are_not_skills_but_directories_stay_strict() {
        let (tmp, path) = dir(&Value::Null);
        let root = tmp.path().join("skills");
        std::fs::create_dir(&root).unwrap();
        let mut file = profile(json!({}));
        file["mounts"] = json!({"skills":"skills"});
        put(&path, &file);
        for (n, text) in [
            "---",
            "---\nname: Unclosed",
            "---\nname: No description\n---\n",
            "---\ndescription: Missing fence.\n---oops\n",
            "---oops\ndescription: Not front matter.\n---\n",
        ]
        .iter()
        .enumerate()
        {
            put(&root.join(format!("plain{n}.md")), text);
        }
        assert_eq!(
            Config::load(&path, None).unwrap().prompts.mounts,
            "Mounts for `load` as MOUNT/PATH: skills."
        );
        std::fs::create_dir(root.join("strict")).unwrap();
        for text in [
            "---\nname: Missing",
            "---\nname: No description\n---\n",
            "---\ndescription: No fence.\n---oops\n",
        ] {
            put(&root.join("strict/SKILL.md"), text);
            fails(Config::load(&path, None), "InvalidSkill", "strict/SKILL.md");
        }
        let prefix = "---\ndescription: Flat boundary.\npadding: ";
        let tail = "\n---";
        let head = format!(
            "{prefix}{}{tail}",
            "x".repeat(prompts::SKILL_HEAD - prefix.len() - tail.len())
        );
        std::fs::remove_dir_all(root.join("strict")).unwrap();
        put(&root.join("boundary.md"), &head);
        assert!(
            Config::load(&path, None)
                .unwrap()
                .prompts
                .mounts
                .contains("skills/boundary.md: Flat boundary.")
        );
    }

    #[test]
    fn a_bad_rule_or_missing_file_names_where() {
        let mut file = profile(json!({}));
        file["policy"] = json!({"shell": {"git push": "deny", "ls (": "deny"}});
        let (tmp, path) = dir(&file);
        let shown = crate::error::home(&path);
        let error = Config::load(&path, None).err().unwrap();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
        let many = (0..=lh_core::policy::RULES).map(|n| (format!("ls {n}"), json!("deny")));
        file["policy"] = json!({"shell": many.collect::<serde_json::Map<_, _>>()});
        put(&path, &file);
        let error = Config::load(&path, None).err().unwrap();
        assert!(error.to_string().contains("RuleLimit"), "{error}");
        file["policy"] = json!({"shell": "deny"});
        file["profiles"]["a"]["rules"] = json!(["gone.md"]);
        put(&path, &file);
        let gone = crate::error::home(&tmp.path().join("gone.md"));
        let error = fails(Config::load(&path, None), "FileNotFound", &gone);
        let field = format!("in: field `rules` of {shown}");
        assert!(error.report(false).contains(&field), "{error}");
        assert!(
            error
                .facts()
                .contains(&lh_core::error::Fact::Os(libc::ENOENT))
        );
    }
}
