//! What the draft's spelling is checked by: the dictionaries this machine
//! has, and the words the person added.
use lh_core::error::Result;
use lh_front::spell::Spell;
use lh_host::file;
use lh_spell::{BUNDLED, Dictionary, Speller, WORD_BYTES, WORDS};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::OpenOptions,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

/// The person's own words, beside the configuration.
const WORDS_FILE: &str = "words.txt";
const WORDS_LIMIT: usize = WORDS * (WORD_BYTES + 1);

/// The most of one dictionary's file read, of all of them together, and how
/// many are held.
const FILE_LIMIT: usize = 16 * 1024 * 1024;
const TOTAL_LIMIT: usize = 32 * 1024 * 1024;
const HELD: usize = 8;

/// The entries of one directory looked at.
const LISTED: usize = 4096;

/// Where dictionaries are, besides where the environment says: Linux's own
/// places, NixOS's, Homebrew's on both kinds of Mac, and macOS's.
const DIRECTORIES: &[&str] = &[
    "/usr/local/share/hunspell",
    "/usr/share/hunspell",
    "/usr/share/myspell",
    "/usr/share/myspell/dicts",
    "/run/current-system/sw/share/hunspell",
    "/opt/homebrew/share/hunspell",
    "/Library/Spelling",
];

/// The languages lh knows that are not in the Latin alphabet: a dictionary of
/// one hides no mistake made in another, so it is used wherever it is.
const APART: &[&str] = &[
    "ar", "be", "bg", "el", "fa", "he", "kk", "ky", "mk", "mn", "ru", "tg", "uk", "ur",
];

/// What the environment says of the languages a person reads and where their
/// dictionaries are.
pub(super) struct Machine {
    /// The languages, the person's own first, such as `uk_UA`.
    locales: Vec<String>,
    directories: Vec<PathBuf>,
}

impl Machine {
    pub(super) fn here() -> Self {
        Self::of(|name| std::env::var_os(name))
    }

    fn of(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let set = |name: &str| var(name).filter(|value| !value.is_empty());
        let home = set("HOME").map(PathBuf::from);

        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(set);
        let more = set("LANGUAGE");
        let mut locales = Vec::new();

        for said in locale.iter().chain(&more).filter_map(|said| said.to_str()) {
            locales.extend(said.split(':').filter_map(language));
        }

        let listed = |name: &str| -> Vec<PathBuf> {
            set(name).map_or_else(Vec::new, |said| std::env::split_paths(&said).collect())
        };
        let shares = set("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".local/share")))
            .into_iter()
            .chain(listed("XDG_DATA_DIRS"))
            .flat_map(|share| [share.join("hunspell"), share.join("myspell")]);

        let mut directories = listed("DICPATH");
        directories.extend(shares);
        directories.extend(home.map(|home| home.join("Library/Spelling")));
        directories.extend(DIRECTORIES.iter().map(PathBuf::from));
        // A relative one would depend on where the client was started.
        directories.retain(|directory| directory.is_absolute());

        Self {
            locales,
            directories,
        }
    }

    /// The dictionaries there are, by name: the first place that has one.
    fn installed(&self) -> BTreeMap<String, PathBuf> {
        let mut found = BTreeMap::new();

        for directory in &self.directories {
            let Ok(entries) = std::fs::read_dir(directory) else {
                continue;
            };

            for path in entries.take(LISTED).flatten().map(|entry| entry.path()) {
                let is_words = path.extension().is_some_and(|end| end == "dic");
                let name = path.file_stem().and_then(|name| name.to_str());

                if let Some(name) = name.filter(|_| is_words)
                    && path.with_extension("aff").is_file()
                {
                    let name = name.replace('-', "_");

                    found.entry(name).or_insert_with(|| path.clone());
                }
            }
        }

        found
    }

    /// The names to check by where the file names none, the person's own
    /// language first.
    fn chosen(&self, installed: &BTreeMap<String, PathBuf>) -> Vec<String> {
        let mut chosen: Vec<String> = Vec::new();
        let mut take = |name: Option<String>| {
            let new = name.filter(|name| {
                let same = |held: &String| code(held) == code(name);

                !chosen.iter().any(same)
            });
            chosen.extend(new);
        };

        for locale in &self.locales {
            take(nearest(installed, locale));
        }

        // English marks every word of a person whose language it is not, and
        // whose own there is no dictionary for.
        let strange = (self.locales.first()).is_some_and(|own| {
            let latin = !APART.contains(&code(own));

            code(own) != "en" && latin && nearest(installed, own).is_none()
        });
        if !strange {
            take(nearest(installed, BUNDLED).or(Some(BUNDLED.into())));
        }

        for language in APART {
            take(nearest(installed, language));
        }

        chosen
    }
}

/// The language of a locale such as `uk_UA.UTF-8`; none for `C` and `POSIX`.
fn language(locale: &str) -> Option<String> {
    let name = locale.split(['.', '@']).next()?.replace('-', "_");

    (!matches!(name.as_str(), "" | "C" | "POSIX")).then_some(name)
}

/// The language of a dictionary's name, without its country.
fn code(name: &str) -> &str {
    name.split('_').next().unwrap_or(name)
}

/// The dictionary of `locale`: its own, else the language's, else another
/// country's.
fn nearest(installed: &BTreeMap<String, PathBuf>, locale: &str) -> Option<String> {
    let language = code(locale);
    let bare = [locale, language]
        .into_iter()
        .find(|name| installed.contains_key(*name));
    let name =
        bare.or_else(|| (installed.keys().map(String::as_str)).find(|name| code(name) == language));

    name.map(str::to_owned)
}

/// The dictionary at `path`, and how many bytes it was read from.
fn read(path: &Path) -> Option<(Dictionary, usize)> {
    let whole = |path: &Path| file::read_all(file::regular(path).ok()?, FILE_LIMIT).ok();
    let (aff, dic) = (whole(&path.with_extension("aff"))?, whole(path)?);

    Some((Dictionary::read(&aff, &dic)?, aff.len() + dic.len()))
}

/// What checks the draft, as the file and this machine have it: nothing where
/// no dictionary is right for the person. Beside it stands what was wrong
/// with one the file names: what was only found is passed over in silence.
pub(super) fn load(
    spell: &Spell,
    machine: &Machine,
    config: &Path,
) -> (Option<Speller>, Option<String>) {
    let installed = machine.installed();
    let named = !spell.dictionaries.is_empty();
    let names = match named {
        true => (spell.dictionaries.iter())
            .map(|name| name.replace('-', "_"))
            .collect(),
        false => machine.chosen(&installed),
    };

    let mut held = Vec::new();
    let mut total = 0;
    let mut missing = Vec::new();

    for name in names {
        let found = (installed.get(&name))
            .and_then(|path| read(path))
            .or_else(|| (name == BUNDLED).then(|| Some((Dictionary::bundled()?, 0)))?);

        match found {
            Some((dictionary, bytes)) if held.len() < HELD && total + bytes <= TOTAL_LIMIT => {
                total += bytes;
                held.push(dictionary);
            }
            _ => missing.push(name),
        }
    }

    let words = file::read(&config.with_file_name(WORDS_FILE), WORDS_LIMIT).unwrap_or_default();
    let speller = (!held.is_empty()).then(|| Speller::new(held, words.lines()));
    let problem = (named && !missing.is_empty())
        .then(|| format!("spelling: no dictionary {} can be read", missing.join(", ")));

    (speller, problem)
}

/// Adds `word` to the person's own, a line of the file beside `config`.
pub(super) fn learn(config: &Path, word: &str) -> Result<()> {
    let path = config.with_file_name(WORDS_FILE);
    let before = match path.try_exists()? {
        true => file::read(&path, WORDS_LIMIT)?,
        false => String::new(),
    };
    // The file is the person's to edit, and may end without a line's end.
    let gap = match before.is_empty() || before.ends_with('\n') {
        true => "",
        false => "\n",
    };

    let mut words = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&path)?;
    words.write_all(format!("{gap}{word}\n").as_bytes())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(vars: &[(&str, &str)]) -> Machine {
        Machine::of(|name| {
            (vars.iter())
                .find(|(var, _)| *var == name)
                .map(|(_, value)| value.into())
        })
    }

    fn chosen(vars: &[(&str, &str)], installed: &[&str]) -> Vec<String> {
        let installed = (installed.iter())
            .map(|name| ((*name).to_owned(), PathBuf::new()))
            .collect();

        machine(vars).chosen(&installed)
    }

    /// A machine whose only dictionaries are in `directory`.
    fn only(directory: &Path) -> Machine {
        Machine {
            locales: vec!["en_US".into()],
            directories: vec![directory.to_owned()],
        }
    }

    fn put(directory: &Path, name: &str, words: &str) {
        let dic = format!("{}\n{words}\n", words.lines().count());

        std::fs::write(directory.join(format!("{name}.aff")), "SET UTF-8\n").unwrap();
        std::fs::write(directory.join(format!("{name}.dic")), dic).unwrap();
    }

    fn marked(speller: &mut Speller, text: &str) -> usize {
        speller.misspelled(text, 0..text.len(), None).len()
    }

    #[test]
    fn a_language_is_read_off_the_first_variable_that_says_one() {
        let of = |vars: &[(&str, &str)]| machine(vars).locales;

        assert_eq!(of(&[("LANG", "uk_UA.UTF-8")]), ["uk_UA"]);
        assert_eq!(
            of(&[
                ("LANG", "en_US.UTF-8"),
                ("LC_MESSAGES", "de_DE@euro"),
                ("LC_ALL", "")
            ]),
            ["de_DE"]
        );
        assert_eq!(
            of(&[("LANG", "en_GB"), ("LANGUAGE", "en_GB:uk")]),
            ["en_GB", "en_GB", "uk"]
        );
        assert!(of(&[("LANG", "C.UTF-8")]).is_empty());
        assert!(of(&[]).is_empty());
    }

    #[test]
    fn the_dictionaries_are_the_persons_own_english_and_other_alphabets() {
        let all = ["de_DE", "en_AU", "en_GB", "en_US", "fr", "ru_RU", "uk_UA"];

        assert_eq!(chosen(&[], &[]), ["en_US"]);
        assert_eq!(
            chosen(&[("LANG", "en_GB")], &all),
            ["en_GB", "ru_RU", "uk_UA"]
        );
        assert_eq!(
            chosen(&[("LANG", "de_AT")], &all),
            ["de_DE", "en_US", "ru_RU", "uk_UA"]
        );
        // A language the person lists is one of theirs, whatever its letters.
        assert_eq!(
            chosen(&[("LANG", "en_US"), ("LANGUAGE", "en:fr")], &all),
            ["en_US", "fr", "ru_RU", "uk_UA"]
        );
        // One with no dictionary leaves English only where it can do no harm.
        assert!(chosen(&[("LANG", "pl_PL")], &["en_US"]).is_empty());
        assert_eq!(chosen(&[("LANG", "uk_UA")], &[]), ["en_US"]);
    }

    #[test]
    fn dictionaries_are_looked_for_where_linux_and_macos_keep_them() {
        let found = machine(&[
            ("HOME", "/home/a"),
            ("DICPATH", "/dicts:relative"),
            ("XDG_DATA_DIRS", "/nix/share"),
        ])
        .directories;

        for directory in [
            "/dicts",
            "/home/a/.local/share/hunspell",
            "/nix/share/hunspell",
            "/home/a/Library/Spelling",
            "/usr/share/hunspell",
            "/usr/share/myspell",
            "/opt/homebrew/share/hunspell",
        ] {
            assert!(found.contains(&directory.into()), "{directory}");
        }
        assert_eq!(found[0], Path::new("/dicts"));
        assert!(!found.contains(&"relative".into()));
    }

    #[test]
    fn a_machine_with_none_checks_by_the_english_that_is_built_in() {
        let root = lh_testkit::tempdir();
        let config = root.path().join("config.yaml");
        let (speller, problem) = load(&Spell::default(), &only(root.path()), &config);

        assert_eq!(marked(&mut speller.unwrap(), "fix teh parser"), 1);
        assert_eq!(problem, None);
    }

    #[test]
    fn what_the_file_names_is_all_there_is_and_one_that_is_missing_is_said() {
        let root = lh_testkit::tempdir();
        let config = root.path().join("config.yaml");
        let machine = only(root.path());
        put(root.path(), "xx-YY", "flurb");

        let spell = |names: &[&str]| Spell {
            on: true,
            dictionaries: names.iter().map(|name| (*name).to_owned()).collect(),
        };

        let (speller, problem) = load(&spell(&["xx_YY"]), &machine, &config);
        let mut speller = speller.unwrap();
        assert_eq!(marked(&mut speller, "flurb"), 0);
        assert_eq!(marked(&mut speller, "line"), 1);
        assert_eq!(problem, None);

        let (speller, problem) = load(&spell(&["xx_YY", "zz"]), &machine, &config);
        assert!(speller.is_some());
        assert!(problem.unwrap().contains("zz"));
    }

    #[test]
    fn a_dictionary_that_cannot_be_read_is_passed_over() {
        let root = lh_testkit::tempdir();
        let config = root.path().join("config.yaml");
        std::fs::write(root.path().join("en_US.aff"), "SET NONSUCH\n").unwrap();
        std::fs::write(root.path().join("en_US.dic"), "1\nword\n").unwrap();

        let (speller, problem) = load(&Spell::default(), &only(root.path()), &config);
        assert_eq!(marked(&mut speller.unwrap(), "fix teh parser"), 1);
        assert_eq!(problem, None);
    }

    #[test]
    fn a_word_added_is_right_for_the_next_client() {
        let root = lh_testkit::tempdir();
        let config = root.path().join("config.yaml");
        let words = root.path().join(WORDS_FILE);

        learn(&config, "axseem").unwrap();
        learn(&config, "flurb").unwrap();
        assert_eq!(std::fs::read_to_string(&words).unwrap(), "axseem\nflurb\n");

        std::fs::write(&words, "axseem").unwrap();
        learn(&config, "flurb").unwrap();
        assert_eq!(std::fs::read_to_string(&words).unwrap(), "axseem\nflurb\n");

        let (speller, _) = load(&Spell::default(), &only(root.path()), &config);
        assert_eq!(marked(&mut speller.unwrap(), "ask axseem of flurb"), 0);
    }
}
