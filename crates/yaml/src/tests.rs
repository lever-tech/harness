use super::{Error, Limits, Mark, Node, Value, read};

fn parse(text: &str) -> Node {
    read(text, &Limits::default()).unwrap()
}

fn scalar(node: &Node) -> (&str, bool) {
    let Value::Scalar { text, plain } = &node.value else {
        panic!("expected a scalar, got {node:?}");
    };
    (text, *plain)
}

fn map(node: &Node) -> &[(Node, Node)] {
    let Value::Map(items) = &node.value else {
        panic!("expected a map, got {node:?}");
    };
    items
}

fn list(node: &Node) -> &[Node] {
    let Value::List(items) = &node.value else {
        panic!("expected a list, got {node:?}");
    };
    items
}

fn field<'a>(node: &'a Node, key: &str) -> &'a Node {
    &map(node)
        .iter()
        .find(|(k, _)| scalar(k).0 == key)
        .unwrap()
        .1
}

fn failure(text: &str, name: &str) -> Error {
    let error = read(text, &Limits::default()).unwrap_err();
    assert_eq!(error.name, name, "{error}");
    assert!(error.mark.line > 0 && error.mark.column > 0);
    assert!(!error.message.is_empty());
    error
}

#[test]
fn untyped_scalars_preserve_text_and_presentation() {
    let node = parse("[no, 1.0, ~, null, '', \"no\", 'it''s', \"a\\n\\u263a\"]");
    let items = list(&node);
    let expected = [
        ("no", true),
        ("1.0", true),
        ("~", true),
        ("null", true),
        ("", false),
        ("no", false),
        ("it's", false),
        ("a\n☺", false),
    ];
    assert_eq!(items.iter().map(scalar).collect::<Vec<_>>(), expected);
    assert_eq!(scalar(field(&parse("missing:\n"), "missing")), ("", true));
}

#[test]
fn block_and_flow_collections_keep_written_order() {
    let block = parse("z:\n  - one\n  - {a: two, b: [three]}\na: {}\n");
    assert_eq!(scalar(&map(&block)[0].0), ("z", true));
    assert_eq!(scalar(&map(&block)[1].0), ("a", true));
    let items = list(field(&block, "z"));
    assert_eq!(scalar(&items[0]), ("one", true));
    assert_eq!(scalar(field(&items[1], "a")), ("two", true));
    assert_eq!(scalar(&list(field(&items[1], "b"))[0]), ("three", true));
    assert!(map(field(&block, "a")).is_empty());
    assert!(list(&parse("[]")).is_empty());
}

#[test]
fn multiline_scalars_have_exact_text() {
    for (source, expected, plain) in [
        ("x: |\n  first\n  second\n", "first\nsecond\n", false),
        ("x: |-\n  first\n\n", "first", false),
        ("x: |+\n  first\n\n", "first\n\n", false),
        (
            "x: >\n  first\n  second\n\n  last\n",
            "first second\nlast\n",
            false,
        ),
        ("x: >-\n  first\n  second\n", "first second", false),
        ("x: |\n\n", "", false),
        ("x: \"first\n  second\"\n", "first second", false),
        ("x: 'first\n  second'\n", "first second", false),
        ("x: first\n  second\n", "first second", true),
    ] {
        assert_eq!(
            scalar(field(&parse(source), "x")),
            (expected, plain),
            "{source}"
        );
    }
}

#[test]
fn documents_and_empty_input() {
    assert_eq!(scalar(&parse("")), ("", true));
    assert_eq!(parse("").mark, Mark { line: 1, column: 1 });
    assert_eq!(scalar(&parse(" \n# comment\n")), ("", true));
    assert_eq!(scalar(&parse("---\n")), ("", true));
    assert_eq!(scalar(&parse("---\nvalue\n...\n")), ("value", true));
    failure("...\n", "NoDocument");
    failure("---\n---\n", "MultipleDocuments");
    failure("one\n---\ntwo\n", "MultipleDocuments");
}

#[test]
fn explicit_tags_are_not_types_or_instructions() {
    for source in [
        "!thing value",
        "!!str value",
        "! value",
        "!!map {}",
        "!!seq []",
        "{!thing key: value}",
        "%TAG !x! tag:example.com,2026:\n--- !x!kind value\n",
    ] {
        failure(source, "ExplicitTag");
    }
}

#[test]
fn scalar_keys_only_and_duplicates_by_text() {
    failure("? [a, b]\n: c\n", "NonScalarKey");
    failure("? {a: b}\n: c\n", "NonScalarKey");
    failure("v: &v [a]\n? *v\n: x\n", "NonScalarKey");
    failure("a: one\na: two\n", "DuplicateKey");
    failure("{a: one, 'a': two}", "DuplicateKey");
    failure("1.0: one\n'1.0': two\n", "DuplicateKey");
    failure("v: &v a\na: one\n*v : two\n", "DuplicateKey");
    assert_eq!(map(&parse("a: {key: one}\nb: {key: two}\n")).len(), 2);
    assert_eq!(map(&parse("{1: a, 1.0: b, no: c, false: d}")).len(), 4);
}

#[test]
fn a_merge_key_puts_a_maps_fields_where_it_stands() {
    let node = parse("base: &base {a: 1, b: 2, c: 3}\nuse: {z: 0, <<: *base, b: mine, y: 9}\n");
    let fields: Vec<_> = map(field(&node, "use"))
        .iter()
        .map(|(key, value)| (scalar(key).0, scalar(value).0, value.mark.line))
        .collect();

    // In place and in the source's order; `b` stays where the map wrote it.
    // A taken field keeps the line it was written on.
    assert_eq!(
        fields,
        [
            ("z", "0", 2),
            ("a", "1", 1),
            ("c", "3", 1),
            ("b", "mine", 2),
            ("y", "9", 2)
        ]
    );
}

#[test]
fn a_merge_key_takes_fields_whole_and_from_the_first_source_that_has_them() {
    let text = "a: &a {x: {deep: 1}, y: a}\nb: &b {y: b, z: b}\n\
                one: {<<: [*a, *b], x: {other: 2}}\ntwo: {<<: *a, <<: *b}\n";
    let node = parse(&text.replace(", <<: *b}", "}"));
    let one = field(&node, "one");

    // Nothing reaches inside a field: `x` is the map's own, without `deep`.
    assert_eq!(map(field(one, "x")).len(), 1);
    assert_eq!(scalar(field(one, "y")).0, "a");
    assert_eq!(scalar(field(one, "z")).0, "b");

    // One merge key a map: several sources are a list.
    assert_eq!(failure(text, "DuplicateKey").mark.line, 4);
}

#[test]
fn a_merged_map_is_a_source_like_any_other() {
    let node = parse("a: &a {x: 1, y: 1}\nb: &b {<<: *a, y: 2}\nc: {<<: *b, z: 3}\n");
    let c: Vec<_> = map(field(&node, "c"))
        .iter()
        .map(|(key, value)| (scalar(key).0, scalar(value).0))
        .collect();
    assert_eq!(c, [("x", "1"), ("y", "2"), ("z", "3")]);

    // The source is not changed by who takes from it.
    assert_eq!(map(field(&node, "a")).len(), 2);
    assert_eq!(scalar(field(field(&node, "a"), "y")).0, "1");
}

#[test]
fn a_merge_key_takes_maps_only_and_is_only_a_plain_key() {
    for text in [
        "<<: text",
        "<<: [{a: 1}, text]",
        "<<: []",
        "a: &a [1]\nb: {<<: *a}",
    ] {
        let error = failure(text, "MergeKey");
        assert!(error.message.contains("<<: *base"), "{error}");
    }
    assert_eq!(
        failure("a: 1\nb:\n  <<: nothing\n", "MergeKey").mark.line,
        3
    );

    let inline = parse("<<: {a: b}");
    assert_eq!(scalar(field(&inline, "a")).0, "b");

    let quoted = parse("{'<<': one, \"other\": two, <<: {'<<': three, more: four}}");
    let keys: Vec<_> = map(&quoted).iter().map(|(key, _)| scalar(key)).collect();
    assert_eq!(keys, [("<<", false), ("other", false), ("more", true)]);
    assert_eq!(scalar(&parse("<<")), ("<<", true));
    assert_eq!(scalar(field(&parse("key: <<"), "key")), ("<<", true));
}

#[test]
fn what_a_merge_key_takes_is_charged_to_the_budgets() {
    let limits = Limits {
        nodes: 17,
        ..Limits::default()
    };
    // Each use is charged its own three nodes and the whole source: six.
    let text = "a: &a {x: 1}\nb: {<<: *a}\nc: {<<: *a}\n";
    assert!(read(text, &limits).is_ok());

    let more = format!("{text}d: {{<<: *a}}\n");
    assert_eq!(read(&more, &limits).unwrap_err().name, "NodeLimit");
}

#[test]
fn syntax_errors_keep_positions_and_display() {
    let error = failure("key: [x, y\n", "Parser");
    assert_eq!(
        error.to_string(),
        format!(
            "line {}, column {}: {}",
            error.mark.line, error.mark.column, error.message,
        )
    );
    assert_eq!(error.mark, Mark { line: 2, column: 1 });
    fn is_error(_: &dyn std::error::Error) {}
    is_error(&error);
}

#[test]
fn tab_after_colon_is_a_visible_known_gap() {
    // Known gap of pinned saphyr-parser 0.3.4: YAML 1.2 permits tabs as
    // separation, but this parser rejects a tab directly after a colon.
    failure("key:\tvalue", "Parser");
}

#[test]
fn marks_are_one_based_on_keys_values_and_unicode_crlf() {
    let node = parse("é: no\r\nmap:\r\n  quoted: 'yes'\r\n  items: [one, two]\r\n");
    assert_eq!(node.mark, Mark { line: 1, column: 1 });
    assert_eq!(map(&node)[0].0.mark, Mark { line: 1, column: 1 });
    assert_eq!(map(&node)[0].1.mark, Mark { line: 1, column: 4 });
    let nested = field(&node, "map");
    assert_eq!(map(nested)[0].0.mark, Mark { line: 3, column: 3 });
    assert_eq!(
        map(nested)[0].1.mark,
        Mark {
            line: 3,
            column: 11
        }
    );
    let items = field(nested, "items");
    assert_eq!(
        items.mark,
        Mark {
            line: 4,
            column: 10
        }
    );
    assert_eq!(
        list(items)[0].mark,
        Mark {
            line: 4,
            column: 11
        }
    );
    assert_eq!(
        list(items)[1].mark,
        Mark {
            line: 4,
            column: 16
        }
    );
}

#[test]
fn aliases_expand_collections_scalars_keys_and_preserve_marks() {
    let node = parse("source: &a {key: [one, 'two']}\ncopy: *a\nagain: [*a, *a]\n");
    let source = field(&node, "source");
    assert_eq!(source, field(&node, "copy"));
    assert_eq!(
        list(field(&node, "again")),
        [source.clone(), source.clone()]
    );
    let key = &map(source)[0].0;
    assert_eq!(key.mark.line, 1);
    assert_eq!(key, &map(field(&node, "copy"))[0].0);
    assert_eq!(scalar(&list(field(source, "key"))[1]), ("two", false));
    let scalar_alias = parse("a: &a 'text'\nb: *a\n");
    assert_eq!(field(&scalar_alias, "a"), field(&scalar_alias, "b"));
    let key_alias = parse("a: &key another\n*key : value\n");
    assert_eq!(scalar(&map(&key_alias)[1].0), ("another", true));
    assert_eq!(map(&key_alias)[1].0.mark, map(&key_alias)[0].1.mark);
}

#[test]
fn aliases_are_real_copies_and_rebinding_keeps_prior_definitions() {
    let mut node = parse("first: &x [one]\ncopy: *x\nsecond: &x [two]\nlast: *x\n");
    let Value::Map(items) = &mut node.value else {
        panic!("map");
    };
    let Value::List(values) = &mut items[1].1.value else {
        panic!("list");
    };
    let Value::Scalar { text, .. } = &mut values[0].value else {
        panic!("scalar");
    };
    text.push_str(" changed");
    assert_eq!(scalar(&list(&items[0].1)[0]), ("one", true));
    assert_eq!(scalar(&list(&items[1].1)[0]), ("one changed", true));
    assert_eq!(items[2].1, items[3].1);
    assert_ne!(items[0].1, items[2].1);
}

#[test]
fn unknown_and_recursive_aliases_have_distinct_errors() {
    let unknown = failure("a: *missing\n", "UnknownAnchor");
    assert!(unknown.message.contains("before"));
    assert_eq!(unknown.mark, Mark { line: 1, column: 4 });
    failure("a: *later\nb: &later value\n", "UnknownAnchor");
    failure("a: &a [*a]\n", "RecursiveAlias");
    failure("a: &a {b: &b [*a]}\n", "RecursiveAlias");
    assert!(read("a: &a []\nb: *a\n", &Limits::default()).is_ok());
}

#[test]
fn bytes_limit_at_boundary_and_one_over() {
    let limits = Limits {
        bytes: 2,
        ..Limits::default()
    };
    assert!(read("é", &limits).is_ok());
    let error = read("éx", &limits).unwrap_err();
    assert_eq!(error.name, "ByteLimit");
    assert!(error.message.contains('2'));
    assert!(
        read(
            "",
            &Limits {
                bytes: 0,
                ..limits.clone()
            }
        )
        .is_ok()
    );
    assert_eq!(
        read("x", &Limits { bytes: 0, ..limits }).unwrap_err().name,
        "ByteLimit"
    );
}

#[test]
fn node_limit_counts_keys_and_expanded_aliases() {
    for (text, nodes) in [("x", 1), ("{a: [x, y]}", 5), ("a: &a [x, y]\nb: *a\n", 9)] {
        let limits = Limits {
            nodes,
            ..Limits::default()
        };
        assert!(read(text, &limits).is_ok(), "{text}");
        let error = read(
            text,
            &Limits {
                nodes: nodes - 1,
                ..limits
            },
        )
        .unwrap_err();
        assert_eq!(error.name, "NodeLimit");
        assert!(error.message.contains(&(nodes - 1).to_string()));
    }
    assert_eq!(
        read(
            "",
            &Limits {
                nodes: 0,
                ..Limits::default()
            }
        )
        .unwrap_err()
        .name,
        "NodeLimit"
    );
}

#[test]
fn depth_limit_counts_keys_and_depth_of_copied_subtrees() {
    for (text, depth) in [("x", 1), ("{a: [x]}", 3), ("a: &a [x]\nb: [[*a]]\n", 5)] {
        let limits = Limits {
            depth,
            ..Limits::default()
        };
        assert!(read(text, &limits).is_ok(), "{text}");
        let error = read(
            text,
            &Limits {
                depth: depth - 1,
                ..limits
            },
        )
        .unwrap_err();
        assert_eq!(error.name, "DepthLimit");
        assert!(error.message.contains(&(depth - 1).to_string()));
    }
    let exact = format!("{}x{}", "[".repeat(63), "]".repeat(63));
    assert!(read(&exact, &Limits::default()).is_ok());
    let over = format!("[{exact}]");
    assert_eq!(
        read(&over, &Limits::default()).unwrap_err().name,
        "DepthLimit"
    );
}

#[test]
fn alias_bomb_is_refused_before_any_expansion_tree_is_built() {
    let mut text = String::from("a: &a [x,x,x,x,x,x,x,x,x]\n");
    for (previous, current) in ('a'..'l').zip('b'..'m') {
        let copies = vec![format!("*{previous}"); 9].join(",");
        text.push_str(&format!("{current}: &{current} [{copies}]\n"));
    }
    let error = read(&text, &Limits::default()).unwrap_err();
    assert_eq!(error.name, "NodeLimit");
    assert!(error.message.contains("100000"));
    // Rejection happens in the fifth generation, not after visiting later
    // anchors or allocating their exponentially large copies. No timing test.
    assert!(error.mark.line <= 6);
}

#[test]
fn realistic_three_hundred_line_configuration() {
    let source = include_str!("fixtures/config.yaml");
    assert_eq!(source.lines().count(), 300);
    let node = parse(source);
    let profiles = field(&node, "profiles");
    assert_eq!(map(profiles).len(), 8);
    assert_eq!(list(field(&node, "include")).len(), 2);
    assert_eq!(scalar(field(&node, "default")), ("agent-0", true));
    for index in 0..8 {
        let profile = field(profiles, &format!("agent-{index}"));
        assert_eq!(scalar(field(profile, "model")), ("example-model", false));
        assert_eq!(list(field(profile, "rules")).len(), 2);
        assert_eq!(list(field(profile, "agents")).len(), 2);
        assert_eq!(
            scalar(field(profile, "instructions")),
            ("Inspect the change.\nReport the evidence.\n", false)
        );
        assert_eq!(
            scalar(field(profile, "description")),
            ("A careful agent that preserves evidence.", false)
        );
        assert_eq!(
            scalar(field(field(profile, "extra_body"), "enabled")),
            ("true", true)
        );
    }
}

#[test]
fn defaults_and_large_boundaries_are_exact() {
    let limits = Limits::default();
    assert_eq!(
        limits,
        Limits {
            bytes: 1_048_576,
            nodes: 100_000,
            depth: 64
        }
    );
    let exact = "x".repeat(limits.bytes);
    assert_eq!(
        scalar(&read(&exact, &limits).unwrap()).0.len(),
        limits.bytes
    );
    assert_eq!(read(&(exact + "x"), &limits).unwrap_err().name, "ByteLimit");

    let exact = "- x\n".repeat(limits.nodes - 1);
    assert_eq!(
        list(&read(&exact, &limits).unwrap()).len(),
        limits.nodes - 1
    );
    let over = exact + "- x\n";
    assert_eq!(read(&over, &limits).unwrap_err().name, "NodeLimit");
}

#[test]
fn positions_never_silently_wrap_the_public_mark() {
    let maximum = u32::MAX as usize;
    assert_eq!(
        super::position(maximum, maximum).unwrap(),
        Mark {
            line: u32::MAX,
            column: u32::MAX
        }
    );
    if let Some(over) = maximum.checked_add(1) {
        assert_eq!(super::position(over, 1).unwrap_err().name, "PositionLimit");
        assert_eq!(super::position(1, over).unwrap_err().name, "PositionLimit");
    }
}
