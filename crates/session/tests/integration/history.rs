//! The tree a log folds to, from records written by hand: the fold checks
//! nothing, so each test says exactly what it is about.
use lh_client::{
    history::{End, History, Id, Kind, Node},
    record::{Done, Edit, EditKind, Entry, Outcome, Record, Seq, Source},
    timeline::What,
};
use lh_core::time::Wall;
use lh_core::{
    conversation::{Assistant, Call, Message, ToolResult},
    record::{Attempt, Purpose},
    status::Timing,
    usage::Usage,
};
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

fn started(turn: u64) -> Record {
    Record::Started {
        turn,
        at_ms: Wall::from_millis(1),
    }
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
        message: Box::new(Message::user(text.into())),
        input: Some(1),
        completions: Vec::new(),
    }
}

fn reply(reasoning: &str, text: &str, calls: &[&str]) -> Record {
    let some = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    let call = |id: &&str| Call::shell((*id).into(), json!({ "command": id }).to_string());

    said(Message::Assistant(Assistant {
        reasoning: some(reasoning),
        content: some(text),
        tool_calls: calls.iter().map(call).collect(),
        provider_state: None,
    }))
}

fn result(call: &str) -> Record {
    let result = ToolResult::exited(0);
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
        resets_ms: None,
        timing: Timing::default(),
    })
}

fn compacted(keep: &[u64], summary: &str) -> Record {
    let checkpoint = Message::Checkpoint(summary.into());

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
                Kind::User(said) => format!("user {}", said.content().unwrap()),
                Kind::Work => "work".into(),
                Kind::Thought(said) => format!("thought {}", said.reasoning().unwrap()),
                Kind::Text(said) => format!("text {}", said.content().unwrap()),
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
                        edited.written().as_deref().unwrap_or("-"),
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

/// One line per point of the timeline, set in as it stands, and which one
/// the conversation is at.
fn timeline(history: &History) -> Vec<String> {
    let timeline = history.timeline();

    (timeline.points().iter().enumerate())
        .map(|(index, point)| {
            let what = match &point.what {
                What::Prompt(text) => format!("{text:?}"),
                What::End => "end".to_owned(),
                What::Call { call, result } => {
                    let went = (result.as_ref()).map_or("-".into(), |result| result.headline());

                    format!("call {} {went}", call.id)
                }
            };
            let now = match timeline.now() == Some(index) {
                true => " now",
                false => "",
            };

            format!("{}{what} at {}{now}", "  ".repeat(point.depth), point.to)
        })
        .collect()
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

/// `records` with a rewind to each of `tos` after them.
fn went(mut records: Vec<Arc<Record>>, tos: &[Seq]) -> Vec<Arc<Record>> {
    records.extend(tos.iter().map(|to| Arc::new(Record::Rewind { to: *to })));
    records
}

#[test]
fn a_rewind_leaves_the_path_the_conversation_is_on() {
    // Back to where the first two calls had their results.
    let mut records = went(two_turns(), &[8]); // 20
    records.extend(log(vec![started(3), user("other way")])); // 21, 22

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
    assert_eq!(history.last_done(), None);

    // The way it left stands one step in, right after what it left from, and
    // the way it is on goes on straight down.
    assert_eq!(
        timeline(&history),
        [
            "\"list\" at 0",
            "  call a exit 0 at 4",
            "  call b exit 0 at 7",
            "    call c exit 0 at 10",
            "  \"thanks\" at 15",
            "  end at 19",
            "\"other way\" at 21",
            "end at 22 now",
        ]
    );
}

#[test]
fn going_forward_shows_all_that_going_back_left() {
    let whole = History::of(0, &two_turns());

    // Back and forward once, twice, and by way of the very beginning.
    for tos in [&[8, 19][..], &[8, 19, 1, 19], &[15, 0, 19]] {
        let mut history = History::of(0, &two_turns());
        for record in went(Vec::new(), tos) {
            history.push(&record);
        }

        assert_eq!(outline(history.nodes()), outline(whole.nodes()), "{tos:?}");
        assert_eq!(history.last_done(), whole.last_done());
        assert_eq!(timeline(&history), timeline(&whole), "{tos:?}");

        // Folded at once it is what it was record by record.
        let folded = History::of(0, &went(two_turns(), tos));
        assert_eq!(outline(folded.nodes()), outline(whole.nodes()));
    }
}

#[test]
fn a_timeline_lists_the_same_points_wherever_the_conversation_stands() {
    let points = |tos: &[Seq]| {
        let mut points = timeline(&History::of(0, &went(two_turns(), tos)));
        for point in &mut points {
            *point = point.trim_end_matches(" now").to_owned();
        }
        points
    };

    let before = points(&[]);
    for to in [0, 4, 7, 10, 15, 19] {
        assert_eq!(points(&[to]), before, "from record {to}");
        assert_eq!(points(&[to, 19]), before, "back from record {to}");
    }
}

#[test]
fn a_path_through_both_ways_is_told_apart_from_the_way_it_left() {
    let mut records = went(two_turns(), &[8]); // 20
    records.extend(log(vec![started(3), user("other way")])); // 21, 22
    let records = went(records, &[19]); // 23

    // The conversation is on the first way again: the other one is the one
    // that stands in.
    assert_eq!(
        timeline(&History::of(0, &records)),
        [
            "\"list\" at 0",
            "  call a exit 0 at 4",
            "  call b exit 0 at 7",
            "  \"other way\" at 21",
            "  end at 22",
            "  call c exit 0 at 10",
            "\"thanks\" at 15",
            "end at 19 now",
        ]
    );
}

/// Three turns, a second way from after the first, two turns long, and a
/// third way from the same place.
fn three_ways() -> Vec<Arc<Record>> {
    log(vec![
        started(1),
        user("one"),
        reply("", "first", &[]),
        done(1), // 3
        started(2),
        user("two"),
        reply("", "second", &[]),
        done(2),
        started(3),
        user("three"),
        reply("", "third", &[]),
        done(3), // 11
        Record::Rewind { to: 4 },
        started(4),
        user("another"),
        reply("", "other", &[]),
        done(4),
        started(5),
        user("deeper"),
        reply("", "deep", &[]),
        done(5), // 20
        Record::Rewind { to: 13 },
        started(6),
        user("third way"), // 23
    ])
}

#[test]
fn prompts_sent_from_one_state_stand_side_by_side() {
    let history = History::of(0, &three_ways());

    assert_eq!(
        timeline(&history),
        [
            "\"one\" at 0",
            "  \"two\" at 4",
            "  \"three\" at 8",
            "  end at 11",
            "  \"another\" at 13",
            "  \"deeper\" at 17",
            "  end at 20",
            "\"third way\" at 22",
            "end at 23 now",
        ]
    );
    named(&history);
    // The turns a rewind left before anything was said in them are none.
    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 done",
            "  1 user one",
            "  2 text first",
            "22 turn 6 open",
            "  23 user third way",
        ]
    );
}

#[test]
fn the_prompt_gone_back_to_is_the_one_the_conversation_is_at() {
    // Three prompts were sent from one state: going to before any of them is
    // the same state, and the one named is the one it is at.
    for (to, at) in [
        (4, "\"two\" at 4 now"),
        (13, "\"another\" at 13 now"),
        (22, "\"third way\" at 22 now"),
    ] {
        let history = History::of(0, &went(three_ways(), &[to]));
        let timeline = timeline(&history);

        assert_eq!(
            timeline.iter().filter(|row| row.ends_with("now")).count(),
            1
        );
        assert!(timeline.iter().any(|row| row == at), "{timeline:?}");
        assert!(history.timeline().point(to).unwrap().here);
    }
}

#[test]
fn a_window_that_begins_mid_log_says_what_stands_before_it() {
    // Back to before the first prompt, which the window does not hold.
    let records = went(two_turns(), &[1]);
    let window = History::of(9, &records[9..]);

    assert_eq!(
        timeline(&window),
        ["  call c exit 0 at 10", "\"thanks\" at 15", "end at 19"]
    );
    assert!(window.timeline().earlier());
    assert!(window.nodes().is_empty());

    // Another way from there is one the window holds, beside the one it
    // began in.
    let mut records = records;
    records.extend(log(vec![
        started(3),                                // 21
        said(Message::note("these tools".into())), // 22
        user("third"),                             // 23
    ]));
    let window = History::of(9, &records[9..]);

    assert_eq!(
        timeline(&window),
        [
            "    call c exit 0 at 10",
            "  \"thanks\" at 15",
            "  end at 19",
            "\"third\" at 22",
            "end at 23 now",
        ]
    );
    assert!(!window.timeline().earlier());
    assert_eq!(
        outline(window.nodes()),
        ["21 turn 3 open", "  23 user third"]
    );
}

#[test]
fn a_way_gone_back_to_goes_on_where_it_ended() {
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
        started(3),                                // 10
        said(Message::note("these tools".into())), // 11
        user("again"),                             // 12
    ]);
    let history = History::of(0, &records);

    assert_eq!(
        timeline(&history),
        [
            "\"one\" at 0",
            "\"two\" at 4",
            "\"again\" at 11",
            "end at 12 now",
        ]
    );
    assert_eq!(
        outline(history.nodes()),
        [
            "0 turn 1 done",
            "  1 user one",
            "  2 text first",
            "4 turn 2 done",
            "  5 user two",
            "  6 text second",
            "10 turn 3 open",
            "  12 user again",
        ]
    );
}

#[test]
fn going_back_before_a_call_stands_the_conversation_there() {
    let history = History::of(0, &went(two_turns(), &[4]));

    assert_eq!(
        timeline(&history),
        [
            "\"list\" at 0",
            "  call a exit 0 at 4 now",
            "  call b exit 0 at 7",
            "  call c exit 0 at 10",
            "\"thanks\" at 15",
            "end at 19",
        ]
    );
    // The turn that runs it writes its result to the reply that made it.
    let mut records = went(two_turns(), &[4]); // 20
    records.extend(log(vec![started(3), allowed("a"), result("a")]));
    let history = History::of(0, &records);

    assert!(outline(history.nodes()).contains(&"    4 call a decided ran".to_owned()));
    assert!(history.waiting("a").is_none());
    assert!(history.waiting("b").is_some());
}

mod mirror {
    use super::*;
    use lh_client::{
        mirror::{Mirror, WantStep},
        protocol::{Delta, Event, Glance, Live, Question, Runtime, Up},
    };
    use lh_core::status::{Phase, Status};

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
            turn_started_unix_ms: Wall::from_millis(1_690_000_000_000),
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
            resets_ms: None,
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
            resets_ms: None,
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
