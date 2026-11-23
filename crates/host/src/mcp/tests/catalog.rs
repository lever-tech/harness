use super::*;

#[test]
fn a_schema_past_the_limit_is_dropped_and_described_as_such() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_BIG_SCHEMA", "1")]);
    let catalog = fake
        .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
        .unwrap();
    let big = (catalog.tools.iter())
        .find(|tool| tool.name == "big")
        .expect("a tool is listed whatever its schema");
    assert!(big.schema_dropped);
    assert_eq!(big.input_schema, json!({}));
    assert!(
        big.output_schema.is_none(),
        "300 KiB is past the schema limit"
    );
    let described = describe(big);
    assert!(described.contains("too large to show"), "{described}");
    assert!(!described.contains("output:"), "{described}");
    assert!(
        listing(catalog.tools.iter(), 0).contains("big: "),
        "still listed"
    );
}

#[test]
fn a_catalog_keeps_its_byte_limit_and_says_how_many_it_dropped() {
    let (mut catalog, mut kept, mut dropped) = (Vec::new(), 0, 0);
    let held = |tool: &Tool| {
        let schema = tool.output_schema.as_ref().map_or(0, size);
        tool.description.len() + size(&tool.input_schema) + schema
    };
    for n in 0..600 {
        retain(
            &mut catalog,
            (&mut kept, &mut dropped),
            Tool {
                name: format!("t{n}"),
                description: "d".repeat(DESCRIPTION_LIMIT),
                input_schema: json!({"type": "object"}),
                output_schema: None,
                schema_dropped: false,
            },
        );
    }
    // The catalog's own bytes, summed, say what it holds: not the
    // counter `retain` keeps.
    let bytes: usize = catalog.iter().map(held).sum();
    assert!(bytes <= CATALOG_LIMIT, "{bytes} > {CATALOG_LIMIT}");
    assert!(
        bytes + held(&catalog[0]) > CATALOG_LIMIT,
        "it stopped at {bytes}"
    );
    assert_eq!(catalog.len() + dropped, 600);
    let said = format!("… {dropped} more tools were too large to keep\n");
    let words = listing(catalog.iter(), dropped);
    assert!(words.contains(&said), "{words}");
    // One tool left out is one tool.
    assert!(listing(std::iter::empty(), 1).contains("… 1 more tool was too large to keep"));
}

#[test]
fn a_catalog_past_its_limit_keeps_names_and_says_how_many_it_left_out() {
    let fake = fixture("2025-06-18");
    // 600 tools of 16 KiB each: 9.4 MiB of one line, under the 16 MiB
    // limit, and twice what the catalog keeps.
    let launch = fake.with(&[("LH_TEST_MCP_LIST", "1,600"), ("LH_TEST_MCP_FAT", "1")]);
    let catalog = fake
        .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
        .unwrap();
    // 9.4 MiB of descriptions do not fit in four.
    assert!(catalog.dropped > 0, "{catalog:?}");
    assert_eq!(catalog.tools.len() + catalog.dropped, 600);
    let held: usize = (catalog.tools.iter())
        .map(|tool| tool.description.len() + size(&tool.input_schema))
        .sum();
    assert!(held <= CATALOG_LIMIT, "{held} > {CATALOG_LIMIT}");
    // Each description was cut where lh keeps it, and says so.
    let kept = &catalog.tools[0];
    assert_eq!(kept.description.len(), DESCRIPTION_LIMIT + "…".len());
    assert!(kept.description.ends_with('…'), "{}", kept.description);
    // The names it kept are listed, and the rest are counted.
    let words = listing(catalog.tools.iter(), catalog.dropped);
    assert!(words.starts_with("t0_0: d\n"), "{}", &words[..64]);
    let said = format!("… {} more tools were too large to keep", catalog.dropped);
    assert!(words.contains(&said), "{said}");
}

#[test]
fn a_description_is_cut_at_a_character_boundary_and_a_schema_is_counted() {
    assert_eq!(cut("abc".into(), 8), "abc");
    // Five bytes end inside the third `é`: the cut backs up to four.
    let cut_text = cut("ééé".into(), 5);
    assert_eq!(cut_text, "éé…");
    assert_eq!(size(&json!({"a": 1})), 7);
    assert_eq!(size(&json!({})), 2);
}

#[test]
fn a_signature_says_what_a_schema_says_in_one_line() {
    let one = |properties: Value, required: Value| {
        signature(&json!({"type": "object", "properties": properties, "required": required}))
    };
    assert_eq!(
        one(json!({"query": {"type": "string"}}), json!(["query"])).unwrap(),
        "{query: string}"
    );
    assert_eq!(
        one(json!({"limit": {"type": "number"}}), json!([])).unwrap(),
        "{limit?: number}"
    );
    assert_eq!(
        one(json!({"kind": {"enum": ["a", "b"]}}), json!([])).unwrap(),
        r#"{kind?: "a" | "b"}"#
    );
    assert_eq!(
        one(
            json!({"tags": {"type": "array", "items": {"type": "string"}}}),
            json!([])
        )
        .unwrap(),
        "{tags?: string[]}"
    );
    assert_eq!(
        one(json!({"filter": {"type": "object"}}), json!([])).unwrap(),
        "{filter?: { … }}"
    );
    // A format narrows a scalar: what `date-time` allows, plain `string`
    // does not say.
    assert_eq!(
        one(
            json!({"after": {"type": "string", "format": "date-time"}}),
            json!([])
        )
        .unwrap(),
        "{after?: string(date-time)}"
    );
    assert_eq!(signature(&json!({"type": "object"})).unwrap(), "{}");
    assert_eq!(
        signature(&json!({"type": "object", "additionalProperties": false})).unwrap(),
        "{} closed"
    );
    // A six-property schema reads in at most a third of the pretty JSON
    // `describe` printed before this: one line, not one field per line.
    let six = json!({"type": "object", "properties": {
        "query": {"type": "string", "description": "What to look for."},
        "limit": {"type": "number", "description": "How many to give."},
        "kind": {"enum": ["a", "b"], "description": "Which kind."},
        "tags": {"type": "array", "items": {"type": "string"},
            "description": "Tags to narrow by."},
        "filter": {"type": "object", "description": "A filter to apply."},
        "after": {"type": "string", "format": "date-time",
            "description": "Only those after this."},
    }, "required": ["query"]});
    let pretty = serde_json::to_string_pretty(&six).unwrap().len();
    let line = signature(&six).unwrap();
    assert!(line.len() * 3 <= pretty, "{} vs {pretty}", line.len());
    assert!(line.contains("after?: string(date-time)"), "{line}");
    // What one line cannot show falls back to JSON, never to a guess.
    assert_eq!(signature(&json!({"$ref": "#/$defs/x"})), None);
    // Arguments are one object: a schema that says otherwise is no
    // signature, and must not read as "no arguments".
    assert_eq!(signature(&json!({"type": "array"})), None);
    assert_eq!(signature(&json!({"type": "string"})), None);
    assert_eq!(signature(&json!({"type": ["null", "string"]})), None);
    let nullable = json!({"type": ["object", "null"], "properties": {"a": {"type": "string"}}});
    assert_eq!(signature(&nullable), Some("{a?: string}".into()));
    // An object beside another type cannot be drawn as one: the other
    // type would vanish from the line.
    assert_eq!(
        signature(&json!({"type": ["string", "object"], "properties": {"a": {"type": "string"}}})),
        None
    );
    assert_eq!(
        signature(&json!({"type": "object", "properties": {"a": {}}})),
        None
    );
    let dropped = Tool {
        name: "big".into(),
        description: String::new(),
        input_schema: json!({}),
        output_schema: None,
        schema_dropped: true,
    };
    assert!(describe(&dropped).contains("too large to show"));
}

#[test]
fn a_signature_handles_unions_and_bounded_inline_objects() {
    let one = |properties: Value, required: Value| {
        signature(&json!({"type": "object", "properties": properties, "required": required}))
    };
    // FastMCP / Pydantic / Zod nullable fields via anyOf / oneOf.
    assert_eq!(
        one(
            json!({
                "cursor": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "after": {"anyOf": [{"type": "string", "format": "date-time"}, {"type": "null"}]},
                "id": {"oneOf": [{"type": "integer"}, {"type": "string"}]}
            }),
            json!(["id"])
        )
        .unwrap(),
        "{after?: string(date-time) | null, cursor?: string | null, id: integer | string}"
    );
    // Array of union wraps the element type for clarity.
    assert_eq!(
        one(
            json!({"items": {"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "number"}]}}}),
            json!([])
        )
        .unwrap(),
        "{items?: (string | number)[]}"
    );
    // Inline objects expand up to depth 2 and 6 fields; deeper or wider collapse to `{ … }`.
    assert_eq!(
        one(
            json!({
                "filter": {
                    "type": "object",
                    "properties": {
                        "range": {
                            "type": "object",
                            "properties": {
                                "from": {"type": "string"},
                                "deeper": {
                                    "type": "object",
                                    "properties": {"x": {"type": "number"}}
                                }
                            },
                            "required": ["from"]
                        }
                    },
                    "required": ["range"],
                    "additionalProperties": false
                }
            }),
            json!([])
        )
        .unwrap(),
        "{filter?: {range: {deeper?: { … }, from: string}} closed}"
    );
    // 6 inline fields expand; 7 collapse to `{ … }`.
    let six_fields = json!({
        "a": {"type": "string"}, "b": {"type": "string"}, "c": {"type": "string"},
        "d": {"type": "string"}, "e": {"type": "string"}, "f": {"type": "string"}
    });
    assert!(
        one(
            json!({"obj": {"type": "object", "properties": six_fields}}),
            json!([])
        )
        .unwrap()
        .contains("f?: string")
    );
    let seven_fields = json!({
        "a": {"type": "string"}, "b": {"type": "string"}, "c": {"type": "string"},
        "d": {"type": "string"}, "e": {"type": "string"}, "f": {"type": "string"},
        "g": {"type": "string"}
    });
    assert_eq!(
        one(
            json!({"obj": {"type": "object", "properties": seven_fields}}),
            json!([])
        )
        .unwrap(),
        "{obj?: { … }}"
    );
    // Array of inline objects and nullable inline object.
    assert_eq!(
        one(
            json!({
                "rows": {"type": "array", "items": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}},
                "meta": {"anyOf": [{"type": "object", "properties": {"tag": {"type": "string"}}}, {"type": "null"}]}
            }),
            json!([])
        )
        .unwrap(),
        "{meta?: {tag?: string} | null, rows?: {id: string}[]}"
    );
    // Bounds and unspoken combinations still fall back to JSON (`None`).
    let six_branches: Vec<Value> = (0..6).map(|i| json!({"const": i})).collect();
    assert!(one(json!({"x": {"anyOf": six_branches}}), json!([])).is_some());
    let seven_branches: Vec<Value> = (0..7).map(|i| json!({"const": i})).collect();
    assert_eq!(
        one(json!({"x": {"anyOf": seven_branches}}), json!([])),
        None
    );
    assert_eq!(one(json!({"x": {"anyOf": []}}), json!([])), None);
    assert_eq!(
        one(
            json!({"x": {"type": "string", "anyOf": [{"type": "string"}]}}),
            json!([])
        ),
        None
    );
    assert_eq!(
        one(
            json!({"x": {"anyOf": [{"type": "string"}], "oneOf": [{"type": "number"}]}}),
            json!([])
        ),
        None
    );
    assert_eq!(
        signature(&json!({"anyOf": [{"type": "object"}, {"type": "null"}]})),
        None
    );
    // Inline object with an unspoken `$ref` child falls back to JSON, never hiding it.
    assert_eq!(
        one(
            json!({"obj": {"type": "object", "properties": {"bad": {"$ref": "#/$defs/x"}}}}),
            json!([])
        ),
        None
    );
    // Deeply nested arrays hit the recursion cap cleanly.
    let mut nested = json!({"type": "string"});
    for _ in 0..12 {
        nested = json!({"type": "array", "items": nested});
    }
    assert_eq!(one(json!({"deep": nested}), json!([])), None);
}

#[test]
fn a_signature_groups_arrays_structurally_bounds_width_and_handles_empty_closed_objects() {
    let one = |properties: Value, required: Value| {
        signature(&json!({"type": "object", "properties": properties, "required": required}))
    };
    // Finding #1: array of inline object containing a union does NOT get spurious parens;
    // array of const string containing " | " does NOT get spurious parens;
    // array of closed inline object DOES get parens.
    assert_eq!(
        one(
            json!({
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "a": {"anyOf": [{"type": "string"}, {"type": "null"}]}
                        }
                    }
                },
                "lit": {"type": "array", "items": {"const": "a | b"}},
                "closed_items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {"id": {"type": "string"}},
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }
            }),
            json!([])
        )
        .unwrap(),
        r#"{closed_items?: ({id: string} closed)[], items?: {a?: string | null}[], lit?: "a | b"[]}"#
    );
    // Finding #2: sibling constraints (required, additionalProperties, format) on anyOf/oneOf fall back to None.
    assert_eq!(
        one(
            json!({"x": {"required": ["id"], "oneOf": [{"type": "object"}, {"type": "null"}]}}),
            json!([])
        ),
        None
    );
    assert_eq!(
        one(
            json!({"x": {"additionalProperties": false, "anyOf": [{"type": "object"}]}}),
            json!([])
        ),
        None
    );
    assert_eq!(
        one(
            json!({"x": {"format": "date-time", "anyOf": [{"type": "string"}, {"type": "null"}]}}),
            json!([])
        ),
        None
    );
    // Finding #4: empty closed inline object renders as `{} closed`, not `{ … }`.
    assert_eq!(
        one(
            json!({
                "unit": {"anyOf": [
                    {"type": "object", "properties": {}, "additionalProperties": false},
                    {"type": "string"}
                ]}
            }),
            json!([])
        )
        .unwrap(),
        "{unit?: {} closed | string}"
    );
    // Finding #3: node budget caps wide nested unions / inline objects.
    let leaf = json!({"type": "object", "properties": {
        "a": {"type": "string"}, "b": {"type": "string"}, "c": {"type": "string"},
        "d": {"type": "string"}, "e": {"type": "string"}, "f": {"type": "string"}
    }});
    let wide = json!({"anyOf": [leaf, leaf, leaf, leaf, leaf, leaf]});
    let wide_union_of_unions = json!({"anyOf": [wide, wide, wide, wide, wide, wide]});
    assert_eq!(one(json!({"huge": wide_union_of_unions}), json!([])), None);
    // Finding #3: byte-length cap bounds oversized signatures.
    let huge_const = "x".repeat(5000);
    assert_eq!(one(json!({"big": {"const": huge_const}}), json!([])), None);
}
