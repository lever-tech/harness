//! The `notify` of a file: which needs ring, when, and through what.
use lh_config::tree::{At, Tree, scalar};
use lh_core::error::Result;
use lh_front::notify::{How, Need, Notify, Report, Sessions, When};

const WHEN: &[(When, &str)] = &[(When::Away, "away"), (When::Always, "always")];
const SESSIONS: &[(Sessions, &str)] = &[(Sessions::All, "all"), (Sessions::Shown, "shown")];
const HOW: &[(How, &str)] = &[(How::Desktop, "desktop"), (How::Bell, "bell")];
const REPORT: &[(Report, &str)] = &[(Report::Status, "status"), (Report::Resume, "resume")];

/// How the client notifies: `true` and `false` ring for every need or for
/// none, and a field a record leaves out keeps its default.
pub(crate) fn notify(tree: &Tree) -> Result<Notify> {
    read(tree).map_err(|error| error.field("notify"))
}

fn read(tree: &Tree) -> Result<Notify> {
    let Some(found) = tree.find("notify")? else {
        return Ok(Notify::default());
    };
    let at = tree.input(found.at)?;

    match scalar(at.node) {
        Some("true") => return Ok(Notify::default()),
        Some("false") => return Ok(Notify::silent()),
        Some(_) => return Err(tree.fail(at, "InvalidConfig", "`notify` is a boolean or a record")),
        None => {}
    }

    let mut notify = Notify::default();

    for (key, value) in tree.members(at)? {
        match scalar(key) {
            Some("on") => notify.on = words(tree, value, Need::ALL)?,
            Some("when") => notify.when = word(tree, value, WHEN)?,
            Some("sessions") => notify.sessions = word(tree, value, SESSIONS)?,
            Some("how") => notify.how = words(tree, value, HOW)?,
            Some("report") => notify.report = words(tree, value, REPORT)?,
            Some("command") => {
                notify.command = tree
                    .items(value)?
                    .into_iter()
                    .map(|at| tree.typed::<String>(tree.input(at)?))
                    .collect::<Result<_>>()?;
            }
            _ => {
                let reason = "a field of `notify` is on, when, sessions, how, command or report";

                return Err(tree.fail(value, "InvalidConfig", reason));
            }
        }
    }

    Ok(notify)
}

fn word<T: Copy>(tree: &Tree, at: At<'_>, names: &[(T, &str)]) -> Result<T> {
    let at = tree.input(at)?;
    let said = scalar(at.node);

    names
        .iter()
        .find(|(_, name)| Some(*name) == said)
        .map(|(value, _)| *value)
        .ok_or_else(|| {
            let names: Vec<_> = names.iter().map(|(_, name)| *name).collect();
            let reason = format!("expected one of {}", names.join(", "));

            tree.fail(at, "InvalidConfig", &reason)
        })
}

fn words<T: Copy>(tree: &Tree, at: At<'_>, names: &[(T, &str)]) -> Result<Vec<T>> {
    tree.items(at)?
        .into_iter()
        .map(|at| word(tree, at, names))
        .collect()
}
