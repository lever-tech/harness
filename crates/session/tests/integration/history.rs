//! The tree a log folds to, from records written by hand: the fold checks
//! nothing, so each test says exactly what it is about.
use lh_core::{
    conversation::{Call, Message, Prompt, Role, Status, ToolResult},
    record::{Attempt, Purpose},
    status::Timing,
    usage::Usage,
};
use lh_session::{
    history::{End, History, Id, Kind, Node, What},
    record::{Done, Edit, EditKind, Entry, Outcome, Record, Source},
};
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

fn started(turn: u64) -> Record {
    Record::Started { turn, at_ms: 1 }
}

fn said(message: Message) -> Record {
    Record::Message {
        message: Box::new(message),
        input: None,
        completions: Vec::new(),
    }
}

fn user(text: &str) -> Record {
    Record::Message {
        message: Box::new(Message::text(Role::User, text.into())),
        input: Some(1),
        completions: Vec::new(),
    }
}

fn reply(reasoning: &str, text: &str, calls: &[&str]) -> Record {
    let some = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    let call = |id: &&str| Call::shell((*id).into(), json!({ "command": id }).to_string());

    said(Message {
        reasoning: some(reasoning),
        content: some(text),
        tool_calls: calls.iter().map(call).collect(),
        ..Message::text(Role::Assistant, String::new())
    })
}

fn result(call: &str) -> Record {
    let result = ToolResult::new(Status::Exited);
    said(Message::tool(call.into(), result, "ok".into()))
}

fn measured(prompt_tokens: u64) -> Record {
    Record::Attempt(Attempt {
        http_status: 200,
        usage: Some(Usage {
            prompt_tokens,
            completion_tokens: 10,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        }),
        ..Attempt::default()
    })
}

fn failed(error: &str) -> Record {
    Record::Attempt(Attempt {
        http_status: 503,
        error: Some(error.into()),
        ..Attempt::default()
    })
}

fn allowed(call: &str) -> Record {
    let policy = json!({"type": "policy", "tool_call_id": call, "decision": "allow"});
    serde_json::from_value(policy).unwrap()
}

fn done(turn: u64) -> Record {
    Record::Done(Done {
        turn,
        outcome: Outcome::Completed,
        failure: None,
        timing: Timing::default(),
    })
}

fn compacted(keep: &[u64], summary: &str) -> Record {
    let checkpoint = Message {
        prompt: Some(Prompt::Checkpoint),
        ..Message::text(Role::Assistant, summary.into())
    };

    let mut entries: Vec<Entry> = vec![Entry::New(Box::new(checkpoint))];
    entries.extend(keep.iter().map(|seq| Entry::Keep(Source::record(*seq))));

    Record::Edit(Edit {
        kind: EditKind::Compaction,
        entries,
        frame: None,
    })
}

fn log(records: Vec<Record>) -> Vec<Arc<Record>> {
    records.into_iter().map(Arc::new).collect()
}

/// One line per node: its record, what it is, and its children indented.
fn outline(nodes: &[Node]) -> Vec<String> {
    fn walk(nodes: &[Node], depth: usize, lines: &mut Vec<String>) {
        for node in nodes {
            let what = match &node.kind {
                Kind::Turn(turn) => {
                    let end = match &turn.end {
                        End::Open => "open",
                        End::Done(_) => "done",
                        End::Cut => "cut",
                    };
                    format!("turn {} {end}", turn.number)
                }
                Kind::User(said) => format!("user {}", said.content.as_deref().unwrap()),
                Kind::Work => "work".into(),
                Kind::Thought(said) => format!("thought {}", said.reasoning.as_deref().unwrap()),
                Kind::Text(said) => format!("text {}", said.content.as_deref().unwrap()),
                Kind::Call(called) => {
                    let decided = match &called.decision {
                        Some(_) => " decided",
                        None => "",
                    };
                    let state = match &called.result {
                        Some(_) => "ran",
                        None => "open",
                    };
                    format!("call {}{decided} {state}", called.call().id)
                }
                Kind::Failure(tried) => format!("failure {}", tried.error.as_deref().unwrap()),
                Kind::Withheld(refused) => {
                    format!("withheld {}: {}", refused.files.len(), refused.detail)
                }
                Kind::Edit(edited) => {
                    let tokens = |tokens: Option<u64>| match tokens {
                        Some(tokens) => tokens.to_string(),
                        None => "?".into(),
                    };
                    format!(
                        "edit {} -> {}, kept {}: {}",
                        tokens(edited.before),
                        tokens(edited.after),
                        edited.kept(),
                        edited.summary().unwrap_or("-"),
                    )
                }
            };

            lines.push(format!("{}{} {what}", "  ".repeat(depth), node.id.seq));
            walk(&node.children, depth + 1, lines);
        }
    }

    let mut lines = Vec::new();
    walk(nodes, 0, &mut lines);
    lines
}

fn ids(nodes: &[Node], into: &mut Vec<Id>) {
    for node in nodes {
        into.push(node.id);
        ids(&node.children, into);
    }
}

/// Every node has a name of its own.
fn named(history: &History) -> BTreeSet<Id> {
    let mut all = Vec::new();
    ids(history.nodes(), &mut all);

    let distinct: BTreeSet<Id> = all.iter().copied().collect();
    assert_eq!(distinct.len(), all.len(), "two nodes share a name");
    distinct
}

/// One line per point of the timeline: its place, how deep it stands, what
/// it is, and the point it hangs under.
fn timeline(history: &History) -> Vec<String> {
    let points = history.timeline().points();

    (points.iter().enumerate())
        .map(|(index, point)| {
            let what = match &point.what {
                What::Prompt(text) => format!("{text:?}"),
                What::End => "end".to_owned(),
                What::Call(called) => {
                    let state = called
                        .result
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), |result| result.headline());

                    format!(
                        "call {}:{} {state}",
                        called.call.id, called.call.function.name
                    )
                }
            };
            let under = point
                .parent
                .map_or_else(|| "-".into(), |parent| parent.to_string());

            format!("{}{index} {what} under {under}", "  ".repeat(point.depth))
        })
        .collect()
}

/// What stands at the point the conversation is in: a prompt's words, or
/// the end of the branch it is on.
fn current(history: &History) -> Option<&str> {
    let points = history.timeline().points();
    let current = history.timeline().current()?;

    Some(match &points[current].what {
        What::Prompt(text) => text.as_str(),
        What::End => "end",
        What::Call(called) => called.call.id.as_str(),
    })
}

fn two_turns() -> Vec<Arc<Record>> {
    log(vec![
        started(1),                    // 0
        user("list"),                  // 1
        failed("Overloaded"),          // 2
        measured(100),                 // 3
        reply("hm", "", &["a", "b"]),  // 4
        allowed("a"),                  // 5
        allowed("b"),                  // 6
        result("a"),                   // 7
        result("b"),                   // 8
        measured(200),                 // 9
        reply("more", "", &["c"]),     // 10
        result("c"),                   // 11
        measured(300),                 // 12
        reply("so", "two files", &[]), // 13
        done(1),                       // 14
        started(2),                    // 15
        user("thanks"),                // 16
        measured(400),                 // 17
        reply("", "welcome", &[]),     // 18
        done(2),                       // 19
    ])
}

#[test]
fn a_turn_is_what_was_said_around_what_was_done() {
    let history = History::of(0, &two_turns());

    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 done",
            "  1 user list",
            "  2 work",
            "    2 failure Overloaded",
            "    4 thought hm",
            "    4 call a decided ran",
            "    4 call b decided ran",
            "    10 thought more",
            "    10 call c ran",
            "    13 thought so",
            "  13 text two files",
            "15 turn 2 done",
            "  16 user thanks",
            "  18 text welcome",
        ]
    );
    named(&history);

    let Kind::Turn(turn) = &history.nodes()[0].kind else {
        panic!("a turn");
    };
    assert_eq!(turn.usage.prompt, 600, "a turn counts its own requests");
}

#[test]
fn a_reply_that_thinks_speaks_and_calls_begins_two_works() {
    let records = log(vec![
        started(1),
        user("go"),
        reply("hm", "first this", &["a"]),
    ]);
    let history = History::of(0, &records);

    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 open",
            "  1 user go",
            "  2 work",
            "    2 thought hm",
            "  2 text first this",
            "  2 work",
            "    2 call a open",
        ]
    );
    named(&history);
}

#[test]
fn a_window_shows_whole_turns_and_names_them_as_the_whole_log_does() {
    let records = two_turns();
    let all = named(&History::of(0, &records));

    // From inside the first turn: only the second is shown.
    let window = History::of(7, &records[7..]);
    assert_eq!(outline(window.nodes())[0], "15 turn 2 done");
    assert_eq!(window.nodes().len(), 1);
    assert!(named(&window).is_subset(&all));

    // From inside the last turn: nothing yet, and it says so.
    let window = History::of(17, &records[17..]);
    assert!(window.nodes().is_empty());
    assert!(!window.whole());
    assert_eq!((window.first(), window.next()), (17, 20));
}

#[test]
fn an_edit_is_a_node_and_takes_nothing_away() {
    let mut records = two_turns();
    records.extend(log(vec![
        compacted(&[16, 18], "they listed two files"), // 20
        started(3),                                    // 21
        user("again"),                                 // 22
        measured(40),                                  // 23
        reply("", "sure", &[]),                        // 24
        done(3),                                       // 25
    ]));
    let history = History::of(0, &records);
    let lines = outline(history.nodes());

    assert_eq!(lines.len(), 14 + 4);
    assert_eq!(
        lines[14..],
        [
            "20 edit 410 -> 40, kept 2: they listed two files",
            "21 turn 3 done",
            "  22 user again",
            "  24 text sure",
        ]
    );
    named(&history);
}

#[test]
fn a_rewind_leaves_the_path_the_conversation_is_on() {
    let mut records = two_turns();
    // Back to where the first two calls had their results.
    records.push(Arc::new(Record::Rewind { to: 8 })); // 20
    records.extend(log(vec![started(3), user("other way")]));

    let history = History::of(0, &records);

    // What the rewind left behind is nowhere in it: no turn of it, no group.
    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 cut",
            "  1 user list",
            "  2 work",
            "    2 failure Overloaded",
            "    4 thought hm",
            "    4 call a decided ran",
            "    4 call b decided ran",
            "21 turn 3 open",
            "  22 user other way",
        ]
    );
    named(&history);

    // The timeline keeps it: the calls of the turn as points of their own
    // under its prompt, where the branch it left ended, and the prompt that
    // went another way from the call before it.
    assert_eq!(
        timeline(&history),
        [
            "0 \"list\" under -",
            "  1 call a:shell exit -1 under 0",
            "  2 call b:shell exit -1 under 0",
            "  3 call c:shell exit -1 under 0",
            "    4 \"thanks\" under 3",
            "      5 end under 4",
            "    6 \"other way\" under 2",
            "      7 end under 6",
        ]
    );
    // The end the branch it left stood at is no end of the conversation's:
    // the row `other way` goes on from is a branch's, and the end of the
    // branch the conversation is on is the one it stands in.
    assert_eq!(current(&history), Some("end"));

    // Every end the tree held was after the point it went to: none of them
    // stands in it now.
    assert_eq!(history.last_done(), None);
}

#[test]
fn going_back_to_the_end_of_a_branch_stands_the_conversation_there() {
    let mut records = two_turns();
    records.push(Arc::new(Record::Rewind { to: 8 })); // 20
    records.extend(log(vec![started(3), user("other way")])); // 21, 22
    // Back to where the branch the first rewind left ended.
    records.push(Arc::new(Record::Rewind { to: 19 })); // 23

    let history = History::of(0, &records);

    assert_eq!(
        timeline(&history),
        [
            "0 \"list\" under -",
            "  1 call a:shell exit -1 under 0",
            "  2 call b:shell exit -1 under 0",
            "  3 call c:shell exit -1 under 0",
            "    4 \"thanks\" under 3",
            "      5 end under 4",
            "    6 \"other way\" under 2",
            "      7 end under 6",
        ]
    );
    // The point it went to is the one the conversation stands at, and the
    // state it left is a branch of its own.
    assert_eq!(history.timeline().current(), Some(5));
    assert_eq!(current(&history), Some("end"));
    // The end it stands at is a point of the timeline already: the one the
    // conversation went to, and no other.
    assert_eq!(history.timeline().points().len(), 8);
    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 cut",
            "  1 user list",
            "  2 work",
            "    2 failure Overloaded",
            "    4 thought hm",
            "    4 call a decided ran",
            "    4 call b decided ran",
        ]
    );
}

#[test]
fn branches_of_a_branch_hang_where_they_were_sent_from() {
    // One, two, three: each prompt after the answer to the one before, and
    // a rewind from the middle of the chain.
    let records = log(vec![
        started(1),
        user("one"),
        reply("", "first", &[]),
        done(1),
        started(2),
        user("two"),
        reply("", "second", &[]),
        done(2),
        started(3),
        user("three"),
        reply("", "third", &[]),
        done(3),
        // Back to before `two`, then another way from there, and deeper.
        Record::Rewind { to: 4 },
        started(4),
        user("another"),
        reply("", "other", &[]),
        done(4),
        started(5),
        user("deeper"),
        reply("", "deep", &[]),
        done(5),
        // Back to before `another`: a branch of the branch that went deeper.
        Record::Rewind { to: 13 },
        started(6),
        user("third way"),
    ]);

    let history = History::of(0, &records);

    assert_eq!(
        timeline(&history),
        [
            "0 \"one\" under -",
            "  1 \"two\" under 0",
            "    2 \"three\" under 1",
            "      3 end under 2",
            "  4 \"another\" under 0",
            "    5 \"deeper\" under 4",
            "      6 end under 5",
            "  7 \"third way\" under 0",
            "    8 end under 7",
        ]
    );
    assert_eq!(current(&history), Some("end"));
}

#[test]
fn a_window_that_begins_mid_log_marks_no_state_it_cannot_place() {
    let mut records = two_turns();
    // Back to before the first prompt, which the window does not hold.
    records.push(Arc::new(Record::Rewind { to: 1 }));

    // The window begins inside the first turn. The state `thanks` was sent
    // from is no record of it, so that point stands at a state the window
    // cannot place: no row says the conversation is there.
    let window = History::of(9, &records[9..]);
    assert_eq!(
        timeline(&window),
        ["0 \"thanks\" under -", "  1 end under 0"]
    );
    assert_eq!(window.timeline().current(), None);
    assert!(
        window.timeline().earlier(),
        "the state is before the window"
    );
    for index in 0..window.timeline().points().len() {
        assert!(!window.timeline().here(index), "point {index} is placed");
    }
}

#[test]
fn a_window_places_a_point_the_records_it_holds_say() {
    let mut records = two_turns();
    records.push(Arc::new(Record::Rewind { to: 1 })); // 20
    // A turn of its own where the conversation went, which begins with the
    // note that says what it works with: a record the window holds.
    records.push(Arc::new(Record::Started { turn: 3, at_ms: 1 })); // 21
    records.push(Arc::new(said(Message::note("these tools".into())))); // 22
    records.push(Arc::new(user("third"))); // 23

    let window = History::of(9, &records[9..]);

    // `thanks` is still unplaced; `third` was sent from the note's state,
    // which the window holds, so it hangs under `thanks` and is where the
    // conversation stands.
    assert_eq!(
        timeline(&window),
        [
            "0 \"thanks\" under -",
            "  1 end under 0",
            "  2 \"third\" under 0",
            "    3 end under 2",
        ]
    );
    assert_eq!(current(&window), Some("end"));
    assert!(!window.timeline().earlier());
}

#[test]
fn a_branch_that_goes_on_takes_the_row_its_end_stood_at() {
    let records = log(vec![
        started(1),                                // 0
        user("one"),                               // 1
        reply("", "first", &[]),                   // 2
        done(1),                                   // 3
        started(2),                                // 4
        user("two"),                               // 5
        reply("", "second", &[]),                  // 6
        done(2),                                   // 7
        Record::Rewind { to: 4 },                  // 8
        Record::Rewind { to: 7 },                  // 9
        Record::Started { turn: 3, at_ms: 1 },     // 10
        said(Message::note("these tools".into())), // 11
        user("again"),                             // 12
    ]);

    let history = History::of(0, &records);

    // The branch ended where it stood when the first rewind left it, and the
    // conversation went back there. What goes on from that end is the branch
    // going on: the row that said it ended is no end any more, and the
    // prompt takes its place under the branch's last prompt.
    assert_eq!(
        timeline(&history),
        [
            "0 \"one\" under -",
            "  1 \"two\" under 0",
            "    2 \"again\" under 1",
            "      3 end under 2",
        ]
    );
    assert_eq!(current(&history), Some("end"));
    let current = history.timeline().current().unwrap();
    assert!(
        history.timeline().here(current),
        "the end is where it stands"
    );

    // The prompt stands where the end it went on from stood: under the
    // branch's last prompt, at the depth that end had.
    let again = &history.timeline().points()[2];
    assert_eq!(
        (again.prompt(), again.parent, again.depth),
        (Some("again"), Some(1), 2)
    );
}

#[test]
fn a_turn_s_calls_are_points_of_their_own_under_its_prompt() {
    let history = History::of(0, &two_turns());
    let timeline = history.timeline();

    // Each call the reply made is a point before it, hung at one depth under
    // the prompt: the first at the state the reply left, and each after it at
    // the state the call before left. The branch ends where the conversation
    // stands, a row of its own under the last of them.
    assert_eq!(
        self::timeline(&history),
        [
            "0 \"list\" under -",
            "  1 call a:shell exit -1 under 0",
            "  2 call b:shell exit -1 under 0",
            "  3 call c:shell exit -1 under 0",
            "    4 \"thanks\" under 3",
            "      5 end under 4",
        ]
    );
    assert_eq!(current(&history), Some("end"));
    assert!(timeline.here(5));

    // The call a point stands before comes back with what it left.
    let called = timeline.points()[3].call().expect("a point before a call");
    assert_eq!(called.call.id.as_str(), "c");
    assert_eq!(
        called.result.as_ref().map(|result| result.headline()),
        Some("exit -1".into())
    );
}

#[test]
fn going_back_before_a_call_stands_the_conversation_there() {
    // The first reply made two calls, and a rewind goes back to the reply: the
    // point before its first call is where the conversation stands, and the
    // ones after it are still rows to go to.
    let mut records = two_turns();
    records.push(Arc::new(Record::Rewind { to: 4 }));

    let history = History::of(0, &records);

    assert_eq!(
        timeline(&history),
        [
            "0 \"list\" under -",
            "  1 call a:shell exit -1 under 0",
            "  2 call b:shell exit -1 under 0",
            "  3 call c:shell exit -1 under 0",
            "    4 \"thanks\" under 3",
            "      5 end under 4",
        ]
    );
    assert_eq!(current(&history), Some("a"));
    assert!(history.timeline().here(1));
    // The call it stands before is the one the turn goes on with, and its
    // result is what the log says came of it.
    let called = history.timeline().points()[1]
        .call()
        .expect("a point before a call");
    assert_eq!(called.call.id.as_str(), "a");
    assert!(called.result.is_some());
}

#[test]
fn a_state_between_points_stands_the_point_before_it() {
    // A rewind into the middle of a turn: the state is no point's, and the
    // point before it is the one the way ends at.
    let mut records = two_turns();
    records.push(Arc::new(Record::Rewind { to: 8 }));

    let history = History::of(0, &records);
    let timeline = history.timeline();

    assert_eq!(timeline.points().len(), 6);

    // No row says the conversation is on it: it is past the point before it,
    // the last call the reply made, and going there would change the
    // conversation. `here` and `current` agree of every row there is, and
    // that row is the one the timeline opens on.
    assert_eq!(timeline.current(), None);
    let tip = timeline.tip().unwrap();
    let called = timeline.points()[tip]
        .call()
        .expect("a point before a call");
    assert_eq!(called.call.id.as_str(), "b");
    for index in 0..timeline.points().len() {
        assert!(!timeline.here(index), "point {index} is where it stands");
        assert_ne!(timeline.current(), Some(index), "point {index}");
    }
}

mod mirror {
    use super::*;
    use lh_core::status::{Phase, Status};
    use lh_session::{
        client::{Mirror, WantStep},
        machine::{Delta, Live},
        protocol::{Event, Glance, Question, Runtime, Up},
    };

    fn head(next: u64) -> Event {
        Event::Head {
            next,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime::default(),
            catchup: Vec::new(),
        }
    }

    fn record(records: &[Arc<Record>], seq: u64) -> Event {
        Event::Record {
            seq,
            record: records[seq as usize].clone(),
        }
    }

    /// Applies `event` as one encoded byte.
    fn apply(mirror: &mut Mirror, event: Event) {
        mirror.apply(event, None, 0, 1);
    }

    fn subscribes(mirror: &mut Mirror) -> bool {
        matches!(
            mirror.want(&mut 0, false),
            WantStep::Send(Up::Subscribe { .. })
        )
    }

    /// Answers every read the mirror wants from `records`, a byte a record;
    /// with `more`, one read.
    fn read(mirror: &mut Mirror, records: &[Arc<Record>], more: bool) -> Vec<(u64, usize)> {
        let mut reads = Vec::new();
        let mut tag = 0;

        while let WantStep::Send(Up::Read {
            tag: asked,
            before,
            limit,
            ..
        }) = mirror.want(&mut tag, more)
        {
            let from = before.saturating_sub(limit as u64);
            let page = records[from as usize..before as usize].to_vec();
            mirror.page(asked, from, page, None, limit);
            reads.push((from, limit));

            if more {
                break;
            }
        }
        reads
    }

    #[test]
    fn it_reads_back_until_it_shows_a_turn_and_further_when_asked() {
        let records = two_turns();
        let mut mirror = Mirror::new("s").paged(4);

        assert!(subscribes(&mut mirror));
        apply(&mut mirror, head(20));

        // Records 16..20 hold no turn's start; 12..16 hold the second's.
        assert_eq!(read(&mut mirror, &records, false), [(16, 4), (12, 4)]);
        assert_eq!(outline(mirror.history().nodes())[0], "15 turn 2 done");

        assert_eq!(read(&mut mirror, &records, true), [(8, 4)]);
        assert_eq!(
            mirror.history().nodes().len(),
            1,
            "the first turn is not whole yet"
        );

        assert_eq!(read(&mut mirror, &records, true), [(4, 4)]);
        assert_eq!(read(&mut mirror, &records, true), [(0, 4)]);
        assert_eq!(
            mirror.want(&mut 0, true),
            WantStep::Idle,
            "the window begins the log"
        );

        let whole = History::of(0, &records);
        assert_eq!(outline(mirror.history().nodes()), outline(whole.nodes()));
    }

    #[test]
    fn a_missed_record_makes_it_subscribe_again_and_keep_what_still_follows() {
        let records = two_turns();
        let mut mirror = Mirror::new("s").paged(64);

        apply(&mut mirror, head(15));
        read(&mut mirror, &records, false);

        apply(&mut mirror, record(&records, 15));
        apply(&mut mirror, record(&records, 17));
        assert!(subscribes(&mut mirror));

        // Nothing is taken until the owner says where it is.
        apply(&mut mirror, record(&records, 18));
        assert_eq!(mirror.history().next(), 16);

        // It missed nothing it cannot have back: the window is dropped, and
        // read again from the head.
        apply(&mut mirror, head(20));
        assert_eq!(mirror.history().first(), 20);
        read(&mut mirror, &records, false);
        assert_eq!(mirror.history().nodes().len(), 2);

        // A head that follows what it holds changes nothing.
        apply(&mut mirror, head(20));
        assert_eq!(mirror.history().first(), 0);
    }

    #[test]
    fn a_head_that_follows_a_loss_keeps_the_window() {
        let records = two_turns();
        let mut mirror = Mirror::new("s").paged(4);

        apply(&mut mirror, head(20));
        read(&mut mirror, &records, false);
        let first = mirror.history().first();
        assert!(first > 0, "a window, not the whole log");

        // The connection went, but the log did not move: nothing is read
        // again, and the window is as it was.
        mirror.lose();
        apply(&mut mirror, head(20));

        assert_eq!(mirror.history().first(), first);
        assert_eq!(mirror.want(&mut 0, false), WantStep::Idle);
    }

    /// Records 12..20 as they came live, a byte each, after a head with a
    /// non-default glance and status.
    fn live(records: &[Arc<Record>]) -> Mirror {
        let mut mirror = Mirror::new("s").paged(4);
        let glance = Glance {
            name: Some("review".into()),
            profile: "review".into(),
            model: "m".into(),
            ..Glance::default()
        };
        let status = Status {
            run: 1,
            phase: Phase::Tool,
            phase_elapsed_ms: 2_000,
            turn_started_unix_ms: 1_690_000_000_000,
            turn_elapsed_ms: 3_000,
            attempt: 1,
            retry: None,
            call: Some("a".into()),
        };
        let head = Event::Head {
            next: 12,
            glance: Box::new(glance),
            status: Some(status),
            runtime: Runtime::default(),
            catchup: Vec::new(),
        };

        apply(&mut mirror, head);
        for seq in 12..20 {
            apply(&mut mirror, record(records, seq));
        }
        mirror
    }

    #[test]
    fn a_trim_keeps_where_the_log_is_and_all_that_was_told() {
        let records = two_turns();
        let mut mirror = live(&records);

        let question = Question {
            call: "c".into(),
            why: "ask".into(),
            loads: Vec::new(),
        };
        let asked = Live::Asked {
            call: question.call.clone(),
            why: question.why.clone(),
            loads: question.loads.clone(),
        };
        apply(&mut mirror, Event::Live(asked));
        apply(
            &mut mirror,
            Event::Live(Live::Delta(Delta::Text("half a reply".into()))),
        );
        let (glance, status) = (mirror.glance.clone(), mirror.status.clone());
        let shown = outline(mirror.history().nodes());

        // A window that fits loses nothing.
        assert!(!mirror.trim(8));
        assert_eq!(outline(mirror.history().nodes()), shown);

        assert!(mirror.trim(5));
        assert_eq!(mirror.history().first(), 15);
        assert_eq!(mirror.history().next(), 20, "the head is where it was");
        assert_eq!(mirror.glance, glance, "what only a record said is kept");
        assert_eq!(mirror.status, status);
        assert_eq!(mirror.question, Some(question));
        assert_eq!(mirror.stream.text, "half a reply");
        assert_eq!(
            outline(mirror.history().nodes()),
            ["15 turn 2 done", "  16 user thanks", "  18 text welcome",]
        );
    }

    #[test]
    fn a_trim_of_everything_keeps_its_place_and_the_log_still_reads() {
        let records = two_turns();
        let mut mirror = live(&records);

        assert!(mirror.trim(0));
        let window = (mirror.history().first(), mirror.history().next());
        assert_eq!(window, (20, 20));
        assert!(mirror.history().nodes().is_empty());

        // The log itself went nowhere: what went reads back when asked.
        assert_eq!(read(&mut mirror, &records, true), [(16, 4)]);
        assert_eq!(read(&mut mirror, &records, true), [(12, 4)]);
        assert_eq!(outline(mirror.history().nodes())[0], "15 turn 2 done");
    }

    #[test]
    fn a_trim_cuts_the_read_back_a_loss_asked_for() {
        let records = two_turns();
        let mut mirror = live(&records);

        // A loss is not a trim, and a trim is not a connection.
        mirror.lose();
        mirror.trim(5);
        assert!(subscribes(&mut mirror));

        // The window still shows a whole turn, so nothing below what is
        // kept is read again, though the loss reached further back.
        apply(&mut mirror, head(20));
        assert_eq!(mirror.history().first(), 15);
        assert_eq!(mirror.want(&mut 0, false), WantStep::Idle);
    }
}

/// Looks through work groups without teaching a view to infer retry state.
fn attempts(nodes: &[Node]) -> Vec<(u32, bool, bool)> {
    let mut found = Vec::new();

    for node in nodes {
        if let Kind::Failure(tried) = &node.kind {
            found.push((tried.attempt, tried.error.is_some(), tried.retried));
        }
        found.extend(attempts(&node.children));
    }

    found
}

#[test]
fn retry_status_requires_a_later_attempt_of_the_same_model_call() {
    let attempt = |number, error: Option<&str>, wait| {
        Record::Attempt(Attempt {
            attempt: number,
            error: error.map(str::to_owned),
            retry_ms: wait,
            ..Attempt::default()
        })
    };
    let records = log(vec![
        started(1),
        user("go"),
        attempt(1, Some("Busy"), Some(500)),
        attempt(2, Some("Busy"), Some(1000)),
        attempt(3, None, None),
        reply("", "answer", &[]),
        // A distinct call starts from one; it did not retry the successful call.
        attempt(1, Some("Permanent"), None),
        done(1),
    ]);
    let history = History::of(0, &records);
    assert_eq!(
        attempts(history.nodes()),
        [(1, true, true), (2, true, true), (1, true, false)]
    );

    let scheduled = History::of(0, &records[..3]);
    assert_eq!(attempts(scheduled.nodes()), [(1, true, false)]);
}

#[test]
fn a_success_without_a_visible_reply_is_represented_only_when_confirmed() {
    let records = log(vec![started(1), user("go"), measured(10), done(1)]);
    let pending = History::of(0, &records[..3]);
    assert!(attempts(pending.nodes()).is_empty());
    let finished = History::of(0, &records);
    assert_eq!(attempts(finished.nodes()), [(0, false, false)]);

    let visible = log(vec![
        started(1),
        user("go"),
        measured(10),
        reply("thinking", "", &[]),
        done(1),
    ]);
    assert!(attempts(History::of(0, &visible).nodes()).is_empty());
}

#[test]
fn a_summary_attempt_does_not_retry_an_ordinary_failure() {
    let ordinary = Record::Attempt(Attempt {
        attempt: 1,
        error: Some("Failed".into()),
        ..Attempt::default()
    });
    let summary = Record::Attempt(Attempt {
        attempt: 2,
        purpose: Purpose::Summary,
        ..Attempt::default()
    });
    let records = log(vec![started(1), user("go"), ordinary, summary, done(1)]);
    assert_eq!(
        attempts(History::of(0, &records).nodes()),
        [(1, true, false)]
    );
}

#[test]
fn cancelled_attempt_does_not_create_a_duplicate_failure_node() {
    let cancelled = Record::Attempt(Attempt {
        attempt: 1,
        error: Some("Cancelled".into()),
        usage: Some(Usage {
            prompt_tokens: 42,
            completion_tokens: 7,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        }),
        ..Attempt::default()
    });
    let records = log(vec![
        started(1),
        user("go"),
        cancelled,
        Record::Done(Done {
            turn: 1,
            outcome: Outcome::Cancelled,
            failure: None,
            timing: Timing::default(),
        }),
    ]);
    let history = History::of(0, &records);

    // No Kind::Failure node for Cancelled; the turn footer carries the cancelled outcome.
    assert!(attempts(history.nodes()).is_empty());
    let Kind::Turn(turn) = &history.nodes()[0].kind else {
        panic!("expected turn node");
    };
    assert_eq!(turn.usage.prompt, 42);
    assert_eq!(turn.usage.completion, 7);
}

#[test]
fn terminal_failure_is_not_duplicated_above_footer_while_retried_attempts_stay() {
    use lh_core::record::Failure;

    let fail_done = |turn, error: &str, detail: Option<&str>| {
        Record::Done(Done {
            turn,
            outcome: Outcome::Failed,
            failure: Some(Failure {
                error: Some(error.into()),
                detail: detail.map(str::to_owned),
                at: None,
            }),
            timing: Timing::default(),
        })
    };

    // 1. Single terminal failure: redundant Kind::Failure and empty Kind::Work
    //    are dropped, while turn.usage and done.failure remain intact.
    let single = log(vec![
        started(1),
        user("go"),
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 400,
            error: Some("BadRequest".into()),
            detail: Some("bad input".into()),
            usage: Some(Usage {
                prompt_tokens: 55,
                completion_tokens: 4,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            }),
            ..Attempt::default()
        }),
        fail_done(1, "BadRequest", Some("bad input")),
    ]);
    let history = History::of(0, &single);
    assert_eq!(outline(history.nodes()), ["0 turn 1 done", "  1 user go"]);
    assert!(attempts(history.nodes()).is_empty());
    let Kind::Turn(turn) = &history.nodes()[0].kind else {
        panic!("expected turn");
    };
    assert_eq!(turn.usage.prompt, 55);
    assert_eq!(turn.usage.completion, 4);
    let End::Done(done) = &turn.end else {
        panic!("expected done");
    };
    assert_eq!(
        done.failure.as_ref().and_then(|f| f.error.as_deref()),
        Some("BadRequest")
    );

    // 2. Retried attempts followed by matching terminal failure: retried rows
    //    stay intact; only the final redundant failure row is removed.
    let retried = log(vec![
        started(1),
        user("go"),
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 503,
            error: Some("HttpStatus".into()),
            retry_ms: Some(500),
            ..Attempt::default()
        }),
        Record::Attempt(Attempt {
            attempt: 2,
            http_status: 503,
            error: Some("HttpStatus".into()),
            retry_ms: Some(1000),
            ..Attempt::default()
        }),
        Record::Attempt(Attempt {
            attempt: 3,
            http_status: 503,
            error: Some("HttpStatus".into()),
            ..Attempt::default()
        }),
        fail_done(1, "HttpStatus", None),
    ]);
    let history = History::of(0, &retried);
    assert_eq!(
        attempts(history.nodes()),
        [(1, true, true), (2, true, true)]
    );

    // 3. Distinct terminal failure (e.g. summary failed with BadRequest while
    //    turn ended with ContextTooLarge): attempt failure row is preserved.
    let distinct = log(vec![
        started(1),
        user("go"),
        Record::Attempt(Attempt {
            attempt: 1,
            purpose: Purpose::Summary,
            http_status: 400,
            error: Some("BadRequest".into()),
            ..Attempt::default()
        }),
        fail_done(1, "ContextTooLarge", Some("context does not fit")),
    ]);
    let history = History::of(0, &distinct);
    assert_eq!(attempts(history.nodes()), [(1, true, false)]);
}
