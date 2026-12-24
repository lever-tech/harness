use super::resume::{Class, KEY, LOOK, SLICE, STOP_LIMIT, SUBMIT, TAIL_PAGES};
use super::*;
use lh_client::{
    protocol::{Delta, Event, Glance, Live, PAGE_RECORDS, Runtime, WireError},
    record::{Accepted, Done, Outcome, Record, Seq},
    roster::Ended,
};
use lh_core::time::Wall;
use lh_core::{
    conversation::{Message, Role},
    record::{Failure, InputOrigin},
    status::Timing,
};
use std::{sync::Arc, time::Duration};

const CLIENT: &str = "c1";
const SESSION: &str = "s1";

fn accepted(id: u64) -> Accepted {
    Accepted {
        id,
        client: CLIENT.into(),
        key: KEY,
        text: "go".into(),
        own: None,
        files: Vec::new(),
        at_ms: Wall::from_millis(0),
        origin: InputOrigin::View,
    }
}

/// The prompt of a client that is not this run.
fn theirs(id: u64) -> Accepted {
    Accepted {
        client: "c2".into(),
        ..accepted(id)
    }
}

fn ended(seq: Seq) -> Ended {
    Ended {
        seq,
        outcome: Outcome::Completed,
        error: None,
        said: Some("finished".into()),
        resets_ms: None,
        resume_ms: None,
    }
}

fn done(turn: u64, outcome: Outcome) -> Record {
    Record::Done(Done {
        turn,
        outcome,
        failure: None,
        resets_ms: None,
        timing: Timing::default(),
    })
}

fn message(role: Role, text: &str, input: Option<u64>) -> Record {
    let message = match role {
        Role::User => Message::user(text.into()),
        Role::Assistant => Message::assistant(text.into()),
        other => unreachable!("{other:?}"),
    };

    Record::Message {
        message: Box::new(message),
        input,
        completions: Vec::new(),
    }
}

/// A look at the session, as the owner answers a subscription with it.
fn look(next: Seq, catchup: Vec<Record>, held: Vec<Accepted>, ended: Option<Ended>) -> Down {
    Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next,
            glance: Box::new(Glance {
                queue: held,
                turns: 1,
                ..Glance::default()
            }),
            status: None,
            runtime: Runtime {
                ended,
                ..Runtime::default()
            },
            catchup: catchup.into_iter().map(Arc::new).collect(),
        },
    }
}

/// A page of the log, as the owner answers a read: its records begin at
/// `from`, and the run then holds the log from there up.
fn page(tag: u64, from: Seq, records: Vec<Record>) -> Down {
    Down::Page {
        tag,
        session: SESSION.into(),
        from,
        records: records.into_iter().map(Arc::new).collect(),
    }
}

/// One record of the live stream.
fn at(seq: Seq, record: Record) -> Down {
    Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq,
            record: Arc::new(record),
        },
    }
}

/// This run after the first head and the prompt it sent: the log ended at
/// 4 then, so the prompt's own records begin there.
fn begun(text: Option<&str>) -> Mine {
    let mut mine = Mine {
        going: text.is_none(),
        text: text.map(str::to_owned),
        generation: 1,
        ..Mine::default()
    };
    assert!(matches!(mine.submit(SESSION), Step::Send(_)));
    assert!(matches!(
        mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.sent_at, Some(4));

    mine
}

/// The run as a lost connection and its way back leave it: one connection
/// more, asking for the log from the record it last saw.
fn lost(mine: &mut Mine) {
    mine.generation += 1;
    mine.asked = mine.wanted();
}

#[test]
fn the_catchup_that_holds_the_end_ends_the_run_with_its_code() {
    let mut mine = begun(Some("go"));
    for down in [
        at(4, Record::Input(accepted(1))),
        at(
            5,
            Record::Started {
                turn: 1,
                at_ms: Wall::from_millis(0),
            },
        ),
        at(6, message(Role::Assistant, "finished", Some(1))),
    ] {
        assert!(matches!(mine.take(down, SESSION, CLIENT), Ok(Step::Wait)));
    }
    assert_eq!(mine.answer, "finished");

    // Away while the turn ended: the way back asks from record 7, and
    // what the log sends carries the end.
    lost(&mut mine);
    assert_eq!(mine.asked, Some(7));
    let step = mine.take(
        look(8, vec![done(1, Outcome::Completed)], Vec::new(), None),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Done(0))),
        "the catchup ends the turn"
    );
    assert_eq!(mine.answer, "finished", "the reply is the one it was");
}

#[test]
fn a_turn_that_ended_below_the_catchup_is_read_back_and_ends_the_run() {
    let mut mine = begun(Some("go"));
    lost(&mut mine);

    // The log is longer than a catchup carries: the head says where it ends,
    // and the page below it holds the prompt, the reply, and the end.
    let step = mine.take(
        look(40, Vec::new(), Vec::new(), Some(ended(39))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read {
        tag,
        before,
        limit,
        session,
    })) = step
    else {
        panic!("the page below the head is asked for");
    };
    assert_eq!(
        (session.as_str(), before, limit),
        (SESSION, 40, PAGE_RECORDS),
        "the page ends where this run's knowledge does"
    );

    let step = mine.take(
        page(
            tag,
            0,
            (0..40)
                .map(|seq| match seq {
                    30 => Record::Input(accepted(1)),
                    31 => message(Role::Assistant, "finished", Some(1)),
                    32 => done(1, Outcome::Completed),
                    _ => Record::Started {
                        turn: 1,
                        at_ms: Wall::from_millis(0),
                    },
                })
                .collect(),
        ),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Done(0))),
        "the end the page holds is this run's"
    );
    assert_eq!(mine.answer, "finished");
}

#[test]
fn a_prompt_the_catchup_carries_is_not_sent_again() {
    let mut mine = begun(Some("go"));
    lost(&mut mine);

    let step = mine.take(
        look(5, vec![Record::Input(accepted(1))], Vec::new(), None),
        SESSION,
        CLIENT,
    );

    assert!(matches!(step, Ok(Step::Wait)), "the log holds the prompt");
    assert_eq!(mine.id, Some(1));
    assert_eq!(mine.sent_in, 1, "nothing was sent a second time");
}

#[test]
fn a_prompt_nobody_has_is_sent_again_once_a_connection() {
    let mut mine = begun(Some("go"));
    lost(&mut mine);

    // Nothing in the log and nothing in the queue: it never arrived.
    match mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT) {
        Ok(Step::Send(Up::Prompt { tag, key, text, .. })) => {
            assert_eq!((tag, key, text.as_str()), (SUBMIT + 2, KEY, "go"));
        }
        _ => panic!("the prompt goes again"),
    }
    assert_eq!(mine.sent_in, 2);

    // Once for a connection: another head on this one sends nothing.
    let step = mine.take(look(4, Vec::new(), Vec::new(), None), SESSION, CLIENT);

    assert!(matches!(step, Ok(Step::Wait)), "a resend belongs to a loss");
}

#[test]
fn a_run_whose_first_head_never_came_sends_its_prompt_again() {
    // The connection was lost before any head came, so this run knows neither
    // where the log ended nor that the prompt is in it; the way back asks from
    // the log's beginning, and the catchup carries all of it.
    let mut mine = Mine {
        text: Some("go".into()),
        generation: 2,
        sent_in: 1,
        asks: 1,
        asked: Some(0),
        ..Mine::default()
    };

    // Another client's turn is the only end the log holds: this run's prompt
    // is not in it, and the log from its beginning is what says so.
    let step = mine.take(
        look(
            1,
            vec![done(1, Outcome::Completed)],
            Vec::new(),
            Some(ended(0)),
        ),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Send(Up::Prompt { .. }))),
        "the log's beginning holds no prompt of this run's: it goes again"
    );
    assert_eq!(mine.sent_in, 2, "once for the connection it came back on");
}

#[test]
fn another_clients_turn_ending_is_not_this_runs_end() {
    let mut mine = begun(Some("go"));
    lost(&mut mine);

    // Another client's prompt, and the end of its turn, came while this run
    // was away: the session's last end is that turn's, and no record of it
    // names this run's prompt.
    let step = mine.take(
        look(
            6,
            vec![Record::Input(theirs(2)), done(1, Outcome::Completed)],
            Vec::new(),
            Some(ended(5)),
        ),
        SESSION,
        CLIENT,
    );

    // So the run does not end on it: its own prompt is in nobody's hands, and
    // a reply nobody printed comes no closer by ending there.
    match step {
        Ok(Step::Send(Up::Prompt { tag, key, text, .. })) => {
            assert_eq!((tag, key, text.as_str()), (SUBMIT + 2, KEY, "go"));
        }
        other => panic!("the prompt goes again, not this run's end: {other:?}"),
    }
    assert!(mine.answer.is_empty(), "there was no reply to print");
}

#[test]
fn a_done_from_before_the_prompt_is_not_this_runs() {
    let mut mine = begun(Some("go"));
    mine.consumed = Some(4);
    lost(&mut mine);

    // A page that holds another turn's end below the record that took this
    // run's prompt, and the reply of this run's own turn.
    let step = mine.take(
        look(20, Vec::new(), Vec::new(), Some(ended(8))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };

    // That end is not this run's to take: its turn goes on, and the run waits
    // for the end that comes after its own prompt.
    let step = mine.take(
        page(
            tag,
            4,
            vec![
                done(0, Outcome::Completed),
                message(Role::Assistant, "finished", None),
            ],
        ),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Wait)),
        "another turn's end is not this run's"
    );
    assert_eq!(mine.answer, "finished", "the reply is the one it was");
}

#[test]
fn a_replayed_tail_prints_the_answer_once() {
    let mut mine = begun(Some("go"));
    mine.consumed = Some(4);
    lost(&mut mine);

    // The page's records are followed as if they had just arrived: the
    // answer, then the end, in the order the log keeps them.
    let step = mine.take(
        look(20, Vec::new(), Vec::new(), Some(ended(18))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    let step = mine.take(
        page(
            tag,
            0,
            (0..8)
                .map(|seq| match seq {
                    6 => message(Role::Assistant, "finished", None),
                    7 => done(1, Outcome::Completed),
                    _ => Record::Started {
                        turn: 1,
                        at_ms: Wall::from_millis(0),
                    },
                })
                .collect(),
        ),
        SESSION,
        CLIENT,
    );

    assert!(matches!(step, Ok(Step::Done(0))));
    assert_eq!(mine.answer, "finished");
}

#[test]
fn a_page_that_overlaps_its_catchup_prints_the_answer_once() {
    let mut mine = begun(Some("go"));
    for down in [
        at(4, Record::Input(accepted(1))),
        at(5, message(Role::User, "go", Some(1))),
        at(6, message(Role::Assistant, "the answer", None)),
    ] {
        assert!(matches!(mine.take(down, SESSION, CLIENT), Ok(Step::Wait)));
    }
    assert_eq!(mine.answer, "the answer");

    // Away while the turn went on. The way back asks from record 7 and the
    // catchup carries only what it can: the head is far above it, so the span
    // this run holds whole begins at the head, and the records below it — the
    // answer's own among them — are the pages' to reach.
    lost(&mut mine);
    assert_eq!(mine.asked, Some(7));
    let carried = (7..100)
        .map(|seq| match seq {
            90 => message(Role::Assistant, " and more", None),
            _ => Record::Started {
                turn: 1,
                at_ms: Wall::from_millis(0),
            },
        })
        .collect::<Vec<_>>();
    let step = mine.take(
        look(200, carried, Vec::new(), Some(ended(150))),
        SESSION,
        CLIENT,
    );

    // The catchup held no end of the turn's, and the head says one came: the
    // page below what this run holds is asked for.
    let Ok(Step::Send(Up::Read { tag, before, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    assert_eq!(before, 200, "the page ends where the log's head does");
    assert_eq!(
        mine.answer, "the answer and more",
        "the catchup's records are folded once"
    );

    // The page ends where the catchup's own span began: part of it — the
    // answer's text among it — is a record this run folded already.
    let step = mine.take(
        page(
            tag,
            200 - PAGE_RECORDS as Seq,
            (72..200)
                .map(|seq| match seq {
                    90 => message(Role::Assistant, " and more", None),
                    150 => done(1, Outcome::Completed),
                    _ => Record::Started {
                        turn: 1,
                        at_ms: Wall::from_millis(0),
                    },
                })
                .collect(),
        ),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Done(0))),
        "the turn's end is in the page"
    );
    assert_eq!(
        mine.answer, "the answer and more",
        "a record the catchup carried is not folded again by the page that overlaps it"
    );
}

/// A page of the log from `from` to `to`, as the owner answers a read, with
/// the records a hole of this run's holds at the numbers `said` names.
fn hole(from: Seq, to: Seq, said: &[(Seq, Record)]) -> Vec<Record> {
    (from..to)
        .map(|seq| match said.iter().find(|(at, _)| *at == seq) {
            Some((_, record)) => record.clone(),
            None => Record::Started {
                turn: 1,
                at_ms: Wall::from_millis(0),
            },
        })
        .collect()
}

#[test]
fn a_hole_deeper_than_a_page_is_read_whole_and_follows_the_turn_it_holds() {
    let mut mine = begun(Some("go"));
    lost(&mut mine);

    // Away while the turn went on: the way back carries nothing, so what became
    // of the prompt is two pages below the head, and its own record is in the
    // lower of them.
    let step = mine.take(
        look(260, Vec::new(), Vec::new(), Some(ended(259))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, before, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    assert_eq!(before, 260, "the page ends where the log's head does");

    // The upper page holds the turn's end and nothing of the prompt's; the
    // run reads no page before the one that reaches what it folded.
    let step = mine.take(
        page(
            tag,
            132,
            hole(132, 260, &[(200, done(1, Outcome::Completed))]),
        ),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, before, .. })) = step else {
        panic!("the page below the upper one is asked for: {step:?}");
    };
    assert_eq!(before, 132, "the pages go down where they end");

    let step = mine.take(
        page(
            tag,
            4,
            hole(
                4,
                132,
                &[
                    (5, Record::Input(accepted(1))),
                    (6, message(Role::User, "go", Some(1))),
                    (60, message(Role::Assistant, "the answer", None)),
                ],
            ),
        ),
        SESSION,
        CLIENT,
    );

    assert!(
        matches!(step, Ok(Step::Done(0))),
        "the end the upper page holds is the end of the turn the lower one names: {step:?}"
    );
    assert_eq!(mine.answer, "the answer", "the reply is printed once");
}

#[test]
fn two_messages_across_a_page_boundary_are_printed_in_the_logs_order() {
    let mut mine = begun(Some("go"));
    mine.consumed = Some(4);
    lost(&mut mine);

    let step = mine.take(
        look(260, Vec::new(), Vec::new(), Some(ended(259))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    let mut tag = tag;

    // The reply is written across the page boundary: its beginning in the lower
    // page, its end in the upper one, and the turn's end above both.
    let step = mine.take(
        page(
            tag,
            132,
            hole(
                132,
                260,
                &[
                    (180, message(Role::Assistant, "second", None)),
                    (200, done(1, Outcome::Completed)),
                ],
            ),
        ),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag: next, .. })) = step else {
        panic!("the page below the upper one is asked for: {step:?}");
    };
    tag = next;

    let step = mine.take(
        page(
            tag,
            4,
            hole(4, 132, &[(60, message(Role::Assistant, "first", None))]),
        ),
        SESSION,
        CLIENT,
    );

    assert!(matches!(step, Ok(Step::Done(0))), "{step:?}");
    assert_eq!(
        mine.answer, "firstsecond",
        "the pages are read in the log's order, not the order they came in"
    );
}

#[test]
fn a_hole_deeper_than_the_pages_may_read_is_never_answered_with_what_was_read() {
    let mut mine = begun(Some("go"));
    mine.consumed = Some(4);
    lost(&mut mine);

    // The turn's end is in the first page below the head, and the reply it
    // speaks is further back than the pages may read.
    let step = mine.take(
        look(2000, Vec::new(), Vec::new(), Some(ended(1999))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    let mut tag = tag;

    for page_number in 1..=TAIL_PAGES {
        let to = 2000 - (page_number as Seq - 1) * PAGE_RECORDS as Seq;
        let from = to - PAGE_RECORDS as Seq;
        let step = mine.take(
            page(
                tag,
                from,
                hole(from, to, &[(1950, done(1, Outcome::Completed))]),
            ),
            SESSION,
            CLIENT,
        );

        if page_number == TAIL_PAGES {
            // The pages last exactly so long: what they read is not a reply.
            let Err(error) = step else {
                panic!("a hole deeper than the pages is never settled by what they read: {step:?}");
            };
            assert_eq!(error.name(), "RuntimeDisconnected", "it says what it lost");
            assert!(
                error.report(false).contains(SESSION),
                "and names the session: {}",
                error.report(false)
            );
            assert!(mine.answer.is_empty(), "no reply was printed");

            return;
        }

        match step {
            Ok(Step::Send(Up::Read { tag: next, .. })) => tag = next,
            other => panic!("a page asks for the one below it: {other:?}"),
        }
    }
}

#[test]
fn reading_back_gives_up_after_the_pages_it_reads() {
    let mut mine = begun(Some("go"));
    mine.consumed = Some(4);
    lost(&mut mine);

    let step = mine.take(
        look(500, Vec::new(), Vec::new(), Some(ended(499))),
        SESSION,
        CLIENT,
    );
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    let mut tag = tag;
    let mut pages = 1;

    loop {
        // A page that neither ends the turn nor reaches the prompt: the run
        // asks for the one below it, while the pages last.
        match mine.take(
            page(tag, 498, vec![message(Role::User, "more", None)]),
            SESSION,
            CLIENT,
        ) {
            Ok(Step::Send(Up::Read { tag: next, .. })) => {
                pages += 1;
                tag = next;
            }
            Ok(_) => panic!("a page asks for the one below it"),
            Err(error) => {
                assert_eq!(pages, TAIL_PAGES, "the bound is the pages it reads");
                assert_eq!(error.name(), "RuntimeDisconnected", "it says what it lost");
                assert!(
                    error.report(false).contains(SESSION),
                    "and names the session: {}",
                    error.report(false)
                );

                return;
            }
        }
    }
}

#[test]
fn a_wait_is_never_nothing() {
    let clock = Clock::default();
    let mut mine = Mine::default();

    assert_eq!(mine.wait(&clock), LOOK, "a wait is a look");

    // A deadline already passed is found by the check that follows the wait:
    // a wait of nothing would run the loop on the spot, and spin a core.
    mine.deadline = clock.now().checked_sub(Duration::from_secs(1));

    assert_eq!(mine.wait(&clock), SLICE, "never a wait of nothing");
}

#[test]
fn a_deadline_passed_while_stopping_still_ends_the_run() {
    let clock = Clock::default();
    let mut mine = Mine::default();
    mine.stop_requested(&clock);
    assert!(!mine.overdue(&clock), "a stop just asked for is waited on");

    // The person asked to stop, and `--timeout` runs out while the turn goes
    // on: the run still ends, with the clock that ran out.
    mine.deadline = clock.now().checked_sub(Duration::from_secs(1));

    assert!(
        mine.overdue(&clock),
        "the deadline is not stopped by a stop"
    );
    assert_eq!(mine.wait(&clock), SLICE);
}

#[test]
fn a_stop_no_turn_answers_is_bounded() {
    let clock = Clock::default();
    let mut mine = Mine::default();
    mine.stop_requested(&clock);
    assert!(!mine.overdue(&clock));

    // A session that does not answer the stop is not waited on forever, with
    // no `--timeout` and nothing coming.
    mine.stopped_at = clock.now().checked_sub(STOP_LIMIT);

    assert!(mine.overdue(&clock), "a stop is bounded too");
}

#[test]
fn a_stopped_run_sends_nothing() {
    let clock = Clock::default();
    let mut mine = begun(None);

    // The person stops the run while it is away, and the connection comes
    // back with the log gone on past what this run saw: nothing of this
    // run's goes in, `--continue` included.
    lost(&mut mine);
    mine.stop_requested(&clock);
    let step = mine.take(look(40, Vec::new(), Vec::new(), None), SESSION, CLIENT);

    assert!(
        matches!(step, Ok(Step::Wait)),
        "a stopped run asks for nothing"
    );

    // A page asked for before the stop, answered after it, reaches the log's
    // end at the time the request went in: it still does not go again.
    let mut mine = begun(None);
    lost(&mut mine);
    let step = mine.take(look(40, Vec::new(), Vec::new(), None), SESSION, CLIENT);
    let Ok(Step::Send(Up::Read { tag, .. })) = step else {
        panic!("the page below the head is asked for");
    };
    mine.stop_requested(&clock);
    let step = mine.take(page(tag, 0, Vec::new()), SESSION, CLIENT);

    assert!(
        matches!(step, Ok(Step::Wait)),
        "no `Continue` goes in once stopping"
    );
}

#[test]
fn an_interrupted_turn_says_how_to_go_on() {
    let done = Done {
        turn: 1,
        outcome: Outcome::Failed,
        failure: Some(Failure::of::<()>(&Err(Error::new(CUT)))),
        resets_ms: None,
        timing: Timing::default(),
    };

    // Cut off is not a plain failure: the run names it, and leaves going
    // on to whoever asked.
    assert_eq!(finish(&done, SESSION).unwrap(), 1);

    let completed = Done {
        failure: None,
        resets_ms: None,
        outcome: Outcome::Completed,
        ..done
    };
    assert_eq!(finish(&completed, SESSION).unwrap(), 0);
}

#[test]
fn a_lost_write_is_a_departure_only_where_the_reader_left() {
    let full = std::io::Error::from_raw_os_error(libc::ENOSPC);
    let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);

    assert!(
        matches!(unwritten(&full, false), Unwritten::Failed),
        "a full disk is the failure it is, not a reader that left"
    );
    assert!(
        matches!(unwritten(&full, true), Unwritten::Stopping),
        "a stop asked for goes in whatever the write did"
    );
    assert!(
        matches!(unwritten(&broken, false), Unwritten::Failed),
        "a pipe broken elsewhere is no reason to leave quietly"
    );
}

#[test]
fn the_timeout_is_a_whole_number_of_seconds() {
    for (text, expected) in [
        ("30", Some(30)),
        ("86400", Some(86_400)),
        ("0", None),
        ("86401", None),
        ("soon", None),
    ] {
        let args = [
            "run".to_owned(),
            "--session".to_owned(),
            "s".to_owned(),
            "--prompt".to_owned(),
            "hi".to_owned(),
            "--timeout".to_owned(),
            text.to_owned(),
        ];
        let invocation = super::super::grammar::parse(&args).unwrap();

        assert_eq!(
            timeout(&invocation).unwrap_or(None),
            expected,
            "--timeout {text}"
        );
    }
}

#[test]
fn a_prompt_the_session_has_not_named_waits_to_be_stopped() {
    let clock = Clock::default();
    let mut mine = begun(Some("go"));

    // Sent, and the session has not said which prompt it is: there is no
    // request to end it by, and a stop now would be for whatever runs.
    assert_eq!(mine.halt(), Halt::Waiting);
    mine.stop_requested(&clock);
    assert!(!mine.released(&clock), "a stop waits for the name");
    assert_eq!(mine.wait(&clock), LOOK, "a look waits for a message");

    // The bound on waiting is the bound a stop no turn answers has: past it
    // the run goes, and says the session never named the prompt.
    mine.stopped_at = clock.now().checked_sub(STOP_LIMIT);
    mine.deadline = clock.now().checked_sub(Duration::from_secs(1));
    assert!(mine.released(&clock), "the name is not waited on for ever");
    assert_eq!(mine.wait(&clock), SLICE, "and the run goes at once");
}

#[test]
fn what_ending_this_run_takes_follows_what_the_session_says() {
    let clock = Clock::default();
    let mut mine = begun(Some("go"));
    assert_eq!(mine.halt(), Halt::Waiting);

    // The session took the prompt, and that is no turn's word: a prompt it
    // took may wait in the queue, and the record is what names it.
    assert!(matches!(
        mine.take(
            Down::Done {
                tag: mine.submit_tag
            },
            SESSION,
            CLIENT
        ),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Waiting);
    assert_eq!(
        mine.halt().class(),
        None,
        "nothing is sent for a queued prompt"
    );

    // The session names the prompt: it waits for a turn, and is taken back by
    // that name.
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Withdraw(1));
    assert!(!mine.released(&clock), "a withdraw waits to be sent");

    // A turn took it, and only the session's stop ends that turn.
    assert!(matches!(
        mine.take(
            at(
                5,
                Record::Started {
                    turn: 1,
                    at_ms: Wall::from_millis(0)
                }
            ),
            SESSION,
            CLIENT
        ),
        Ok(Step::Wait)
    ));
    assert!(matches!(
        mine.take(
            at(6, message(Role::Assistant, "finished", Some(1))),
            SESSION,
            CLIENT
        ),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Stop);
}

/// A withdraw that went in stands for no stop: the turn may have taken the
/// prompt between the log this run read and the session's word, and then the
/// stop is what ends it -- sent once, and only then is the run released.
#[test]
fn a_withdraw_that_went_in_does_not_stand_for_the_stop_after_it() {
    let clock = Clock::default();
    let mut mine = begun(Some("go"));
    mine.stop_requested(&clock);
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Withdraw(1));

    // The withdraw went in on this run's connection, and sending it is not
    // the prompt going back: nothing says it did.
    mine.told = Some((mine.generation, Class::Withdraw));
    assert!(
        !mine.released(&clock),
        "sending a withdraw releases nothing"
    );
    assert_eq!(mine.wait(&clock), LOOK, "the word is waited on");

    // The turn took the prompt meanwhile: the stop is owed and unsent, and
    // the withdraw that went in does not stand for it.
    assert!(matches!(
        mine.take(
            at(5, message(Role::Assistant, "finished", Some(1))),
            SESSION,
            CLIENT
        ),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Stop);
    assert!(mine.untold(), "a withdraw is not a stop");
    assert!(!mine.stopped());
    assert!(!mine.released(&clock), "the stop waits to be sent");
    assert_eq!(mine.wait(&clock), LOOK);

    // The stop goes in, and only then is there nothing left to tell.
    mine.told = Some((mine.generation, Class::Stop));
    assert!(mine.stopped());
    assert!(mine.released(&clock));
}

/// The session's record of a prompt going back is the word that nothing of
/// the run's is left to end, and a withdraw sent before it is not.
#[test]
fn a_prompt_the_session_took_back_has_nothing_left_to_end() {
    let clock = Clock::default();
    let mut mine = begun(Some("go"));
    mine.stop_requested(&clock);
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    mine.told = Some((mine.generation, Class::Withdraw));
    assert!(!mine.released(&clock));

    assert!(matches!(
        mine.take(
            at(5, Record::Withdrawn { inputs: vec![1] }),
            SESSION,
            CLIENT
        ),
        Ok(Step::Done(130))
    ));
    // The record ends the run and leaves nothing of it to end: no cancel of
    // a turn this run never began.
    assert_eq!(mine.halt(), Halt::Nothing);
    assert!(mine.released(&clock));
    assert!(!mine.stopped());
}

#[test]
fn a_continue_run_stops_the_turn_it_went_on_with() {
    let clock = Clock::default();
    let mut mine = begun(None);

    // A run that only goes on with a session has no prompt of its own: the
    // session has not said it took the request yet, so no turn is named and
    // nothing is sent for one.
    assert_eq!(mine.halt(), Halt::Waiting);
    mine.stop_requested(&clock);
    assert!(
        !mine.released(&clock),
        "a stop waits for the session's word"
    );

    // The session took it: the turn it began is this run's to stop, and the
    // stop needs no id of its own -- the prompt this run went on with is the
    // session's.
    assert!(matches!(
        mine.take(
            Down::Done {
                tag: mine.submit_tag
            },
            SESSION,
            CLIENT
        ),
        Ok(Step::Wait)
    ));
    assert_eq!(mine.halt(), Halt::Stop);
    assert!(mine.untold(), "the stop is owed and unsent");
    assert!(!mine.released(&clock), "a stop waits to be sent");
}

/// A continue the session refused ends the run, and sends no stop: the turn
/// another client runs is nobody's but that client's.
#[test]
fn a_refused_continue_sends_no_stop() {
    let clock = Clock::default();
    let mut mine = begun(None);
    mine.stop_requested(&clock);

    // The session would not take it: the run ends there, with the reason.
    assert!(matches!(
        mine.take(
            Down::Failed {
                tag: mine.submit_tag,
                error: WireError::code("SessionBusy"),
            },
            SESSION,
            CLIENT
        ),
        Ok(Step::Done(1))
    ));

    // And no turn of this run's is named for a stop: what it would stop is
    // whatever the session runs instead.
    assert_eq!(mine.halt().class(), None);
    assert!(!mine.stopped());
}

/// A run that never sent a request has nothing to end and nothing to wait for.
#[test]
fn a_run_that_sent_nothing_has_nothing_to_end() {
    let clock = Clock::default();
    let mine = Mine::default();

    assert_eq!(mine.halt(), Halt::Nothing);
    assert!(mine.released(&clock), "nothing waits for nothing");
}

#[test]
fn a_stop_that_did_not_go_in_is_not_said_to_have() {
    for (timed_out, stopped) in [(true, true), (true, false), (false, true), (false, false)] {
        let said = super::resume::over_said(SESSION, 1, timed_out, stopped);

        // The word is the stop's alone: a withdraw that went in is not one,
        // and a stop that did not go in is not said to have.
        assert_eq!(
            said.contains("asked to stop"),
            stopped,
            "a stop is said only where it went in: {said:?}"
        );
        assert_eq!(said.contains("no stop went in"), !stopped, "{said:?}");
        assert_eq!(said.contains("over its 1 s"), timed_out, "{said:?}");
    }
}

/// A piece of the reply that is arriving.
fn arriving(live: Live) -> Down {
    Down::Event {
        session: SESSION.into(),
        event: Event::Live(live),
    }
}

/// What a run told the reader of `--json` of each message it took.
fn told(mine: &mut Mine, down: Down) -> Vec<events::Event> {
    assert!(matches!(mine.take(down, SESSION, CLIENT), Ok(Step::Wait)));

    std::mem::take(&mut mine.events)
}

#[test]
fn deltas_are_told_from_the_prompt_on_and_taken_back_where_they_come_again() {
    let delta = || arriving(Live::Delta(Delta::Text("fin".into())));
    let shown = || events::Event::TextDelta { text: "fin".into() };
    let mut mine = begun(Some("go"));

    // Another turn's reply is not this run's.
    assert_eq!(told(&mut mine, delta()), []);

    let mut began = told(&mut mine, at(4, Record::Input(accepted(1))));
    began.extend(told(
        &mut mine,
        at(
            5,
            Record::Started {
                turn: 1,
                at_ms: Wall::from_millis(0),
            },
        ),
    ));
    began.extend(told(&mut mine, at(6, message(Role::User, "go", Some(1)))));
    assert_eq!(began, [events::Event::Started], "said once");

    // The model begins again: what it said is void, and said so once.
    assert_eq!(told(&mut mine, delta()), [shown()]);
    let dropped = || arriving(Live::Dropped);
    assert_eq!(told(&mut mine, dropped()), [events::Event::Discarded]);
    assert_eq!(told(&mut mine, dropped()), []);

    // The way back brings the reply that was arriving from its start.
    assert_eq!(told(&mut mine, delta()), [shown()]);
    lost(&mut mine);
    let back = look(7, Vec::new(), Vec::new(), None);
    assert_eq!(told(&mut mine, back), [events::Event::Discarded]);

    // A reply stands for its deltas: nothing is taken back after it.
    assert_eq!(told(&mut mine, delta()), [shown()]);
    let reply = told(&mut mine, at(7, message(Role::Assistant, "finished", None)));
    assert!(
        matches!(reply[..], [events::Event::Reply { .. }]),
        "{reply:?}"
    );
    assert_eq!(told(&mut mine, dropped()), []);
}
