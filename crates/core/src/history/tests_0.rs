use super::*;
use crate::record::{Attempt, Warm};
use crate::usage::{Rate, Speed, Usage};
use serde_json::{Value, json};

#[test]
fn rewind_restores_context_before_at_and_after_two_compactions() {
    let mut history = framed("rules");
    let mut points = Vec::new();
    for turn in 0..2 {
        let before = history.sources.clone();
        history.apply(say("user", &format!("goal-{turn}"))).unwrap();
        let prompt = *history.sources.last().unwrap();
        points.push((prompt.start, before));
        history.apply(say("assistant", "work")).unwrap();
        points.push((history.source_end, history.sources.clone()));
        let system = history.sources[0];
        history
            .apply(Record::Edit {
                kind: crate::record::EditKind::Compaction,
                tokens: None,
                frame: None,
                messages: vec![
                    Entry::Keep(system),
                    Entry::New(Box::new(Message::text(
                        Role::Assistant,
                        "checkpoint".into(),
                    ))),
                ],
            })
            .unwrap();
        points.push((history.source_end, history.sources.clone()));
    }
    assert_eq!(history.rewind_points.len(), 4);
    let rows = history.display.len();
    for (to, expected) in points {
        history.apply(Record::Rewind { to }).unwrap();
        assert_eq!(history.sources, expected);
        assert!(history.expected.is_empty());
    }
    assert_eq!(history.display.len(), rows + 6);
    let first_user = history.rewind_points[0].source;
    let system = history.sources[0];
    history
        .apply(Record::Edit {
            kind: crate::record::EditKind::Manual,
            tokens: None,
            frame: None,
            messages: vec![Entry::Keep(system), Entry::Keep(first_user)],
        })
        .unwrap();
    assert_eq!(history.messages[1].content.as_deref(), Some("goal-0"));
}

#[test]
fn rewind_inside_a_tool_batch_snaps_before_its_decision() {
    let mut history = framed("rules");
    history.apply(say("user", "work")).unwrap();
    let before = history.sources.clone();
    let mut assistant = Message::text(Role::Assistant, String::new());
    assistant
        .tool_calls
        .push(Call::shell("one".into(), "{}".into()));
    assistant
        .tool_calls
        .push(Call::shell("two".into(), "{}".into()));
    history
        .apply(Record::Message {
            input: None,
            message: assistant,
        })
        .unwrap();
    let inside = history.source_end;
    let result = Message::tool(
        "one".into(),
        ToolResult::skipped(Skip::NotRun),
        "not run".into(),
    );
    history
        .apply(Record::Message {
            input: None,
            message: result,
        })
        .unwrap();
    let partial = history.source_end;
    for to in [inside, partial] {
        history.apply(Record::Rewind { to }).unwrap();
        assert_eq!(history.sources, before);
        assert!(history.transcript.pending().is_empty());
        assert!(history.expected.is_empty());
    }
    assert_eq!(history.rewind_points.len(), 1);
    assert_eq!(history.display.len(), 5);
}

#[test]
fn only_an_edit_moves_the_order() {
    let mut history = framed("rules");
    let frame = Record::Frame(history.frame.clone().unwrap());
    let source = |start, end| crate::projection::Source {
        start,
        end,
        slot: 0,
    };
    let before = history.order;
    history.commit_source(frame, source(10, 20));
    assert_eq!(history.order, before, "a frame moves no order");
    history.commit_source(
        Record::Edit {
            kind: crate::record::EditKind::Manual,
            tokens: None,
            frame: None,
            messages: vec![Entry::Keep(history.sources[0])],
        },
        source(20, 30),
    );
    assert_eq!(history.order, 30, "an edit's own end is the order");
}

pub(crate) fn log<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
fn say(role: &str, text: &str) -> Record {
    log(json!({"type":"message","message":{"role":role,"content":text}}))
}
fn apply(history: &mut History, records: Value) {
    for value in records.as_array().unwrap() {
        let record = fixture_record(history, value.clone());
        history.apply(record).unwrap();
    }
}
pub(crate) fn fixture_record(history: &History, mut value: Value) -> Record {
    if value["type"] == "edit" {
        value["kind"] = json!("manual");
        for entry in value["messages"].as_array_mut().unwrap() {
            if let Some(index) = entry.as_u64() {
                *entry = json!(history.sources[index as usize]);
            }
        }
    }
    log(value)
}
pub(crate) fn framed(instructions: &str) -> History {
    let shell = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
    let mut history = History::new(Header {
        shell,
        created_ms: 0,
    });
    history.keep = true;
    apply(
        &mut history,
        json!([{"type":"frame","endpoint":"http://127.0.0.1:1/model","wire":"chat_completions",
                "model":"fixture","instructions":instructions,"tools":[]}]),
    );
    history
}
fn warming_history() -> History {
    framed("instructions")
}
fn warm(phase: &str) -> Warm {
    log(
        json!({"at_ms":5,"phase":phase,"source":1,"exchange":{"attempt":1,"http_status":200,
            "error":"EmptyResponse","bytes":0,"ms":0,"body_sha256":"0123456789abcdef",
            "usage":{"prompt_tokens":10,"completion_tokens":1,"cost":0.125}}}),
    )
}

#[test]
fn delegated_evidence_survives_consumption_and_an_authored_rebinding() {
    let mut history = warming_history();
    let dispatch = json!({"turn":7,"tool_call_id":"original","parent_bytes":876});
    apply(
        &mut history,
        json!([
            {"type":"accepted","input":1,"client":"0000000000000001","id":1,"text":"delegated",
                "at_ms":0,"origin":{"kind":"parent","dispatch":dispatch}},
            {"type":"started","inputs":[1],"at_ms":0},
            {"type":"message","input":1,"message":{"role":"user","content":"delegated"}},
            {"type":"edit","messages":[0,{"role":"user","content":"authored"}]},
        ]),
    );
    assert!(history.inputs.pending().next().is_none());
    let mut dispatch: crate::record::Dispatch = log(dispatch);
    assert!(history.delegated.contains(&dispatch));
    dispatch.parent_bytes = 877;
    assert!(!history.delegated.contains(&dispatch));
    assert_eq!(history.tool_index, 0);
}

#[test]
fn batch_profile_resolution_is_first_wins_without_weakening_policy_equality() {
    let mut history = warming_history();
    let call = |id: &str, profile: Option<&str>| {
        let mut arguments = json!({"name":"w","prompt":"work"});
        if let Some(profile) = profile {
            arguments["profile"] = json!(profile);
        }
        json!({"id":id,"type":"function","function":{"name":"agent","arguments":arguments.to_string()}})
    };
    let calls = [
        call("one", Some("A")),
        call("two", Some("B")),
        call("three", None),
    ];
    apply(
        &mut history,
        json!([{"type":"message","message":{"role":"user","content":"work"}},
                {"type":"message","message":{"role":"assistant","content":"","tool_calls":calls}}]),
    );
    let policy = |id: &str, profile: &str| -> Record {
        log(
            json!({"type":"policy","tool_call_id":id,"agent":profile,"decision":"allow","approval":null}),
        )
    };
    history.apply(policy("one", "A")).unwrap();
    history.apply(policy("two", "B")).unwrap();
    let mismatch = history.check(&policy("three", "B"));
    assert_eq!(mismatch.unwrap_err().name(), "InvalidRecord");
    history.apply(policy("three", "A")).unwrap();
    assert!(history.children.is_empty(), "policy is not child creation");
}

#[test]
fn warming_is_metadata_inside_and_outside_a_turn_and_survives_edits() {
    let mut history = warming_history();
    let messages = history.messages.clone();
    let frame = history.frame.clone();
    history.apply(Record::Warm(warm("idle"))).unwrap();
    assert!(!history.open);
    assert_eq!(history.turns, 0);
    apply(&mut history, json!([{"type":"started","at_ms":8}]));
    let mut inference = warm("streaming").exchange;
    inference.error = None;
    history.apply(Record::Attempt(inference)).unwrap();
    let usage = history.usage.clone();
    history.apply(Record::Warm(warm("streaming"))).unwrap();
    assert!(history.open);
    assert_eq!(history.started_ms, Some(8));
    assert_eq!(history.usage, usage);
    let done = Record::done(&Ok(Outcome::Completed), 1);
    history.apply(done).unwrap();
    history.apply(Record::Warm(warm("idle"))).unwrap();
    assert_eq!(history.messages, messages);
    assert_eq!(history.frame, frame);
    assert_eq!(history.tool_index, 0);
    assert!(history.transcript.pending().is_empty());
    assert_eq!(history.turns, 1);
    assert!(!history.open);
    assert_eq!(history.ended, Some(Ok(Outcome::Completed)));
    let warmed = |history: &History| {
        assert_eq!(history.warm_requests, 3);
        assert_eq!(history.warming.cost_usd, 0.375);
    };
    warmed(&history);
    history.apply(say("user", "prompt")).unwrap();
    apply(&mut history, json!([{"type":"edit","messages":[0,1]}]));
    warmed(&history);
    let warm = |record: &Record| matches!(record, Record::Warm(_));
    assert!(history.tail.iter().any(warm));
}

#[test]
fn warming_requires_a_frame_and_valid_metadata_without_mutating_on_failure() {
    let mut history = warming_history();
    let frame = history.frame.take().unwrap();
    let record = warm("idle");
    assert!(history.apply(Record::Warm(record.clone())).is_err());
    history.frame = Some(frame);
    let mut invalid = record;
    invalid.exchange.attempt = 0;
    assert!(history.apply(Record::Warm(invalid)).is_err());
    assert_eq!(history.warm_requests, 0);
    assert_eq!(history.warming, UsageTotal::default());
}

#[test]
fn idle_warm_tail_is_bounded_without_trimming_messages_or_lifetime_usage() {
    let mut history = warming_history();
    history.tail_limit = Some(usize::MAX);
    history.apply(say("user", "keep me")).unwrap();
    for at_ms in 0..(REPLAY_LIMIT as u64 + 3) {
        let mut warm = warm("idle");
        warm.at_ms = at_ms;
        history.apply(Record::Warm(warm)).unwrap();
    }
    assert_eq!(history.warm_requests, REPLAY_LIMIT + 3);
    assert_eq!(history.warming.prompt, (REPLAY_LIMIT as u64 + 3) * 10);
    assert_eq!(history.tail_warms, REPLAY_LIMIT);
    assert_eq!(history.tail.len(), REPLAY_LIMIT + 2);
    assert_eq!(history.skipped, 0);
    let third = history.tail.get(2);
    assert!(matches!(third, Some(Record::Warm(Warm { at_ms: 3, .. }))));
    history.tail_limit = Some(0);
    history.trim_tail();
    assert_eq!(history.tail_warms, REPLAY_LIMIT);
    assert_eq!(history.skipped, 1);
}

#[test]
fn edits_preserve_the_chronological_display_tail() {
    let mut history = framed("instructions\n");
    history.tail_limit = Some(usize::MAX);
    for (role, text) in [
        ("user", "one"),
        ("assistant", "a1"),
        ("user", "two"),
        ("assistant", "a2"),
    ] {
        history.apply(say(role, text)).unwrap();
    }
    assert_eq!(history.tail.len(), 5);
    apply(&mut history, json!([{"type":"edit","messages":[0,1,2]}]));
    assert_eq!(history.messages.len(), 3);
    let text = |record: &Record| match record {
        Record::Message { message, .. } => message.content.clone(),
        _ => None,
    };
    let shown: Vec<String> = history.tail.iter().filter_map(text).collect();
    assert_eq!(shown, ["one", "a1", "two", "a2"]);
    assert_eq!(history.display.len(), 5);
    for item in &history.display {
        if let crate::projection::Display::Message { source, .. } = item {
            assert!(history.message_at(*source).is_some());
        }
    }
    assert_eq!(history.skipped, 0);
}

#[test]
fn completion_outcomes_keep_their_persisted_spellings() {
    for (outcome, encoded) in [
        (Outcome::Completed, "\"completed\""),
        (Outcome::ApprovalRequired, "\"approval_required\""),
    ] {
        assert_eq!(serde_json::to_string(&outcome).unwrap(), encoded);
        assert_eq!(serde_json::from_str::<Outcome>(encoded).unwrap(), outcome);
    }
    assert!(serde_json::from_str::<Outcome>("\"unknown\"").is_err());
}

#[test]
fn canonical_attempt_usage_rejects_unknown_fields() {
    let usage = Usage::parse(&json!({"prompt_tokens": 3, "completion_tokens": 2})).unwrap();
    let attempt = Attempt {
        attempt: 1,
        http_status: 200,
        usage: Some(usage),
        body_sha256: "0123456789abcdef".into(),
        ..Attempt::default()
    };
    assert!(attempt.valid());
    let mut record = serde_json::to_value(Record::Attempt(attempt)).unwrap();
    assert!(serde_json::from_value::<Record>(record.clone()).is_ok());
    record["usage"]["unexpected"] = json!({"nested": true});
    assert!(serde_json::from_value::<Record>(record.clone()).is_err());
    // Provider parsing deliberately accepts fields outside canonical Usage.
    assert_eq!(Usage::parse(&record["usage"]).unwrap(), usage);
}

#[test]
fn done_carries_a_required_completion_time_and_a_checked_partition() {
    let result = Ok(Outcome::Completed);
    let record = Record::done(&result, 50);
    let Record::Done { timing, .. } = &record else {
        unreachable!()
    };
    assert_eq!(timing.total_ms, 50);
    assert_eq!(timing.ended_unix_ms, 0);
    assert!(timing.valid());
    let mut encoded = serde_json::to_value(record).unwrap();
    assert!(encoded.get("ms").is_none());
    encoded["ended_unix_ms"] = json!(123);
    let read = serde_json::from_value::<Record>(encoded).unwrap();
    assert!(matches!(read, Record::Done { timing, .. } if timing.ended_unix_ms == 123));
}

#[test]
fn an_edit_may_not_make_a_sendable_history_unsendable() {
    let mut history = warming_history();
    apply(
        &mut history,
        json!([
            {"type":"message","message":{"role":"user","content":"first"}},
            {"type":"message","message":{"role":"assistant","content":"second"}},
        ]),
    );
    let base = vec![
        Entry::Keep(history.sources[0]),
        Entry::Keep(history.sources[1]),
        Entry::Keep(history.sources[2]),
    ];
    assert!(history.check_sendable(&base).is_ok());

    let mut call = Message::text(Role::Assistant, String::new());
    call.tool_calls
        .push(Call::shell("pending".into(), "{}".into()));
    let trailing = vec![
        Entry::Keep(history.sources[0]),
        Entry::Keep(history.sources[1]),
        Entry::Keep(history.sources[2]),
        Entry::New(Box::new(call)),
    ];
    assert!(
        history.check_edit(&trailing).is_ok(),
        "the load path stays lenient"
    );
    assert_eq!(
        history.check_sendable(&trailing).unwrap_err().name(),
        "InvalidTranscript"
    );

    let ghost = log::<Message>(json!({"role":"tool","content":"out",
            "tool_call_id":"ghost","result":{"status":"edited"}}));
    let result = vec![
        Entry::Keep(history.sources[0]),
        Entry::Keep(history.sources[1]),
        Entry::Keep(history.sources[2]),
        Entry::New(Box::new(ghost)),
    ];
    assert!(history.check_edit(&result).is_ok());
    assert_eq!(
        history.check_sendable(&result).unwrap_err().name(),
        "UnexpectedToolResult"
    );

    assert_eq!(
        history.check_edit(&[]).err().unwrap().name(),
        "InvalidRecord"
    );
    assert_eq!(
        history.check_sendable(&[]).unwrap_err().name(),
        "InvalidRecord"
    );
}

#[test]
fn an_edit_may_repair_an_unsendable_history_in_part() {
    let mut history = warming_history();
    apply(
        &mut history,
        json!([
            {"type":"message","message":{"role":"user","content":"first"}},
            {"type":"message","message":{"role":"assistant","content":"","tool_calls":[
                {"id":"pending","type":"function","function":{"name":"shell","arguments":"{}"}}
            ]}},
        ]),
    );
    let still = vec![
        Entry::Keep(history.sources[0]),
        Entry::Keep(history.sources[1]),
        Entry::Keep(history.sources[2]),
    ];
    assert!(history.check_sendable(&still).is_ok(), "damage may stay");
    let repaired = vec![
        Entry::Keep(history.sources[0]),
        Entry::Keep(history.sources[1]),
    ];
    assert!(
        history.check_sendable(&repaired).is_ok(),
        "a partial repair is not trapped"
    );
}

#[test]
fn a_checked_edit_commits_the_same_transcript() {
    let mut history = warming_history();
    apply(
        &mut history,
        json!([
            {"type":"message","message":{"role":"user","content":"first"}},
            {"type":"message","message":{"role":"assistant","content":"second"}},
        ]),
    );
    let entries = vec![
        Entry::Keep(history.sources[0]),
        Entry::New(log(json!({"role":"assistant","content":"edited"}))),
    ];
    let expected = history.check_edit(&entries).unwrap();
    history.edit(
        entries,
        crate::projection::Source {
            start: 100,
            end: 101,
            slot: 0,
        },
    );
    assert_eq!(history.transcript.pending(), expected.pending());
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[1].content.as_deref(), Some("edited"));
}

#[test]
#[should_panic(expected = "commit follows check")]
fn an_unchecked_edit_is_an_invariant_violation() {
    let mut history = History::default();
    history.edit(
        vec![Entry::New(log(
            json!({"role":"user","content":"no system first"}),
        ))],
        crate::projection::Source::default(),
    );
}

#[test]
fn decode_is_measured_over_the_output_that_was_timed() {
    let usage = |completion_tokens: u64, reasoning_tokens: Option<u64>| -> Usage {
        log(
            json!({"prompt_tokens":10,"completion_tokens":completion_tokens,
                "reasoning_tokens":reasoning_tokens}),
        )
    };
    let attempt = |usage, output_ms, answer_ms, timings| Attempt {
        usage: Some(usage),
        output_ms,
        answer_ms,
        timings,
        ..Attempt::default()
    };
    let (output, answer) = (Some([0, 3000]), Some([2000, 3000]));
    let decode = |usage| attempt(usage, output, answer, None).speed().decode;
    let rate = |tokens, ms| {
        let measured = true;
        Some(Rate {
            tokens,
            ms,
            measured,
        })
    };
    let streamed = decode(usage(101, None));
    assert_eq!(streamed, rate(100, 3000), "reasoning streamed");
    let apart = decode(usage(101, Some(40)));
    assert_eq!(apart, rate(60, 1000), "reasoning apart");
    let burst = attempt(usage(101, None), Some([0, 300]), Some([200, 300]), None);
    assert_eq!(burst.speed().decode, None, "a burst is timed by buffering");
    assert_eq!(decode(usage(1, None)), None, "one token leaves no interval");
    let server = Speed {
        encode: Some(Rate::default()),
        decode: Some(Rate::default()),
    };
    let timed = attempt(usage(101, None), output, answer, Some(server));
    assert_eq!(timed.speed(), server, "the server's wins");
    let untimed = attempt(usage(101, None), None, None, None);
    assert_eq!(untimed.speed().decode, None);
}
