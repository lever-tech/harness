//! One-shot local controls, not a second execution or recovery protocol.
use super::{Invocation, config_path, missing, prompt, session};
use lh_core::error::{Error, Fact, Result};
use lh_core::event::Task;
use lh_core::{base64, error::Class, json};
use lh_host::client::{Admit, Client, Stop};
use lh_host::{clock::Clock, config, output};
use lh_host::{config::Config, view};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::OsString,
    io::Write,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

const PREFIX: &str = "lh1.";
const TARGET_LIMIT: usize = 32 * 1024;

/// Opaque, versioned observation, not a credential. Own the session identity
/// so a caller cannot accidentally apply a run target to another session.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    path: Vec<u8>,
    incarnation: String,
    run: u64,
}
impl Target {
    fn valid(&self) -> bool {
        self.path.first() == Some(&b'/')
            && self.path.len() <= 4096
            && !self.path.contains(&0)
            && self
                .directory()
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
            && lh_core::text::valid(&self.incarnation, 128)
            && self.run != 0
    }
    fn directory(&self) -> PathBuf {
        PathBuf::from(OsString::from_vec(self.path.clone()))
    }
    fn encode(&self) -> Result<String> {
        if !self.valid() {
            return Err(Error::new("InvalidTarget"));
        }
        let bytes = json::encode(self, (TARGET_LIMIT - PREFIX.len()) / 4 * 3)?;
        Ok(format!("{PREFIX}{}", base64::encode(&bytes)))
    }
    fn decode(token: &str) -> Result<Self> {
        let invalid = || Error::new("InvalidTarget");
        if token.len() > TARGET_LIMIT {
            return Err(invalid());
        }
        let bytes = token
            .strip_prefix(PREFIX)
            .and_then(base64::decode)
            .ok_or_else(invalid)?;
        let target: Self = json::parse(&bytes).map_err(|_| invalid())?;
        if !target.valid() {
            return Err(invalid());
        }
        Ok(target)
    }
    fn open(&self, invocation: &Invocation<'_>) -> Result<Client> {
        let client = open(&self.directory(), invocation, true)?;
        if client.session.as_os_str().as_bytes() != self.path {
            return Err(Error::new("InvalidTarget"));
        }
        if client.incarnation != self.incarnation {
            return Err(Error::new("RuntimeIncarnation"));
        }
        if client.current_run() != Some(self.run) {
            return Err(Error::new("RuntimeChanged"));
        }
        Ok(client)
    }
}

/// Passive control uses a live resident attachment, never a launching view.
/// Without the explicit command flag, current config remains a prerequisite.
/// Send always loads the recorded profile and captures its launch explicitly.
fn open(path: &Path, invocation: &Invocation<'_>, targeted: bool) -> Result<Client> {
    let sessions = config::state_root()?.join("sessions");
    let mut client = Client::attach(path, &sessions, Clock::from_env()).map_err(|error| {
        if targeted && lh_host::client::retry_startup(&error) {
            Error::new("RuntimeIncarnation")
        } else {
            error
        }
    })?;
    if !invocation.has("no-config") {
        let config = config_path(invocation)?;
        let facts = client.facts().settled()?;
        facts
            .header
            .as_ref()
            .ok_or(Error::new(Error::UNKNOWN_SESSION))?;
        let settings = facts.settings.as_ref();
        let cfg = missing(
            Config::load(&config, settings.map(|settings| settings.profile.as_str())),
            &config,
            invocation,
        )?;
        if invocation.spec.0 == "send" {
            let cfg = view::continued(cfg, settings.and_then(|settings| settings.effort))?;
            client.configure(&cfg)?;
        }
    }
    Ok(client)
}

pub(super) fn status(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = session(invocation)?.expect("required by grammar");
    let client = open(&path, invocation, false)?;
    // Never claim or acknowledge recovery belonging to a receiving UI.
    let status = client.status(false)?;
    let target = status
        .busy
        .map(|run| Target {
            path: client.session.as_os_str().as_bytes().into(),
            incarnation: status.incarnation,
            run,
        })
        .map(|target| target.encode())
        .transpose()?;
    output::json(
        out,
        &json!({
            "version": 1, "type": "status", "busy": status.busy,
            "seen": status.seen, "log": {"bytes": std::fs::metadata(client.session.join(lh_host::session::LOG))?.len()},
            "queued": status.queued.len(),
            "questions": status.questions.len(), "target": target,
        }),
    )?;
    Ok(0)
}

/// A failed exchange may already have acted; a failed output may have lost
/// the only receipt. Neither path retries, cancels, or reports completion.
fn uncertain(error: Error) -> Error {
    error.with(Fact::Reason(
        "outcome may be unknown; shared work may still run. Inspect the session before retrying."
            .into(),
    ))
}
fn mutation<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| match error.class() {
        Class::Uncertain => uncertain(error),
        _ => error,
    })
}

pub(super) fn send(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let target = Target::decode(invocation.get("target").expect("required by grammar"))?;
    let text = prompt(invocation)?.expect("required by grammar");
    let client = target.open(invocation)?;
    // Some(run) is deliberate: this surface can never start an idle turn.
    // The authority atomically rejects a run that changed after open.
    let receipt = mutation(client.admit(Admit {
        task: Task::Prompt(text),
        seen: None,
        expected: Some(target.run),
        scripted: false,
        name: None,
    }))?;
    output::json(
        out,
        &json!({"version": 1, "type": "accepted", "receipt": receipt.prompt_receipt()?, "run": receipt.run, "queued": receipt.queued}),
    )
    .map_err(uncertain)?;
    Ok(0)
}

pub(super) fn cancel(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let target = Target::decode(invocation.get("target").expect("required by grammar"))?;
    let client = target.open(invocation)?;
    // A run already stopping had its cancellation requested; one that
    // ended is no longer the target.
    if mutation(client.stop(target.run))? == Stop::Ended {
        return Err(Error::new("RuntimeChanged"));
    }
    output::json(
        out,
        &json!({
            "version": 1, "type": "cancel", "run": target.run, "requested": true,
        }),
    )
    .map_err(uncertain)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            path: b"/sessions/non-utf8-\xff".into(),
            incarnation: "authority".into(),
            run: 7,
        }
    }
    #[test]
    fn targets_round_trip_unix_bytes_and_reject_invalid_or_unbounded_input() {
        let original = target();
        let decoded = Target::decode(&original.encode().unwrap()).unwrap();
        assert_eq!(decoded.path, original.path);
        assert_eq!(decoded.incarnation, original.incarnation);
        assert_eq!(decoded.run, 7);
        for token in [
            "".into(),
            "lh2.e30".into(),
            "lh1.Z".into(),
            "lh1.Zg==".into(),
            "a".repeat(TARGET_LIMIT + 1),
        ] {
            assert_eq!(Target::decode(&token).unwrap_err().name(), "InvalidTarget");
        }
        for bytes in [
            br#"{"path":[47],"incarnation":"a","run":1,"run":2,"seen":null}"#.as_slice(),
            br#"{"path":[47],"incarnation":"a","run":1,"seen":null,"extra":true}"#,
            br#"{"path":[47],"incarnation":"a","run":0,"seen":null}"#,
            br#"{"path":[47],"incarnation":"","run":1,"seen":null}"#,
            br#"{"path":[47,0],"incarnation":"a","run":1,"seen":null}"#,
            br#"{"path":[46],"incarnation":"a","run":1,"seen":null}"#,
            br#"{"path":[47,46,46],"incarnation":"a","run":1,"seen":null}"#,
        ] {
            assert_eq!(
                Target::decode(&format!("{PREFIX}{}", base64::encode(bytes)))
                    .unwrap_err()
                    .name(),
                "InvalidTarget"
            );
        }
        let mut longest = target();
        longest.path = [b"/".as_slice(), &[255; 4095]].concat();
        assert!(longest.encode().unwrap().len() <= TARGET_LIMIT);
        longest.path.push(255);
        assert_eq!(longest.encode().unwrap_err().name(), "InvalidTarget");
    }

    #[test]
    fn control_grammar_has_no_launch_edit_or_implicit_start_options() {
        let parse = |line: &str| {
            let args = line
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            super::super::parse(&args).map(|call| call.spec.0)
        };
        for line in [
            "status --session existing",
            "status --no-config --session existing",
            "cancel --no-config --target opaque",
            "status --config config.yaml --session ./existing",
            "send --target opaque --prompt hello",
            "send --config config.yaml --target opaque --prompt-file -",
            "cancel --target opaque",
        ] {
            assert!(parse(line).is_ok(), "{line}");
        }
        for line in [
            "status",
            "send --no-config --target opaque --prompt hello",
            "run --no-config --session new --prompt hello",
            "status --config config.yaml --no-config --session existing",
            "send --prompt hello",
            "send --target opaque",
            "cancel --session existing",
            "send --target opaque --session other --prompt hello",
            "send --target opaque --prompt hello --prompt-file -",
            "status --session existing --name renamed",
            "status --session existing --profile new",
            "send --target opaque --prompt hello --auto",
            "cancel --target opaque --model different",
            "status --session existing --json",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn only_uncertain_mutation_failures_add_retry_warning() {
        for name in ["RuntimeAmbiguous", "RuntimeProtocol", "RuntimeDisconnected"] {
            let error = mutation::<()>(Err(Error::new(name))).unwrap_err();
            assert_eq!(error.name(), name);
            assert!(
                error
                    .report(false)
                    .contains("Inspect the session before retrying")
            );
        }
        for name in ["RuntimeChanged", "RuntimeIncarnation", "QueueFull"] {
            assert!(
                mutation::<()>(Err(Error::new(name)))
                    .unwrap_err()
                    .facts()
                    .is_empty()
            );
        }
    }
}
