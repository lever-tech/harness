use super::*;

/// The tree of `files`, the first being the person's root. A path without
/// `.yaml` is a directory holding `config.yaml`.
fn load(files: &[(&str, &str)]) -> Result<Tree> {
    let mut read = |path: &Path| {
        let path = match path.extension() {
            Some(_) => path.to_owned(),
            None => path.join("config.yaml"),
        };
        let found = files.iter().find(|(name, _)| Path::new(name) == path);
        let (name, text) = found.ok_or(Error::new("FileNotFound"))?;

        Ok(Source {
            path,
            label: (*name).to_owned(),
            text: (*text).to_owned(),
        })
    };

    Tree::load(Path::new(files[0].0), &mut read)
}

fn text(tree: &Tree, path: &str) -> String {
    let found = tree.find(path).unwrap().unwrap_or_else(|| panic!("{path}"));

    tree.typed::<serde_json::Value>(found.at)
        .unwrap()
        .to_string()
}

/// The entry the string at `path` names, as text.
fn named(tree: &Tree, path: &str) -> Result<(String, String)> {
    let found = tree.find(path).unwrap().unwrap();
    let target = tree.name(found.at)?;

    Ok((
        target.id,
        tree.typed::<serde_json::Value>(target.at)?.to_string(),
    ))
}

fn failure<T>(result: Result<T>) -> (&'static str, String) {
    let Err(error) = result else {
        panic!("expected a failure")
    };

    (error.name(), error.report(false))
}

const HOME: &str = "/home/user/.config/lh/config.yaml";

#[test]
fn a_name_is_a_path_from_the_root_of_the_file_it_is_written_in() {
    let tree = load(&[(
        HOME,
        "models:\n  strong: {id: big}\nprofiles:\n  home: {model: models/strong}\n  typo: {model: big}\n",
    )])
    .unwrap();

    let (id, value) = named(&tree, "profiles/home/model").unwrap();
    assert_eq!(
        (id.as_str(), value.as_str()),
        ("models/strong", r#"{"id":"big"}"#)
    );

    let (name, report) = failure(named(&tree, "profiles/typo/model"));
    assert_eq!(name, "UnknownName");
    assert!(
        report.contains("line: 5")
            && report.contains("`big` is neither a key of this file nor one of its inputs")
            && !report.contains("belongs under `id`"),
        "{report}"
    );
    assert!(report.contains(HOME), "{report}");
}

#[test]
fn a_name_that_is_an_included_file_is_told_to_name_an_entry_of_it() {
    let tree = load(&[
        (
            HOME,
            "m: {include: m.yaml}\nprofiles:\n  bare: {model: m}\n  whole: {model: m/one}\n",
        ),
        ("/home/user/.config/lh/m.yaml", "one: {id: big}\n"),
    ])
    .unwrap();

    assert_eq!(named(&tree, "profiles/whole/model").unwrap().0, "m/one");

    let (name, report) = failure(named(&tree, "profiles/bare/model"));
    assert_eq!(name, "UnknownName");
    assert!(
        report.contains("name an entry of it, as `m/ENTRY`"),
        "{report}"
    );
}

#[test]
fn entries_do_not_nest_and_a_key_on_the_way_is_a_plain_name() {
    let tree = load(&[(
        HOME,
        "profiles:\n  r: {model: {id: big}}\n  s: {model: profiles/r/model}\n",
    )])
    .unwrap();
    assert_eq!(failure(named(&tree, "profiles/s/model")).0, "UnknownName");

    for key in ["a/b", "''", "..", "include"] {
        let file = format!("{key}: {{}}\n");
        assert_eq!(failure(load(&[(HOME, &file)])).0, "InvalidKey", "{key}");
    }
}

#[test]
fn a_root_include_key_names_the_old_configuration_format() {
    for body in ["include: old.yaml\n", "include: [a.yaml, b.yaml]\n"] {
        let (name, report) = failure(load(&[(HOME, body)]));
        assert_eq!(name, "InvalidKey", "{body}");
        assert!(
            report.contains("old configuration format")
                && report.contains("lh config default")
                && report.contains("lh config help"),
            "{report}"
        );
        assert!(report.contains("line: 1"), "{report}");
    }

    // In a file the new format includes, the key is told how to include now.
    let root = "crew: {include: crew.yaml}\n";
    let crew = "include: deeper.yaml\n";
    let (name, report) = failure(load(&[(HOME, root), (CREW, crew)]));
    assert_eq!(name, "InvalidKey");
    assert!(
        report.contains("a value includes a file, as NAME: {include: PATH}"),
        "{report}"
    );
}

#[test]
fn profiles_are_listed_by_their_path_without_the_profiles_keys() {
    let tree = load(&[
        (
            HOME,
            "profiles: {home: {}}\nchild: {}\ncrew: {include: crew.yaml}\n",
        ),
        (
            "/home/user/.config/lh/crew.yaml",
            "profiles: {lead: {}}\nhelper: {}\n",
        ),
    ])
    .unwrap();

    let listed = tree.profiles().unwrap();
    let names: Vec<_> = listed
        .iter()
        .map(|(name, found)| (name.as_str(), found.id.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("home", "profiles/home"),
            ("crew/lead", "crew/profiles/lead")
        ]
    );
    // An entry outside `profiles` has a name and is not listed.
    assert_eq!(text(&tree, "crew/helper"), "{}");

    // A file included at `profiles` gives its keys as profiles, one of them
    // named `profiles`; a file it includes lists its own.
    let clash = load(&[
        (HOME, "profiles: {include: p.yaml}\na: {include: q.yaml}\n"),
        (
            "/home/user/.config/lh/p.yaml",
            "x: {}\nprofiles: {}\na: {include: q.yaml}\n",
        ),
        ("/home/user/.config/lh/q.yaml", "profiles: {x: {}}\n"),
    ])
    .unwrap();
    let (name, report) = failure(clash.profiles());
    assert_eq!(name, "ProfileNameTaken");
    assert!(
        report.contains("`a/x`") && report.contains("profiles/a/profiles/x"),
        "{report}"
    );
}

const CREW: &str = "/home/user/.config/lh/crew.yaml";

#[test]
fn an_included_file_is_closed_and_takes_what_it_declares() {
    let crew = "inputs: [strong, servers, effort]\n\
        models: {local: {id: small}}\n\
        profiles:\n  lead: {model: strong, effort: effort, mcp: servers/slack, other: models/local, stray: models/strong}\n";
    let root = "models: {strong: {id: big}, local: {id: mine}}\n\
        servers: {slack: {command: [mcp-slack]}}\n\
        crew: {include: crew.yaml, with: {strong: models/strong, servers: servers, effort: high}}\n";
    let tree = load(&[(HOME, root), (CREW, crew)]).unwrap();

    // A record input, a member of a namespace input, and the file's own key.
    assert_eq!(
        named(&tree, "crew/profiles/lead/model").unwrap().1,
        r#"{"id":"big"}"#
    );
    assert_eq!(
        named(&tree, "crew/profiles/lead/mcp").unwrap(),
        (
            "servers/slack".into(),
            r#"{"command":["mcp-slack"]}"#.into()
        )
    );
    assert_eq!(
        named(&tree, "crew/profiles/lead/other").unwrap().1,
        r#"{"id":"small"}"#
    );
    // Nothing is looked up outside the file: the includer's key is not seen.
    assert_eq!(
        failure(named(&tree, "crew/profiles/lead/stray")).0,
        "UnknownName"
    );
    // A plain value: the string that is exactly the input's name.
    assert_eq!(text(&tree, "crew/profiles/lead/effort"), r#""high""#);
}

#[test]
fn with_gives_every_input_and_nothing_else() {
    let crew = "inputs: [strong, servers/slack]\nprofiles: {}\n";
    for (with, ok) in [
        ("{strong: a, servers/slack: {}}", true),
        ("{strong: a}", false),
        ("{strong: a, servers/slack: {}, more: 1}", false),
    ] {
        let root = format!("crew: {{include: crew.yaml, with: {with}}}\n");
        let loaded = load(&[(HOME, &root), (CREW, crew)]);
        match ok {
            true => drop(loaded.unwrap()),
            false => assert_eq!(failure(loaded).0, "InputMismatch", "{with}"),
        }
    }

    // The person's root has nobody to take from.
    assert_eq!(failure(load(&[(HOME, "inputs: [m]\n")])).0, "InputMismatch");
    // An input is not also a key, and no input is inside another.
    let defined = "inputs: [servers/slack]\nservers: {slack: {}}\n";
    let root = "crew: {include: crew.yaml, with: {servers/slack: {}}}\n";
    assert_eq!(
        failure(load(&[(HOME, root), (CREW, defined)])).0,
        "InputDefined"
    );
    let inside = "inputs: [m, m/provider]\n";
    assert_eq!(
        failure(load(&[(HOME, root), (CREW, inside)])).0,
        "InvalidInputs"
    );
}

#[test]
fn the_same_file_included_twice_is_two_trees() {
    let crew = "inputs: [m]\nprofiles: {lead: {model: m}}\n";
    let root = "models: {a: {id: small}, b: {id: big}}\n\
        cheap: &crew {include: crew.yaml, with: {m: models/a}}\n\
        deep: {include: crew.yaml, with: {m: models/b}}\n\
        again: *crew\n";
    let tree = load(&[(HOME, root), (CREW, crew)]).unwrap();

    assert_eq!(
        named(&tree, "cheap/profiles/lead/model").unwrap().0,
        "models/a"
    );
    assert_eq!(
        named(&tree, "deep/profiles/lead/model").unwrap().0,
        "models/b"
    );
    let listed = tree.profiles().unwrap();
    let names: Vec<_> = listed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["cheap/lead", "deep/lead", "again/lead"]);
}

#[test]
fn an_input_is_handed_on_at_each_edge() {
    let root = "models: {company: {id: big}}\nx: {include: b.yaml, with: {m: models/company}}\n";
    let b = "inputs: [m]\ny: {include: c.yaml, with: {m: m}}\n";
    let c = "inputs: [m]\nprofiles: {r: {model: m}}\n";
    let files = [
        (HOME, root),
        ("/home/user/.config/lh/b.yaml", b),
        ("/home/user/.config/lh/c.yaml", c),
    ];
    let tree = load(&files).unwrap();

    assert_eq!(
        named(&tree, "x/y/profiles/r/model").unwrap().0,
        "models/company"
    );
    assert_eq!(tree.profiles().unwrap()[0].0, "x/y/r");

    // Two files that hand each other's inputs around name nothing.
    let root = "a: {include: b.yaml, with: {m: c/m}}\nc: {include: b.yaml, with: {m: a/m}}\n";
    let b = "inputs: [m]\nprofiles: {r: {model: m}}\n";
    let tree = load(&[(HOME, root), ("/home/user/.config/lh/b.yaml", b)]).unwrap();
    assert_eq!(failure(named(&tree, "a/profiles/r/model")).0, "NameCycle");
}

#[test]
fn replace_gives_a_whole_entry_from_the_including_side() {
    let crew = "inputs: [m]\nmodels: {own: {id: small}}\n\
        profiles:\n  lead: {model: m, rules: [lead.md]}\n  reviewer: {model: models/own}\n";
    let root = "models: {a: {id: big}}\nmine: {model: models/a}\n\
        crew:\n  include: crew.yaml\n  with: {m: models/a}\n  replace:\n    \
        profiles/lead: {model: models/a}\n    profiles/reviewer: mine\n";
    let tree = load(&[(HOME, root), (CREW, crew)]).unwrap();

    // No field falls back to the entry it replaced, and its names are the
    // includer's.
    assert_eq!(text(&tree, "crew/profiles/lead"), r#"{"model":"models/a"}"#);
    assert_eq!(
        named(&tree, "crew/profiles/lead/model").unwrap().0,
        "models/a"
    );
    // It keeps its place: listed where the entry it replaced was.
    let listed = tree.profiles().unwrap();
    let ids: Vec<_> = listed
        .iter()
        .map(|(name, found)| (name.as_str(), found.id.as_str()))
        .collect();
    assert_eq!(
        ids,
        [
            ("crew/lead", "crew/profiles/lead"),
            ("crew/reviewer", "mine")
        ]
    );

    for path in [
        "profiles/lead/model",
        "profiles/none",
        "m",
        "deeper/profiles/r",
    ] {
        let root =
            format!("crew: {{include: crew.yaml, with: {{m: x}}, replace: {{{path}: {{}}}}}}\n");
        let crew = format!("{crew}deeper: {{include: c.yaml}}\n");
        let files = [
            (HOME, root.as_str()),
            (CREW, crew.as_str()),
            ("/home/user/.config/lh/c.yaml", "profiles: {r: {}}\n"),
        ];
        assert_eq!(failure(load(&files)).0, "InvalidReplace", "{path}");
    }
}

#[test]
fn an_include_stands_only_at_a_root_key_and_is_data_anywhere_else() {
    let root = "policies:\n  strict: {shell: {include: allow}}\n";
    let tree = load(&[(HOME, root)]).unwrap();
    assert_eq!(
        text(&tree, "policies/strict"),
        r#"{"shell":{"include":"allow"}}"#
    );

    for bad in [
        "{include: [a]}",
        "{include: a.yaml, more: 1}",
        "{include: a.yaml, with: []}",
    ] {
        let root = format!("crew: {bad}\n");
        assert_eq!(failure(load(&[(HOME, &root)])).0, "InvalidInclude", "{bad}");
    }
}

#[test]
fn a_file_that_includes_itself_is_refused_with_the_line() {
    let files = [
        (HOME, "a: {include: a.yaml}\n"),
        (
            "/home/user/.config/lh/a.yaml",
            "x: {}\nb: {include: config.yaml}\n",
        ),
    ];
    let (name, report) = failure(load(&files));
    assert_eq!(name, "IncludeCycle");
    assert!(
        report.contains("line: 2") && report.contains("a.yaml"),
        "{report}"
    );
}

#[test]
fn a_path_is_relative_to_the_file_it_was_written_in() {
    let crew = "inputs: [extra]\n\
        profiles:\n  lead: {rules: [prompts/lead.md, extra], out: ../secret.md}\n\
        more: {include: ../other/config.yaml}\n";
    let root = "crew: {include: ../../../crew, with: {extra: rules/mine.md}}\n\
        own: {include: sub/own.yaml}\n";
    let files = [
        (HOME, root),
        ("/home/crew/config.yaml", crew),
        (
            "/home/user/.config/lh/sub/own.yaml",
            "profiles: {p: {rules: [../shared.md]}}\n",
        ),
    ];
    let path = |tree: &Tree, name: &str| {
        let found = tree.find(name).unwrap().unwrap();
        let items = tree.items(found.at).unwrap();

        items
            .into_iter()
            .map(|at| tree.path(at))
            .collect::<Result<Vec<_>>>()
    };

    // A foreign tree may not reach out, also through a further include.
    assert_eq!(failure(load(&files)).0, "PathEscapes");
    let crew = crew.replace("more: {include: ../other/config.yaml}\n", "");
    let files = [
        files[0],
        ("/home/crew/config.yaml", crew.as_str()),
        files[2],
    ];
    let tree = load(&files).unwrap();

    // What the receiver gave keeps the receiver's base and reach.
    let rules = path(&tree, "crew/profiles/lead/rules").unwrap();
    let expected = [
        "/home/crew/prompts/lead.md",
        "/home/user/.config/lh/rules/mine.md",
    ];
    assert_eq!(rules, expected.map(PathBuf::from));
    let out = tree.find("crew/profiles/lead/out").unwrap().unwrap();
    assert_eq!(failure(tree.path(out.at)).0, "PathEscapes");
    // The person's own files are one tree: a subdirectory reaches its parent.
    let own = path(&tree, "own/profiles/p/rules").unwrap();
    assert_eq!(own, [PathBuf::from("/home/user/.config/lh/shared.md")]);
}

#[test]
fn a_scalar_is_text_until_a_field_asks_and_a_map_keeps_its_order() {
    use std::collections::BTreeMap;

    let root = "a: {id: 1.0, on: no, ok: true, n: 42, f: 0.5, q: 'true', none: null, v: 1e3x}\n\
        b: {z: 1, a: 2, m: 3}\n\
        c: {n: forty, deep: [{ok: maybe}]}\n";
    let tree = load(&[(HOME, root)]).unwrap();
    let at = |path: &str| tree.find(path).unwrap().unwrap().at;

    // A string field takes every scalar as written.
    let texts: BTreeMap<String, String> = tree.typed(at("a")).unwrap();
    assert_eq!(texts["id"], "1.0");
    assert_eq!(
        (
            texts["on"].as_str(),
            texts["ok"].as_str(),
            texts["none"].as_str()
        ),
        ("no", "true", "null")
    );
    // A field that takes any JSON reads the unquoted literals, and only them.
    assert_eq!(
        text(&tree, "a"),
        r#"{"f":0.5,"id":1.0,"n":42,"none":null,"ok":true,"on":"no","q":"true","v":"1e3x"}"#
    );
    // A typed field parses what it asks for, and an optional one may be null.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Model {
        n: u32,
        ok: bool,
        f: f64,
        none: Option<String>,
    }
    let partial = "m: {n: 42, ok: true, f: 2, none: ~}\n";
    let other = load(&[(HOME, partial)]).unwrap();
    let model: Model = other.typed(other.find("m").unwrap().unwrap().at).unwrap();
    assert_eq!(
        (model.n, model.ok, model.f, model.none),
        (42, true, 2.0, None)
    );

    // Written order survives: a policy's rules are ordered.
    struct Keys;
    impl<'de> serde::de::Visitor<'de> for Keys {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Vec<String>, A::Error> {
            let mut keys = Vec::new();
            while let Some((key, _)) = map.next_entry::<String, u8>()? {
                keys.push(key);
            }
            Ok(keys)
        }
    }
    struct Ordered(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Ordered {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            deserializer.deserialize_map(Keys).map(Self)
        }
    }
    assert_eq!(tree.typed::<Ordered>(at("b")).unwrap().0, ["z", "a", "m"]);

    // A mistake names the innermost value: the line and column of `forty`,
    // and of the unknown key.
    let (name, report) = failure(tree.typed::<BTreeMap<String, u32>>(at("c")));
    assert_eq!(name, "InvalidConfig");
    assert!(
        report.contains("line: 3, column 8") && report.contains("forty"),
        "{report}"
    );
    let more = load(&[(HOME, "m: {n: 1, ok: true, f: 1, none: x, more: 2}\n")]).unwrap();
    let (_, report) = failure(more.typed::<Model>(more.find("m").unwrap().unwrap().at));
    assert!(
        report.contains("`more`") && report.contains("column 36"),
        "{report}"
    );
}
