//! The page's settings as a file on the server: what a person chooses once
//! and every device of this server opens with.
//!
//! They are declared here, in one table that is also what the page is told, so
//! the menu cannot drift from what the server keeps; and they are kept in
//! `web.json` in the state directory, which holds only what differs from the
//! defaults. What belongs to one screen — the width of a sidebar — is not
//! here: it is the device's, and a page keeps it in its own storage.
use lh_core::error::Result;
use lh_host::file;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

/// The most the file is read as: five settings, and a person's own edit.
pub(super) const LIMIT: usize = 4 * 1024;

/// The most a request changing them is.
pub(super) const BODY_LIMIT: usize = 4 * 1024;

/// One setting: its name, what it is for, the values it takes, and the one it
/// has where nothing says otherwise.
pub(super) struct Setting {
    pub(super) key: &'static str,
    pub(super) about: &'static str,
    pub(super) values: &'static [&'static str],
    pub(super) default: &'static str,
}

/// Every setting there is, and the whole of what the page may change.
pub(super) const SCHEMA: &[Setting] = &[
    Setting {
        key: "title",
        about: "how a session is called in the list",
        values: &["name", "id", "opening"],
        default: "name",
    },
    Setting {
        key: "theme",
        about: "the colours, or the system's",
        values: &["system", "light", "dark"],
        default: "system",
    },
    Setting {
        key: "ground",
        about: "whether panes are painted or only ruled",
        values: &["solid", "clear"],
        default: "solid",
    },
    Setting {
        key: "layout",
        about: "whether the panes are bento or one ground",
        values: &["compact", "bento"],
        default: "compact",
    },
    Setting {
        key: "notify",
        about: "what rings while you are elsewhere",
        values: &["all", "needed", "off"],
        default: "all",
    },
];

/// What `web.json` holds: a number that says which writing of the settings
/// this is, and the values that differ from the defaults.
#[derive(Default)]
struct Saved {
    rev: u64,
    values: BTreeMap<String, String>,
}

impl Saved {
    /// The file as it is written: those two fields and no others, in one
    /// order, so the same settings are always the same bytes.
    fn read(text: &str) -> std::result::Result<Self, String> {
        let read: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
        let mut saved = Self::default();

        for (key, value) in read.as_object().ok_or("not an object of settings")? {
            match (key.as_str(), value) {
                ("rev", Value::Number(number)) => {
                    saved.rev = number.as_u64().ok_or("`rev` is not a whole number")?;
                }

                ("values", Value::Object(values)) => {
                    for (key, value) in values {
                        let value = value.as_str().ok_or("a value that is not a word")?;

                        saved.values.insert(key.clone(), value.to_owned());
                    }
                }

                _ => {
                    let allowed = "rev, values";

                    return Err(format!("unknown field `{key}`; allowed fields: {allowed}"));
                }
            }
        }

        Ok(saved)
    }
}

/// What a change asks for: the writing it was made against, what to set, and
/// what to forget.
struct Asked {
    rev: Option<u64>,
    set: BTreeMap<String, String>,
    clear: Vec<String>,
}

impl Asked {
    fn read(bytes: &[u8]) -> std::result::Result<Self, String> {
        let read: Value =
            serde_json::from_slice(bytes).map_err(|error| format!("not a change: {error}"))?;
        let object = read
            .as_object()
            .ok_or("not an object of settings to change")?;
        let mut asked = Self {
            rev: None,
            set: BTreeMap::new(),
            clear: Vec::new(),
        };

        for (key, value) in object {
            match (key.as_str(), value) {
                ("rev", Value::Number(number)) => {
                    asked.rev = Some(number.as_u64().ok_or("`rev` is not a whole number")?);
                }

                ("set", Value::Object(values)) => {
                    for (key, value) in values {
                        let value = value.as_str().ok_or("a value that is not a word")?;

                        asked.set.insert(key.clone(), value.to_owned());
                    }
                }

                ("clear", Value::Array(keys)) => {
                    for key in keys {
                        asked.clear.push(
                            key.as_str()
                                .ok_or("a setting that is not a name")?
                                .to_owned(),
                        );
                    }
                }

                _ => {
                    let allowed = "rev, set, clear";

                    return Err(format!("unknown field `{key}`; allowed fields: {allowed}"));
                }
            }
        }

        Ok(asked)
    }
}

/// What a change came to: the settings as they are now, or why not.
pub(super) enum Reply {
    /// The whole document, as `GET` answers it.
    Saved(String),
    /// The status it is refused under, and the one sentence saying why.
    Refused(&'static str, String),
}

/// The settings of one server, and the file they are kept in.
pub(super) struct Prefs {
    path: PathBuf,
    /// One change at a time: what is read, changed and written is one fact,
    /// and two devices changing at once must not lose one of the changes.
    writing: Mutex<()>,
}

impl Prefs {
    pub(super) fn in_state(state: &Path) -> Self {
        Self {
            path: state.join("web.json"),
            writing: Mutex::default(),
        }
    }

    /// What `GET /api/preferences` answers: every setting with what it takes,
    /// what it is, and what it is now.
    pub(super) fn document(&self) -> String {
        Self::body(&self.read())
    }

    /// The settings after `asked`, written down, or why they are not.
    pub(super) fn change(&self, asked: &[u8]) -> Reply {
        let _one = self.writing.lock().unwrap_or_else(PoisonError::into_inner);

        let asked = match Asked::read(asked) {
            Ok(asked) => asked,
            Err(why) => return Reply::Refused("400 Bad Request", why),
        };

        let mut saved = self.read();

        // A file this server could not read is a person's own edit, and is
        // never overwritten by a page.
        if let Some(why) = saved.why_broken() {
            return Reply::Refused("409 Conflict", why);
        }

        for key in asked.set.keys().chain(asked.clear.iter()) {
            if !SCHEMA.iter().any(|setting| setting.key == key) {
                return Reply::Refused("400 Bad Request", Self::unknown(key));
            }
        }

        for (key, value) in &asked.set {
            let setting = SCHEMA
                .iter()
                .find(|setting| setting.key == key)
                .expect("a key");

            if !setting.values.contains(&value.as_str()) {
                return Reply::Refused("400 Bad Request", Self::outside(setting, value));
            }
        }

        if asked.rev.is_some_and(|rev| rev != saved.rev) {
            return Reply::Refused(
                "409 Conflict",
                format!(
                    "these settings were changed since you read them; they are at {}. {}",
                    saved.rev,
                    Self::body(&saved)
                ),
            );
        }

        for (key, value) in asked.set {
            // What is the default is not written down: the file is what a
            // person meant, not what the server would have said anyway.
            let setting = SCHEMA
                .iter()
                .find(|setting| setting.key == key)
                .expect("a key");

            if setting.default == value {
                saved.values.remove(&key);
            } else {
                saved.values.insert(key, value);
            }
        }

        for key in &asked.clear {
            saved.values.remove(key);
        }
        saved.rev += 1;

        match Self::write(&self.path, saved.text().as_bytes()) {
            Ok(()) => Reply::Saved(Self::body(&saved)),
            Err(error) => Reply::Refused("500 Internal Server Error", error.report(false)),
        }
    }

    /// What the file says now, with why it does not say anything where it
    /// does not.
    fn read(&self) -> Settings {
        match file::missing(file::read(&self.path, LIMIT)) {
            Ok(Some(text)) => match Saved::read(&text) {
                Ok(saved) => Settings::kept(saved),
                Err(why) => Settings::broken(format!("{}: {why}", self.path.display())),
            },

            // No file is no choice made: the defaults, and nothing broken.
            Ok(None) => Settings::kept(Saved::default()),

            Err(error) => Settings::broken(error.report(false)),
        }
    }

    /// Why the file could not be read, where it could not: what a person is
    /// told once when the server starts, since a change will be refused
    /// until it is put right.
    pub(super) fn trouble(&self) -> Option<String> {
        self.read().why_broken()
    }

    fn write(path: &Path, bytes: &[u8]) -> Result<()> {
        let state = path.parent().unwrap_or(Path::new("."));
        let dir = file::Directory::open(state)?;

        file::replace(&dir, "web.json", bytes)
    }

    /// The document: every setting, what it takes, and what it is.
    fn body(settings: &Settings) -> String {
        let schema: Vec<Value> = SCHEMA
            .iter()
            .map(|setting| {
                json!({
                    "key": setting.key,
                    "about": setting.about,
                    "values": setting.values,
                    "default": setting.default,
                })
            })
            .collect();

        let mut values = Map::new();

        for setting in SCHEMA {
            values.insert(setting.key.to_owned(), json!(settings.value(setting.key)));
        }

        let mut body = json!({ "rev": settings.rev, "schema": schema, "values": values });

        // A file that could not be read is said, not hidden: it is why a
        // change is refused.
        if let Some(why) = settings.broken.as_ref() {
            body["broken"] = json!(why);
        }

        body.to_string()
    }

    fn unknown(key: &str) -> String {
        let allowed = SCHEMA
            .iter()
            .map(|setting| setting.key)
            .collect::<Vec<_>>()
            .join(", ");

        format!("unknown field `{key}`; allowed fields: {allowed}")
    }

    fn outside(setting: &Setting, value: &str) -> String {
        format!(
            "`{}` is one of {}; not `{value}`",
            setting.key,
            setting.values.join(", ")
        )
    }
}

/// The settings as one server has them: what the file says over what the
/// table declares.
struct Settings {
    rev: u64,
    values: BTreeMap<String, String>,
    /// Why the file could not be read, where it could not.
    broken: Option<String>,
}

impl Settings {
    fn kept(saved: Saved) -> Self {
        Self {
            rev: saved.rev,
            values: saved.values,
            broken: None,
        }
    }

    fn broken(why: String) -> Self {
        Self {
            rev: 0,
            values: BTreeMap::new(),
            broken: Some(why),
        }
    }

    /// The file as it is written: those two fields and no others, in one
    /// order, so the same settings are always the same bytes.
    fn text(&self) -> String {
        json!({ "rev": self.rev, "values": self.values }).to_string()
    }

    fn why_broken(&self) -> Option<String> {
        self.broken.as_ref().map(|why| {
            format!("the settings file could not be read, so it is not written over: {why}")
        })
    }

    fn value(&self, key: &str) -> String {
        self.values.get(key).cloned().unwrap_or_else(|| {
            SCHEMA
                .iter()
                .find(|setting| setting.key == key)
                .map_or_else(String::new, |setting| setting.default.to_owned())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;

    fn body_of(reply: Reply) -> String {
        match reply {
            Reply::Saved(body) => body,
            Reply::Refused(status, why) => panic!("{status}: {why}"),
        }
    }

    fn refused(reply: Reply) -> (&'static str, String) {
        match reply {
            Reply::Saved(body) => panic!("saved: {body}"),
            Reply::Refused(status, why) => (status, why),
        }
    }

    fn value(document: &str, key: &str) -> String {
        let read: Value = serde_json::from_str(document).unwrap();

        read["values"][key].as_str().unwrap().to_owned()
    }

    #[test]
    fn what_is_not_changed_is_what_the_table_declares() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());
        let document = prefs.document();
        let read: Value = serde_json::from_str(&document).unwrap();

        assert_eq!(read["rev"], 0);
        assert_eq!(value(&document, "title"), "name");
        assert_eq!(value(&document, "theme"), "system");
        assert_eq!(value(&document, "ground"), "solid");
        assert_eq!(value(&document, "layout"), "compact");
        assert!(read.get("broken").is_none());

        let schema = read["schema"].as_array().unwrap();

        assert_eq!(schema.len(), SCHEMA.len());
        assert_eq!(schema[0]["key"], "title");
        assert_eq!(schema[0]["default"], "name");
        assert_eq!(schema[0]["values"][2], "opening");
    }

    #[test]
    fn a_change_is_written_down_and_read_again_by_another_server() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());
        let saved = body_of(
            prefs.change(br#"{"set":{"ground":"clear","title":"opening","layout":"bento"}}"#),
        );

        assert_eq!(value(&saved, "ground"), "clear");
        assert_eq!(value(&saved, "title"), "opening");
        assert_eq!(value(&saved, "layout"), "bento");

        // The revision moved, and the file holds what differs and nothing
        // more.
        let read: Value = serde_json::from_str(&saved).unwrap();

        assert_eq!(read["rev"], 1);

        let text = std::fs::read_to_string(dir.path().join("web.json")).unwrap();
        let kept: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(kept["rev"], 1);
        assert_eq!(kept["values"]["ground"], "clear");
        assert_eq!(kept["values"]["layout"], "bento");
        assert!(kept["values"].get("theme").is_none(), "{text}");

        // Another server of the same directory, and a page that asks again.
        let again = Prefs::in_state(dir.path());

        assert_eq!(value(&again.document(), "ground"), "clear");
        assert_eq!(value(&again.document(), "layout"), "bento");
    }

    #[test]
    fn a_change_made_against_another_revision_is_refused_with_the_one_there_is() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());

        body_of(prefs.change(br#"{"rev":0,"set":{"theme":"dark"}}"#));

        let (status, why) = refused(prefs.change(br#"{"rev":0,"set":{"theme":"light"}}"#));

        assert_eq!(status, "409 Conflict");
        assert!(why.contains("they are at 1"), "{why}");
        assert!(why.contains(r#""theme":"dark""#), "{why}");
        assert_eq!(value(&prefs.document(), "theme"), "dark");
    }

    #[test]
    fn a_field_that_is_not_one_and_a_value_it_does_not_take_are_refused_by_name() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());
        let (status, why) = refused(prefs.change(br#"{"set":{"theme_x":"dark"}}"#));

        assert_eq!(status, "400 Bad Request");
        assert_eq!(
            why,
            "unknown field `theme_x`; allowed fields: title, theme, ground, layout, notify"
        );

        let (status, why) = refused(prefs.change(br#"{"set":{"theme":"sepia"}}"#));

        assert_eq!(status, "400 Bad Request");
        assert_eq!(why, "`theme` is one of system, light, dark; not `sepia`");

        let (status, why) = refused(prefs.change(br#"{"clear":["rail"]}"#));

        assert_eq!(status, "400 Bad Request");
        assert!(
            why.contains("allowed fields: title, theme, ground, layout, notify"),
            "{why}"
        );

        let (status, _) = refused(prefs.change(br#"{"set":{"theme":"dark"},"extra":1}"#));

        assert_eq!(status, "400 Bad Request");
        assert_eq!(value(&prefs.document(), "theme"), "system");
    }

    #[test]
    fn clearing_forgets_a_change_and_the_default_shows_through_again() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());

        body_of(prefs.change(br#"{"set":{"ground":"clear"}}"#));

        // Setting a value back to its default is the same as clearing it:
        // the file holds only what a person meant.
        let saved = body_of(prefs.change(br#"{"set":{"ground":"solid"}}"#));

        assert_eq!(value(&saved, "ground"), "solid");

        let text = std::fs::read_to_string(dir.path().join("web.json")).unwrap();

        assert!(!text.contains("ground"), "{text}");

        body_of(prefs.change(br#"{"set":{"theme":"dark"}}"#));

        let saved = body_of(prefs.change(br#"{"clear":["theme"]}"#));

        assert_eq!(value(&saved, "theme"), "system");
        assert_eq!(value(&saved, "title"), "name");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_said_and_never_written_over() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());

        std::fs::write(dir.path().join("web.json"), "{ this is not json").unwrap();

        let document = prefs.document();
        let read: Value = serde_json::from_str(&document).unwrap();

        assert_eq!(value(&document, "theme"), "system");
        assert!(read["broken"].as_str().unwrap().contains("web.json"));

        let (status, why) = refused(prefs.change(br#"{"set":{"theme":"dark"}}"#));

        assert_eq!(status, "409 Conflict");
        assert!(why.contains("not written over"), "{why}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("web.json")).unwrap(),
            "{ this is not json"
        );
    }

    #[test]
    fn a_change_that_is_no_document_is_refused_rather_than_saved() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());

        for asked in [
            b"".as_slice(),
            b"nonsense",
            b"[]",
            b"{\"set\":{\"theme\":1}}",
        ] {
            let (status, _) = refused(prefs.change(asked));

            assert_eq!(status, "400 Bad Request", "{asked:?}");
        }
        assert!(!dir.path().join("web.json").exists());
    }

    #[test]
    fn a_file_a_person_wrote_with_the_defaults_in_it_reads_the_same() {
        let dir = tempdir();
        let prefs = Prefs::in_state(dir.path());

        std::fs::write(
            dir.path().join("web.json"),
            "{\"rev\":4,\"values\":{\"title\":\"name\"}}",
        )
        .unwrap();

        let document = prefs.document();

        assert_eq!(value(&document, "title"), "name");
        assert_eq!(serde_json::from_str::<Value>(&document).unwrap()["rev"], 4);
    }
}
