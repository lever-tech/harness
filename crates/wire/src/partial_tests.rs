// A reply that broke off is kept and gone on from with a note. Whatever the
// wire can send of it goes, and no request ends with it.
use super::*;

const ENDPOINT: &str = "https://a.test/v1";

fn target(reasoning: Reasoning) -> Target<'static> {
    Target {
        endpoint: ENDPOINT,
        model: "m",
        max_tokens: Some(1024),
        reasoning,
        ..Target::default()
    }
}

/// A partial reply as the session keeps it: what it showed, and for a chat
/// server that named its reasoning field, that field alone as its state.
fn partial(content: Option<&str>, reasoning: &str, field: Option<ReasoningField>) -> Message {
    let state = field.map(|field| {
        let mut replay = Replay::new(Wire::ChatCompletions, Vec::new());

        replay.endpoint = ENDPOINT.into();
        replay.model = "m".into();
        replay.reasoning_field = Some(field);
        replay
    });

    Message {
        content: content.map(str::to_owned),
        reasoning: Some(reasoning.into()),
        provider_state: state,
        ..Message::text(Role::Assistant, String::new())
    }
}

fn conversation(reply: Message) -> Vec<Message> {
    let note = "Your previous reply stopped before it was complete. \
                Continue from where it stopped, without repeating what it already contains.";

    vec![
        Message::text(Role::User, "go".into()),
        reply,
        Message::note(note.into()),
    ]
}

fn body(wire: Wire, reasoning: Reasoning, messages: &[Message]) -> Value {
    let to = target(reasoning);
    let digest: Digest = |_| [0; 32];
    let built = request(wire, &to, vec![], messages, &mut Urls::default(), digest);

    built.unwrap().body
}

/// The entries a wire sends in order: messages, or input items.
fn entries(wire: Wire, body: &Value) -> Vec<Value> {
    let key = match wire {
        Wire::ChatCompletions | Wire::AnthropicMessages => "messages",
        Wire::OpenaiResponses | Wire::GeminiInteractions => "input",
    };

    body[key].as_array().cloned().unwrap_or_default()
}

fn from_person(wire: Wire, entry: &Value) -> bool {
    match wire {
        Wire::GeminiInteractions => entry["type"] == "user_input",
        _ => entry["role"] == "user",
    }
}

fn from_model(wire: Wire, entry: &Value) -> bool {
    match wire {
        Wire::GeminiInteractions => entry["type"] != "user_input",
        _ => entry["role"] == "assistant",
    }
}

#[test]
fn no_request_ends_with_a_partial_reply_on_any_wire() {
    let replies = [
        partial(Some("half"), "because", None),
        partial(None, "half thought", None),
        partial(None, "half thought", Some(ReasoningField::ReasoningContent)),
    ];

    for wire in Wire::ALL {
        for reasoning in [Reasoning::Text, Reasoning::Content, Reasoning::Gemini] {
            for reply in &replies {
                let body = body(wire, reasoning, &conversation(reply.clone()));
                let entries = entries(wire, &body);
                let last = entries.last().expect("the request says something");
                let case = format!("{wire:?} {reasoning:?} {:?}", reply.content);

                assert!(from_person(wire, last), "{case}: {last}");

                // What the model showed as text always goes.
                if reply.content.is_some() {
                    assert!(body.to_string().contains("half"), "{case}");
                }
            }
        }
    }
}

#[test]
fn a_partial_reply_with_nothing_the_wire_reads_is_left_out() {
    let reply = partial(None, "half thought", None);
    let wires = [
        (Wire::ChatCompletions, Reasoning::Gemini),
        (Wire::AnthropicMessages, Reasoning::Text),
        (Wire::OpenaiResponses, Reasoning::Text),
        (Wire::GeminiInteractions, Reasoning::Text),
    ];

    for (wire, reasoning) in wires {
        let body = body(wire, reasoning, &conversation(reply.clone()));
        let entries = entries(wire, &body);
        let spoken = entries.iter().filter(|entry| from_model(wire, entry));

        // An empty model turn is refused; the note alone asks for the rest.
        assert_eq!(spoken.count(), 0, "{wire:?}: {body}");
    }
}

#[test]
fn partial_reasoning_goes_back_under_the_field_it_streamed_in() {
    let wire = Wire::ChatCompletions;

    for (field, name, other) in [
        (ReasoningField::ReasoningContent, "reasoning_content", "reasoning"),
        (ReasoningField::Reasoning, "reasoning", "reasoning_content"),
    ] {
        let reply = partial(None, "half thought", Some(field));
        let body = body(wire, Reasoning::Text, &conversation(reply));
        let said = &body["messages"][1];

        assert_eq!(said["role"], "assistant");
        assert_eq!(said[name], "half thought", "{body}");
        assert!(said.get(other).is_none(), "{body}");
    }
}
