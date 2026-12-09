//! Wire bytes, program values and model views stay distinct.
use super::*;
use lh_core::value::{Kind, Ref};
use lh_host::objects::Objects;

fn fixture(raw: &str) -> Fixture {
    Fixture::new(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", raw)],
        false,
    )
}

fn bytes(fixture: &Fixture, value: &Ref) -> Vec<u8> {
    let objects = Objects::open(fixture.root.path()).unwrap();
    objects.verify(value).unwrap();
    fs::read(objects.path(&value.id)).unwrap()
}

#[test]
fn structured_bytes_are_exact_even_with_large_numbers_and_text() {
    let structured = "{ \"z\":12345678901234567890123,  \"a\" : [1, 2] }";
    let raw = format!(
        r#"{{"content":[{{"type":"text","text":"for the model"}}],"structuredContent":{structured},"_meta":{{"ignored":true}}}}"#
    );
    let mut fixture = fixture(&raw);
    let message = fixture.run(json!({"tool":"echo", "arguments":{}}));
    let result = message.result.as_ref().unwrap();
    let value = result.value.as_ref().unwrap();
    assert_eq!(value.kind, Kind::Json);
    assert_eq!(bytes(&fixture, value), structured.as_bytes());
    assert_eq!(bytes(&fixture, &result.parts[0].value), b"for the model");
    let text = message.content.as_deref().unwrap();
    assert!(
        text.contains("for the model\n[structured content: 46 bytes; in \"0\"]"),
        "{text}"
    );
}

#[test]
fn structured_only_is_pretty_but_stored_exactly() {
    let mut fixture = fixture(r#"{"structuredContent": { "n" : 1 }}"#);
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    let result = message.result.as_ref().unwrap();
    assert_eq!(
        bytes(&fixture, result.value.as_ref().unwrap()),
        b"{ \"n\" : 1 }"
    );
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("{\n  \"n\": 1\n}")
    );
    assert!(result.parts.is_empty());
}

#[test]
fn two_text_blocks_form_one_value_and_two_parts_including_empty_text() {
    let mut fixture =
        fixture(r#"{"content":[{"type":"text","text":"\nfirst"},{"type":"text","text":""}]}"#);
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    let result = message.result.as_ref().unwrap();
    assert_eq!(
        bytes(&fixture, result.value.as_ref().unwrap()),
        b"\nfirst\n"
    );
    assert_eq!(result.parts.len(), 2);
    assert_eq!(bytes(&fixture, &result.parts[0].value), b"\nfirst");
    assert_eq!(bytes(&fixture, &result.parts[1].value), b"");
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .ends_with("\n\n\nfirst\n")
    );
}

#[test]
fn image_audio_and_resources_keep_decoded_bytes_and_media() {
    let mut fixture = fixture(
        r#"{"content":[{"type":"image","data":"+/8=","mimeType":"image/png"},{"type":"audio","data":"aGk=","mimeType":"audio/wav"},{"type":"resource","resource":{"text":"embedded","mimeType":"text/plain"}},{"type":"resource","resource":{"blob":"AA==","mimeType":"application/octet-stream"}}]}"#,
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    let result = message.result.as_ref().unwrap();
    assert!(result.value.is_none());
    for (part, (expected, media)) in result.parts.iter().zip([
        (&[251, 255][..], "image/png"),
        (&b"hi"[..], "audio/wav"),
        (&b"embedded"[..], "text/plain"),
        (&[0][..], "application/octet-stream"),
    ]) {
        assert_eq!(part.value.kind, Kind::Bytes);
        assert_eq!(part.value.media.as_deref(), Some(media));
        assert_eq!(bytes(&fixture, &part.value), expected);
    }
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("[\"0/0\": image, image/png, 2 bytes]")
    );
}

#[test]
fn bad_base64_unknown_blocks_and_resource_links_keep_original_json() {
    let blocks = [
        r#"{ "type":"image", "data":"Zh==", "mimeType":"image/png" }"#,
        r#"{"type":"resource_link", "uri":"file:///x"}"#,
        r#"{ "type":"future", "n":12345678901234567890123 }"#,
    ];
    let mut fixture = fixture(&format!(r#"{{"content":[{}]}}"#, blocks.join(",")));
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    for (part, original) in message.result.as_ref().unwrap().parts.iter().zip(blocks) {
        assert_eq!(part.value.kind, Kind::Json);
        assert_eq!(bytes(&fixture, &part.value), original.as_bytes());
    }
}

#[test]
fn eighteen_blocks_keep_sixteen_and_report_the_rest() {
    let blocks: Vec<_> = (0..18)
        .map(|_| json!({"type":"image","data":"AA==","mimeType":"image/png"}))
        .collect();
    let mut fixture = fixture(&json!({"content":blocks}).to_string());
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    assert_eq!(message.result.as_ref().unwrap().parts.len(), 16);
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .ends_with("[2 more blocks were not kept]")
    );
}

#[test]
fn error_results_keep_values_and_parts() {
    let mut fixture = fixture(
        r#"{"content":[{"type":"text","text":"failed answer"}],"structuredContent":{"error":1},"isError":true}"#,
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    let result = message.result.as_ref().unwrap();
    assert_eq!(result.exit_code, Some(1));
    assert_eq!(
        bytes(&fixture, result.value.as_ref().unwrap()),
        b"{\"error\":1}"
    );
    assert_eq!(bytes(&fixture, &result.parts[0].value), b"failed answer");
}

#[test]
fn stored_structured_value_is_the_exact_input_of_a_later_shell() {
    use lh_core::{tool::ShellCall, value::Load};
    let mut fixture = fixture(r#"{"structuredContent": { "n" : 12345678901234567890123 }}"#);
    let message = fixture.run(json!({"tool":"echo","arguments":{},"store":"json"}));
    let result = message.result.as_ref().unwrap();
    let value = result.value.as_ref().unwrap().clone();
    let text = message.content.as_deref().unwrap();
    assert_eq!(text, "exit 0\nstored as \"json\": 33 bytes, 0 lines");
    let back = fixture.actor.handle();
    let grant = fixture.actor.machine().state().grant().unwrap().clone();
    fixture.actor.workers().run(
        Job {
            grant,
            request: ToolRequest::Shell(ShellCall {
                tool_call_id: "loaded".into(),
                name: "shell".into(),
                command: Some("cat".into()),
                shell: Argv::read("/bin/sh\n-c").unwrap(),
                cwd: None,
                input: lh_core::argv::InputMode::Arg,
                env: std::collections::BTreeMap::new(),
                timeout: 10,
                max_timeout: 86_400,
                view: false,
                load: Some("json".into()),
                store: None,
                output_bytes: 32768,
            }),
            ordinal: 1,
            loads: vec![Load {
                slot: "stdin".into(),
                name: "json".into(),
                value: value.clone(),
            }],
        },
        back,
    );
    let loaded = fixture.finish("loaded").unwrap();
    assert_eq!(
        loaded.result.as_ref().unwrap().value.as_ref().unwrap().id,
        value.id
    );
    assert_eq!(
        bytes(&fixture, &value),
        b"{ \"n\" : 12345678901234567890123 }"
    );
}

#[test]
fn no_content_has_no_value_but_an_empty_text_block_is_a_value() {
    let mut empty = fixture(r#"{"content":[],"_meta":{"ignored":true}}"#);
    let message = empty.run(json!({"tool":"echo","arguments":{},"store":"nothing"}));
    let result = message.result.as_ref().unwrap();
    assert!(result.value.is_none());
    assert!(result.parts.is_empty());
    assert!(!message.content.as_deref().unwrap().contains("stored as"));

    let mut text = fixture(r#"{"content":[{"type":"text","text":""}]}"#);
    let message = text.run(json!({"tool":"echo","arguments":{}}));
    let value = message.result.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(value.bytes, 0);
    assert_eq!(bytes(&text, value), b"");
}

#[test]
fn stored_structured_only_shows_the_summary() {
    let mut fixture = fixture(r#"{"structuredContent":{"n":1}}"#);
    let message = fixture.run(json!({"tool":"echo","arguments":{},"store":"saved"}));
    assert_eq!(
        message.content.as_deref(),
        Some("exit 0\nstored as \"saved\": 7 bytes, 0 lines")
    );
}

#[test]
fn stored_structured_text_and_image_shows_only_the_summary_and_image() {
    let mut fixture = fixture(
        r#"{"structuredContent":{"n":1},"content":[{"type":"text","text":"for the model"},{"type":"image","data":"+/8=","mimeType":"image/png"}]}"#,
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{},"store":"saved"}));
    assert_eq!(
        message.content.as_deref(),
        Some(
            "exit 0\nstored as \"saved\": 7 bytes, 0 lines\n\n[\"0/1\": image, image/png, 2 bytes]"
        )
    );
}

#[test]
fn mcp_image_and_resource_blocks_attach_directly_when_store_is_unset() {
    let chunk = |kind: &[u8], data: &[u8]| -> Vec<u8> {
        let len = (data.len() as u32).to_be_bytes();
        [&len[..], kind, data, &[0; 4]].concat()
    };
    let ihdr = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    let png = [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &ihdr),
        &chunk(b"IDAT", b"\x78\x9c\xff\xd9"),
        &chunk(b"IEND", b""),
    ]
    .concat();
    let pdf = b"%PDF-1.7\nbody\n%%EOF";
    let raw = json!({
        "content": [
            {"type": "image", "data": lh_core::base64::standard(&png), "mimeType": "image/png"},
            {"type": "resource", "resource": {"blob": lh_core::base64::standard(pdf), "mimeType": "application/pdf"}},
        ]
    })
    .to_string();

    // Shell-less profile with PNG and PDF enabled: both attach directly when `store` is unset.
    let mut fixture = Fixture::with_media(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", &raw)],
        &["image/png", "application/pdf"],
        false,
    );
    let message = fixture.run(json!({"tool": "echo", "arguments": {}}));
    assert_eq!(message.files.len(), 2);
    assert_eq!(message.files[0].kind, lh_core::media::Kind::Png);
    assert_eq!(message.files[1].kind, lh_core::media::Kind::Pdf);
    let objects = Objects::open(fixture.root.path()).unwrap();
    assert_eq!(
        fs::read(objects.path(&message.files[0].id().unwrap())).unwrap(),
        png
    );
    assert_eq!(
        fs::read(objects.path(&message.files[1].id().unwrap())).unwrap(),
        pdf
    );
    let content = message.content.as_deref().unwrap();
    assert!(
        content.contains("[\"0/0\": image, image/png,") && content.contains("; attached]"),
        "{content}"
    );
    assert!(
        content.contains("[\"0/1\": resource, application/pdf,") && content.contains("; attached]"),
        "{content}"
    );

    // When `store` is set, blocks stay as parts and do not attach to `message.files`.
    let stored = fixture.run(json!({"tool": "echo", "arguments": {}, "store": "saved"}));
    assert!(stored.files.is_empty());
}

#[test]
fn mcp_attachment_respects_media_allowlist_files_limit_and_fills_missing_mime() {
    let chunk = |kind: &[u8], data: &[u8]| -> Vec<u8> {
        let len = (data.len() as u32).to_be_bytes();
        [&len[..], kind, data, &[0; 4]].concat()
    };
    let ihdr = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    let png = [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &ihdr),
        &chunk(b"IDAT", b"\x78\x9c\xff\xd9"),
        &chunk(b"IEND", b""),
    ]
    .concat();
    let png_b64 = lh_core::base64::standard(&png);

    // 1. Disallowed kind (PDF-only profile) and empty profile.media do not attach PNG.
    let one_png = json!({"content": [{"type": "image", "data": png_b64, "mimeType": "image/png"}]})
        .to_string();
    let mut pdf_only = Fixture::with_media(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", &one_png)],
        &["application/pdf"],
        false,
    );
    assert!(
        pdf_only
            .run(json!({"tool": "echo", "arguments": {}}))
            .files
            .is_empty()
    );

    let mut no_media = Fixture::with_media(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", &one_png)],
        &[],
        false,
    );
    assert!(
        no_media
            .run(json!({"tool": "echo", "arguments": {}}))
            .files
            .is_empty()
    );

    // 2. Audio and malformed image blocks stay unattached; missing mimeType gets detected MIME.
    let mixed = json!({
        "content": [
            {"type": "audio", "data": png_b64, "mimeType": "audio/wav"},
            {"type": "image", "data": "AA==", "mimeType": "image/png"},
            {"type": "image", "data": png_b64},
        ]
    })
    .to_string();
    let mut fixture = Fixture::with_media(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", &mixed)],
        &["image/png"],
        false,
    );
    let msg = fixture.run(json!({"tool": "echo", "arguments": {}}));
    assert_eq!(msg.files.len(), 1);
    let content = msg.content.as_deref().unwrap();
    assert!(content.contains("[\"0/2\": image, image/png,"), "{content}");
    assert!(content.contains("; attached]"), "{content}");

    // 3. 17 valid PNG blocks are capped at 16 (PARTS_LIMIT / FILES_LIMIT).
    let seventeen: Vec<_> = (0..17)
        .map(|_| json!({"type": "image", "data": png_b64, "mimeType": "image/png"}))
        .collect();
    let many = json!({"content": seventeen}).to_string();
    let mut capped = Fixture::with_media(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[("LH_TEST_MCP_RESULT", &many)],
        &["image/png"],
        false,
    );
    let msg = capped.run(json!({"tool": "echo", "arguments": {}}));
    assert_eq!(msg.files.len(), lh_core::media::FILES_LIMIT);
}
