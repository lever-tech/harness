//! Routing algorithms and synthetic fixtures retained from the owner branch.
use super::*;
use serde_json::json;

#[test]
fn annotation_locations_types_duplicates_and_sentinel_encoding_are_strict() {
    for schema in [
        json!({"x-mcp-header":"Root","type":"string"}),
        json!({"properties":{"x":{"type":"number","x-mcp-header":"X"}}}),
        json!({"properties":{"x":{"type":["string","null"],"x-mcp-header":"X"}}}),
        json!({"properties":{"x":{"type":"string","x-mcp-header":"bad name"}}}),
        json!({"properties":{"x":{"type":"string","x-mcp-header":""}}}),
        json!({"properties":{"x":{"type":"string","x-mcp-header":true}}}),
        json!({"properties":{"x":{"type":"string","x-mcp-header":"A"},"y":{"type":"boolean","x-mcp-header":"a"}}}),
        json!({"properties":{"x":{"items":{"type":"string","x-mcp-header":"X"}}}}),
        json!({"allOf":[{"properties":{"x":{"type":"string","x-mcp-header":"X"}}}]}),
        json!({"$defs":{"x":{"type":"string","x-mcp-header":"X"}}}),
    ] {
        assert!(annotations(&schema).is_err(), "{schema}");
    }
    let schema = json!({"properties":{"n":{"type":"integer","x-mcp-header":"N"},"b":{"type":"boolean","x-mcp-header":"B"}}});
    let routes = annotations(&schema).unwrap();
    assert_eq!(
        parameter_headers(&routes, json!({"n":null,"b":false}).as_object().unwrap()).unwrap(),
        [("mcp-param-B".into(), "false".into())]
    );
    assert!(
        parameter_headers(
            &routes,
            json!({"n":9007199254740992u64}).as_object().unwrap()
        )
        .is_err()
    );
    assert!(parameter_headers(&routes, json!({"n":1.5}).as_object().unwrap()).is_err());
    for number in ["42.0", "4.2e1"] {
        let args = serde_json::from_str::<Value>(&format!("{{\"n\":{number}}}")).unwrap();
        assert_eq!(
            parameter_headers(&routes, args.as_object().unwrap()).unwrap(),
            [("mcp-param-N".into(), "42".into())]
        );
    }
    for text in [" padded ", "line\nnext", "世界", "=?base64?literal?=", "\t"] {
        assert_eq!(
            header_value(text),
            format!("=?base64?{}?=", base64::standard(text.as_bytes()))
        );
    }
    assert_eq!(header_value("plain"), "plain");
}
#[test]
fn annotation_looking_instance_data_is_not_a_schema_location() {
    let data = json!({"x-mcp-header":true,"properties":{"x":{"type":"string","x-mcp-header":"unreachable"}}});
    let schema = json!({
        "type":"object",
        "default":data,
        "examples":[data],
        "const":data,
        "enum":[data],
        "x-vendor":data,
        "properties":{
            "x-mcp-header":{"type":"string","default":{"x-mcp-header":"ordinary-data"}},
            "nested":{"properties":{"region":{
                "type":"string","x-mcp-header":"Region",
                "default":data,"examples":[data],"const":data,"enum":[data],"x-vendor":data
            }}}
        },
        "$defs":{"x-mcp-header":{"type":"string","default":data}},
        "dependencies":{"nested":["x-mcp-header"]}
    });
    let routes = annotations(&schema).unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].path, ["nested", "region"]);
    assert_eq!(routes[0].name, "Region");
    assert_eq!(
        parameter_headers(
            &routes,
            json!({"nested":{"region":"west"},"x-mcp-header":"ordinary-data"})
                .as_object()
                .unwrap()
        )
        .unwrap(),
        [("mcp-param-Region".into(), "west".into())]
    );
}
#[test]
fn real_annotations_in_unsupported_schema_locations_and_malformed_schemas_are_rejected() {
    let annotation = json!({"type":"string","x-mcp-header":"Route"});
    for key in [
        "$defs",
        "definitions",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
    ] {
        assert!(
            annotations(&json!({key:{"x":annotation}})).is_err(),
            "{key}"
        );
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems", "items"] {
        assert!(annotations(&json!({key:[annotation]})).is_err(), "{key}");
    }
    for key in [
        "items",
        "additionalItems",
        "additionalProperties",
        "contains",
        "unevaluatedItems",
        "unevaluatedProperties",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        assert!(annotations(&json!({key:annotation})).is_err(), "{key}");
        // A properties path below any unsupported applicator remains unreachable.
        assert!(
            annotations(&json!({key:{"properties":{"x":annotation}}})).is_err(),
            "{key}"
        );
    }
    for schema in [
        json!({"properties":[]}),
        json!({"properties":{"x":"not a schema"}}),
        json!({"allOf":{"type":"string","x-mcp-header":"Route"}}),
        json!({"anyOf":[null]}),
        json!({"$defs":[annotation]}),
        json!({"items":"not a schema"}),
        json!({"dependencies":{"x":[annotation]}}),
        json!({"properties":{"x":{"type":"string","x-mcp-header":{"default":"Route"}}}}),
    ] {
        assert!(annotations(&schema).is_err(), "{schema}");
    }
}
#[test]
fn schema_walk_is_bounded_by_nodes_and_depth_without_inspecting_instance_data() {
    let properties: Map<String, Value> = (0..65535)
        .map(|n| (format!("p{n}"), Value::Bool(true)))
        .collect();
    let mut schema = json!({"properties":properties});
    assert!(annotations(&schema).is_ok());
    schema["properties"]["one-too-many"] = Value::Bool(true);
    assert!(
        matches!(annotations(&schema), Err(Failure::Failed(why)) if why == "MCP: schema traversal limit")
    );
    let mut schema = Value::Bool(true);
    for _ in 0..127 {
        schema = json!({"not":schema});
    }
    assert!(annotations(&schema).is_ok());
    assert!(
        matches!(annotations(&json!({"not":schema})), Err(Failure::Failed(why)) if why == "MCP: schema traversal limit")
    );
    assert!(annotations(&json!({"default":vec![json!({"x-mcp-header":true}); 65536]})).is_ok());
}

#[test]
fn retained_paths_have_an_aggregate_allocation_budget() {
    let children: Map<String, Value> = (0..100)
        .map(|n| {
            (
                format!("p{n}"),
                json!({"type":"string","x-mcp-header":format!("H{n}")}),
            )
        })
        .collect();
    let schema = json!({"properties":{"x".repeat(65536):{"properties":children}}});
    assert!(
        matches!(annotations(&schema), Err(Failure::Failed(why)) if why == "MCP: routing allocation limit")
    );
}
