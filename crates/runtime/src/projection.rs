//! Owner-side frame validation against the engine's one resident fold.
use lh_config::settings::frame;
use lh_core::{error::Result, history::History, record::Frame, usage::Cost};
use lh_engine::frame::{change, changed};
use lh_host::config::Config;
use std::path::Path;

/// What applying `cfg` to the session `history` holds changes, in words,
/// such as "changes model, tools; re-reads ~N tokens, $X": the frame's
/// fields, then what `change` says, or why it cannot send. The new frame is
/// built once (TRN13).
pub(crate) fn note(cfg: &Config, history: &History, session: &Path) -> Option<String> {
    let old = history.frame.as_ref()?;
    let new = frame(cfg, &history.messages);
    let cost = cfg.profile.rates(&new.model);
    let changed = changed(old, &new).join(", ");
    match project_frame(history, &new, cost, session, &cfg.profile.media) {
        Ok(preview) => (preview.change).map(|cache| format!("changes {changed}; {cache}")),
        Err(error) => {
            let prefix = match changed.is_empty() {
                true => String::new(),
                false => format!("changes {changed}; "),
            };
            Some(format!("{prefix}cannot send: {}", error.name()))
        }
    }
}
/// The sole owner's preview: validate the target once and retain only counts.
pub(crate) fn project_frame(
    history: &History,
    new: &Frame,
    cost: Option<Cost>,
    session: &Path,
    taken: &[lh_core::media::Kind],
) -> Result<lh_core::projection::Preview> {
    // Requests carry the shell tool naming the session's shell.
    let placed = Frame {
        tools: (history.shell()).map_or_else(
            || new.tools.clone(),
            |shell| lh_core::conversation::placed(&new.tools, shell),
        ),
        ..new.clone()
    };
    let unsent = crate::execution::model::dropped(&placed, &history.messages, session, taken)?;
    let mut result = lh_core::projection::Preview {
        fields: Vec::new(),
        change: None,
        unsent,
    };
    let Some(old) = history.frame.as_ref() else {
        return Ok(result);
    };
    result.fields = changed(old, new).into_iter().map(str::to_owned).collect();
    result.change = change(
        old,
        new,
        history.usage.last.map(|usage| usage.prompt_tokens),
        cost,
        unsent,
    );
    Ok(result)
}
