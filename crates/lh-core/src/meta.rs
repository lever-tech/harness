//! The session's portable facts: what a banner, a status line, or a page says
//! about it. Where its commands run, what `$name` completes to, and how a
//! notification goes out are the host's, and sit beside these.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Meta {
    /// The session's own name, shown first in the status line.
    pub name: Option<String>,
    /// Profile, model, and effort.
    pub head: String,
    /// The tokens that trigger compaction: the last response's tokens
    /// are shown against this, not against the model's window.
    pub compact_at: Option<u64>,
    pub http: bool,
    /// Whether each call's line shows the model's description instead of
    /// the command.
    pub described: bool,
    /// The profile gives rates, so a price is shown: the status line and a
    /// turn's end carry no cost when it gives none.
    pub cost: bool,
    /// An approval rings the bell and posts a notification.
    pub notify: bool,
    /// The session's id as the startup line shows it, for a notification
    /// when it has no name.
    pub id: String,
    /// The launcher the session's commands run through, as its banner
    /// shows it: the program and its arguments, shell-quoted.
    pub environment: String,
    /// The session runs with `--auto`, so every call is allowed.
    pub auto: bool,
    /// The colours the config gives, when it gives any. A page reads them as
    /// the tokens it starts from; a terminal keeps its own.
    pub colors: Option<Colors>,
}

/// The session's own colours, as the config spells them. A terminal keeps what
/// its palette makes of the names; a page needs values, so only RGB crosses.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Colors {
    /// The session's accent, as `#rrggbb`.
    pub accent: Option<String>,
    pub foreground: Option<String>,
    pub secondary: Option<String>,
    pub background: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_portable_facts_default_to_an_unnamed_local_session() {
        let meta = Meta::default();
        assert_eq!(meta.name, None);
        assert_eq!(meta.id, "");
        assert_eq!(meta.head, "");
        assert_eq!(meta.environment, "");
        assert_eq!(meta.compact_at, None);
        assert!(!meta.http && !meta.described && !meta.notify);
        let named = Meta {
            name: Some("parser".into()),
            id: "abcd1234".into(),
            ..Meta::default()
        };
        assert_eq!(
            (named.name.as_deref(), named.id.as_str()),
            (Some("parser"), "abcd1234")
        );
    }
}
