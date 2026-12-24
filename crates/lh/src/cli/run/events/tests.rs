use super::*;

const REFERENCE: &str = include_str!("../../../../../../docs/run-json.md");

fn problem() -> Problem {
    Problem::new("HttpStatus", Some("HttpStatus: status 429"))
}

/// One of each event, with every field it can have.
fn each() -> Vec<Event> {
    let text = |text: &str| text.to_owned();

    vec![
        Event::Session {
            version: VERSION,
            id: text("0198c2d4"),
            new: true,
        },
        Event::Started,
        Event::ReasoningDelta {
            text: text("The tests"),
        },
        Event::TextDelta {
            text: text("I'll run"),
        },
        Event::Discarded,
        Event::Request(Box::new(Request {
            attempt: 1,
            elapsed_ms: 2140,
            http_status: Some(200),
            error: None,
            retry_ms: None,
            usage: Some(Usage {
                input_tokens: 5210,
                output_tokens: 84,
                cached_tokens: Some(4096),
                cache_write_tokens: Some(1114),
                reasoning_tokens: Some(31),
            }),
            cost_usd: Some(0.0125),
        })),
        Event::Request(Box::new(Request {
            attempt: 1,
            elapsed_ms: 95,
            http_status: Some(429),
            error: Some(problem()),
            retry_ms: Some(3000),
            usage: None,
            cost_usd: None,
        })),
        Event::Reply {
            text: text("I'll run the tests."),
            reasoning: Some(text("The tests come first.")),
            calls: vec![Call {
                id: text("call_1"),
                tool: text("shell"),
                arguments: text(r#"{"command":"cargo test"}"#),
            }],
        },
        Event::CallEnded {
            id: text("call_1"),
            status: Status::Exited,
            exit_code: Some(0),
            elapsed_ms: Some(812),
            output: text("exit 0\n\nok"),
        },
        Event::Refreshed,
        Event::Approval {
            id: text("call_2"),
            why: text("no shell rule matches"),
        },
        Event::End(End {
            outcome: Outcome::Completed,
            exit_code: 0,
            reply: text("All tests pass."),
            error: None,
        }),
        Event::End(End {
            outcome: Outcome::Failed,
            exit_code: 1,
            reply: String::new(),
            error: Some(problem()),
        }),
    ]
}

/// The reference is the promise: each event prints as the line it shows, so
/// a name, a type or an order that changed fails here before it reaches a
/// program that reads it.
#[test]
fn every_event_prints_as_the_reference_shows_it() {
    let shown: Vec<_> = (REFERENCE.lines())
        .filter(|line| line.starts_with("{\"type\":"))
        .collect();

    let printed: Vec<_> = each()
        .iter()
        .map(|event| {
            let mut line = Vec::new();
            event.write(&mut line).unwrap();
            String::from_utf8(line).unwrap()
        })
        .collect();
    let printed: Vec<_> = printed.iter().map(|line| line.trim_end()).collect();

    assert_eq!(printed, shown);
}

#[test]
fn every_word_an_event_uses_is_in_the_reference() {
    let ends = [
        Status::Exited,
        Status::Signaled,
        Status::Timeout,
        Status::Cancelled,
        Status::Limit,
        Status::Failed,
        Status::Interrupted,
        Status::Skipped,
        Status::Edited,
    ];
    let outcomes = [
        Outcome::Completed,
        Outcome::ApprovalRequired,
        Outcome::Cancelled,
        Outcome::Detached,
        Outcome::Failed,
    ];

    let ends = ends.iter().map(|end| serde_json::to_value(end).unwrap());
    let outcomes = (outcomes.iter()).map(|outcome| serde_json::to_value(outcome).unwrap());

    for word in ends.chain(outcomes) {
        let word = word.as_str().unwrap();

        assert!(REFERENCE.contains(&format!("`{word}`")), "{word}");
    }
}
