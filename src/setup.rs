//! Bounded line prompts and no-clobber publication. No network is held while prompting.
use crate::{
    cancel::{self, Signals},
    config::{self, CODEX_ENDPOINT, Config, File, Profile, Wire},
    credentials,
    error::{Error, Result},
    json,
    login::{self, Method},
    models,
    policy::Policy,
    tui_config,
};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// ChatGPT credential acquisition: prompt for the login parameters and run the
/// login. Configuration and policy are separate; nothing is published here.
pub fn login_prompted(input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    writeln!(
        out,
        "ChatGPT login. Credentials are unencrypted; keep the auth directory outside projects and tool access."
    )?;
    let method = Method::parse(&ask(input, out, "Login method", "browser")?)?;
    let cwd = std::env::current_dir()?;
    let default = std::env::var_os("HOME")
        .map(|p| PathBuf::from(p).join(".harness-chatgpt"))
        .unwrap_or_default();
    let auth_dir = config::resolve(
        &cwd,
        Path::new(&ask(
            input,
            out,
            "Private auth directory (login may replace its credentials)",
            &default.to_string_lossy(),
        )?),
    )?;
    login::login(&auth_dir, out, &cancel::CANCELLED, method)
}

/// Store one prompted API key bound to an endpoint origin under a name in the
/// private credential store. No provider is contacted, so the key is stored
/// unvalidated; re-running replaces the stored key.
pub fn add_credential(
    out: &mut dyn Write,
    secret: &mut dyn FnMut(&str) -> Result<String>,
    name: &str,
    endpoint: &str,
    paths: &tui_config::Paths,
) -> Result<()> {
    if !credentials::valid_name(name) {
        return Err(Error::new("InvalidCredentialSource"));
    }
    config::credential_endpoint(endpoint)?;
    let replaced = if paths.credentials.is_dir() {
        match credentials::Store::open(&paths.credentials, false, &cancel::CANCELLED)?.key(name) {
            Ok(_) => true,
            Err(error) if error.name() == "MissingCredential" => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    writeln!(
        out,
        "Storing an API key in {} as {name} for {endpoint}; configuration, sessions, and logs never contain it.",
        paths.credentials.display()
    )?;
    let mut key = None;
    for attempt in 1..=3 {
        match secret("API key (input hidden): ") {
            Ok(candidate) => {
                key = Some(candidate);
                break;
            }
            Err(error) if error.name() == "InvalidCredential" && attempt < 3 => {
                writeln!(out, "That key is not usable; try again.")?;
                out.flush()?;
            }
            Err(error) => return Err(error),
        }
    }
    let key = key.ok_or(Error::new("InvalidCredential"))?;
    let store = credentials::Store::open(&paths.credentials, true, &cancel::CANCELLED)?;
    store.insert(name, &key, endpoint)?;
    writeln!(
        out,
        "{} API key for {name}.",
        if replaced { "Replaced" } else { "Stored" }
    )?;
    out.flush()?;
    Ok(())
}

/// How the generated configuration authenticates.
pub enum Source<'a> {
    /// Saved ChatGPT credentials in this directory; the model comes from the catalog.
    ChatGpt(&'a Path),
    /// A stored credential; the endpoint comes from the store entry.
    Credential { name: &'a str, model: &'a str },
    /// OpenAI-compatible Chat Completions endpoint; no secret is requested here.
    Endpoint { endpoint: &'a str, model: &'a str },
}

/// The profile to add or replace in the configuration file.
pub struct ProfileSpec<'a> {
    pub name: &'a str,
    pub extra_body: Option<&'a Map<String, Value>>,
    pub default: bool,
}

/// Add or replace one named profile in the configuration file and, when the
/// file is new, its ask-only policy. Credentials are acquired by `auth
/// login`/`auth add`; this operation never prompts for a secret. The ChatGPT
/// source lists the catalog; the endpoint sources do not contact a provider.
pub fn guided_config(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    spec: ProfileSpec<'_>,
    source: Source<'_>,
    paths: &tui_config::Paths,
) -> Result<()> {
    if !credentials::valid_name(spec.name) {
        return Err(Error::new("InvalidProfile"));
    }
    match source {
        Source::ChatGpt(auth_dir) => chatgpt_config(input, out, spec, auth_dir, paths),
        Source::Credential { name, model } => {
            if !credentials::valid_name(name) {
                return Err(Error::new("InvalidCredentialSource"));
            }
            if !paths.credentials.is_dir() {
                return Err(Error::new("MissingCredential"));
            }
            let endpoint = credentials::Store::open(&paths.credentials, false, &cancel::CANCELLED)?
                .endpoint(name)?;
            endpoint_config(input, out, spec, &endpoint, model, Some(name), paths)
        }
        Source::Endpoint { endpoint, model } => {
            endpoint_config(input, out, spec, endpoint, model, None, paths)
        }
    }
}

struct Target {
    cwd: PathBuf,
    config: PathBuf,
    policy: Option<PathBuf>,
    fresh_policy: Option<PathBuf>,
    existing: Option<File>,
}

fn endpoint_config(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    spec: ProfileSpec<'_>,
    endpoint: &str,
    model: &str,
    credential: Option<&str>,
    paths: &tui_config::Paths,
) -> Result<()> {
    let profile = spec.name;
    if !config::valid_text(model, 256) {
        return Err(Error::new("InvalidModelSelection"));
    }
    if let Some(name) = credential
        && !credentials::valid_name(name)
    {
        return Err(Error::new("InvalidCredentialSource"));
    }
    let plain_http = url::Url::parse(endpoint)
        .map_err(|_| Error::new("InvalidEndpoint"))?
        .scheme()
        == "http";
    match credential {
        Some(name) => writeln!(
            out,
            "Configuration setup. Profile {profile} references the stored credential {name}; no key is requested."
        )?,
        None => writeln!(
            out,
            "Configuration setup for profile {profile} without a credential."
        )?,
    }
    let target = target(input, out, paths)?;
    let mut file = match &target.existing {
        Some(file) => file.clone(),
        None => empty_file(&target.cwd, target.policy.as_deref())?,
    };
    if file.default.is_none() || spec.default {
        file.default = Some(profile.into());
    }
    if plain_http {
        file.allow_http = true;
    }
    // Fields this command cannot express are retained on replacement; the
    // command's own inputs win.
    let previous = file.profiles.get(profile).cloned();
    file.profiles.insert(
        profile.into(),
        Profile {
            endpoint: endpoint.into(),
            model: model.into(),
            wire: Wire::default(),
            api_key_env: None,
            credential: credential.map(str::to_owned),
            auth_dir: None,
            max_tokens: previous.as_ref().and_then(|profile| profile.max_tokens),
            reasoning_effort: previous
                .as_ref()
                .and_then(|profile| profile.reasoning_effort),
            reasoning_efforts: previous
                .as_ref()
                .and_then(|profile| profile.reasoning_efforts.clone()),
            cost: previous.as_ref().and_then(|profile| profile.cost),
            extra_body: spec.extra_body.cloned(),
        },
    );
    let base = target.config.parent().ok_or(Error::new("InvalidParent"))?;
    let cfg = Config::from_file(file.clone(), Some(profile), None, base)?;
    for (label, value) in [
        ("Profile", profile.to_string()),
        ("Endpoint", cfg.endpoint.clone()),
        ("Model", cfg.model.clone()),
        (
            "Configuration",
            target.config.to_string_lossy().into_owned(),
        ),
        (
            "Policy",
            cfg.policy
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|| "none".into()),
        ),
        ("Working directory", cfg.cwd.to_string_lossy().into_owned()),
    ] {
        printable(&value)?;
        writeln!(out, "{label}: {value}")?;
    }
    if let Some(name) = credential {
        writeln!(out, "Credential name: {name}")?;
        writeln!(out, "Credential store: {}", paths.credentials.display())?;
        if plain_http {
            writeln!(out, "Warning: this endpoint uses plaintext HTTP.")?;
        }
    }
    if let Some(extra) = spec.extra_body {
        let encoded = String::from_utf8(json::encode(extra, 4096)?)
            .map_err(|_| Error::new("InvalidExtraBody"))?;
        writeln!(out, "Extra body: {encoded}")?;
    }
    if file.profiles.len() > 1 {
        writeln!(
            out,
            "Profiles: {}. Default: {}.",
            file.profiles.keys().cloned().collect::<Vec<_>>().join(", "),
            file.default.as_deref().unwrap_or("none")
        )?;
    }
    if ask(input, out, "Proceed? Type yes", "no")? != "yes" {
        return Err(Error::new("SetupDeclined"));
    }
    publish_config(out, paths, &target, &file)?;
    if file.default.as_deref() == Some(profile) {
        writeln!(
            out,
            "Saved profile {profile} in {}. It is the default; bare harness opens the TUI with it.",
            target.config.display()
        )?;
    } else {
        writeln!(
            out,
            "Saved profile {profile} in {}. Select it with --profile {profile} or /profile in the TUI.",
            target.config.display()
        )?;
    }
    out.flush()?;
    Ok(())
}

fn chatgpt_config(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    spec: ProfileSpec<'_>,
    auth_dir: &Path,
    paths: &tui_config::Paths,
) -> Result<()> {
    let profile = spec.name;
    writeln!(
        out,
        "Configuration setup for profile {profile} using saved ChatGPT credentials. Keep unencrypted credentials outside projects and tool access."
    )?;
    let target = target(input, out, paths)?;
    let mut file = match &target.existing {
        Some(file) => file.clone(),
        None => empty_file(&target.cwd, target.policy.as_deref())?,
    };
    if file.default.is_none() || spec.default {
        file.default = Some(profile.into());
    }
    for (label, path) in [
        ("Configuration", target.config.as_path()),
        ("Auth", auth_dir),
    ] {
        printable(&path.to_string_lossy())?;
        writeln!(out, "{label}: {}", path.display())?;
    }
    writeln!(
        out,
        "New files permit at most two model requests per run. Ask-only requires approval in the TUI; headless run never executes.\nLogin is retained if discovery or selection fails; retry config init with the same auth directory."
    )?;
    if ask(input, out, "Proceed? Type yes", "no")? != "yes" {
        return Err(Error::new("SetupDeclined"));
    }
    let catalog = {
        let _signals = Signals::install()?;
        let catalog = models::list(auth_dir, &cancel::CANCELLED)?;
        cancel::check(&cancel::CANCELLED)?;
        catalog
    };
    catalog.write(out, false)?;
    let choice = ask(input, out, "Model number", "1")?
        .parse::<usize>()
        .map_err(|_| Error::new("InvalidModelSelection"))?;
    let model = catalog
        .models
        .get(
            choice
                .checked_sub(1)
                .ok_or(Error::new("InvalidModelSelection"))?,
        )
        .ok_or(Error::new("InvalidModelSelection"))?;
    if file.profiles.is_empty() {
        file.max_steps = 2;
    }
    let previous = file.profiles.get(profile).cloned();
    file.profiles.insert(
        profile.into(),
        Profile {
            endpoint: CODEX_ENDPOINT.into(),
            model: model.id.clone(),
            wire: Wire::OpenaiResponses,
            api_key_env: None,
            credential: None,
            auth_dir: Some(auth_dir.to_owned()),
            max_tokens: previous.as_ref().and_then(|profile| profile.max_tokens),
            reasoning_effort: previous
                .as_ref()
                .and_then(|profile| profile.reasoning_effort),
            reasoning_efforts: previous
                .as_ref()
                .and_then(|profile| profile.reasoning_efforts.clone()),
            cost: previous.as_ref().and_then(|profile| profile.cost),
            extra_body: None,
        },
    );
    let base = target.config.parent().ok_or(Error::new("InvalidParent"))?;
    let cfg = Config::from_file(file.clone(), Some(profile), None, base)?;
    writeln!(out, "Model: {}", cfg.model)?;
    publish_config(out, paths, &target, &file)?;
    writeln!(
        out,
        "Saved profile {profile} in {}. Use tools only with a policy you understand.",
        target.config.display()
    )?;
    out.flush()?;
    Ok(())
}

fn target(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    defaults: &tui_config::Paths,
) -> Result<Target> {
    let cwd = std::env::current_dir()?;
    let config_path = config::resolve(
        &cwd,
        Path::new(&ask(
            input,
            out,
            "Configuration file",
            &defaults.config.to_string_lossy(),
        )?),
    )?;
    let existing = match fs::symlink_metadata(&config_path) {
        Ok(_) => Some(json::parse::<File>(&config::read(
            &config_path,
            1024 * 1024,
        )?)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let parent = config_path.parent().ok_or(Error::new("InvalidParent"))?;
    if existing.is_none() && config_path != defaults.config && !parent.is_dir() {
        return Err(Error::new("InvalidParent"));
    }
    let (policy, fresh_policy) = if existing.is_some() {
        (None, None)
    } else {
        let chosen = ask(input, out, "Existing policy (blank creates ask-only)", "")?;
        if chosen.is_empty() {
            let path = PathBuf::from(format!(
                "{}.policy.json",
                config_path.to_str().ok_or(Error::new("InvalidPath"))?
            ));
            absent(&path)?;
            (Some(path.clone()), Some(path))
        } else {
            let path = config::resolve(&cwd, Path::new(&chosen))?;
            Policy::new(&config::read(&path, 1024 * 1024)?)?;
            (Some(path), None)
        }
    };
    Ok(Target {
        cwd,
        config: config_path,
        policy,
        fresh_policy,
        existing,
    })
}

fn empty_file(cwd: &Path, policy: Option<&Path>) -> Result<File> {
    Ok(serde_json::from_value(json!({
        "profiles": {},
        "policy": policy,
        "cwd": cwd,
    }))?)
}

fn publish_config(
    out: &mut dyn Write,
    paths: &tui_config::Paths,
    target: &Target,
    file: &File,
) -> Result<()> {
    let bytes = json::encode(file, 1024 * 1024)?;
    if target.config == paths.config {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(target.config.parent().ok_or(Error::new("InvalidParent"))?)?;
    }
    if let Some(policy) = &target.fresh_policy {
        publish(
            policy,
            &json::encode(&json!({"version":1,"fallback":"ask","fragments":[]}), 1024)?,
        )?;
        writeln!(out, "Created ask-only policy: {}", policy.display())?;
        out.flush()?;
    }
    match target.existing {
        Some(_) => replace(&target.config, &bytes)?,
        None => publish(&target.config, &bytes)?,
    }
    if target.config == paths.config {
        match absent(&paths.ui) {
            Ok(()) => publish(
                &paths.ui,
                &json::encode(&tui_config::Settings::default(), 1024)?,
            )?,
            Err(error) if error.name() == "PathAlreadyExists" => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn printable(value: &str) -> Result<()> {
    if value.len() > 4096 || value.chars().any(char::is_control) {
        Err(Error::new("InvalidSetupInput"))
    } else {
        Ok(())
    }
}
fn ask(input: &mut dyn BufRead, out: &mut dyn Write, label: &str, default: &str) -> Result<String> {
    printable(default)?;
    write!(out, "{label} [{default}]: ")?;
    out.flush()?;
    let mut line = Vec::new();
    input.take(4098).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(Error::new("IncompleteSetupInput"));
    }
    line.pop();
    let text = std::str::from_utf8(&line)
        .map_err(|_| Error::new("InvalidUtf8"))?
        .trim_matches([' ', '\r']);
    printable(text)?;
    Ok(if text.is_empty() {
        default.into()
    } else {
        text.into()
    })
}
fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Error::new("PathAlreadyExists")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(".harness-{}.tmp", crate::auth::random()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result: Result<()> = (|| {
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::hard_link(&temporary, path)?;
        Ok(())
    })();
    let cleanup = fs::remove_file(&temporary);
    result?;
    cleanup?;
    Ok(())
}

/// Atomically replace an existing file, keeping the 0600 mode.
fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(".harness-{}.tmp", crate::auth::random()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result: Result<()> = (|| {
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn test_paths(tmp: &tempfile::TempDir) -> tui_config::Paths {
        tui_config::Paths {
            config: tmp.path().join("config.json"),
            ui: tmp.path().join("tui.json"),
            sessions: tmp.path().join("sessions"),
            credentials: tmp.path().join("credentials"),
        }
    }

    fn seed(paths: &tui_config::Paths, name: &str) {
        let store = credentials::Store::open(&paths.credentials, true, &cancel::CANCELLED).unwrap();
        store.insert(name, "sk-synthetic-secret", ENDPOINT).unwrap();
    }

    const ENDPOINT: &str = "https://provider.invalid/v1/chat/completions";

    fn endpoint_source<'a>(endpoint: &'a str, model: &'a str) -> Source<'a> {
        Source::Endpoint { endpoint, model }
    }

    fn credential_source<'a>(name: &'a str, model: &'a str) -> Source<'a> {
        Source::Credential { name, model }
    }

    #[test]
    fn config_setup_takes_endpoint_from_the_stored_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        let policy = paths.config.with_file_name("config.json.policy.json");
        let mut input = &b"\n\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "fixture",
                extra_body: None,
                default: false,
            },
            credential_source("provider", "fixture-model"),
            &paths,
        )
        .unwrap();
        let config = fs::read(&paths.config).unwrap();
        assert!(!config.windows(7).any(|window| window == b"sk-synt"));
        let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
        assert_eq!(config["default"], "fixture");
        assert_eq!(config["profiles"]["fixture"]["credential"], "provider");
        assert_eq!(config["profiles"]["fixture"]["model"], "fixture-model");
        assert_eq!(config["profiles"]["fixture"]["endpoint"], ENDPOINT);
        assert_eq!(config["policy"], json!(policy.to_string_lossy()));
        assert!(paths.ui.exists());
        let policy: serde_json::Value = serde_json::from_slice(&fs::read(policy).unwrap()).unwrap();
        assert_eq!(policy["fallback"], "ask");
    }

    #[test]
    fn config_setup_without_credential_allows_plain_loopback_http() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        let mut input = &b"\n\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "local",
                extra_body: None,
                default: false,
            },
            endpoint_source("http://127.0.0.1:8080/v1/chat/completions", "local-model"),
            &paths,
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        assert!(config["profiles"]["local"].get("credential").is_none());
        assert_eq!(config["allow_http"], true);
        assert!(!paths.credentials.exists());
    }

    #[test]
    fn config_setup_with_extra_body_writes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        let extra: Map<String, Value> = serde_json::from_value(json!({
            "provider": {"only": ["inference-net"], "allow_fallbacks": false}
        }))
        .unwrap();
        let mut input = &b"\n\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "fixture",
                extra_body: Some(&extra),
                default: false,
            },
            credential_source("provider", "fixture-model"),
            &paths,
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        assert_eq!(
            config["profiles"]["fixture"]["extra_body"]["provider"]["only"][0],
            "inference-net"
        );
        assert_eq!(
            config["profiles"]["fixture"]["extra_body"]["provider"]["allow_fallbacks"],
            false
        );

        let other = tempfile::tempdir().unwrap();
        let other_paths = test_paths(&other);
        seed(&other_paths, "provider");
        let reserved: Map<String, Value> =
            serde_json::from_value(json!({"model": "other"})).unwrap();
        let mut input = &b"\n\n"[..];
        assert_eq!(
            guided_config(
                &mut input,
                &mut Vec::new(),
                ProfileSpec {
                    name: "fixture",
                    extra_body: Some(&reserved),
                    default: false,
                },
                credential_source("provider", "fixture-model"),
                &other_paths,
            )
            .err()
            .unwrap()
            .name(),
            "InvalidExtraBody"
        );
        assert!(!other_paths.config.exists());
    }

    #[test]
    fn config_setup_updates_one_profile_and_keeps_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        let mut input = &b"\n\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "one",
                extra_body: None,
                default: false,
            },
            credential_source("provider", "model-one"),
            &paths,
        )
        .unwrap();
        let mut input = &b"\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "two",
                extra_body: None,
                default: false,
            },
            credential_source("provider", "model-two"),
            &paths,
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        assert_eq!(config["default"], "one");
        assert_eq!(config["profiles"]["one"]["model"], "model-one");
        assert_eq!(config["profiles"]["two"]["model"], "model-two");

        let mut input = &b"\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "two",
                extra_body: None,
                default: true,
            },
            credential_source("provider", "model-three"),
            &paths,
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        assert_eq!(config["default"], "two");
        assert_eq!(config["profiles"]["two"]["model"], "model-three");
        assert_eq!(config["profiles"]["one"]["model"], "model-one");
    }

    #[test]
    fn config_setup_replacement_keeps_manual_profile_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        fs::write(
            &paths.config,
            serde_json::to_vec(&json!({
                "profiles": {"fixture": {
                    "endpoint": ENDPOINT,
                    "model": "old-model",
                    "max_tokens": 512,
                    "reasoning_effort": "low",
                    "reasoning_efforts": ["low", "high"],
                    "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0},
                    "extra_body": {"provider": {"only": ["inference-net"]}}
                }},
            }))
            .unwrap(),
        )
        .unwrap();
        let mut input = &b"\nyes\n"[..];
        guided_config(
            &mut input,
            &mut Vec::new(),
            ProfileSpec {
                name: "fixture",
                extra_body: None,
                default: false,
            },
            credential_source("provider", "new-model"),
            &paths,
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.config).unwrap()).unwrap();
        let profile = &config["profiles"]["fixture"];
        assert_eq!(profile["model"], "new-model");
        assert_eq!(profile["max_tokens"], 512);
        assert_eq!(profile["reasoning_effort"], "low");
        assert_eq!(profile["reasoning_efforts"][1], "high");
        assert_eq!(profile["cost"]["output_usd_per_million"], 2.0);
        // `extra_body` remains command-owned and is dropped when not passed.
        assert!(profile.get("extra_body").is_none());
    }

    #[test]
    fn config_setup_rejects_an_invalid_profile_name_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        let mut input = &b""[..];
        assert_eq!(
            guided_config(
                &mut input,
                &mut Vec::new(),
                ProfileSpec {
                    name: "bad name",
                    extra_body: None,
                    default: false,
                },
                credential_source("provider", "fixture-model"),
                &paths,
            )
            .err()
            .unwrap()
            .name(),
            "InvalidProfile"
        );
        assert!(!paths.config.exists());
    }

    #[test]
    fn config_setup_missing_credential_fails_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        let mut input = &b""[..];
        assert_eq!(
            guided_config(
                &mut input,
                &mut Vec::new(),
                ProfileSpec {
                    name: "fixture",
                    extra_body: None,
                    default: false,
                },
                credential_source("provider", "fixture-model"),
                &paths,
            )
            .err()
            .unwrap()
            .name(),
            "MissingCredential"
        );
        assert!(!paths.config.exists());
    }

    #[test]
    fn config_setup_declined_publishes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        seed(&paths, "provider");
        let mut input = &b"\n\nno\n"[..];
        assert_eq!(
            guided_config(
                &mut input,
                &mut Vec::new(),
                ProfileSpec {
                    name: "fixture",
                    extra_body: None,
                    default: false,
                },
                credential_source("provider", "fixture-model"),
                &paths,
            )
            .err()
            .unwrap()
            .name(),
            "SetupDeclined"
        );
        assert!(!paths.config.exists());
    }

    #[test]
    fn add_credential_retries_keeps_the_key_out_of_output_and_replaces() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        let mut attempts = 0;
        let mut secret = |_: &str| {
            attempts += 1;
            if attempts == 1 {
                Err(Error::new("InvalidCredential"))
            } else {
                Ok("sk-synthetic-secret".to_string())
            }
        };
        let mut out = Vec::new();
        add_credential(&mut out, &mut secret, "provider", ENDPOINT, &paths).unwrap();
        assert_eq!(attempts, 2);
        assert!(!out.windows(7).any(|window| window == b"sk-synt"));
        let store =
            credentials::Store::open(&paths.credentials, false, &cancel::CANCELLED).unwrap();
        assert_eq!(store.key("provider").unwrap(), "sk-synthetic-secret");
        assert_eq!(store.endpoint("provider").unwrap(), ENDPOINT);
        drop(store);

        let mut replaced = |_: &str| Ok("sk-synthetic-second".to_string());
        let mut out = Vec::new();
        add_credential(&mut out, &mut replaced, "provider", ENDPOINT, &paths).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Replaced"));
        let store =
            credentials::Store::open(&paths.credentials, false, &cancel::CANCELLED).unwrap();
        assert_eq!(store.key("provider").unwrap(), "sk-synthetic-second");
    }

    #[test]
    fn add_credential_rejects_invalid_names_and_plaintext_endpoints_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        let mut asked = false;
        let mut secret = |_: &str| {
            asked = true;
            Ok("sk-synthetic-secret".to_string())
        };
        assert_eq!(
            add_credential(&mut Vec::new(), &mut secret, "bad name", ENDPOINT, &paths)
                .err()
                .unwrap()
                .name(),
            "InvalidCredentialSource"
        );
        assert_eq!(
            add_credential(
                &mut Vec::new(),
                &mut secret,
                "provider",
                "http://provider.invalid/v1/chat/completions",
                &paths,
            )
            .err()
            .unwrap()
            .name(),
            "PlaintextCredentialsNotAllowed"
        );
        assert!(!asked);
        assert!(!paths.credentials.exists());
    }

    #[test]
    fn add_credential_rejects_an_incompatible_store_before_prompting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(&tmp);
        drop(credentials::Store::open(&paths.credentials, true, &cancel::CANCELLED).unwrap());
        let store_file = paths.credentials.join(credentials::STORE_FILE);
        fs::write(&store_file, br#"{"version":1,"providers":{}}"#).unwrap();
        fs::set_permissions(&store_file, fs::Permissions::from_mode(0o600)).unwrap();
        let mut asked = false;
        let mut secret = |_: &str| {
            asked = true;
            Ok("sk-synthetic-secret".to_string())
        };
        assert_eq!(
            add_credential(&mut Vec::new(), &mut secret, "provider", ENDPOINT, &paths)
                .err()
                .unwrap()
                .name(),
            "UnsupportedCredentialStore"
        );
        assert!(!asked);
    }

    #[test]
    fn eof_never_confirms_and_publish_never_overwrites() {
        assert!(ask(&mut &b"yes"[..], &mut Vec::new(), "Proceed", "no").is_err());
        assert_eq!(
            ask(&mut &b"\n"[..], &mut Vec::new(), "Proceed", "no").unwrap(),
            "no"
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config");
        publish(&path, b"original").unwrap();
        assert!(publish(&path, b"replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original\n");
        replace(&path, b"replacement").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"replacement\n");
    }
}
