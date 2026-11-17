//! A page from its first word to a key in its draft, as its script drives it.
use lh_session::protocol::VERSION;
use serde_json::{Value, json};

fn told(now_ms: u64, what: Value) -> Value {
    let answer = lh_page::take(&json!({"now_ms": now_ms, "what": what}).to_string());

    serde_json::from_str(&answer).unwrap()
}

fn screen(answer: &Value) -> String {
    let rows = answer["rows"].as_array().unwrap().iter();
    let text = |row: &Value| -> String {
        let spans = row[1].as_array().unwrap().iter();

        spans.map(|span| span[1].as_str().unwrap()).collect()
    };

    rows.map(text).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_page_greets_makes_its_session_and_is_the_terminal_from_there() {
    let begin = json!({"begin": {
        "client": "00000000000000b1", "width": 60, "height": 12,
        "started_unix_ms": 1_700_000_000_000_u64, "utc_offset_seconds": 0
    }});

    // It asks for a stream, and greets on it as any client does.
    let answer = told(0, begin);
    assert_eq!(answer["connect"], true);
    assert_eq!(screen(&answer), "reaching lh");

    let answer = told(1, json!("stream"));
    let hello: Value = serde_json::from_str(answer["send"][0].as_str().unwrap()).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["version"], VERSION);
    assert_eq!(hello["attended"], true);

    // An owner that is another lh has another page to give.
    let other = json!({"type": "hello", "version": VERSION + 1}).to_string();
    assert_eq!(told(2, json!({"down": other}))["reload"], true);

    // The same lh: with no session named, one is made.
    let same = json!({"type": "hello", "version": VERSION}).to_string();
    let answer = told(3, json!({"down": same}));
    let create: Value = serde_json::from_str(answer["send"][0].as_str().unwrap()).unwrap();
    assert_eq!(create["type"], "create");

    let made = json!({"type": "created", "tag": create["tag"], "session": "abc123"}).to_string();
    let answer = told(4, json!({"down": made}));
    let sent = answer["send"].as_array().unwrap();
    assert_eq!(answer["session"], "abc123");
    assert!(
        sent.iter()
            .any(|line| line.as_str().unwrap().contains(r#""type":"watch""#))
    );
    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    // A row is its ground, if any, and its spans.
    assert!(
        rows.iter()
            .all(|row| row[0].is_null() || row[0].is_string())
    );
    assert!(rows.iter().all(|row| row[1].is_array()));

    // A key is the view's: it is in the draft, where the caret is.
    let answer = told(5, json!({"key": {"code": {"char": "q"}}}));
    assert!(screen(&answer).contains('q'));
    assert!(answer["caret"].is_array());

    // What is told with more to come is taken and not shown.
    let quiet =
        lh_page::take(&json!({"now_ms": 6, "what": {"focused": true}, "more": true}).to_string());
    let quiet: Value = serde_json::from_str(&quiet).unwrap();
    assert!(quiet["rows"].as_array().unwrap().is_empty());

    // A stream that ends is the view's to come back from.
    let answer = told(7, json!({"lost": null}));
    assert!(answer["connect"] == true || answer["due_ms"].is_u64());
}
