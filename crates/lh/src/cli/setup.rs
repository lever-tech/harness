//! Shared configuration, session preparation and error presentation.
use super::*;

/// One preparation path for scripts, the terminal and browser entry. The
/// inspection retains its owner lease through explicit frame edits and handoff.
pub(super) fn prepare(
    path: &Path,
    session: Option<&Path>,
    paths: &Paths,
    invocation: &Invocation<'_>,
    strict: bool,
) -> Result<(Config, Option<lh_host::client::Inspection>)> {
    let resumed = match session {
        Some(session) => missing(
            view::resume(
                path,
                session,
                &paths.sessions,
                invocation.get("profile"),
                strict,
                Clock::from_env(),
                START,
            ),
            path,
            invocation,
        )?,
        None => None,
    };
    if let Some((cfg, inspection)) = resumed {
        let cfg = apply(cfg, invocation)?;
        if ["profile", "model", "effort"]
            .iter()
            .any(|option| invocation.has(option))
            && let Some(note) = view::apply(&cfg, inspection.client())?
        {
            writeln!(std::io::stderr(), "lh: profile {}: {note}", cfg.name)?;
        }
        return Ok((cfg, Some(inspection)));
    }
    let cfg = match strict {
        true => apply(
            missing(
                Config::load(path, invocation.get("profile")),
                path,
                invocation,
            )?,
            invocation,
        )?,
        false => start(path, paths, invocation)?,
    };
    Ok((cfg, None))
}
pub(super) fn config_path(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("config") {
        Some(path) => file::absolute(Path::new(path)),
        None => Ok(Paths::discover()?.config),
    }
}
/// A missing default config is a setup step, not a typo: say how to make one.
/// Another file that is missing keeps its own error.
pub(super) fn missing<T>(loaded: Result<T>, path: &Path, invocation: &Invocation<'_>) -> Result<T> {
    match loaded {
        Err(error)
            if error.name() == Error::FILE_NOT_FOUND
                && !invocation.has("config")
                && !path.exists() =>
        {
            let hint = format!(
                "lh: no config at {}; create one with: lh init\n",
                path.display()
            );
            output::text(&mut std::io::stderr(), &hint)?;
            Err(Error::new("MissingConfiguration"))
        }
        result => result,
    }
}
/// The UI's configuration for a new session. The newest readable session's
/// effort fills in when none is given and the profile offers it.
pub(super) fn start(path: &Path, paths: &Paths, invocation: &Invocation<'_>) -> Result<Config> {
    let newest = session::list::inventory(&paths.sessions, 16).ok();
    let last = newest.and_then(|list| list.entries.into_iter().find_map(|e| e.settings));
    let cfg = Config::load(path, invocation.get("profile"));
    let mut cfg = apply(missing(cfg, path, invocation)?, invocation)?;
    if let Some(effort) = last.and_then(|settings| settings.effort)
        && invocation.get("effort").is_none()
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}
/// The invocation's `--model` and `--effort` over the loaded profile, and
/// its `--auto`, which no profile or config edit can turn on.
pub(super) fn apply(mut cfg: Config, invocation: &Invocation<'_>) -> Result<Config> {
    cfg.auto = invocation.has("auto");
    if let Some(model) = invocation.get("model") {
        cfg.profile.model = model.into();
    }
    if let Some(effort) = invocation.get("effort").and_then(Effort::parse) {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}
/// The error's name and the facts that locate it; with `LH_DEBUG` set, also
/// where in lh it was made.
pub(super) fn failure(error: Error, config: Option<&str>) -> u8 {
    let debug = std::env::var_os("LH_DEBUG").is_some();
    let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug));
    for fact in error.facts() {
        if let Fact::Files(dir) = fact {
            let _ = files_hint(dir, config);
        }
    }
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    exit_code(error.name())
}
pub(super) fn exit_code(name: &str) -> u8 {
    match name {
        "RuntimeChanged" | "RuntimeIncarnation" => 6,
        _ => Class::of(name).exit_code(),
    }
}
pub(super) fn files_hint(dir: &Path, config: Option<&str>) -> Result<()> {
    let quote = text::shell_word;
    let config = config
        .map(|path| format!("--config {} ", quote(path)))
        .unwrap_or_default();
    let dir = quote(&dir.to_string_lossy());
    output::text(
        &mut std::io::stderr(),
        &format!(
            "lh: the conversation holds files: open it with `lh {config}--session {dir}` and remove them with Esc\n"
        ),
    )
}
pub(super) fn remote_failure(
    record: &Record,
    diagnostic: Option<&lh_runtime::Diagnostic>,
    config: Option<&str>,
) -> Result<()> {
    let Record::Done {
        error: Some(error),
        detail,
        at,
        ..
    } = record
    else {
        return Ok(());
    };
    let report = diagnostic
        .map(|value| value.report.as_str())
        .or(detail.as_deref())
        .unwrap_or(error);
    let mut report = format!("lh: {report}");
    if std::env::var_os("LH_DEBUG").is_some()
        && let Some(at) = at
    {
        report.push_str(&format!("\n  at: {at}"));
    }
    output::text(&mut std::io::stderr(), &(report + "\n"))?;
    if let Some(files) = diagnostic.and_then(|value| value.files.as_ref()) {
        use std::os::unix::ffi::OsStringExt;
        files_hint(
            &PathBuf::from(std::ffi::OsString::from_vec(files.clone())),
            config,
        )?;
    }
    Ok(())
}
