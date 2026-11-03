//! Independent originating-view acceptance: literal receipts/end fences, not
//! an expected queue derived by the production reconciliation helper. Unrun.
use crate::{Act, Cmd, Msg, Reply, TextEdit, View, input::Input, machine::Pending};
use lh_core::{
    authority::{Receipt, Returned},
    event::AuthorityEvent,
    keys::{Code, Key},
};
use serde_json::json;

fn view() -> View {
    let mut view = crate::View::sample();
    view.apply(AuthorityEvent::Control {
        incarnation: "owner".into(),
        run: Some(7),
        seen: 19,
    });
    status(&mut view, Some(19), &[]);
    view
}
fn receipt(input: u64, id: u64) -> Receipt {
    Receipt {
        input,
        client: "0000000000000001".into(),
        id,
    }
}
fn status_event(end: Option<u64>, queued: &[Receipt], log_failed: bool) -> AuthorityEvent {
    AuthorityEvent::Status {
        incarnation: "owner".into(),
        end,
        run: Some(7),
        busy: true,
        warming: Default::default(),
        failure: None,
        warnings: Vec::new(),
        queued: queued.to_vec(),
        returned: Vec::new(),
        log_failed,
    }
}
fn status(view: &mut View, end: Option<u64>, queued: &[Receipt]) {
    view.apply(status_event(end, queued, false));
}
fn submit(view: &mut View, text: &str) -> u64 {
    view.dispatch(Msg::Edit(TextEdit {
        start: 0,
        end: view.core.prompt.text.len(),
        text: text.into(),
    }));
    let commands = view.dispatch(Msg::Act { action: Act::Send });
    match commands.as_slice() {
        [Cmd::Submit { id, .. }] => *id,
        _ => panic!("one submit: {commands:?}"),
    }
}
fn accepted(view: &mut View, id: u64, receipt: &Receipt, end: u64) {
    // Handwritten completion wire also qualifies the browser's new metadata.
    view.dispatch(
        serde_json::from_value(json!({
            "type":"done", "id":id, "reply":{"type":"submitted", "reply":{
                "receipt":receipt, "queued":true, "log_end":end
            }}
        }))
        .unwrap(),
    );
}
fn returned(view: &mut View, receipt: &Receipt, text: &str) {
    let entry = Returned {
        receipt: receipt.clone(),
        text: text.into(),
        fenced: false,
        sequence: 1,
    };
    view.apply(AuthorityEvent::Delivery {
        incarnation: "owner".into(),
        recipient: "origin".into(),
        generation: 1,
        entries: vec![entry],
    });
}
fn done(view: &mut View, id: u64, reply: Reply) {
    view.dispatch(Msg::Done { id, reply });
}
fn failed(view: &mut View, id: u64, error: &str) {
    let error = error.into();
    view.dispatch(Msg::Failed {
        id,
        error,
        uncertain: false,
    });
}
fn send(view: &mut View) -> Vec<Cmd> {
    view.dispatch(Msg::Act { action: Act::Send })
}
fn cancel(run: u64) -> Msg {
    let incarnation = "owner".into();
    Msg::Act {
        action: Act::Cancel { incarnation, run },
    }
}
fn send_now(run: u64) -> Act {
    let incarnation = "owner".into();
    Act::SendNow { incarnation, run }
}
fn held_text(view: &View, id: u64) -> &String {
    let Pending::Submit(text) = &view.pending[&id] else {
        panic!("submit owns body")
    };
    text
}

#[test]
fn duplicate_text_is_not_disposition_and_reply_order_is_not_queue_order() {
    let mut v = view();
    let a = submit(&mut v, "same\nwhole body");
    let b = submit(&mut v, "same\nwhole body");
    let (first, second) = (receipt(11, 201), receipt(12, 202));
    accepted(&mut v, b, &second, 110);
    accepted(&mut v, a, &first, 100);
    assert_eq!(
        v.core.pending_admissions,
        [(first, 100), (second.clone(), 110)]
    );
    assert_eq!(v.core.pending, ["same\nwhole body", "same\nwhole body"]);
    v.core.entered("same\nwhole body");
    assert_eq!(
        v.core.pending.len(),
        2,
        "a user row is not a receipt disposition"
    );
    status(&mut v, Some(120), std::slice::from_ref(&second));
    assert_eq!(v.core.pending_admissions, [(second, 110)]);
    assert_eq!(v.core.pending, ["same\nwhole body"]);
    let live = v.doc().live.unwrap();
    let queued: Vec<_> = (live.iter())
        .filter(|row| matches!(row.kind, crate::projection::Kind::Queued { .. }))
        .collect();
    assert_eq!(
        queued.len(),
        1,
        "one logical queue projection, never a footer duplicate"
    );
    let text: String = queued[0].runs.iter().map(|run| run.t.as_str()).collect();
    assert_eq!(text, "» same …");
}

#[test]
fn pre_admission_and_out_of_order_statuses_never_erase_newer_accepted_text() {
    let mut v = view();
    let a = submit(&mut v, "old body");
    status(&mut v, Some(90), &[]);
    accepted(&mut v, a, &receipt(11, 201), 100);
    assert_eq!(v.core.pending, ["old body"]);
    let count = v.state().queued.count;
    assert_eq!(
        count, 1,
        "a pre-admission public count cannot hide local work"
    );
    let b = submit(&mut v, "newer accepted body");
    accepted(&mut v, b, &receipt(12, 202), 200);
    status(&mut v, None, &[]);
    assert_eq!(v.core.pending, ["old body", "newer accepted body"]);
    v.apply(status_event(None, &[], true));
    assert!(
        v.core.log_failed,
        "a fault without a usable end still reports its token"
    );
    assert_eq!(v.core.pending, ["old body", "newer accepted body"]);
    status(&mut v, Some(150), &[]);
    assert_eq!(v.core.pending, ["newer accepted body"]);
    status(&mut v, Some(120), &[receipt(11, 201)]);
    assert_eq!(
        v.core.pending,
        ["newer accepted body"],
        "an older whole status is ignored"
    );
    status(&mut v, Some(220), &[receipt(12, 202)]);
    status(&mut v, Some(221), &[]);
    assert!(v.core.pending.is_empty());
    status(&mut v, Some(200), &[receipt(12, 202)]);
    assert!(
        v.core.pending.is_empty(),
        "old receipts cannot resurrect bodies"
    );
    let c = submit(&mut v, "HTTP completion arrives last");
    status(&mut v, Some(300), &[]);
    accepted(&mut v, c, &receipt(13, 203), 250);
    assert!(
        v.core.pending.is_empty(),
        "consumption can precede completion"
    );
}

#[test]
fn receipts_share_metadata_not_other_views_private_bodies() {
    let mut origin = view();
    let mut other = view();
    let id = submit(
        &mut origin,
        "private queued body 64f2\ncomplete second line",
    );
    let own = receipt(11, 201);
    accepted(&mut origin, id, &own, 100);
    status(&mut origin, Some(110), std::slice::from_ref(&own));
    status(&mut other, Some(110), std::slice::from_ref(&own));
    assert_eq!(other.state().queued.count, 1);
    assert!(other.core.pending.is_empty());
    let public = serde_json::to_string(&(other.state(), other.doc())).unwrap();
    assert!(!public.contains("private queued body 64f2"));
    assert!(!public.contains("complete second line"));
    let mut foreign = own;
    foreign.client = "0000000000000002".into();
    status(&mut origin, Some(120), &[foreign]);
    let message = "same input/id with a different client is not our receipt";
    assert!(origin.core.pending.is_empty(), "{message}");
}

#[test]
fn an_exact_private_return_cannot_clear_a_newer_admission_or_resurrect_on_late_reply() {
    let mut v = view();
    let a = submit(&mut v, "returned original");
    let b = submit(&mut v, "newer accepted");
    let first = receipt(11, 201);
    accepted(&mut v, b, &receipt(12, 202), 200);
    v.core.prompt.set("newer typing".into());
    returned(&mut v, &first, "returned original");
    accepted(&mut v, a, &first, 100);
    assert_eq!(v.core.pending, ["newer accepted"]);
    // Typing is never replaced: the returned original waits in Up history.
    assert_eq!(v.core.prompt.text, "newer typing");
    v.core.prompt.key(Key::new(Code::Up)).unwrap();
    assert_eq!(v.core.prompt.text, "returned original");
    v.core.prompt.key(Key::new(Code::Down)).unwrap();
    assert_eq!(v.core.prompt.text, "newer typing");
    v.apply(AuthorityEvent::Returned {
        incarnation: "owner".into(),
        sequence: 2,
        text: "unrelated legacy return".into(),
    });
    let message = "an uncorrelated return is not a queue clear";
    assert_eq!(v.core.pending, ["newer accepted"], "{message}");
}

#[test]
fn queue_storage_is_bounded_but_a_full_queue_still_accepts_empty_enter() {
    let mut v = view();
    for index in 1..=128 {
        let id = submit(&mut v, "x");
        accepted(&mut v, id, &receipt(index, index), index + 19);
    }
    v.dispatch(Msg::Edit(TextEdit {
        start: 0,
        end: 0,
        text: "kept unsent".into(),
    }));
    assert!(send(&mut v).is_empty());
    assert_eq!(v.core.prompt.text, "kept unsent");
    assert_eq!(v.core.pending.len(), 128);
    v.core.prompt.set(String::new());
    let action = v.state().send;
    assert_eq!(action, send_now(7));
    let commands = v.dispatch(Msg::Act { action });
    assert!(matches!(commands.as_slice(), [Cmd::SendNow { run: 7, .. }]));
}

#[test]
fn queue_bodies_survive_same_owner_reseed_but_not_authority_replacement() {
    let mut v = view();
    let id = submit(&mut v, "still accepted");
    accepted(&mut v, id, &receipt(11, 201), 100);
    reseed(&mut v, true, "owner");
    assert_eq!(v.core.pending, ["still accepted"]);
    v.apply(AuthorityEvent::Control {
        incarnation: "replacement".into(),
        run: None,
        seen: 0,
    });
    status(&mut v, Some(300), &[receipt(11, 201)]);
    assert!(v.core.pending.is_empty());
}

#[test]
fn completion_moves_one_allocation_and_byte_backpressure_keeps_the_unsent_original() {
    let mut v = view();
    let text = "x".repeat(crate::prompt::INPUT_LIMIT);
    for index in 1..=16 {
        let id = submit(&mut v, &text);
        let allocation = held_text(&v, id).as_ptr();
        accepted(&mut v, id, &receipt(index, index), index + 19);
        let moved = v.core.pending.last().unwrap().as_ptr();
        assert_eq!(moved, allocation, "move, not a second retained body");
    }
    v.core.prompt.set("not lost at byte bound".into());
    assert!(send(&mut v).is_empty());
    assert_eq!(v.core.prompt.text, "not lost at byte bound");
    let retained: usize = v.core.pending.iter().map(String::capacity).sum();
    assert_eq!(retained, 4 * 1024 * 1024);
}

fn reseed(view: &mut View, reset: bool, incarnation: &str) {
    let snapshot = lh_core::Snapshot {
        incarnation: incarnation.into(),
        run: Some(7),
        seen: 90,
        busy: true,
        cursor: Default::default(),
        head: Default::default(),
    };
    view.apply(if reset {
        AuthorityEvent::Reset { snapshot }
    } else {
        AuthorityEvent::Snapshot(snapshot)
    });
}

#[test]
fn same_owner_reseed_keeps_held_submit_original_but_discards_unrelated_effects() {
    for reset in [false, true] {
        let mut v = view();
        let old = submit(&mut v, "already admitted");
        let old_receipt = receipt(10, 200);
        accepted(&mut v, old, &old_receipt, 80);
        let held = submit(&mut v, "held original\ncomplete second line");
        let allocation = held_text(&v, held).as_ptr();
        let unrelated = v.dispatch(Msg::Act {
            action: Act::Session { id: None },
        });
        let [Cmd::Command { id: unrelated, .. }] = unrelated.as_slice() else {
            panic!("one unrelated effect")
        };
        let own = receipt(11, 201);
        status(&mut v, Some(120), &[old_receipt.clone(), own.clone()]);
        reseed(&mut v, reset, "owner");
        assert_eq!(v.pending.len(), 1);
        assert!(v.pending.contains_key(&held));
        assert_eq!(v.core.pending, ["already admitted"]);
        let message = v.core.message.clone();
        failed(&mut v, *unrelated, "stale failure");
        done(&mut v, *unrelated, Reply::Ok);
        assert_eq!(v.core.message, message, "unrelated completion stays stale");
        accepted(&mut v, held, &own, 100);
        assert!(v.pending.is_empty());
        assert_eq!(
            v.core.pending,
            ["already admitted", "held original\ncomplete second line"]
        );
        assert_eq!(
            v.core.pending_admissions,
            [(old_receipt, 80), (own.clone(), 100)]
        );
        let moved = v.core.pending[1].as_ptr();
        assert_eq!(
            moved, allocation,
            "reseed and completion move the same original"
        );
        status(&mut v, Some(130), &[own]);
        assert_eq!(v.core.pending, ["held original\ncomplete second line"]);
    }
}

#[test]
fn same_owner_reseed_keeps_disposition_before_a_held_completion() {
    for reset in [false, true] {
        for disposed in [false, true] {
            let mut v = view();
            let held = submit(&mut v, "disposed original");
            let own = receipt(11, 201);
            if disposed {
                returned(&mut v, &own, "disposed original");
            } else {
                status(&mut v, Some(150), &[]);
            }
            reseed(&mut v, reset, "owner");
            assert!(v.pending.contains_key(&held));
            accepted(&mut v, held, &own, 100);
            assert!(v.pending.is_empty());
            assert!(
                v.core.pending.is_empty(),
                "consumed/returned input cannot resurrect"
            );
            if disposed {
                assert_eq!(v.core.prompt.text, "disposed original");
            }
        }
    }
}

#[test]
fn delayed_explicit_rejection_after_same_owner_reseed_keeps_new_typing_and_full_original() {
    for reset in [false, true] {
        let mut v = view();
        let held = submit(&mut v, "rejected original\ncomplete second line");
        v.core.prompt.set("newer typing".into());
        v.core.prompt.cursor = 3;
        v.core.prompt.scroll = 2;
        reseed(&mut v, reset, "owner");
        done(&mut v, held, Reply::Answered(true));
        assert!(
            v.pending.contains_key(&held),
            "wrong-kind reply cannot consume original"
        );
        failed(&mut v, held, "explicit rejection");
        assert!(v.pending.is_empty());
        assert!(v.core.pending.is_empty());
        assert_eq!(v.core.prompt.text, "newer typing");
        assert_eq!((v.core.prompt.cursor, v.core.prompt.scroll), (3, 2));
        assert_eq!(v.core.message, "not sent; the complete draft was retained");
        v.core.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(
            v.core.prompt.text,
            "rejected original\ncomplete second line"
        );
        v.core.prompt.key(Key::new(Code::Down)).unwrap();
        assert_eq!(v.core.prompt.text, "newer typing");
        let message = v.core.message.clone();
        failed(&mut v, held, "duplicate rejection");
        accepted(&mut v, held, &receipt(11, 201), 100);
        assert_eq!(v.core.message, message);
        assert_eq!(v.core.prompt.text, "newer typing");
        assert!(v.core.pending.is_empty());
    }
}

#[test]
fn replacement_and_explicit_view_reset_invalidate_held_submit_completions() {
    for reset in [false, true] {
        let mut v = view();
        let success = submit(&mut v, "old owner success");
        let failure = submit(&mut v, "old owner rejection");
        v.core.prompt.set("replacement draft".into());
        reseed(&mut v, reset, "replacement");
        assert!(v.pending.is_empty());
        let message = v.core.message.clone();
        accepted(&mut v, success, &receipt(11, 201), 100);
        failed(&mut v, failure, "old rejection");
        assert_eq!(v.core.message, message);
        assert_eq!(v.core.prompt.text, "replacement draft");
        assert!(v.core.pending.is_empty());
    }
    let mut v = view();
    let held = submit(&mut v, "before explicit view reset");
    v.dispatch(Msg::Reset);
    accepted(&mut v, held, &receipt(11, 201), 100);
    failed(&mut v, held, "stale");
    assert!(v.pending.is_empty());
    assert!(v.core.pending.is_empty());
    assert!(v.core.prompt.text.is_empty());
}

// No completion is delivered here: the pressure is genuinely in-flight,
// not already-admitted presentation bodies or fabricated bookkeeping.
fn hold_submissions(count: usize, text: &str) -> (View, Vec<(u64, Receipt)>) {
    let mut v = view();
    let held: Vec<_> = (1..=count)
        .map(|index| {
            (
                submit(&mut v, text),
                receipt(index as u64, index as u64 + 200),
            )
        })
        .collect();
    assert_eq!(v.pending.len(), count);
    assert!(v.core.pending.is_empty());
    let receipts: Vec<_> = held.iter().map(|(_, receipt)| receipt.clone()).collect();
    status(&mut v, Some(500), &receipts);
    v.core.activity = Some("working");
    (v, held)
}

/// The id of the one exact escape control `commands` hold.
fn control_id(commands: &[Cmd], cancel: bool, run: u64) -> u64 {
    let (id, incarnation, target) = match commands {
        [
            Cmd::Cancel {
                id,
                incarnation,
                run,
            },
        ] if cancel => (id, incarnation, run),
        [
            Cmd::SendNow {
                id,
                incarnation,
                run,
            },
        ] if !cancel => (id, incarnation, run),
        _ => panic!("one exact escape control: {commands:?}"),
    };
    assert_eq!((incarnation.as_str(), *target), ("owner", run));
    *id
}

#[test]
fn held_completion_saturation_allows_only_bounded_escape_controls_and_retains_body_limits() {
    for (count, text, bytes) in [
        (128, "x".into(), 128),
        (16, "x".repeat(crate::prompt::INPUT_LIMIT), 4 * 1024 * 1024),
    ] {
        let (mut v, held) = hold_submissions(count, &text);
        let first = held[0].0;
        let allocation = held_text(&v, first).as_ptr();
        let retained = |v: &View| {
            let held = v.pending.values().map(|pending| match pending {
                Pending::Submit(text) => text.capacity(),
                _ => 0,
            });
            held.sum::<usize>() + v.core.pending.iter().map(String::capacity).sum::<usize>()
        };
        assert_eq!(retained(&v), bytes);
        v.core.prompt.set("kept unsent".into());
        assert!(send(&mut v).is_empty());
        assert_eq!(v.core.prompt.text, "kept unsent");
        assert_eq!(v.pending.len(), count);
        let session = Act::Session {
            id: Some("other".into()),
        };
        assert!(v.dispatch(Msg::Act { action: session }).is_empty());
        assert_eq!(v.core.prompt.text, "kept unsent");
        v.core.prompt.set("/session".into());
        assert!(send(&mut v).is_empty(), "picker cannot bypass effect bound");
        assert_eq!(v.core.prompt.text, "/session");
        v.core.prompt.set(String::new());
        v.local.pick = None;
        let cancelled = control_id(&v.dispatch(cancel(7)), true, 7);
        let send_action = v.state().send;
        assert_eq!(send_action, send_now(7));
        let sent = control_id(
            &v.dispatch(Msg::Act {
                action: send_action.clone(),
            }),
            false,
            7,
        );
        for _ in 0..256 {
            for message in [
                cancel(7),
                Msg::Act {
                    action: send_action.clone(),
                },
                Msg::Act {
                    action: send_now(7),
                },
            ] {
                assert!(v.dispatch(message).is_empty(), "held controls coalesce");
            }
        }
        assert_eq!(v.pending.len(), count + 2);
        assert_eq!(retained(&v), bytes);
        done(&mut v, cancelled, Reply::Answered(true));
        let refused = v.dispatch(cancel(7)).is_empty();
        assert!(refused, "wrong-kind completion cannot release control");
        done(&mut v, cancelled, Reply::Ok);
        done(&mut v, sent, Reply::Ok);
        v.apply(AuthorityEvent::Control {
            incarnation: "owner".into(),
            run: Some(8),
            seen: 500,
        });
        let next_cancel = control_id(&v.dispatch(cancel(8)), true, 8);
        let next_send = control_id(
            &v.dispatch(Msg::Act {
                action: send_now(8),
            }),
            false,
            8,
        );
        assert!(next_cancel > sent && next_send > next_cancel);
        done(&mut v, cancelled, Reply::Ok);
        failed(&mut v, sent, "duplicate completion");
        assert!(v.dispatch(cancel(8)).is_empty());
        assert!(
            v.dispatch(Msg::Act {
                action: send_now(8)
            })
            .is_empty()
        );
        assert_eq!(v.pending.len(), count + 2);
        accepted(&mut v, first, &held[0].1, 100);
        assert_eq!(v.core.pending[0].as_ptr(), allocation);
        assert_eq!(
            retained(&v),
            bytes,
            "completion moves rather than duplicates the body"
        );
        v.core.prompt.set("still bounded".into());
        assert!(send(&mut v).is_empty());
        assert_eq!(v.core.prompt.text, "still bounded");
        assert_eq!(v.core.pending.len(), 1);
        assert_eq!(v.pending.len(), count + 1);
    }
}

#[test]
fn held_completion_saturation_routes_configured_raw_keys_and_empty_enter() {
    for (count, text) in [
        (128, "x".into()),
        (16, "x".repeat(crate::prompt::INPUT_LIMIT)),
    ] {
        for browser in [false, true] {
            let (mut v, _) = hold_submissions(count, &text);
            // Exercise the configured router, not a second hard-coded shortcut.
            let mut keys = v.core.keys.configured();
            keys.insert("ctrl+k".into(), vec!["turn.cancel".into()]);
            keys.insert("ctrl+s".into(), vec!["prompt.send".into()]);
            let settings = crate::env::UiSettings {
                keys: Some(keys),
                ..Default::default()
            };
            v.dispatch(Msg::Settings { settings });
            let press = |v: &mut View, key| {
                v.dispatch(if browser {
                    Msg::Key {
                        at_ms: 0,
                        key,
                        cursor: 0,
                    }
                } else {
                    let input = Input::Key(key);
                    Msg::Input { at_ms: 0, input }
                })
            };
            let sent = control_id(&press(&mut v, Key::new(Code::Enter)), false, 7);
            let cancelled = control_id(&press(&mut v, Key::control('c')), true, 7);
            assert!(press(&mut v, Key::control('c')).is_empty());
            assert!(press(&mut v, Key::new(Code::Enter)).is_empty());
            done(&mut v, sent, Reply::Ok);
            done(&mut v, cancelled, Reply::Ok);
            let custom_cancel = control_id(&press(&mut v, Key::control('k')), true, 7);
            let custom_send = control_id(&press(&mut v, Key::control('s')), false, 7);
            assert!(custom_cancel > cancelled && custom_send > custom_cancel);
            for _ in 0..256 {
                assert!(press(&mut v, Key::control('k')).is_empty());
                assert!(press(&mut v, Key::control('s')).is_empty());
            }
            assert_eq!(v.pending.len(), count + 2);
            assert!(
                v.core.pending.is_empty(),
                "all submit completions are still held"
            );
        }
    }
}

#[test]
fn escape_controls_do_not_take_the_last_normal_submission_slot() {
    let (mut v, _) = hold_submissions(127, "held body");
    control_id(&v.dispatch(cancel(7)), true, 7);
    control_id(
        &v.dispatch(Msg::Act {
            action: send_now(7),
        }),
        false,
        7,
    );
    let last = submit(&mut v, "128th held original");
    assert_eq!(held_text(&v, last), "128th held original");
    assert_eq!(v.pending.len(), 130);
    assert!(v.core.pending.is_empty());
    v.core.prompt.set("129th stays unsent".into());
    assert!(send(&mut v).is_empty());
    assert_eq!(v.core.prompt.text, "129th stays unsent");
    assert_eq!(v.pending.len(), 130);
}

#[test]
fn rejected_answer_effect_does_not_leave_approval_stuck_in_flight() {
    let (mut v, held) = hold_submissions(128, "held body");
    v.apply(AuthorityEvent::Approval {
        incarnation: "owner".into(),
        run: 7,
        id: 3,
        tool_call_id: "call".into(),
        call: "printf literal".into(),
        why: "ask".into(),
        child: None,
    });
    v.presented(v.presentation());
    let answer = || Msg::Act {
        action: Act::Answer {
            incarnation: "owner".into(),
            run: 7,
            id: 3,
            choice: lh_core::policy::Approval::AllowOnce,
        },
    };
    assert!(v.dispatch(answer()).is_empty());
    assert!(!v.core.asking.front().unwrap().answering);
    assert_eq!(v.pending.len(), 128);
    accepted(&mut v, held[0].0, &held[0].1, 100);
    let refused = v.dispatch(answer()).is_empty();
    assert!(refused, "rejected attempt needs a newly presented approval");
    v.presented(v.presentation());
    let commands = v.dispatch(answer());
    assert!(matches!(
        commands.as_slice(),
        [Cmd::Answer {
            run: 7,
            question: 3,
            ..
        }]
    ));
    assert!(v.core.asking.front().unwrap().answering);
}
