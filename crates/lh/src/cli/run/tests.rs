use super::resume::{KEY, SUBMIT, TAIL_PAGES};
use super::*;
use lh_core::{
    conversation::{Message, Role},
    record::{Failure, InputOrigin},
    status::Timing,
};
use lh_session::{
    protocol::{Event, Glance, PAGE_RECORDS, Runtime},
    record::{Accepted, Done, Outcome, Record, Seq},
    roster::Ended,
};
use std::sync::Arc;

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
        at_ms: 0,
        origin: InputOrigin::View,
    }
}

fn ended(seq: Seq) -> Ended {
    Ended {
        seq,
        outcome: Outcome::Completed,
        error: None,
        said: Some("finished".into()),
    }
}

fn done(turn: u64, outcome: Outcome) -> Record {
    Record::Done(Done {
        turn,
        outcome,
        failure: None,
        timing: Timing::default(),
    })
}

fn message(role: Role, text: &str, input: Option<u64>) -> Record {
    Record::Message {
        message: Box::new(Message::text(role, text.into())),
        input,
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
        at(5, Record::Started { turn: 1, at_ms: 0 }),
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
fn a_head_too_long_to_catch_up_asks_for_the_page_that_ends_the_turn() {
    let mut mine = begun(Some("go"));
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    lost(&mut mine);

    // The log is longer than a catchup carries: the head says where the
    // turn ended, and a page brings back the end and the answer before it.
    let step = mine.take(
        look(40, Vec::new(), Vec::new(), Some(ended(40))),
        SESSION,
        CLIENT,
    );

    match step {
        Ok(Step::Send(Up::Read {
            tag,
            session,
            before,
            limit,
        })) => assert_eq!(
            (tag, session.as_str(), before, limit),
            (SUBMIT + 2, SESSION, 41, PAGE_RECORDS)
        ),
        _ => panic!("the page that ends the turn is asked for"),
    }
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
fn a_done_from_before_the_prompt_is_not_this_runs() {
    let mut mine = begun(Some("go"));
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    mine.taken = true;
    mine.tail = Some(9);

    // A page that holds another turn's end, and none of this one's.
    mine.reading = Some(5);
    let page = Down::Page {
        tag: 5,
        session: SESSION.into(),
        from: 3,
        records: vec![Arc::new(done(0, Outcome::Completed))],
    };

    // That end is not this run's to take, and the run says it lost its
    // own rather than end on another's.
    let error = mine.take(page, SESSION, CLIENT).unwrap_err();
    assert_eq!(error.name(), "RuntimeDisconnected");
}

#[test]
fn a_replayed_tail_prints_the_answer_once() {
    let mut mine = begun(Some("go"));
    assert!(matches!(
        mine.take(at(4, Record::Input(accepted(1))), SESSION, CLIENT),
        Ok(Step::Wait)
    ));
    mine.taken = true;
    mine.tail = Some(8);

    // The page's records are followed as if they had just arrived: the
    // answer, then the end, in the order the log keeps them.
    mine.reading = Some(5);
    let page = Down::Page {
        tag: 5,
        session: SESSION.into(),
        from: 7,
        records: vec![
            Arc::new(message(Role::Assistant, "finished", None)),
            Arc::new(done(1, Outcome::Completed)),
        ],
    };

    assert!(matches!(
        mine.take(page, SESSION, CLIENT),
        Ok(Step::Done(0))
    ));
    assert_eq!(mine.answer, "finished");
}

#[test]
fn reading_back_gives_up_after_the_pages_it_reads() {
    let mut mine = begun(Some("go"));
    mine.taken = true;
    let mut pages = 0;

    loop {
        // A page that neither ends the turn nor reaches the prompt: the
        // run asks for the one before it, while the pages last.
        mine.reading = Some(1);
        let page = Down::Page {
            tag: 1,
            session: SESSION.into(),
            from: 398,
            records: vec![Arc::new(message(Role::User, "more", None))],
        };
        match mine.take(page, SESSION, CLIENT) {
            Ok(Step::Send(Up::Read { .. })) => pages += 1,
            Ok(_) => panic!("a page asks for the one before it"),
            Err(error) => {
                assert_eq!(pages, TAIL_PAGES, "the bound is the pages it reads");
                assert_eq!(error.name(), "RuntimeDisconnected", "it says what it lost");

                return;
            }
        }
    }
}

#[test]
fn an_interrupted_turn_says_how_to_go_on() {
    let done = Done {
        turn: 1,
        outcome: Outcome::Failed,
        failure: Some(Failure::of::<()>(&Err(Error::new(CUT)))),
        timing: Timing::default(),
    };

    // Cut off is not a plain failure: the run names it, and leaves going
    // on to whoever asked.
    assert_eq!(finish(&done, SESSION).unwrap(), 1);

    let completed = Done {
        failure: None,
        outcome: Outcome::Completed,
        ..done
    };
    assert_eq!(finish(&completed, SESSION).unwrap(), 0);
}

#[test]
fn a_completed_turn_the_owner_would_not_archive_says_so() {
    let error = Error::new("SessionRuns").with(Fact::Reason("ab is running; stop it first".into()));
    let (saying, code) = refused("ab", &error);

    assert!(
        saying.starts_with("lh: ab completed; not archived: SessionRuns: ab is running"),
        "{saying}"
    );
    assert_eq!(code, 1);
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
