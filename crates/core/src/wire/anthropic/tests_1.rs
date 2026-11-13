#[test]
fn a_sealed_reply_sends_its_call_ids_as_its_results_do() {
    let mut reply = decoded(&calling()).unwrap().message;
    reply.tool_calls[0].id = "a.b".into();
    if let Some(state) = &mut reply.provider_state {
        state.output[3]["id"] = "a.b".into();
    }
    let history = [
        Message::text(Role::User, "list".into()),
        reply,
        result("a.b", "a b"),
    ];
    let (uses, results) = sent_ids(&sent(&history).body);
    assert_eq!(uses, ["lh_2e7336dc8eba87ef"]);
    assert_eq!(results, uses);
}
