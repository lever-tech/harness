//! Actual name resolutions, and shallow unused-entry candidates.
use super::*;

impl Tree {
    pub(crate) fn remember<'a>(&self, found: Found<'a>) -> Found<'a> {
        self.used.borrow_mut().insert(found.id.clone());
        found
    }

    /// Begin a fresh reading for diagnostics, independent of earlier queries.
    pub fn reset_usage(&self) {
        self.used.borrow_mut().clear();
    }

    /// Root entries are candidates, or their direct members when the root is
    /// used only as a namespace. Never descend into a resolved record.
    pub fn unused(&self) -> Result<Vec<(String, At<'_>)>> {
        let used = self.used.borrow().clone();
        let below = |id: &str| {
            let prefix = format!("{id}/");
            used.range(prefix.clone()..)
                .next()
                .is_some_and(|id| id.starts_with(&prefix))
        };
        let mut unused = Vec::new();
        for (scope, instance) in self.instances.iter().enumerate() {
            for (key, _, slot) in &instance.slots {
                if matches!(key.as_str(), "default" | "profiles" | "inputs") {
                    continue;
                }
                let Slot::Value(node) = slot else {
                    continue;
                };
                let id = join(&instance.prefix, key);
                if used.contains(&id) {
                    continue;
                }
                let at = At { node, scope };
                if below(&id) {
                    for (key, value) in self.members(at)? {
                        let member = join(&id, scalar(key).unwrap_or_default());
                        if !used.contains(&member) && !below(&member) {
                            unused.push((member, value));
                        }
                    }
                } else {
                    unused.push((id, at));
                }
            }
        }
        Ok(unused)
    }
}
