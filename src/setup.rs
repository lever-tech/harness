//! Bounded line prompts and no-clobber publication. No network is held while prompting.
use crate::{
    cancel::{self, Signals},
    config::{self, CODEX_ENDPOINT, Config},
    error::{Error, Result},
    json,
    login::{self, Method},
    models,
    policy::Policy,
    tui_config,
};
use serde_json::json;
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn guided(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    saved_auth: Option<&Path>,
) -> Result<()> {
    writeln!(
        out,
        "ChatGPT setup. Keep unencrypted credentials outside projects and tool access.\nConfiguration and policy paths must be new; only the default XDG config directory is created."
    )?;
    let method = if saved_auth.is_none() {
        Some(Method::parse(&ask(input, out, "Login method", "browser")?)?)
    } else {
        None
    };
    let cwd = std::env::current_dir()?;
    let defaults = tui_config::Paths::discover()?;
    let config_path = config::resolve(
        &cwd,
        Path::new(&ask(
            input,
            out,
            "New configuration",
            &defaults.config.to_string_lossy(),
        )?),
    )?;
    let auth_dir = if let Some(path) = saved_auth {
        config::resolve(&cwd, path)?
    } else {
        let default = std::env::var_os("HOME")
            .map(|p| PathBuf::from(p).join(".harness-chatgpt"))
            .unwrap_or_default();
        config::resolve(
            &cwd,
            Path::new(&ask(
                input,
                out,
                "Private auth directory (login may replace its credentials)",
                &default.to_string_lossy(),
            )?),
        )?
    };
    let existing = ask(input, out, "Existing policy (blank creates ask-only)", "")?;
    let policy_path = if existing.is_empty() {
        PathBuf::from(format!(
            "{}.policy.json",
            config_path.to_str().ok_or(Error::new("InvalidPath"))?
        ))
    } else {
        config::resolve(&cwd, Path::new(&existing))?
    };
    absent(&config_path)?;
    let config_parent = config_path.parent().ok_or(Error::new("InvalidParent"))?;
    if config_path != defaults.config && !config_parent.is_dir() {
        return Err(Error::new("InvalidParent"));
    }
    if existing.is_empty() {
        absent(&policy_path)?;
    } else {
        Policy::new(&config::read(&policy_path, 1024 * 1024)?)?;
    }
    for (label, path) in [
        ("Configuration", &config_path),
        ("Auth", &auth_dir),
        ("Policy", &policy_path),
        ("Working directory", &cwd),
    ] {
        printable(&path.to_string_lossy())?;
        writeln!(out, "{label}: {}", path.display())?;
    }
    writeln!(
        out,
        "The generated config permits at most two model requests per run. Ask-only requires approval in the TUI; headless run never executes.\nLogin is retained if discovery or selection fails; retry auth setup with the same auth directory."
    )?;
    if ask(input, out, "Proceed? Type yes", "no")? != "yes" {
        return Err(Error::new("SetupDeclined"));
    }
    if config_path == defaults.config {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(config_parent)?;
    }
    let catalog = {
        let _signals = Signals::install()?;
        if let Some(method) = method {
            login::login(&auth_dir, out, &cancel::CANCELLED, method)?;
        }
        let catalog = models::list(&auth_dir, &cancel::CANCELLED)?;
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
    let cfg = json!({"version":1,"endpoint":CODEX_ENDPOINT,"wire":"openai_responses","model":model.id,"auth_dir":auth_dir,"policy":policy_path,"cwd":cwd,"max_steps":2});
    let parsed: Config = serde_json::from_value(cfg.clone())?;
    parsed.validate()?;
    absent(&config_path)?;
    if existing.is_empty() {
        publish(
            &policy_path,
            &json::encode(&json!({"version":1,"fallback":"ask","fragments":[]}), 1024)?,
        )?;
        writeln!(out, "Created ask-only policy: {}", policy_path.display())?;
        out.flush()?;
    }
    publish(&config_path, &json::encode(&cfg, 1024 * 1024)?)?;
    if config_path == defaults.config {
        match absent(&defaults.ui) {
            Ok(()) => publish(
                &defaults.ui,
                &json::encode(&tui_config::Settings::default(), 1024)?,
            )?,
            Err(error) if error.name() == "PathAlreadyExists" => {}
            Err(error) => return Err(error),
        }
    }
    writeln!(
        out,
        "Saved {}. Bare harness opens the TUI with the default XDG config. Use tools only with a policy you understand.",
        config_path.display()
    )?;
    out.flush()?;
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

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(fs::read(path).unwrap(), b"original\n");
    }
}
