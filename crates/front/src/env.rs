//! What a host tells a view about itself before it folds anything: the
//! session's portable facts and the window's budget. A browser sets a small
//! one; a terminal keeps the native default.
use crate::state::WINDOW_BYTES;
use lh_core::meta::Meta;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The facts a view is made with. `window` is how many bytes of transcript
/// the view keeps before its oldest rows leave.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Env {
    pub meta: Meta,
    pub settings: UiSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<usize>,
}
impl Env {
    /// The bytes this view's window keeps.
    pub fn budget(&self) -> usize {
        match self.window {
            Some(bytes) => bytes.max(1024),
            None => WINDOW_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_sets_its_own_window_and_a_terminal_the_native_one() {
        assert_eq!(Env::default().budget(), WINDOW_BYTES);
        let small = Env {
            window: Some(1024 * 1024),
            ..Env::default()
        };
        assert_eq!(small.budget(), 1024 * 1024);
        let tiny = Env {
            window: Some(1),
            ..Env::default()
        };
        assert_eq!(tiny.budget(), 1024, "a window holds at least a row");
    }
}

/// Only public UI choices cross to a page. Never serialize the host configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct UiSettings {
    pub keys: Option<BTreeMap<String, Vec<String>>>,
    pub commands: BTreeMap<String, String>,
}
impl UiSettings {
    pub fn install(&self, core: &mut crate::state::Core) -> lh_core::error::Result<()> {
        let keys = self
            .keys
            .as_ref()
            .map(lh_core::keys::Bindings::parse)
            .transpose()?
            .unwrap_or_default();
        let aliases = lh_core::command::Aliases::new(&self.commands)?;
        core.keys = keys;
        core.aliases = aliases;
        Ok(())
    }
}
