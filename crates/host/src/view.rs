//! Native view preparation over the resident owner's bounded projections.
//! Views never own a History or acquire a journal to preview/apply settings.
use crate::{clock::Clock, config::Config, error::PathLabel};
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    projection::Answer,
    record::Settings,
    wire::Effort,
};
use std::path::Path;

/// Writes the settings and frame `cfg` makes to the session at `path`,
/// where they differ from the newest: what `--profile` does to a session
/// that exists. What it changes, in words, or `None`.
pub fn apply(cfg: &Config, client: &crate::client::Client) -> Result<Option<String>> {
    // Validate BEFORE writing settings or a frame, on that same owner fold.
    let facts = client.facts().settled()?;
    let frame = lh_config::settings::frame_with_tools(cfg, facts.used_mcp, facts.used_agent);
    let cost = cfg.profile.rates(&frame.model);
    let preview = client.preview(frame, cost, &cfg.profile.media).settled()?;
    let logged = facts.settings.as_ref();
    let settings = Settings {
        name: logged.and_then(|s| s.name.clone()),
        profile: cfg.name.clone(),
        effort: cfg.effort,
        shell: logged.and_then(|s| s.shell.clone()),
    };
    client.apply_configuration(
        &facts,
        logged,
        &settings,
        cfg,
        crate::client::FrameDraft {
            whole: true,
            ..Default::default()
        },
    )?;
    Ok(preview.note())
}
/// The configuration that continues the session at `session`, or `None` when
/// there is none yet. It takes `profile`, else the profile the session used
/// last, and the effort used last when that profile offers it. When the file
/// no longer has the last profile, `strict` fails (`UnknownProfile`), as a
/// script needs; else the file picks one.
pub fn resume(
    config: &Path,
    session: &Path,
    sessions: &Path,
    profile: Option<&str>,
    strict: bool,
    clock: Clock,
    start: crate::client::Start,
) -> Result<Option<(Config, crate::client::Inspection)>> {
    match std::fs::metadata(session.join(crate::session::LOG)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        read => {
            read?;
        }
    }
    let inspection = crate::client::inspect(session, sessions, clock, start)?;
    let facts = &inspection.facts;
    if facts.header.is_none() {
        return Err(Error::new("InvalidSession"));
    }
    let settings = facts.settings.as_ref();
    let last = settings.as_ref().map(|settings| settings.profile.as_str());
    let cfg = match strict {
        true => Config::load(config, profile.or(last))?,
        false => Config::load_last(config, profile, last)?,
    };
    let effort = settings.and_then(|settings| settings.effort);
    continued(cfg, effort).map(|cfg| Some((cfg, inspection)))
}
/// `cfg` continuing a session at `effort`, when its profile offers it. The
/// profile cannot change where the session's work happens: an existing turn
/// takes its shell from the loaded header, or the one `/shell` recorded
/// after it.
pub fn continued(mut cfg: Config, effort: Option<Effort>) -> Result<Config> {
    if let Some(effort) = effort
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}

/// Session settings as displayed by a native view, not a write decision.
pub fn settings(cfg: &Config, name: Option<String>, shell: Option<Argv>) -> Settings {
    Settings {
        name,
        profile: cfg.name.clone(),
        effort: cfg.effort,
        shell,
    }
}
/// Follow recorded changes without adopting a profile's shell or writing
/// back a setting that the user did not change. No reload on an unchanged value.
pub fn follow(
    cfg: &mut Config,
    config: &Path,
    name: &mut Option<String>,
    launcher: &mut Option<Argv>,
    settled: &mut Option<Settings>,
    recorded: Settings,
) -> Vec<String> {
    if !recorded.differs(settled.as_ref()) {
        return Vec::new();
    }
    let mut notes = Vec::new();
    launcher.clone_from(&recorded.shell);
    if *name != recorded.name {
        name.clone_from(&recorded.name);
        notes.push(
            name.as_ref()
                .map_or_else(|| "name cleared".into(), |name| format!("name {name}")),
        );
    }
    if recorded.profile != cfg.name || recorded.effort != cfg.effort {
        match Config::load(config, Some(&recorded.profile))
            .and_then(|next| continued(next, recorded.effort))
        {
            Ok(mut next) => {
                next.auto = cfg.auto;
                next.shell = cfg.shell.take();
                if next.name != cfg.name {
                    notes.push(format!("profile {}", next.name));
                }
                if next.effort != cfg.effort {
                    notes.push(format!(
                        "effort {}",
                        next.effort.unwrap_or(Effort::Default).label()
                    ));
                }
                *cfg = next;
            }
            Err(error) => notes.push(format!(
                "profile {} not followed: {}",
                recorded.profile,
                error.name()
            )),
        }
    }
    *settled = Some(settings(cfg, name.clone(), launcher.clone()));
    notes
}
/// The shell in effect: the one recorded after the header, else the
/// header's, else the one a new session starts with.
pub fn launcher<'a>(
    cfg: &'a Config,
    override_: Option<&'a Argv>,
    header: Option<&'a Argv>,
) -> Option<&'a Argv> {
    override_.or(header).or(cfg.shell.as_ref())
}
/// The shell a new session starts with: what the profile's `shell` command
/// prints, one word per line, run here, in this process's directory with its
/// variables. A failure, or words a session cannot keep, names the field.
pub fn shell(cfg: &Config, clock: &Clock) -> Result<Argv> {
    let located = |error: Error| {
        (error.with(lh_core::error::Fact::Detail("profile", cfg.name.clone())))
            .field("shell")
            .path(&cfg.path)
    };
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    let flag = crate::cancel::Flag::new(false);
    let bytes = crate::auth::printed(
        &cfg.profile.shell,
        &std::env::current_dir()?,
        &cfg.variables,
        (2 * lh_core::argv::LAUNCHER_LIMIT, timeout),
        "ShellFailed",
        (&flag, clock),
    )
    .map_err(located)?;
    let text = String::from_utf8(bytes).map_err(|_| located(Error::new("ShellFailed")))?;
    Argv::read(&text).map_err(located)
}
/// Choose the shell the session at `path` starts with, while it has no log
/// and none is chosen: what the profile's command prints. A session with a
/// log keeps its own.
pub fn start(cfg: &mut Config, path: &Path, clock: &Clock) -> Result<()> {
    if cfg.shell.is_none() && !path.join(crate::session::LOG).exists() {
        cfg.shell = Some(shell(cfg, clock)?);
    }
    Ok(())
}
/// Shared banner facts; renderers decide only how to paint them.
pub fn banner(
    cfg: &Config,
    name: Option<String>,
    id: String,
    shell: Option<&Argv>,
    colors: Option<lh_core::color::Colors>,
) -> lh_core::meta::Meta {
    let mut head = cfg.name.clone();
    if let Some(effort) = cfg
        .reasoning_effort()
        .filter(|effort| *effort != Effort::Default)
    {
        head.push(' ');
        head.push_str(effort.label());
    }
    lh_core::meta::Meta {
        name,
        head,
        compact_at: cfg.profile.compact_threshold.map(|n| n.0.into()),
        http: cfg.file.allow_http,
        cost: cfg.profile.cost.is_some(),
        notify: cfg.ui.notify,
        id,
        shell: shell.map(Argv::line).unwrap_or_default(),
        auto: cfg.auto,
        colors,
    }
}
/// Native page colour policy, independent of a terminal module.
pub fn page_colors(cfg: &Config) -> Option<lh_core::color::Colors> {
    std::env::var_os("NO_COLOR")
        .is_none_or(|value| value.is_empty())
        .then(|| cfg.ui.colors.clone())
}
/// An atomic owner seed and the connection keeping its fold resident.
pub struct Prepared {
    pub client: crate::client::Client,
    pub head: lh_core::event::Head,
    pub facts: lh_core::projection::Facts,
    pub existing: bool,
}
pub fn open(
    cfg: &Config,
    path: &Path,
    sessions: &Path,
    name: Option<&str>,
    clock: Clock,
    start: crate::client::Start,
) -> Result<Prepared> {
    let existing = match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let client = crate::client::Client::open(cfg, path, sessions, name, clock, start)?;
    let lh_core::projection::Start { head, facts } = client.seed().settled()?;
    if existing {
        facts.header.as_ref().ok_or(Error::new("InvalidSession"))?;
    }
    Ok(Prepared {
        client,
        head,
        facts,
        existing,
    })
}
/// Apply a view's settings intent through the resident owner. Cheap field patches
/// merge there; whole-frame intent is fenced against the boundary actually shown.
/// No native adapter writes or reloads a journal. Answers the log range
/// written now; busy, the owner applies the change after accepted work.
pub fn synchronize(
    client: &crate::client::Client,
    cfg: &Config,
    base: Option<&Settings>,
    now: &Settings,
    seen: Option<u64>,
    busy: bool,
    draft: crate::client::FrameDraft,
) -> Result<Option<std::ops::Range<u64>>> {
    if busy && (draft.whole || draft.instructions.is_some()) {
        return Err(Error::new("SessionBusy"));
    }
    if !draft.pending() || busy {
        if !now.differs(base) && !draft.pending() {
            return Ok(None);
        }
        return client.settle(base, now, draft.effort);
    }
    let facts = client.facts().settled()?;
    if seen != Some(facts.end) {
        return Err(Error::new("SessionChanged"));
    }
    client.apply_configuration(&facts, base, now, cfg, draft)
}
/// A proposed effort change is fenced at its preview and applied by the owner.
/// Busy edits remain bounded field-wise patches; they never replace a frame.
pub struct Applied {
    pub written: Option<std::ops::Range<u64>>,
    pub change: Option<String>,
    pub deferred: bool,
}
pub fn effort(
    client: &crate::client::Client,
    cfg: &Config,
    base: Option<&Settings>,
    now: &Settings,
    seen: Option<u64>,
    busy: bool,
) -> Result<Applied> {
    if busy {
        return Ok(Applied {
            written: client.settle(base, now, cfg.effort)?,
            change: None,
            deferred: true,
        });
    }
    let probe = client.facts().settled()?;
    if seen != Some(probe.end) {
        return Err(Error::new("SessionChanged"));
    }
    let draft = crate::client::FrameDraft {
        effort: cfg.effort,
        ..Default::default()
    };
    let (facts, preview) = client.retry(|facts| {
        client.frame(facts.revision).then(|prior| {
            let frame = draft.frame(cfg, facts.used_mcp, facts.used_agent, prior);
            let cost = cfg.profile.rates(&frame.model);
            client.preview(frame, cost, &cfg.profile.media)
        })
    })?;
    let change = match preview {
        Answer::Done(preview) => preview.change,
        Answer::Stale(_) => return Err(Error::new("SessionChanged")),
        Answer::Fatal(error) => Some(format!("cannot send: {}", error.name())),
    };
    let written = client.apply_configuration(&facts, base, now, cfg, draft)?;
    Ok(Applied {
        written,
        change,
        deferred: false,
    })
}
/// A profile switch keeps the session's shell: only `/shell` changes it.
pub fn profile(cfg: &Config, config: &Path, name: &str) -> Result<(Config, Option<Effort>)> {
    let mut next = Config::load(config, Some(name))?;
    let dropped = cfg.effort.filter(|effort| !next.efforts().contains(effort));
    if let (Some(effort), None) = (cfg.effort, dropped) {
        next.set_effort(effort)?;
    }
    next.auto = cfg.auto;
    next.shell.clone_from(&cfg.shell);
    Ok((next, dropped))
}

/// An explicitly selected local snippet, never an inference/tool execution.
/// Reuse the host's bounded capture and environment without granting
/// terminal adapters the model executor, HTTP, MCP or credential capabilities.
pub fn snippet(
    cfg: &Config,
    path: &Path,
    limit: usize,
    flag: &crate::cancel::Flag,
    clock: &Clock,
) -> Result<Vec<u8>> {
    let mut command = std::process::Command::new(path);
    command.env_clear();
    command.envs(cfg.variables.iter().cloned());

    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    crate::executor::output(command, (limit, timeout), "SnippetFailed", flag, clock)
}

/// Failure from an editor/pager the user explicitly lent the terminal to.
pub fn program_error(failed: &'static str, status: std::process::ExitStatus) -> Error {
    crate::executor::exit_error(failed, Some(status))
}

/// Shared argument choices from bounded native facts. Renderers only filter
/// and paint these rows; no host duplicates a session fold or choice schema.
pub fn choices(
    cfg: &mut Config,
    config: &Path,
    sessions_path: &Path,
    path: &Path,
    client: Option<&crate::client::Client>,
    name: &str,
) -> Result<Vec<lh_core::command::Choice>> {
    match name {
        "profile" => Ok(profiles(cfg, config, client)),
        "effort" => Ok(efforts(cfg)),
        "session" => sessions(sessions_path, path),
        "rewind" => prompts(client),
        _ => Err(Error::new("UnknownCommand")),
    }
}
fn profiles(
    cfg: &mut Config,
    config: &Path,
    client: Option<&crate::client::Client>,
) -> Vec<lh_core::command::Choice> {
    // Hand-added profiles appear without a restart.
    if let Ok(names) = Config::shown(config, &cfg.name) {
        cfg.profiles = names;
    }
    let facts = client
        .as_ref()
        .map(|client| client.facts().settled())
        .transpose();
    let profiles = cfg.profiles.clone();
    (profiles.into_iter())
        .map(|name| {
            let detail = match (profile(cfg, config, &name), &facts) {
                (Err(error), _) => error.name().to_owned(),
                (Ok((next, _)), Err(error)) => {
                    format!("{} · {}", next.profile.model, error.name())
                }
                (Ok((next, _)), Ok(Some(facts))) if facts.turns > 0 => {
                    let note = client
                        .as_ref()
                        .ok_or(Error::new("RuntimeUnavailable"))
                        .and_then(|client| {
                            let frame = lh_config::settings::frame_with_tools(
                                &next,
                                facts.used_mcp,
                                facts.used_agent,
                            );
                            let cost = next.profile.rates(&frame.model);
                            client.preview(frame, cost, &next.profile.media).settled()
                        })
                        .map(|preview| preview.note().unwrap_or_else(|| "keeps cache".into()))
                        .unwrap_or_else(|error| format!("cannot send: {}", error.name()));
                    format!("{} · {note}", next.profile.model)
                }
                (Ok((next, _)), Ok(_)) => next.profile.model.clone(),
            };
            lh_core::command::Choice {
                current: name == cfg.name,
                label: name.clone(),
                value: name,
                detail,
                ..lh_core::command::Choice::default()
            }
        })
        .collect()
}
fn efforts(cfg: &Config) -> Vec<lh_core::command::Choice> {
    let current = cfg.reasoning_effort().unwrap_or(Effort::Default);
    (cfg.efforts().iter())
        .map(|effort| lh_core::command::Choice {
            value: effort.label().into(),
            label: effort.label().into(),
            detail: String::new(),
            current: *effort == current,
            ..lh_core::command::Choice::default()
        })
        .collect()
}

fn prompts(client: Option<&crate::client::Client>) -> Result<Vec<lh_core::command::Choice>> {
    let client = client.ok_or(Error::new("RuntimeUnavailable"))?;
    let (_, labels) = client.retry(|facts| client.prompts(facts))?;
    let mut items: Vec<lh_core::command::Choice> = labels
        .closed("SessionChanged")?
        .into_iter()
        .map(|label| lh_core::command::Choice {
            label,
            ..lh_core::command::Choice::default()
        })
        .collect();
    for (index, item) in items.iter_mut().enumerate() {
        item.value = (index + 1).to_string();
        item.detail = format!(
            "drops {} prompt{}",
            index + 1,
            if index == 0 { "" } else { "s" }
        );
    }
    if items.is_empty() {
        return Err(Error::new("NothingToRewind"));
    }
    Ok(items)
}

fn sessions(sessions: &Path, path: &Path) -> Result<Vec<lh_core::command::Choice>> {
    let inventory = crate::file::missing(crate::session::list::inventory(sessions, 64))?
        .ok_or(Error::new("NoSessions"))?;
    if inventory.entries.is_empty() {
        return Err(Error::new("NoSessions").with(lh_core::Fact::Detail(
            "incompatible",
            inventory.incompatible.to_string(),
        )));
    }
    let items: Vec<lh_core::command::Choice> = (inventory.entries.iter())
        .map(|entry| {
            let settings = entry.settings.as_ref();
            let name = settings.and_then(|s| s.name.clone());
            let profile = settings.map_or("-", |s| s.profile.as_str());
            let date = date(entry.modified_ms);
            let mut detail = vec![date, profile.to_owned(), format!("{} bytes", entry.bytes)];
            if !entry.complete {
                detail.push("facts incomplete".into());
            }
            if name.is_some() {
                detail.insert(0, entry.id.clone());
            }
            // A session another view runs says so first, before its id,
            // and one that finished unseen says it ended.
            if entry.busy {
                detail.insert(0, "running".into());
            } else if entry.done {
                detail.insert(0, "done".into());
            }
            lh_core::command::Choice {
                value: entry.id.clone(),
                label: name
                    .or_else(|| entry.label.clone())
                    .unwrap_or_else(|| entry.id.clone()),
                detail: detail.join(" · "),
                current: entry.path == path,
                running: entry.busy,
                done: entry.done,
                depth: entry.id.matches('/').count(),
            }
        })
        .collect();
    Ok(ranked(items))
}

/// Each session leads its children, as the inventory lists them. The
/// sessions that want a reader come first: the ones that run, or whose
/// children do, then the ones that finished unseen; the rest keep the newest
/// first.
fn ranked(items: Vec<lh_core::command::Choice>) -> Vec<lh_core::command::Choice> {
    let mut trees: Vec<Vec<lh_core::command::Choice>> = Vec::new();
    for item in items {
        match trees.last_mut() {
            Some(tree) if item.depth > 0 => tree.push(item),
            _ => trees.push(vec![item]),
        }
    }
    trees.sort_by_key(|tree| (!tree.iter().any(|item| item.running), !tree[0].done));
    trees.concat()
}

/// The day a session began, `2026-10-04`, in the local time zone, the one
/// the user reads dates in; `?` for a session from before its record existed,
/// or a time too far out to hold a date.
pub fn date(ms: u64) -> String {
    let zero = || "?".into();
    let Some(seconds) = i64::try_from(ms / 1000).ok().filter(|s| *s >= 0) else {
        return zero();
    };
    // SAFETY: `localtime_r` writes only the `tm` it is given; it reads the
    // process's time zone, which lh never changes; the value is copied out.
    let local = unsafe {
        let time = libc::time_t::from(seconds);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&raw const time, &mut tm).is_null() {
            return zero();
        }
        (tm.tm_year, tm.tm_mon, tm.tm_mday)
    };
    let (year, month, day) = (i64::from(local.0) + 1900, local.1 + 1, local.2);
    match year {
        -9999..=9999 => format!("{year:04}-{month:02}-{day:02}"),
        _ => zero(),
    }
}

#[cfg(test)]
mod choice_tests {
    use super::*;

    #[test]
    fn sessions_rank_as_trees_and_children_stay_under_their_parent() {
        let item = |value: &str, running, done| lh_core::command::Choice {
            value: value.into(),
            running,
            done,
            depth: value.matches('/').count(),
            ..Default::default()
        };
        let items = vec![
            item("a", false, false),
            item("b", false, true),
            item("c", false, false),
            item("c/y", true, false),
            item("c/y/z", false, false),
        ];
        let values: Vec<_> = ranked(items).into_iter().map(|item| item.value).collect();
        assert_eq!(
            values,
            ["c", "c/y", "c/y/z", "b", "a"],
            "a running child lifts its tree, and its children stay under it"
        );
    }

    #[test]
    fn public_choices_refresh_profiles_and_refuse_missing_authority() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.json");
        let document = |names: &[&str]| {
            serde_json::json!({
                "default": "one", "allow_http": true,
                "profiles": names.iter().map(|name| ((*name).to_owned(), serde_json::json!({
                    "endpoint": "http://127.0.0.1:1/model", "model": name,
                    "reasoning_efforts": ["default", "low", "high"]
                }))).collect::<serde_json::Map<_, _>>()
            })
        };
        lh_testkit::write(&path, document(&["one"]));
        let mut cfg = Config::load(&path, None).unwrap();
        lh_testkit::write(&path, document(&["one", "two"]));
        let sessions = tmp.path().join("sessions");
        let session = sessions.join("draft");
        let profiles = choices(&mut cfg, &path, &sessions, &session, None, "profile").unwrap();
        assert_eq!(
            profiles
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert!(profiles[0].current && !profiles[1].current);
        assert_eq!(profiles[1].detail, "two");
        let efforts = choices(&mut cfg, &path, &sessions, &session, None, "effort").unwrap();
        assert_eq!(efforts.iter().filter(|item| item.current).count(), 1);
        for (name, error) in [
            ("rewind", "RuntimeUnavailable"),
            ("session", "NoSessions"),
            ("bogus", "UnknownCommand"),
        ] {
            assert_eq!(
                choices(&mut cfg, &path, &sessions, &session, None, name)
                    .unwrap_err()
                    .name(),
                error
            );
        }
    }

    #[test]
    fn a_new_session_takes_the_shell_its_command_prints_once_or_the_one_it_comes_from() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.json");
        let write = |shell: &str| {
            lh_testkit::write(
                &path,
                serde_json::json!({"profiles": {"a": {
                    "endpoint": "http://127.0.0.1:1/model", "model": "m", "shell": shell,
                    "command_timeout_s": 5}}}),
            )
        };
        let clock = Clock::test(None);
        let session = tmp.path().join("new");
        let runs = tmp.path().join("runs");
        // It runs once, here, and its lines are the words; a later start
        // keeps the chosen shell.
        write(&format!(
            "echo >> {}; printf '%s\\n' env -C \"$PWD\" 'a b'",
            runs.display()
        ));
        let mut cfg = Config::load(&path, None).unwrap();
        start(&mut cfg, &session, &clock).unwrap();
        let here = std::env::current_dir().unwrap();
        let words = cfg.shell.as_ref().unwrap().words();
        assert_eq!(words, ["env", "-C", here.to_str().unwrap(), "a b"]);
        start(&mut cfg, &session, &clock).unwrap();
        assert_eq!(
            std::fs::read(&runs).unwrap().len(),
            1,
            "the command ran once"
        );
        // A session with a log keeps its own: nothing runs.
        std::fs::create_dir(&session).unwrap();
        std::fs::write(session.join(crate::session::LOG), "").unwrap();
        let mut existing = Config::load(&path, None).unwrap();
        start(&mut existing, &session, &clock).unwrap();
        assert_eq!(
            (existing.shell, std::fs::read(&runs).unwrap().len()),
            (None, 1)
        );
        // A failure, no words, or a program a session cannot keep names the
        // field and starts nothing.
        for bad in ["exit 3", "true", "printf '%s\\n' ./relative -c"] {
            write(bad);
            let mut cfg = Config::load(&path, None).unwrap();
            let error = start(&mut cfg, &tmp.path().join("other"), &clock).unwrap_err();
            assert!(
                error
                    .facts()
                    .contains(&lh_core::error::Fact::Field("shell")),
                "{bad}: {error}"
            );
            assert_eq!(cfg.shell, None);
        }
    }
}
