//! One configuration file: shared runtime settings plus named provider/model
//! profiles. Exactly one profile is selected per invocation.
use crate::{
    error::{Error, Result},
    file::{absolute, directory, read, resolve},
    http::Url,
    json,
    media::Kind,
    policy::Rule,
    text,
    usage::Cost,
    wire::{Effort, Wire},
};
use serde::{
    Deserialize,
    de::{self, Unexpected, Visitor},
};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Bytes of a configuration file.
const LIMIT: usize = 1024 * 1024;
/// Rules in `allow`, and in `deny`.
const RULES: usize = 256;

/// A whole number in `MIN..=MAX`, `DEF` when absent. Out of range fails the
/// parse, so the error quotes the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Int<const MIN: u32, const MAX: u32, const DEF: u32 = MIN>(pub u32);
impl<'de, const MIN: u32, const MAX: u32, const DEF: u32> Deserialize<'de> for Int<MIN, MAX, DEF> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_u64(Self(DEF))
    }
}
/// Its own visitor: the error comes from inside the number, at its position.
impl<const MIN: u32, const MAX: u32, const DEF: u32> Visitor<'_> for Int<MIN, MAX, DEF> {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a whole number in {MIN}..={MAX}")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let fits = u32::try_from(n).ok().filter(|n| (MIN..=MAX).contains(n));
        fits.map(Self)
            .ok_or_else(|| E::invalid_value(Unexpected::Unsigned(n), &self))
    }
}
impl<const MIN: u32, const MAX: u32, const DEF: u32> Default for Int<MIN, MAX, DEF> {
    fn default() -> Self {
        Self(DEF)
    }
}

/// A terminal color: `"default"`, the terminal's own; a palette index 0–255,
/// which follows the terminal's theme; or `"#rrggbb"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}
impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(Color::Default)
    }
}
impl Visitor<'_> for Color {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("\"default\", a palette index 0..=255, or \"#rrggbb\"")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let index = u8::try_from(n).map_err(|_| E::invalid_value(Unexpected::Unsigned(n), &self));
        index.map(Self::Index)
    }
    fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Self, E> {
        let hex = (text.strip_prefix('#'))
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        match (text, hex) {
            ("default", _) => Ok(Self::Default),
            (_, Some(hex)) => {
                let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
                Ok(Self::Rgb(byte(0), byte(2), byte(4)))
            }
            _ => Err(E::invalid_value(Unexpected::Str(text), &self)),
        }
    }
}

/// The UI's only colors. By default it uses the terminal's own background and
/// text colors, palette gray (8), and palette yellow (3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Colors {
    pub background: Color,
    /// Replies, prompts, and commands.
    pub foreground: Color,
    /// Everything around them: output, notes, status.
    pub gray: Color,
    /// Markers, and whatever needs attention.
    pub accent: Color,
}
impl Default for Colors {
    fn default() -> Self {
        Self {
            background: Color::Default,
            foreground: Color::Default,
            gray: Color::Index(8),
            accent: Color::Index(3),
        }
    }
}

/// Provider and model fields of one named profile. Everything else in the file
/// is shared runtime configuration.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub wire: Wire,
    /// A shell command that prints the API key, run once per turn.
    pub api_key_command: Option<String>,
    /// Output cap. The provider is the authority on its own ceiling and names
    /// it in a 400, so only zero and values past `u32` fail here.
    pub max_tokens: Option<Int<1, { u32::MAX }>>,
    pub reasoning_effort: Option<Effort>,
    /// Optional allowlist of efforts this model accepts, in picker order.
    pub reasoning_efforts: Option<Vec<Effort>>,
    /// Optional local rates for a cost estimate when the provider reports none.
    pub cost: Option<Cost>,
    /// Context window, shown against the last response's tokens.
    pub context_tokens: Option<Int<1, 1_000_000_000>>,
    /// Compact mid-turn, after a batch, once the last response's tokens
    /// reach this.
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    /// Bytes of each command's output the model reads, from its start and
    /// end; the output file keeps all of it.
    #[serde(default)]
    pub command_output_bytes: Int<1024, 1_048_576, 32_768>,
    /// Types of file the model takes. With any, `shell` offers `view`.
    #[serde(default)]
    pub media: Vec<Kind>,
    pub extra_body: Option<Map<String, Value>>,
}

/// The configuration file as written on disk.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Profile used when no `--profile` is given; required when there is more
    /// than one profile.
    pub default: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
    /// Dirs and files a `$name` in the prompt reads on Tab; unset lists none.
    pub snippets: Option<Vec<PathBuf>>,
    /// File injected as the session's first message, the user's own text, in
    /// place of the built-in one.
    pub system: Option<PathBuf>,
    /// File replacing the built-in compaction prompt.
    pub compact: Option<PathBuf>,
    /// File replacing the built-in prompt after a mid-turn compaction.
    pub resume: Option<PathBuf>,
    /// Commands that run without asking, as word prefixes like `git status`.
    #[serde(default)]
    pub allow: Vec<Rule>,
    /// Commands that never run; deny wins over allow and over approval.
    #[serde(default)]
    pub deny: Vec<Rule>,
    /// Unset means the directory harness starts in.
    pub cwd: Option<PathBuf>,
    pub shell: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub allow_http: bool,
    #[serde(default)]
    pub allow_http_credentials: bool,
    #[serde(default)]
    pub proxy_env: bool,
    /// Longest silence allowed while waiting for a response or its next chunk.
    #[serde(default)]
    pub idle_timeout_ms: Int<1, 600_000, 120_000>,
    /// Default time limit for a shell call, in seconds.
    #[serde(default)]
    pub command_timeout_s: Int<1, { crate::conversation::TIMEOUT_LIMIT }, 60>,
    /// Each call shows the model's one-sentence description. Off shows the
    /// command itself and drops the field from the tool schema.
    #[serde(default = "described")]
    pub command_descriptions: bool,
    /// Further attempts per model call after the first. Retries and
    /// continuations after a broken stream share this budget.
    #[serde(default)]
    pub retry_max: Int<0, 16, 4>,
    /// First backoff delay; each further retry doubles it.
    #[serde(default)]
    pub retry_base_ms: Int<1, 60_000, 500>,
    /// Upper bound on any single backoff delay; at least the first.
    #[serde(default)]
    pub retry_max_ms: Int<1, 600_000, 8_000>,
    #[serde(default)]
    pub colors: Colors,
}

/// A missing `command_descriptions` keeps the descriptive mode.
fn described() -> bool {
    true
}

impl Profile {
    fn valid(&self) -> bool {
        let efforts = self.reasoning_efforts.as_deref();
        text::valid(&self.model, 256)
            && efforts.is_none_or(|efforts| valid_efforts(efforts, self.reasoning_effort))
            && self.cost.is_none_or(|cost| cost.valid())
    }
    /// One credential source, and no key over plaintext HTTP unless allowed.
    fn validate_auth(&self, file: &File) -> Result<()> {
        let url = endpoint_url(&self.endpoint).map_err(|e| e.field("endpoint"))?;
        if url.scheme == "http" {
            if !file.allow_http {
                return Err(Error::new("InvalidTransport").field("endpoint"));
            }
            let keyed = self.api_key_command.is_some();
            if keyed && !file.allow_http_credentials && !loopback(&url) {
                return Err(Error::new("PlaintextCredentialsNotAllowed").field("api_key_command"));
            }
        }
        let command = self.api_key_command.as_deref();
        if !command.is_none_or(|command| text::valid(command, 4096)) {
            return Err(Error::new("InvalidCredentialSource").field("api_key_command"));
        }
        Ok(())
    }
}
/// An allowlist without repeats that offers the profile default. An empty
/// allowlist means the model takes no effort setting.
fn valid_efforts(efforts: &[Effort], default: Option<Effort>) -> bool {
    efforts.len() <= Effort::ALL.len()
        && (efforts.iter().enumerate()).all(|(index, effort)| !efforts[..index].contains(effort))
        && default.is_none_or(|effort| efforts.contains(&effort))
}

/// One selected profile and the shared settings, with paths resolved.
#[derive(Clone)]
pub struct Config {
    pub name: String,
    pub profiles: Vec<String>,
    pub cwd: PathBuf,
    pub profile: Profile,
    /// The effort chosen over the profile's, if any.
    pub effort: Option<Effort>,
    /// The session this continues, whose model, wire, shell, and
    /// instructions win over the file's (`turn::resume`).
    pub continues: Option<crate::session::Header>,
    pub file: File,
    /// The configuration file, which an error names.
    pub path: PathBuf,
}
impl Config {
    pub fn load(path: &Path, profile: Option<&str>) -> Result<Self> {
        Self::read(path, profile, Fallback::Strict)
    }

    /// The file alone, with `ca_file` resolved, for a command that needs no
    /// profile.
    pub fn file(path: &Path) -> Result<File> {
        let path = absolute(path)?;
        let mut file = open(&path)?;
        for (field, value) in [
            ("ca_file", &mut file.ca_file),
            ("system", &mut file.system),
            ("compact", &mut file.compact),
            ("resume", &mut file.resume),
        ] {
            if let Some(value) = value {
                *value = resolve(base(&path)?, value).map_err(|e| e.field(field).path(&path))?;
            }
        }
        Ok(file)
    }

    /// The UI's start, where a file with no default and several profiles
    /// still works: the profile used last applies, else the first by name.
    /// Scripts keep the strict `load`, so a remembered name never changes
    /// which model `run` uses.
    pub fn start(path: &Path, profile: Option<&str>, remembered: Option<&str>) -> Result<Self> {
        Self::read(path, profile, Fallback::Ui(remembered))
    }

    /// The file at `path`, merged; any error names the file.
    fn read(path: &Path, profile: Option<&str>, fallback: Fallback<'_>) -> Result<Self> {
        let path = absolute(path)?;
        let merged = open(&path).and_then(|file| Self::merge(file, profile, fallback, &path));
        merged.map_err(|error| error.path(&path))
    }

    /// Merge the selected profile with the shared settings. `path` is where
    /// the file was read; relative paths resolve against its directory.
    fn merge(
        file: File,
        profile: Option<&str>,
        fallback: Fallback<'_>,
        path: &Path,
    ) -> Result<Self> {
        let base = base(path)?;
        let name = select(&file, profile, fallback)?;
        let cwd = match &file.cwd {
            Some(cwd) if cwd.as_os_str().is_empty() => {
                return Err(Error::new("InvalidConfig").field("cwd"));
            }
            Some(cwd) => resolve(base, cwd).map_err(|error| error.field("cwd"))?,
            None => std::env::current_dir()?,
        };
        let mut config = Self {
            profile: file
                .profiles
                .get(&name)
                .cloned()
                .ok_or(Error::new("UnknownProfile"))?,
            profiles: file.profiles.keys().cloned().collect(),
            name,
            cwd,
            effort: None,
            continues: None,
            file,
            path: path.to_owned(),
        };
        config.validate()?;
        let snippets = config.file.snippets.iter_mut().flatten();
        for (field, path) in [
            ("shell", config.file.shell.as_mut()),
            ("ca_file", config.file.ca_file.as_mut()),
            ("system", config.file.system.as_mut()),
            ("compact", config.file.compact.as_mut()),
            ("resume", config.file.resume.as_mut()),
        ]
        .into_iter()
        .chain(snippets.map(|path| ("snippets", Some(path))))
        {
            if let Some(path) = path {
                *path = resolve(base, path).map_err(|error| error.field(field))?;
            }
        }
        let named = config.file.cwd.is_some();
        directory(&config.cwd).map_err(|error| if named { error.field("cwd") } else { error })?;
        Ok(config)
    }

    /// Warnings this configuration earns without being invalid. Empty for a
    /// coherent one; each is a name the caller prints, not an error.
    pub fn warnings(&self) -> Vec<&'static str> {
        let profile = &self.profile;
        let mut warnings = Vec::new();
        // A context window is shown, but nothing acts on it: only a
        // `compact_threshold` starts a compaction, so the two are set
        // together.
        if profile.context_tokens.is_some() && profile.compact_threshold.is_none() {
            warnings.push("ContextWindowWithoutCompaction");
        }
        warnings
    }

    pub fn validate(&self) -> Result<()> {
        let (file, profile) = (&self.file, &self.profile);
        if file.retry_max_ms.0 < file.retry_base_ms.0 || !profile.valid() {
            return Err(Error::new("InvalidConfig"));
        }
        profile.validate_auth(file)?;
        let media = &profile.media;
        if (media.iter().enumerate()).any(|(index, kind)| media[..index].contains(kind)) {
            return Err(Error::new("InvalidConfig").field("media"));
        }
        let bad_key = |key: &String| key.is_empty() || key.len() > 64 || profile.wire.reserved(key);
        if let Some(extra) = &profile.extra_body
            && (json::encode(extra, 4096).is_err() || extra.keys().any(bad_key))
        {
            return Err(Error::new("InvalidExtraBody"));
        }
        Ok(())
    }

    /// Effort values this profile offers: its allowlist, else the full
    /// OpenAI-compatible vocabulary.
    pub fn efforts(&self) -> &[Effort] {
        self.profile
            .reasoning_efforts
            .as_deref()
            .unwrap_or(&Effort::ALL)
    }

    /// Apply an effort override, refusing values this profile does not offer.
    pub fn set_effort(&mut self, effort: Effort) -> Result<()> {
        if !self.efforts().contains(&effort) {
            return Err(Error::new("InvalidEffort"));
        }
        self.profile.reasoning_effort = Some(effort);
        self.effort = Some(effort);
        Ok(())
    }
}

/// Where the interactive commands keep their files, from the XDG variables or
/// else `HOME`. Relative values are ignored, as the XDG spec requires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config: PathBuf,
    pub sessions: PathBuf,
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
        let root = |xdg: Option<PathBuf>, fallback: &str, error| {
            xdg.filter(|path| path.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(fallback)))
                .ok_or(Error::new(error))
        };
        let config = root(config, ".config", "ConfigPathUnavailable")?;
        let state = root(state, ".local/state", "StatePathUnavailable")?;
        Ok(Self {
            config: app_path(&config, "config.json"),
            sessions: app_path(&state, "sessions"),
        })
    }
}

/// `root/lh/rest`, or the `root/harness/rest` an earlier version wrote while
/// that is the only one there: a config and its sessions survive the rename,
/// and nothing is orphaned. Remove once no user
/// can still have the old directory.
fn app_path(root: &Path, rest: &str) -> PathBuf {
    let new = root.join("lh").join(rest);
    let old = root.join("harness").join(rest);
    if new.exists() || !old.exists() {
        new
    } else {
        old
    }
}

/// Blank out whole-line `//` comments. A JSON string cannot hold a raw
/// newline, so such a line is never inside one; line numbers stay intact.
fn uncomment(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if line.trim_ascii_start().starts_with(b"//") {
            out.extend(line.ends_with(b"\n").then_some(b'\n'));
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

const TEMPLATE: &str = r##"// lh configuration: JSON plus whole-line // comments.
// Every field is described in the README under "Configuration".
{
  "profiles": {
    "main": {
      // Any OpenAI-compatible chat completions URL.
      "endpoint": "https://openrouter.ai/api/v1/chat/completions",
      "model": "MODEL",
      // Prints the key; e.g. "pass show openrouter" or, on macOS,
      // "security find-generic-password -s openrouter -w".
      "api_key_command": "printenv OPENROUTER_API_KEY"
      // Optional: "context_tokens": 200000, "reasoning_effort": "high",
      // "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0}
    }
    // ChatGPT subscription: lh auth login --auth-dir DIR, then
    // "chatgpt": {"endpoint": "https://chatgpt.com/backend-api/codex/responses",
    //   "wire": "openai_responses", "model": "MODEL",
    //   "api_key_command": "lh auth token --auth-dir DIR",
    //   "media": ["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"]}
  },
  // With several profiles, "default" names the one used without --profile.
  // UI colors, each "default", a palette number 0-255, or "#rrggbb":
  // "colors": {"background": "default", "foreground": "default", "gray": 8, "accent": 3},
  // Tab on a $word in the prompt inserts a snippet file from these paths,
  // in order, or what it prints if executable; relative paths resolve against
  // this file.
  // "snippets": ["snippets", "extra.md"],
  // Files replacing the built-in prompts, relative to this file: the session's
  // first message, the compaction prompt, and the prompt after a compaction.
  // "system": "system.md", "compact": "compact.md", "resume": "resume.md",
  // Commands that start with these words run without asking, e.g.
  // ["git status", "ls"], or never run; everything else asks.
  "allow": [],
  "deny": []
}
"##;

/// Write a starter configuration, never replacing a file.
pub fn init(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or(Error::new("InvalidPath"))?;
    crate::file::create_dir(parent)?;
    crate::file::create_file(path, TEMPLATE.as_bytes())
}

/// The file at `path`. A mistake quotes its line: configuration holds no
/// secret.
fn open(path: &Path) -> Result<File> {
    let bytes = read(path, LIMIT)?;
    let file: File =
        (json::document(&uncomment(&bytes))).map_err(|error| error.quote(&bytes).path(path))?;
    if file.allow.len() > RULES || file.deny.len() > RULES {
        return Err(Error::new("RuleLimit").path(path));
    }
    Ok(file)
}
/// The directory of the file at `path`, which its relative paths resolve
/// against.
fn base(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::new("InvalidPath"))
}

fn loopback(url: &Url) -> bool {
    matches!(url.host.as_str(), "127.0.0.1" | "[::1]" | "localhost")
}
/// A profile name: a label shown as written. At most 64 characters, no
/// control characters, no leading or trailing space, and never starting with
/// a dot.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && !name.starts_with('.')
        && !name.starts_with(char::is_whitespace)
        && !name.ends_with(char::is_whitespace)
        && !name.chars().any(char::is_control)
}
/// Where a file that names no default and holds several profiles falls back.
/// A script must not change which profile it uses, so it fails instead.
pub enum Fallback<'a> {
    Strict,
    /// The UI repeats the profile used last, when the file still offers it.
    Ui(Option<&'a str>),
}
/// The profile named by `--profile`, else the file default, else the
/// fallback: the only profile, or the UI's, or the file's first by name.
fn select(file: &File, requested: Option<&str>, fallback: Fallback<'_>) -> Result<String> {
    if file.profiles.is_empty() {
        return Err(Error::new("MissingProfile"));
    }
    if file.profiles.keys().any(|name| !valid_name(name)) {
        return Err(Error::new("InvalidProfile"));
    }
    if let Some(name) = requested.or(file.default.as_deref()) {
        if !valid_name(name) {
            return Err(Error::new("InvalidProfile"));
        }
        return (file.profiles.contains_key(name))
            .then(|| name.to_owned())
            .ok_or(Error::new("UnknownProfile"));
    }
    if file.profiles.len() == 1 {
        return Ok(file.profiles.keys().next().unwrap().clone());
    }
    // No default, several profiles. The UI repeats the profile used last,
    // when this file still offers it, else takes the first by name.
    if let Fallback::Ui(remembered) = fallback
        && let Some(name) =
            remembered.filter(|name| valid_name(name) && file.profiles.contains_key(*name))
    {
        return Ok(name.to_owned());
    }
    if matches!(fallback, Fallback::Ui(_)) {
        return Ok(file
            .profiles
            .keys()
            .next()
            .expect("checked non-empty")
            .clone());
    }
    Err(Error::new("MissingProfile"))
}

/// URL shape shared by configuration endpoints and session headers.
pub fn endpoint_url(endpoint: &str) -> Result<Url> {
    let url = Url::parse(endpoint)?;
    if url.query.is_some() {
        return Err(Error::new("InvalidEndpoint"));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(value: Value) -> Result<Config> {
        Config::merge(
            serde_json::from_value(value).map_err(|_| Error::new("InvalidJson"))?,
            None,
            Fallback::Strict,
            Path::new("/tmp/config.json"),
        )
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

    #[test]
    fn a_context_window_without_a_compaction_threshold_warns() {
        // Only a `compact_threshold` acts on the context, so a window alone
        // is worth one warning, and never an error.
        let alone = config(profile(json!({"context_tokens": 10000}))).unwrap();
        assert_eq!(alone.warnings(), ["ContextWindowWithoutCompaction"]);
        let paired = config(profile(
            json!({"context_tokens": 10000, "compact_threshold": 8000}),
        ))
        .unwrap();
        assert!(paired.warnings().is_empty());
        let neither = config(profile(json!({}))).unwrap();
        assert!(neither.warnings().is_empty());
        // A threshold with no window is complete on its own.
        let threshold = config(profile(json!({"compact_threshold": 8000}))).unwrap();
        assert!(threshold.warnings().is_empty());
    }

    #[test]
    fn a_single_profile_needs_no_default_and_a_selected_profile_overrides_it() {
        let file = json!({
            "default": "second",
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let selected = Config::merge(
            serde_json::from_value(file.clone()).unwrap(),
            Some("first"),
            Fallback::Strict,
            Path::new("/tmp/config.json"),
        )
        .unwrap();
        assert_eq!(selected.name, "first");
        assert_eq!(selected.profiles, vec!["first", "second"]);
        assert_eq!(selected.profile.model, "one");
        let fallback = config(file).unwrap();
        assert_eq!(fallback.name, "second");
        assert_eq!(fallback.profile.model, "two");
        assert_eq!(config(profile(json!({}))).unwrap().name, "a");
    }

    #[test]
    fn a_default_always_wins_over_the_profile_used_last() {
        let file = json!({
            "default": "second",
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let load = |remembered: Option<&str>| {
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                None,
                Fallback::Ui(remembered),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name
        };
        // `--profile` beats the default; the default beats the last used one.
        assert_eq!(load(Some("first")), "second");
        assert_eq!(
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                Some("first"),
                Fallback::Ui(Some("first")),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name,
            "first"
        );
    }

    #[test]
    fn a_remembered_profile_only_decides_an_ambiguous_config() {
        // One shared record: a config that names a profile ignores it, so
        // two configs with a profile of the same name cannot disagree.
        let one = json!({
            "default": "work",
            "profiles": {"work": {"endpoint": "https://a.invalid/v1/chat/completions", "model": "one"}},
        });
        let resolved = Config::merge(
            serde_json::from_value(one).unwrap(),
            None,
            Fallback::Ui(Some("work")),
            Path::new("/tmp/config.json"),
        )
        .unwrap();
        assert_eq!(resolved.name, "work");
        assert_eq!(resolved.profile.model, "one");
    }

    #[test]
    fn without_a_default_the_last_used_profile_wins_else_the_first() {
        let file = json!({
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let load = |remembered: Option<&str>| {
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                None,
                Fallback::Ui(remembered),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name
        };
        // Names sort, so `first` is what no memory falls back to.
        assert_eq!(load(None), "first");
        assert_eq!(load(Some("second")), "second");
        // A name this file no longer has is ignored, as is a malformed one.
        assert_eq!(load(Some("gone")), "first");
        assert_eq!(load(Some(".hidden")), "first");
        // A single profile is still taken, memory or not.
        let one = json!({"profiles": {"only": {"endpoint": "https://x.invalid/a", "model": "m"}}});
        assert_eq!(
            Config::merge(
                serde_json::from_value(one).unwrap(),
                None,
                Fallback::Ui(Some("other")),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name,
            "only"
        );
    }

    #[test]
    fn a_script_keeps_the_strict_selection() {
        // The UI falls back; `run` must not, or a remembered name would
        // change which model a script uses.
        let file = json!({
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let file = serde_json::from_value(file).unwrap();
        assert_eq!(
            Config::merge(file, None, Fallback::Strict, Path::new("/tmp"))
                .err()
                .unwrap()
                .name(),
            "MissingProfile"
        );
    }

    #[test]
    fn profile_selection_is_strict() {
        let file = json!({
            "profiles": {
                "one": {"endpoint": "https://one.invalid/v1/chat/completions", "model": "m"},
                "two": {"endpoint": "https://two.invalid/v1/chat/completions", "model": "m"},
            },
        });
        let choose = |profile: Option<&str>| {
            let file = serde_json::from_value(file.clone()).unwrap();
            Config::merge(
                file,
                profile,
                Fallback::Strict,
                Path::new("/tmp/config.json"),
            )
            .err()
            .unwrap()
            .name()
        };
        assert_eq!(choose(Some("three")), "UnknownProfile");
        assert_eq!(choose(Some("bad name")), "UnknownProfile");
        assert_eq!(choose(Some("bad\tname")), "InvalidProfile");
        assert_eq!(choose(Some(" name")), "InvalidProfile");
        let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
        assert_eq!(
            error(json!({"profiles": {"bad\tname": one}})),
            "InvalidProfile"
        );
        assert_eq!(
            error(json!({"default": "gone", "profiles": {"one": one}})),
            "UnknownProfile"
        );
        assert_eq!(error(json!({"profiles": {}})), "MissingProfile");
        assert_eq!(
            error(json!({"profiles": {"one": one}, "endpoint": "https://x.invalid/a"})),
            "InvalidJson"
        );
    }

    #[test]
    fn profile_names_are_readable_labels() {
        let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
        let load = |name: &str| {
            let mut profiles = serde_json::Map::new();
            profiles.insert(name.to_owned(), one.clone());
            let file = serde_json::from_value(json!({"profiles": profiles})).unwrap();
            Config::merge(file, None, Fallback::Strict, Path::new("/tmp/config.json"))
                .map(|config| config.name)
        };
        for name in [
            "GLM 5.3 Flash",
            "MiMo V2.6 Pro [EXPENSIVE]",
            "Muse Spark 1.3 Contributor",
        ] {
            assert_eq!(load(name).unwrap(), name);
        }
        let long = "x".repeat(65);
        for name in [".hidden", " lead", "trail ", "two\nlines", long.as_str()] {
            assert_eq!(
                load(name).err().unwrap().name(),
                "InvalidProfile",
                "{name:?}"
            );
        }
    }

    #[test]
    fn an_empty_effort_allowlist_offers_nothing() {
        let mut cfg = config(profile(json!({"reasoning_efforts": []}))).unwrap();
        assert!(cfg.efforts().is_empty());
        assert_eq!(
            cfg.set_effort(Effort::High).unwrap_err().name(),
            "InvalidEffort"
        );
        assert_eq!(
            error(profile(
                json!({"reasoning_effort": "low", "reasoning_efforts": []})
            )),
            "InvalidConfig"
        );
    }

    #[test]
    fn invalid_profile_fields_name_their_error() {
        let extra = |body: Value| json!({"extra_body": body});
        let responses = |body: Value| json!({"wire": "openai_responses", "extra_body": body});
        let cost = |rates: Value| {
            let mut cost = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0});
            cost.as_object_mut()
                .unwrap()
                .extend(rates.as_object().unwrap().clone());
            json!({"cost": cost})
        };
        config(profile(extra(json!({})))).unwrap();
        let bytes = |n: u32| json!({"command_output_bytes": n});
        assert_eq!(
            config(profile(json!({})))
                .unwrap()
                .profile
                .command_output_bytes
                .0,
            32_768
        );
        for n in [1024, 1_048_576] {
            assert_eq!(
                config(profile(bytes(n)))
                    .unwrap()
                    .profile
                    .command_output_bytes
                    .0,
                n
            );
        }
        config(profile(extra(
            json!({"provider": {"only": ["x"]}, "metadata": {}}),
        )))
        .unwrap();
        for (fields, name) in [
            (extra(json!({"model": "other"})), "InvalidExtraBody"),
            (extra(json!({"messages": []})), "InvalidExtraBody"),
            (extra(json!({"stream": false})), "InvalidExtraBody"),
            (extra(json!({"stream_options": {}})), "InvalidExtraBody"),
            (extra(json!({"max_tokens": 1})), "InvalidExtraBody"),
            (extra(json!({"tools": []})), "InvalidExtraBody"),
            (
                extra(json!({"reasoning_effort": "low"})),
                "InvalidExtraBody",
            ),
            (extra(json!({"": 1})), "InvalidExtraBody"),
            (extra(json!({"key": "x".repeat(5000)})), "InvalidExtraBody"),
            (responses(json!({"input": []})), "InvalidExtraBody"),
            (responses(json!({"reasoning": {}})), "InvalidExtraBody"),
            (json!({"reasoning_effort": "extreme"}), "InvalidJson"),
            (
                json!({"reasoning_efforts": ["low", "low"]}),
                "InvalidConfig",
            ),
            (
                json!({"reasoning_effort": "max", "reasoning_efforts": ["low"]}),
                "InvalidConfig",
            ),
            (
                cost(json!({"input_usd_per_million": -1.0})),
                "InvalidConfig",
            ),
            (
                cost(json!({"cache_read_usd_per_million": -0.1})),
                "InvalidConfig",
            ),
            (cost(json!({"unknown": 1})), "InvalidJson"),
            (
                json!({"cost": {"input_usd_per_million": 1.0}}),
                "InvalidJson",
            ),
            (json!({"api_key_command": ""}), "InvalidCredentialSource"),
            (
                json!({"api_key_command": "a\0b"}),
                "InvalidCredentialSource",
            ),
            (
                json!({"endpoint": "ftp://provider.invalid/x"}),
                "InvalidEndpoint",
            ),
            (
                json!({"endpoint": "http://provider.invalid/x"}),
                "InvalidTransport",
            ),
            (
                json!({"endpoint": "https://user@provider.invalid/x"}),
                "InvalidEndpoint",
            ),
            (json!({"model": ""}), "InvalidConfig"),
            (json!({"max_tokens": 0}), "InvalidJson"),
            (json!({"max_tokens": 4_294_967_296u64}), "InvalidJson"),
            (json!({"context_tokens": 0}), "InvalidJson"),
            (json!({"context_tokens": 1_000_000_001u64}), "InvalidJson"),
            (json!({"command_output_bytes": 1023}), "InvalidJson"),
            (json!({"command_output_bytes": 1_048_577}), "InvalidJson"),
            (json!({"media": ["audio/wav"]}), "InvalidJson"),
            (
                json!({"media": ["image/png", "image/png"]}),
                "InvalidConfig",
            ),
        ] {
            assert_eq!(error(profile(fields.clone())), name, "{fields}");
        }
        let mut file = profile(json!({}));
        file["retry_base_ms"] = 100.into();
        file["retry_max_ms"] = 50.into();
        assert_eq!(error(file), "InvalidConfig");
    }

    #[test]
    fn an_output_cap_is_any_positive_whole_number() {
        let cfg = config(profile(json!({"max_tokens": 384_000}))).unwrap();
        assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
        assert_eq!(error(profile(json!({"max_tokens": 0}))), "InvalidJson");
    }

    #[test]
    fn reasoning_effort_is_typed_and_optional() {
        for (text, effort) in [
            ("default", Effort::Default),
            ("none", Effort::Disabled),
            ("minimal", Effort::Minimal),
            ("low", Effort::Low),
            ("medium", Effort::Medium),
            ("high", Effort::High),
            ("xhigh", Effort::XHigh),
            ("max", Effort::Max),
        ] {
            assert_eq!(Effort::parse(text), Some(effort));
            let cfg = config(profile(json!({"reasoning_effort": text}))).unwrap();
            assert_eq!(cfg.profile.reasoning_effort, Some(effort));
        }
        assert_eq!(Effort::parse("extreme"), None);
        assert_eq!(
            config(profile(json!({}))).unwrap().profile.reasoning_effort,
            None
        );
    }

    #[test]
    fn effort_allowlist_bounds_the_picker_and_overrides() {
        let mut cfg = config(profile(json!({
            "reasoning_effort": "low",
            "reasoning_efforts": ["default", "low", "high"],
        })))
        .unwrap();
        assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
        cfg.set_effort(Effort::High).unwrap();
        assert_eq!(cfg.profile.reasoning_effort, Some(Effort::High));
        assert_eq!(
            cfg.set_effort(Effort::Max).unwrap_err().name(),
            "InvalidEffort"
        );
        assert_eq!(config(profile(json!({}))).unwrap().efforts(), &Effort::ALL);
    }

    #[test]
    fn cost_rates_are_optional() {
        let cost = |cost: Value| config(profile(json!({"cost": cost}))).unwrap().profile.cost;
        let full = cost(json!({
            "input_usd_per_million": 1.0,
            "output_usd_per_million": 2.0,
            "cache_read_usd_per_million": 0.1,
            "cache_write_usd_per_million": 1.0,
        }));
        assert_eq!(full.unwrap().cache_read_usd_per_million, Some(0.1));
        let minimal = cost(json!({"input_usd_per_million": 0.0, "output_usd_per_million": 0.0}));
        assert_eq!(minimal.unwrap().cache_write_usd_per_million, None);
    }

    #[test]
    fn shared_settings_apply_to_every_profile() {
        let cfg = config(json!({
            "default": "https",
            "profiles": {
                "https": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
                "plain": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "m"},
            },
            "allow_http": true,
            "allow_http_credentials": true,
            "allow": ["git status", "'my tool'"],
        }))
        .unwrap();
        assert_eq!(cfg.name, "https");
        assert!(cfg.file.allow_http);
        assert!(cfg.file.allow_http_credentials);
        assert_eq!(cfg.file.allow.len(), 2);
        let file = json!({
            "profiles": {
                "a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
                "b": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m"},
            },
        });
        let file = serde_json::from_value(file).unwrap();
        let cfg = Config::merge(
            file,
            Some("a"),
            Fallback::Strict,
            Path::new("/tmp/config.json"),
        )
        .unwrap();
        assert_eq!(cfg.profile.api_key_command.as_deref(), Some("printenv KEY"));
    }

    #[test]
    fn command_descriptions_default_on_and_can_be_turned_off() {
        let toggle = |fields: Value| {
            let mut file = profile(json!({}));
            file.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            config(file).unwrap().file.command_descriptions
        };
        assert!(toggle(json!({})));
        assert!(!toggle(json!({"command_descriptions": false})));
        assert!(toggle(json!({"command_descriptions": true})));
    }

    #[test]
    fn comments_blank_whole_lines_only() {
        let text = b"// head\n{\n  // note\n  \"a\": \"// kept\" // not a comment\n}\n";
        let out = uncomment(text);
        assert_eq!(out.len(), text.len() - 16);
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 5);
        assert!(json::parse::<Value>(&out).is_err());
        let text = b"{\n  // note\n  \"a\": \"// kept\"\n}";
        let value: Value = json::parse(&uncomment(text)).unwrap();
        assert_eq!(value["a"], "// kept");
    }

    #[test]
    fn init_template_loads_and_defaults_cwd_to_the_start_directory() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("lh/config.json");
        init(&path).unwrap();
        assert_eq!(init(&path).err().unwrap().name(), "PathAlreadyExists");
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.name, "main");
        assert!(cfg.profile.api_key_command.is_some());
        assert!(cfg.file.allow.is_empty() && cfg.file.deny.is_empty());
        assert_eq!(cfg.cwd, std::env::current_dir().unwrap());
    }

    #[test]
    fn transport_needs_no_profile() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"ca_file": "ca.pem", "proxy_env": true, "profiles": {}}"#,
        )
        .unwrap();
        let file = Config::file(&path).unwrap();
        assert_eq!(file.ca_file, Some(tmp.path().join("ca.pem")));
        assert!(file.proxy_env);
    }

    #[test]
    fn explicit_cwd_is_relative_to_the_file() {
        let mut file = profile(json!({"context_tokens": 200_000, "compact_threshold": 150_000}));
        file["cwd"] = json!(".");
        let cfg = config(file.clone()).unwrap();
        assert_eq!(cfg.profile.context_tokens, Some(Int(200_000)));
        assert_eq!(cfg.cwd, Path::new("/tmp"));
        file["cwd"] = json!("");
        assert_eq!(error(file), "InvalidConfig");
    }

    #[test]
    fn xdg_paths_win_over_home_and_relative_values_are_ignored() {
        let path = |p: &str| Some(PathBuf::from(p));
        let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/config/lh/config.json"));
        assert_eq!(
            paths.sessions,
            Path::new("/home/t/.local/state/lh/sessions")
        );
        let paths = Paths::from(None, None, path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/home/t/.config/lh/config.json"));
        assert!(Paths::from(None, None, path("relative")).is_err());
        assert!(Paths::from(path("/c"), None, None).is_err());
    }

    #[test]
    fn a_config_under_the_old_name_still_loads() {
        let tmp = crate::test_support::tempdir();
        let old = tmp.path().join("config/harness");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("config.json"), b"{}").unwrap();
        let given = || {
            (
                Some(tmp.path().join("config")),
                Some(tmp.path().join("state")),
            )
        };
        let (config, state) = given();
        assert_eq!(
            Paths::from(config, state, None).unwrap().config,
            old.join("config.json")
        );
        // The new directory wins as soon as it holds the same file.
        let new = tmp.path().join("config/lh");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("config.json"), b"{}").unwrap();
        let (config, state) = given();
        assert_eq!(
            Paths::from(config, state, None).unwrap().config,
            new.join("config.json")
        );
        // Sessions and the remembered profile fall back the same way.
        let sessions = tmp.path().join("state/harness/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let (config, state) = given();
        assert_eq!(Paths::from(config, state, None).unwrap().sessions, sessions);
    }

    #[test]
    fn snippet_entries_resolve_against_the_config_file() {
        let mut file = profile(json!({}));
        file["snippets"] = json!(["snips", "/abs/one.md"]);
        assert_eq!(
            config(file).unwrap().file.snippets,
            Some(vec![
                PathBuf::from("/tmp/snips"),
                PathBuf::from("/abs/one.md")
            ])
        );
        assert_eq!(config(profile(json!({}))).unwrap().file.snippets, None);
    }

    #[test]
    fn prompt_files_resolve_against_the_config_file() {
        let mut file = profile(json!({}));
        file["system"] = json!("system.md");
        file["compact"] = json!("prompts/compact.txt");
        file["resume"] = json!("/abs/resume.md");
        let cfg = config(file).unwrap().file;
        assert_eq!(cfg.system, Some(PathBuf::from("/tmp/system.md")));
        assert_eq!(cfg.compact, Some(PathBuf::from("/tmp/prompts/compact.txt")));
        assert_eq!(cfg.resume, Some(PathBuf::from("/abs/resume.md")));
        // Unset leaves the built-in prompt.
        let built_in = config(profile(json!({}))).unwrap().file;
        assert!(built_in.system.is_none());
        assert!(built_in.compact.is_none() && built_in.resume.is_none());
        // An empty name is not a path.
        let mut empty = profile(json!({}));
        empty["system"] = json!("");
        assert_eq!(error(empty), "InvalidPath");
    }

    #[test]
    fn colors_are_palette_indexes_hex_or_the_terminal_default() {
        let mut file = profile(json!({}));
        file["colors"] = json!({"background": "#0a0B0c", "gray": 244, "accent": "default"});
        let colors = config(file).unwrap().file.colors;
        assert_eq!(colors.background, Color::Rgb(10, 11, 12));
        assert_eq!(colors.foreground, Color::Default);
        assert_eq!(colors.gray, Color::Index(244));
        assert_eq!(colors.accent, Color::Default);
        assert_eq!(
            config(profile(json!({}))).unwrap().file.colors,
            Colors::default()
        );
        for bad in [
            json!(256),
            json!(-1),
            json!("#12345"),
            json!("#12345g"),
            json!("red"),
        ] {
            let mut file = profile(json!({}));
            file["colors"] = json!({ "accent": bad });
            assert_eq!(error(file), "InvalidJson", "{bad}");
        }
        let mut file = profile(json!({}));
        file["colors"] = json!({"red": 1});
        assert_eq!(error(file), "InvalidJson");
    }

    #[test]
    fn a_mistake_names_the_file_and_quotes_its_line() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        let shown = crate::error::home(&path);
        for (body, reason) in [
            ("\"version\": 1", "unknown field `version`"),
            (
                "\"retry_max\": 17",
                "integer `17`, expected a whole number in 0..=16",
            ),
            ("\"profiles\": {}, \"profiles\": {}", "duplicate key"),
        ] {
            std::fs::write(&path, format!("// old format\n{{\n  {body}\n}}\n")).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "InvalidJson");
            let report = error.report(false);
            let head = report.lines().next().unwrap();
            assert!(head.starts_with("InvalidJson: ") && head.contains(reason));
            assert!(report.contains(&format!("\n  path: {shown}\n  line: 3, column ")));
            assert!(
                report.contains(&format!("\n  3 |   {body}\n    |   ")),
                "{report}"
            );
        }
    }

    #[test]
    fn a_bad_rule_or_missing_directory_names_where() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        let shown = crate::error::home(&path);
        let mut file = profile(json!({}));
        file["deny"] = json!(["git push", "ls > f"]);
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
        file["deny"] = json!(vec!["ls"; RULES + 1]);
        std::fs::write(&path, file.to_string()).unwrap();
        assert_eq!(Config::load(&path, None).err().unwrap().name(), "RuleLimit");
        file["deny"] = json!(vec!["ls"; RULES]);
        file["cwd"] = json!("gone");
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "InvalidDirectory");
        let gone = crate::error::home(&tmp.path().join("gone"));
        let lines = format!("\n  path: {gone}\n  in: field `cwd` of {shown}");
        assert!(error.report(false).ends_with(&lines), "{error}");
        assert!(
            error
                .facts()
                .contains(&crate::error::Fact::Os(libc::ENOENT))
        );
    }
}
