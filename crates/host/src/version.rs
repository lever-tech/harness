//! The version a build stamps into itself: which source it came from.
//!
//! `build.rs` gathers the facts, from git or from the environment Nix sets,
//! and hands them to [`stamp`]. The library includes this file for its tests
//! alone, so the grammar has one home and `cargo test -p lh-host` proves it.

/// What the build knows about the source it compiles.
pub(crate) struct Facts<'a> {
    /// The workspace's version, which every checkout starts from.
    pub cargo: &'a str,
    /// `git describe --tags --long --dirty --abbrev=8 --match 'v*'`'s answer:
    /// `v0.1.0` at the tag, `v0.1.0-12-gabc12345` past it, `-dirty` at the
    /// end of either when the tree has changes. `None` when neither git nor
    /// the environment could name the source.
    pub describe: Option<&'a str>,
    /// The commit's short sha, for a source whose `describe` carries none.
    pub rev: Option<&'a str>,
    /// The commit's date: `YYYY-MM-DD` as git writes it, `YYYYMMDD` as Nix
    /// does.
    pub date: Option<&'a str>,
    /// The source has uncommitted changes.
    pub dirty: bool,
}

/// What the build stamps.
pub(crate) struct Stamp {
    /// `v0.1.0` at the tag, `v0.1.0+12.abc12345` past it, with the dirt in
    /// the metadata: `.dirty` after it, or `+dirty` where there is none.
    pub version: String,
    /// `--version`'s line: the version and the commit's date, when known.
    pub long: String,
}

/// The version, and the line `--version` prints.
pub(crate) fn stamp(facts: &Facts<'_>) -> Stamp {
    let described = facts.describe.and_then(parse);
    let mut version = match &described {
        Some(described) => described.render(),
        None => fallback(facts),
    };

    // Dirt is metadata, and the last of it: a tag at the source has none yet.
    if facts.dirty || described.is_some_and(|described| described.dirty) {
        version.push_str(if version.contains('+') {
            ".dirty"
        } else {
            "+dirty"
        });
    }

    let long = match facts.date.and_then(date) {
        Some(date) => format!("{version} {date}"),
        None => version.clone(),
    };

    Stamp { version, long }
}

/// A source no `describe` named: its version, then the rev this build knows,
/// or nothing at all.
fn fallback(facts: &Facts<'_>) -> String {
    match facts.rev {
        Some(rev) => format!("v{}+{rev}", facts.cargo),
        None => format!("v{}+unknown", facts.cargo),
    }
}

/// `git describe`'s answer, split into the tag and what lies past it.
struct Describe<'a> {
    tag: &'a str,
    past: Option<Past<'a>>,
    dirty: bool,
}

/// The commits between the tag and the source, and the source's sha.
struct Past<'a> {
    count: &'a str,
    rev: &'a str,
}

impl Describe<'_> {
    /// The version proper: the tag, and the metadata of what lies past it.
    fn render(&self) -> String {
        match &self.past {
            Some(past) => format!("{}+{}.{}", self.tag, past.count, past.rev),
            None => self.tag.to_owned(),
        }
    }
}

/// Splits `git describe --long --dirty`'s answer, and `None` for a string
/// that names no version.
fn parse(text: &str) -> Option<Describe<'_>> {
    let (text, dirty) = match text.strip_suffix("-dirty") {
        Some(rest) => (rest, true),
        None => (text, false),
    };

    let (tag, past) = match text.rsplit_once("-g") {
        Some((head, rev)) if is_rev(rev) => {
            let (tag, count) = head.rsplit_once('-')?;
            if count.is_empty() || !count.bytes().all(|digit| digit.is_ascii_digit()) {
                return None;
            }
            (tag, Some(Past { count, rev }))
        }
        _ => (text, None),
    };

    // The describe asks for tagged versions only, and a tag is never bare `v`.
    if tag.len() < 2 || !tag.starts_with('v') {
        return None;
    }

    Some(Describe { tag, past, dirty })
}

/// A rev as `git describe --abbrev=8` leaves it: seven hex digits or more,
/// lengthened where eight are ambiguous.
fn is_rev(text: &str) -> bool {
    (7..=40).contains(&text.len()) && text.bytes().all(|digit| digit.is_ascii_hexdigit())
}

/// The commit's date as `YYYY-MM-DD`, from the two ways git and Nix write it,
/// and `None` for anything else: `--version` says what the build knows.
fn date(text: &str) -> Option<String> {
    let digits: String = text.chars().filter(|digit| *digit != '-').collect();
    if digits.len() != 8 || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }

    Some(format!(
        "{}-{}-{}",
        &digits[0..4],
        &digits[4..6],
        &digits[6..8]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The repository states its version once, in the workspace it builds
    /// from: the desktop, which is no member of that workspace and carries its
    /// own graph, states the same number rather than one of its own. Its files
    /// are read here and not included, so nothing of the desktop's is this
    /// crate's to compile.
    #[test]
    fn the_desktop_states_the_version_the_workspace_does() {
        let desktop =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../desktop/src-tauri");
        let version = env!("CARGO_PKG_VERSION");

        let package = read(&desktop.join("Cargo.toml"));
        assert_eq!(
            package_version(&package).as_deref(),
            Some(version),
            "{}",
            desktop.join("Cargo.toml").display()
        );

        let config = read(&desktop.join("tauri.conf.json"));
        let config: serde_json::Value =
            serde_json::from_str(&config).expect("the desktop's config is JSON");

        assert_eq!(
            config["version"].as_str(),
            Some(version),
            "{}",
            desktop.join("tauri.conf.json").display()
        );
    }

    /// What the file says, or a failure that names it.
    fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// The version a Cargo manifest states for the package it is, taken from
    /// the `[package]` the manifest begins with and no table after it.
    fn package_version(manifest: &str) -> Option<String> {
        let mut package = false;

        for line in manifest.lines() {
            let line = line.trim();

            if line.starts_with('[') {
                package = line == "[package]";
                continue;
            }
            if !package {
                continue;
            }

            let Some(stated) = line.strip_prefix("version").map(str::trim_start) else {
                continue;
            };
            let Some(value) = stated.strip_prefix('=') else {
                continue;
            };

            return Some(value.trim().trim_matches('"').to_owned());
        }

        None
    }

    /// The version alone, for the facts a build has without a date.
    fn version(cargo: &str, describe: Option<&str>, rev: Option<&str>, dirty: bool) -> String {
        let facts = Facts {
            cargo,
            describe,
            rev,
            date: None,
            dirty,
        };
        stamp(&facts).version
    }

    #[test]
    fn at_the_tag_the_version_is_the_tag() {
        assert_eq!(version("0.1.0", Some("v0.1.0"), None, false), "v0.1.0");
    }

    #[test]
    fn past_the_tag_it_names_the_commits_and_the_rev() {
        assert_eq!(
            version("0.1.0", Some("v0.1.0-12-gabc12345"), None, false),
            "v0.1.0+12.abc12345"
        );
        // A rev git had to lengthen past eight still reads.
        assert_eq!(
            version("0.1.0", Some("v0.1.0-12-gabc1234567890"), None, false),
            "v0.1.0+12.abc1234567890"
        );
    }

    #[test]
    fn with_no_tag_the_count_is_the_whole_history() {
        assert_eq!(
            version("0.0.0", Some("v0.0.0-812-g58bbcff7"), None, false),
            "v0.0.0+812.58bbcff7"
        );
    }

    #[test]
    fn an_environment_that_names_only_a_rev_still_names_the_source() {
        assert_eq!(
            version("0.0.0", None, Some("58bbcff7"), false),
            "v0.0.0+58bbcff7"
        );
    }

    #[test]
    fn the_environment_speaks_for_the_git_a_build_lacks() {
        // What the flake passes: a describe for a commit no tag reaches, the
        // sha beside it, and a date as Nix writes it.
        let facts = Facts {
            cargo: "0.0.0",
            describe: Some("v0.0.0-793-g58bbcff7"),
            rev: Some("58bbcff7"),
            date: Some("20261211"),
            dirty: false,
        };
        let stamp = stamp(&facts);
        assert_eq!(stamp.version, "v0.0.0+793.58bbcff7");
        assert_eq!(stamp.long, "v0.0.0+793.58bbcff7 2026-12-11");
    }

    #[test]
    fn uncommitted_changes_are_metadata() {
        assert_eq!(
            version("0.1.0", Some("v0.1.0-12-gabc12345"), None, true),
            "v0.1.0+12.abc12345.dirty"
        );
        assert_eq!(version("0.1.0", Some("v0.1.0"), None, true), "v0.1.0+dirty");
        // git's own `--dirty` suffix says the same as the flag.
        assert_eq!(
            version("0.1.0", Some("v0.1.0-12-gabc12345-dirty"), None, false),
            "v0.1.0+12.abc12345.dirty"
        );
    }

    #[test]
    fn without_git_the_version_says_so() {
        assert_eq!(version("0.0.0", None, None, false), "v0.0.0+unknown");
        // A describe that names no version is no describe.
        assert_eq!(
            version("0.0.0", Some("no names found"), None, false),
            "v0.0.0+unknown"
        );
    }

    #[test]
    fn the_long_form_adds_the_commit_date() {
        let facts = Facts {
            cargo: "0.0.0",
            describe: Some("v0.0.0-812-g58bbcff7"),
            rev: None,
            date: Some("2026-12-11"),
            dirty: false,
        };
        let stamp = stamp(&facts);
        assert_eq!(stamp.version, "v0.0.0+812.58bbcff7");
        assert_eq!(stamp.long, "v0.0.0+812.58bbcff7 2026-12-11");
    }

    #[test]
    fn a_date_reads_as_git_or_nix_writes_it() {
        let stamped = |date: &'static str| {
            let facts = Facts {
                cargo: "0.0.0",
                describe: Some("v0.1.0"),
                rev: None,
                date: Some(date),
                dirty: false,
            };
            stamp(&facts).long
        };
        assert_eq!(stamped("2026-12-11"), "v0.1.0 2026-12-11");
        assert_eq!(stamped("20261211"), "v0.1.0 2026-12-11");
        assert_eq!(stamped("yesterday"), "v0.1.0");
    }
}
