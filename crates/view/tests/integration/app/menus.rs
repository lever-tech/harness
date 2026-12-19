//! The one menu as the app fills it: the palette, a command's argument,
//! the timeline's points, a denial's words, and help.
use super::{
    sessions::{brief, choose, known},
    withdrawing::queue_input,
    *,
};
use lh_core::time::Wall;
use lh_core::tool::Builtin;

fn set(key: u64, name: Option<&str>, effort: Option<Effort>) -> Vec<Intent> {
    vec![Intent::Send(Up::Set {
        tag: key + 2,
        session: "root".into(),
        name: name.map(str::to_owned),
        effort,
        profile: None,
        shell: None,
        switch: None,
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    })]
}

fn rewind(key: u64, to: u64) -> Vec<Intent> {
    vec![Intent::Send(Up::Rewind {
        tag: key + 2,
        session: "root".into(),
        to,
    })]
}

/// Where the rewind among `intents` goes back to.
fn pointed(intents: &[Intent]) -> Option<u64> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Rewind { to, .. }) => Some(*to),
        _ => None,
    })
}

#[test]
fn a_slash_on_an_empty_draft_is_a_command_and_its_name_and_a_space_ask_its_argument() {
    let mut app = following();
    can_act(&mut app);

    // The list stands over the border, and the query under it.
    kind(&mut app, "/");
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ commands ─"));

    // The query stands under the border, empty until something is typed.
    assert_eq!(text(&mut app).split('\n').next_back(), Some(""));

    kind(&mut app, "compact ");
    assert!(border(&mut app).starts_with("─ compact · summarize the context now"));

    kind(&mut app, "the tests");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Compact {
            tag: 3,
            session: "root".into(),
            focus: Some("the tests".into()),
        })]
    );
    assert_eq!(app.focus(), Focus::Composer);

    // In a draft that has begun, a slash is text.
    kind(&mut app, "a/");
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(enter(&mut app).len(), 1);

    // The palette is one chord away from there too, and no focus is none.
    kind(&mut app, "kept");
    press(&mut app, control('p'));
    kind(&mut app, "compact");
    enter(&mut app);
    let compact = |key: u64| {
        vec![Intent::Send(Up::Compact {
            tag: key + 2,
            session: "root".into(),
            focus: None,
        })]
    };
    assert_eq!(enter(&mut app), compact(3));

    // The draft was never touched.
    assert!(text(&mut app).contains("kept"));
}

#[test]
fn escape_goes_back_one_stage_and_then_closes() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "name");
    press(&mut app, Key::new(Code::Tab));
    assert!(border(&mut app).starts_with("─ name ─"));

    press(&mut app, Key::new(Code::Esc));
    assert!(border(&mut app).starts_with("─ commands ─"));

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    // A paste in the menu is typed there, and a command that is not
    // there is not run.
    press(&mut app, control('p'));
    app.handle(Occurrence::Paste("nothing like it".into()), 0);
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
}

#[test]
fn a_name_and_an_effort_are_set_from_the_palette() {
    let mut app = following();

    kind(&mut app, "/name ");
    kind(&mut app, "review");
    assert_eq!(enter(&mut app), set(1, Some("review"), None));

    // The name it has is there to change, and none takes it away.
    let glance = Glance {
        name: Some("review".into()),
        profile: "p".into(),
        model: "m".into(),
        effort: Some(Effort::Low),
        ..Glance::default()
    };
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );
    kind(&mut app, "/name ");
    assert!(text(&mut app).contains("\nreview"));
    for _ in 0..6 {
        press(&mut app, Key::new(Code::Backspace));
    }
    assert_eq!(enter(&mut app), set(2, Some(""), None));

    kind(&mut app, "/effort ");
    let low = text(&mut app);
    let low = low.lines().find(|line| line.starts_with("low")).unwrap();
    assert!(low.ends_with("now"));

    kind(&mut app, "hi");
    assert_eq!(enter(&mut app), set(3, None, Some(Effort::High)));
    assert_eq!(app.focus(), Focus::Composer);

    // The border says the effort that is in force.
    assert!(border(&mut app).ends_with("p m low review ─"));

    // During an active turn, `/name` applies immediately without claiming deferral,
    // while deferred settings like `/effort` announce that they wait for the next request.
    let [working, _] = asking("c1");
    app.handle(working, 0);
    kind(&mut app, "/name ");
    kind(&mut app, "later");
    enter(&mut app);
    assert!(!text(&mut app).contains("taken on the next request"));

    // The effort is a part of the border, which says what is in force and
    // what waits for the next request: no notice repeats it.
    kind(&mut app, "/effort high");
    enter(&mut app);
    assert!(!text(&mut app).contains("taken on the next request"));
}

#[test]
fn the_timeline_lists_the_points_and_going_back_sends_one() {
    let mut app = talked();

    // The timeline is a name in the palette, and the list it opens says so.
    timeline(&mut app);
    assert!(border(&mut app).starts_with("─ timeline ─"));
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].contains("one"), "{rows:?}");
    assert!(rows[1].contains("two"), "{rows:?}");
    assert!(rows[2].starts_with("      end"), "{rows:?}");
    assert!(rows[2].ends_with("now"), "{rows:?}");

    // The cursor opens on the end of the branch, which is where the
    // conversation is: going there sends nothing.
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("already here"));

    // The prompt before it is one step up from it, and going there is going
    // back before that prompt.
    timeline(&mut app);
    press(&mut app, Key::new(Code::Up));
    assert_eq!(enter(&mut app), rewind(1, 4));
    assert_eq!(app.focus(), Focus::Composer);

    // The prompt comes back when the session has gone back, not before.
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert_eq!(enter(&mut app).len(), 1, "the draft holds the prompt");

    // Where the conversation went is where it stands now: going there again
    // changes nothing, and says so.
    timeline(&mut app);
    let rows = listed(&mut app);
    assert!(rows[0].ends_with("now"), "{rows:?}");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("already here"));
}

#[test]
fn a_state_between_points_opens_on_the_point_before_it_and_goes_nowhere() {
    // A rewind into the middle of a turn: the conversation stands at a state
    // no point does, and the point before it is the one the way ends at.
    let mut app = talked();
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 1})),
        0,
    );

    timeline(&mut app);
    let rows = listed(&mut app);
    assert_eq!(rows, ["▸ one"], "{rows:?}");

    // The cursor opens on the point before the state, and no row says the
    // conversation is on it: going to it would change the conversation.
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("already here"));

    // The branches it holds are still there to open, and where the last one
    // ended is a point to go to.
    timeline(&mut app);
    press(&mut app, Key::new(Code::Right));
    press(&mut app, Key::new(Code::Down));
    press(&mut app, Key::new(Code::Right));
    press(&mut app, Key::new(Code::Down));
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(pointed(&enter(&mut app)), Some(6));
}

/// A conversation whose second call failed: `one`, a reply that ran `ls` and
/// then `cargo test`, what each left, and the answer after them.
fn ran() -> App {
    let mut app = following();
    let call = |id: &str, command: &str| {
        serde_json::json!({
            "id": id, "type": "function",
            "function": {"name": "shell", "arguments": serde_json::json!({"command": command}).to_string()},
        })
    };
    let records = [
        started(1),
        user("one"),
        serde_json::json!({
            "type": "message",
            "message": {"role": "assistant", "tool_calls": [call("a", "ls"), call("b", "cargo test")]},
        }),
        serde_json::json!({"type": "policy", "tool_call_id": "a", "decision": "allow", "approval": null}),
        serde_json::json!({
            "type": "message",
            "message": {"role": "tool", "tool_call_id": "a", "content": "ok",
                        "result": {"status": "exited", "exit_code": 0}},
        }),
        serde_json::json!({"type": "policy", "tool_call_id": "b", "decision": "allow", "approval": null}),
        serde_json::json!({
            "type": "message",
            "message": {"role": "tool", "tool_call_id": "b", "content": "boom",
                        "result": {"status": "exited", "exit_code": 1}},
        }),
        answer("done"),
        done(1),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    app
}

#[test]
fn the_timeline_lists_the_calls_of_a_turn_and_going_before_one_sends_that_point() {
    let mut app = ran();
    timeline(&mut app);

    // The calls of the reply stand under the prompt that made it, each with
    // what running it left, and the end of the branch under the last.
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0], "▾ one");
    assert!(rows[1].contains("call  shell: ls"), "{rows:?}");
    assert!(rows[1].ends_with("ok"), "{rows:?}");
    assert!(rows[2].contains("call  shell: cargo test"), "{rows:?}");
    assert!(rows[2].ends_with("exit 1"), "{rows:?}");
    assert!(rows[3].contains("end"), "{rows:?}");
    assert!(rows[3].ends_with("now"), "{rows:?}");

    // Up from the end to the call that failed: going there is going back to
    // the state before it, which is the result of the call before.
    press(&mut app, Key::new(Code::Up));
    assert_eq!(pointed(&enter(&mut app)), Some(4));

    // Nothing typed goes on from there: the call runs again with no prompt of
    // the person's.
    states(
        &mut app,
        lh_session::protocol::Runtime {
            can_continue: true,
            ..Default::default()
        },
    );
    let going = enter(&mut app);
    assert!(
        matches!(going.as_slice(), [Intent::Send(Up::Continue { .. })]),
        "{going:?}"
    );
}

/// A conversation that went two ways: `one`, `two`, and back to before `two`
/// to send `another`.
fn branched() -> App {
    let mut app = talked();
    let records = [
        serde_json::json!({"type": "rewind", "to": 4}),
        started(3),
        user("another"),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(8 + seq as u64, record), 0);
    }
    app
}

/// The timeline, open.
fn timeline(app: &mut App) {
    press(app, control('p'));
    kind(app, "timeline");
    enter(app);
    assert_eq!(app.focus(), Focus::Menu);
}

#[test]
fn the_timeline_hangs_each_branch_under_the_point_it_was_sent_from() {
    let mut app = branched();
    timeline(&mut app);

    // The way to the point the conversation stands at is open, and the
    // branch it was sent from hangs under the point before it. The branch
    // the rewind left is closed, and its end with it.
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0], "▾ one");
    assert_eq!(rows[1], "  ▸ two");
    assert_eq!(rows[2], "  ▾ another");
    assert!(rows[3].starts_with("      end"), "{rows:?}");
    assert!(rows[3].ends_with("now"), "{rows:?}");

    // Up to the branch the rewind left, and in under it: what it holds
    // stands under it, its own end with it.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Right));
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(rows[1], "  ▾ two");
    assert!(rows[2].starts_with("      end"), "{rows:?}");
    assert!(!rows[2].ends_with("now"), "{rows:?}");

    // That end is a point of its own, and going there is going back to it.
    press(&mut app, Key::new(Code::Down));
    assert_eq!(pointed(&enter(&mut app)), Some(6));
}

#[test]
fn a_prompt_that_does_not_fit_a_draft_already_begun_is_in_recall() {
    let mut app = talked();

    // The owner recalls the prompt the rewind gives back, so recall holds it.
    let prompts = vec![lh_session::protocol::Recalled::sent("one")];
    app.handle(Occurrence::Down(Down::Recall { tag: 9, prompts }), 0);
    kind(&mut app, "kept");

    timeline(&mut app);
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    assert_eq!(rewind(1, 0), enter(&mut app));

    // The session went back, and the prompt it is owed would take the words
    // the person has begun: it stays in recall, and they are told so.
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert!(text(&mut app).contains("the prompt is in recall"));
    assert_eq!(enter(&mut app).len(), 1, "the draft is the person's own");
}

#[test]
fn an_empty_send_goes_on_where_the_session_waits_on_the_model() {
    let going = |key: u64| {
        vec![Intent::Send(Up::Continue {
            tag: key + 2,
            session: "root".into(),
        })]
    };
    let mut app = talked();
    states(
        &mut app,
        lh_session::protocol::Runtime {
            can_continue: true,
            ..Default::default()
        },
    );

    // Nothing written, and the session waits on the model: going on is what
    // an empty draft says.
    assert_eq!(enter(&mut app), going(1));

    let refused = Occurrence::Down(Down::Failed {
        tag: 3,
        error: lh_session::protocol::WireError::from(&lh_core::Error::new("NothingToContinue")),
    });
    app.handle(refused, 0);
    assert!(text(&mut app).contains("nothing to go on with"));

    // There is no command for it: the draft is the one way to say it.
    assert!(!offered(&mut app, "continue"));

    // A session that waits on nothing sends nothing.
    states(&mut app, lh_session::protocol::Runtime::default());
    assert!(enter(&mut app).is_empty());
}

#[test]
fn a_timeline_at_work_is_refused_and_one_with_no_prompt_is_not_offered() {
    let mut app = talked();

    timeline(&mut app);
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 3, "{rows:?}");

    // Up from the end the conversation is in, past the newest prompt, to the
    // earliest.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    assert_eq!(pointed(&enter(&mut app)), Some(0));

    let refused = Occurrence::Down(Down::Failed {
        tag: 3,
        error: lh_session::protocol::WireError::from(&lh_core::Error::new("SessionBusy")),
    });
    app.handle(refused, 0);
    assert!(text(&mut app).contains("not done: the session is at work"));

    // Somebody else's rewind is not this person's prompt.
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert!(enter(&mut app).is_empty(), "the draft is empty");

    // With no prompt to go back to, the command is not offered at all: no
    // empty list, and no refusal for a row nobody can press.
    let mut empty = following();
    press(&mut empty, control('p'));
    kind(&mut empty, "timeline");
    assert!(listed(&mut empty).is_empty(), "{}", text(&mut empty));
}

#[test]
fn a_denial_may_say_what_to_do_instead() {
    let mut app = following();
    let deny = |call: &str, note: Option<&str>| {
        vec![Intent::Send(Up::Answer {
            session: "root".into(),
            call: call.into(),
            approval: Approval::Deny,
            note: note.map(str::to_owned),
        })]
    };

    ask(&mut app, "c1");
    assert!(press(&mut app, char('e')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    kind(&mut app, "use rg");
    assert_eq!(enter(&mut app), deny("c1", Some("use rg")));
    assert_eq!(app.focus(), Focus::Composer);

    // Without words it is a plain denial.
    ask(&mut app, "c2");
    press(&mut app, char('e'));
    assert_eq!(enter(&mut app), deny("c2", None));

    // A question that goes away takes the words for it along.
    ask(&mut app, "c3");
    press(&mut app, char('e'));
    kind(&mut app, "too late");
    app.handle(
        event(Event::Status {
            status: None,
            runtime: Default::default(),
        }),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_question_waits_for_an_open_menu_and_then_takes_no_key_typed_before_it() {
    let mut app = following();
    press(&mut app, control('p'));

    assert!(ask(&mut app, "c1").is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    // The keys typed into the menu are the menu's.
    kind(&mut app, "y");
    assert_eq!(app.focus(), Focus::Menu);

    assert_eq!(press(&mut app, Key::new(Code::Esc)), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
}

#[test]
fn help_lists_every_key_by_where_it_is_one() {
    let mut app = following();
    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);

    assert!(border(&mut app).starts_with("─ keys ─"));

    // The list stands against the foot of the screen, and the key every
    // session begins with is the one against the query, where the cursor
    // opens: the rest climb away above it. Every row gives way to the
    // gutter of the tree, in which the draft's own keys hang.
    let foot = listed(&mut app);
    let first = foot.last().cloned().unwrap();
    assert!(
        first.trim_start().starts_with("enter  ") && first.contains("  send the draft  "),
        "{first:?}"
    );
    assert!(first.ends_with("  in the draft"));

    kind(&mut app, "question deny");
    let left = listed(&mut app);
    assert_eq!(left.len(), 2);
    assert!(left[0].starts_with("e  deny"));
    assert!(left[1].starts_with("n  deny") && left[1].ends_with("at a question"));

    // Help only informs: pressing Enter does nothing and leaves Help open.
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ keys ─"));
}

#[test]
fn pressing_enter_in_help_never_answers_a_waiting_approval() {
    let mut app = following();
    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);

    // Open Help via the palette while a question waits behind it.
    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ keys ─"));

    // Filter to the approval key and press Enter: nothing is sent.
    kind(&mut app, "allow once");
    assert!(listed(&mut app)[0].starts_with("y  allow once"));
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ keys ─"));
}

#[test]
fn keybound_new_and_profile_request_profiles_from_the_owner() {
    let overrides: std::collections::BTreeMap<String, String> = [
        ("alt+n".into(), "new".into()),
        ("alt+p".into(), "profile".into()),
    ]
    .into();
    let keymap = lh_view::keys::Keymap::with_overrides(&overrides).unwrap();

    let mut app = following();
    app.set_keymap(keymap);

    let alt = |ch| Key {
        alt: true,
        ..Key::new(Code::Char(ch))
    };

    assert_eq!(
        press(&mut app, alt('n')),
        [Intent::Send(Up::Profiles { tag: 3 })]
    );
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ new ·"));

    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    assert_eq!(
        press(&mut app, alt('p')),
        [Intent::Send(Up::Profiles { tag: 4 })]
    );
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ profile ·"));
}

fn settled(glance: Glance) -> App {
    let mut app = following();
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Default::default(),
        catchup: Vec::new(),
    };

    app.handle(event(head), 0);
    app
}

/// A change of profile, or of a shell: its name and where it runs, none
/// when empty.
fn change(key: u64, profile: Option<&str>, shell: Option<(&str, &str)>) -> Vec<Intent> {
    let launch = |(name, word): (&str, &str)| Launch {
        name: name.into(),
        words: Some(word.to_owned())
            .filter(|word| !word.is_empty())
            .into_iter()
            .collect(),
    };

    vec![Intent::Send(Up::Set {
        tag: key + 2,
        session: "root".into(),
        name: None,
        effort: None,
        profile: profile.map(str::to_owned),
        shell: shell.map(launch),
        switch: None,
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    })]
}

#[test]
fn the_session_goes_on_as_a_profile_the_owner_lists_and_says_so_once_it_does() {
    let mut app = settled(Glance {
        profile: "sol".into(),
        model: "m".into(),
        ..Glance::default()
    });

    kind(&mut app, "/profile");
    let asks = [Intent::Send(Up::Profiles { tag: 3 })];
    assert_eq!(press(&mut app, char(' ')), asks);

    let offered = Down::Profiles {
        tag: 3,
        profiles: vec![Offer::named("sol"), Offer::named("luna")],
    };
    app.handle(Occurrence::Down(offered), 0);

    // The one it has is said, and choosing it reads it again.
    let screen = text(&mut app);
    let sol = screen.lines().find(|line| line.starts_with("sol")).unwrap();
    assert!(sol.ends_with("now"));

    kind(&mut app, "lu");
    assert_eq!(enter(&mut app), change(2, Some("luna"), None));
    assert_eq!(app.focus(), Focus::Composer);

    let settings = serde_json::json!({
        "type": "settings", "name": null, "profile": "luna", "effort": null, "shells": null
    });
    app.handle(recorded(0, settings), 0);
    assert!(text(&mut app).contains("the profile is now luna"));

    // What the owner refuses is said in one line, with what it lists.
    kind(&mut app, "/profile");
    press(&mut app, char(' '));
    kind(&mut app, "nosuch");
    assert_eq!(enter(&mut app), change(4, Some("nosuch"), None));

    let refused = Occurrence::Down(Down::Failed {
        tag: 5,
        error: lh_session::protocol::WireError {
            code: "UnknownProfile".into(),
            summary: "UnknownProfile · profiles: sol, luna".into(),
            detail: Some("UnknownProfile\n  profiles: sol, luna".into()),
        },
    });
    app.handle(refused, 0);
    assert!(text(&mut app).contains("UnknownProfile · profiles: sol, luna"));
}

/// A change of model: its name, or the empty string for the profile's own.
fn model_change(key: u64, model: &str) -> Vec<Intent> {
    vec![Intent::Send(Up::Set {
        tag: key + 2,
        session: "root".into(),
        name: None,
        effort: None,
        profile: None,
        shell: None,
        switch: None,
        model: Some(model.to_owned()),
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    })]
}

#[test]
fn the_session_goes_on_with_a_model_the_owner_lists_or_the_profiles_own() {
    let mut app = settled(Glance {
        profile: "sol".into(),
        model: "m".into(),
        ..Glance::default()
    });

    kind(&mut app, "/model");
    let asks = [Intent::Send(Up::Models { tag: 3 })];
    assert_eq!(press(&mut app, char(' ')), asks);

    let offered = Down::Models {
        tag: 3,
        models: vec!["big".into(), "small".into()],
    };
    app.handle(Occurrence::Down(offered), 0);

    // The profile's own is the first item, then each name the owner lists.
    let rows = listed(&mut app);
    assert_eq!(rows[0], "profile's own", "{rows:?}");
    assert_eq!(rows[1], "big", "{rows:?}");
    assert_eq!(rows[2], "small", "{rows:?}");

    // Choosing a name sends it, and nothing else changes.
    kind(&mut app, "bi");
    assert_eq!(enter(&mut app), model_change(2, "big"));
    assert_eq!(app.focus(), Focus::Composer);

    // Choosing the profile's own sends the empty string: the model taken
    // away, and the profile's own in force. The second list is asked for
    // and answered like the first.
    kind(&mut app, "/model");
    assert_eq!(
        press(&mut app, char(' ')),
        [Intent::Send(Up::Models { tag: 5 })]
    );
    app.handle(
        Occurrence::Down(Down::Models {
            tag: 5,
            models: vec!["big".into(), "small".into()],
        }),
        0,
    );
    kind(&mut app, "profile's");
    assert_eq!(enter(&mut app), model_change(4, ""));
}

#[test]
fn typing_a_model_name_after_the_command_sends_it_without_a_list() {
    let mut app = settled(Glance {
        profile: "sol".into(),
        model: "m".into(),
        ..Glance::default()
    });

    // The space after the command opens its stage, which asks the owner for
    // the models; the word typed after it is what Enter chooses.
    kind(&mut app, "/model");
    assert_eq!(
        press(&mut app, char(' ')),
        [Intent::Send(Up::Models { tag: 3 })]
    );
    app.handle(
        Occurrence::Down(Down::Models {
            tag: 3,
            models: vec!["big".into(), "small".into()],
        }),
        0,
    );
    kind(&mut app, "big");
    assert_eq!(enter(&mut app), model_change(2, "big"));
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn model_is_in_the_palette_after_profile() {
    let mut app = settled(Glance {
        profile: "sol".into(),
        model: "m".into(),
        ..Glance::default()
    });

    press(&mut app, control('p'));
    kind(&mut app, "model");
    let rows = listed(&mut app);
    assert!(rows.iter().any(|row| row.starts_with("model")), "{rows:?}");
    press(&mut app, Key::new(Code::Esc));
}

#[test]
fn a_child_session_takes_no_model_and_is_told_so() {
    // A child is shown: its id has a slash, and the view follows it so.
    let mut app = App::new(
        "root/child".into(),
        ME.into(),
        origin(),
        Env::default(),
        60,
        18,
    )
    .unwrap();
    app.open();
    let head = Occurrence::Down(Down::Event {
        session: "root/child".into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });
    app.handle(head, 0);

    kind(&mut app, "/model");
    assert!(enter(&mut app).is_empty());
    // The border holds the notice to its width, so the names are what shows.
    assert!(
        text(&mut app).contains("root/child: an agent goes with"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn a_shell_is_asked_for_by_name_with_where_it_runs() {
    let database = Shell {
        cwd: Some("/srv".into()),
        ..shell("db", &["psql", "-c"])
    };
    let mut app = settled(Glance {
        profile: "p".into(),
        shells: vec![
            shell("shell", &["env", "-C", "/work", "sh", "-c"]),
            database,
        ],
        ..Glance::default()
    });
    states(
        &mut app,
        lh_session::protocol::Runtime {
            moving_shells: Some(vec!["shell".into(), "db".into()]),
            ..Default::default()
        },
    );
    let asked = |app: &mut App| {
        kind(app, "/shell");
        assert!(press(app, char(' ')).is_empty());
    };

    // The shells are listed with where they run, in the banner's words: no
    // launcher line with a literal `$session` in it.
    asked(&mut app);
    let screen = text(&mut app);
    let row = |name: &str| screen.lines().find(|line| line.starts_with(name));
    assert!(row("shell").unwrap().contains("where its launcher says"));
    assert!(row("db").unwrap().contains("cwd=/srv"));
    assert!(!screen.contains("env -C /work sh -c"), "{screen}");

    // What is typed is where the first shell runs, whole, also when it is a
    // part of what is listed.
    kind(&mut app, "/work");
    assert_eq!(enter(&mut app), change(1, None, Some(("shell", "/work"))));
    assert_eq!(app.focus(), Focus::Composer);

    asked(&mut app);
    kind(&mut app, "~/my project");
    let whole = change(2, None, Some(("shell", "~/my project")));
    assert_eq!(enter(&mut app), whole);

    // A shell's name first, and the rest is where that one runs.
    asked(&mut app);
    kind(&mut app, "db test db");
    assert_eq!(enter(&mut app), change(3, None, Some(("db", "test db"))));

    // With nothing typed, the shell the cursor is on: the first of them,
    // against the query, and up to the one after it.
    asked(&mut app);
    press(&mut app, Key::new(Code::Up));
    assert_eq!(enter(&mut app), change(4, None, Some(("db", ""))));

    // Whoever asked, the session says what the shell runs through now.
    let shells = serde_json::json!([
        {"name": "shell", "launcher": ["env", "-C", "/work", "sh", "-c"]},
        {"name": "db", "launcher": ["psql", "-c", "test"], "cwd": "/srv"},
    ]);
    let settings = serde_json::json!({
        "type": "settings", "name": null, "profile": "p", "effort": null, "shells": shells
    });
    app.handle(recorded(0, settings), 0);
    assert!(text(&mut app).contains("db now runs commands as `psql -c test (cwd: /srv)`"));

    // What the owner refuses is said: the shell is as it was.
    let refused = Occurrence::Down(Down::Failed {
        tag: 6,
        error: lh_session::protocol::WireError {
            code: "ShellFailed".into(),
            summary: "ShellFailed · shell: db".into(),
            detail: Some("ShellFailed\n  shell: db".into()),
        },
    });
    app.handle(refused, 0);
    assert!(text(&mut app).contains("ShellFailed · shell: db"));
}

#[test]
fn a_server_or_a_profile_is_turned_off_from_what_the_grant_holds_and_on_again() {
    let names = |names: [&str; 2]| names.map(str::to_owned);
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        held: [
            ("mcp".to_owned(), names(["github", "slack"]).to_vec()),
            ("agent".to_owned(), Vec::new()),
        ]
        .into(),
        off: [("mcp".to_owned(), ["slack".to_owned()].into())].into(),
        ..Glance::default()
    };
    // What the session holds is said beside the mark, which stands for a
    // program that names itself.
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 60, 18).unwrap();

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );
    let switch = |key: u64, name: &str, on| {
        vec![Intent::Send(Up::Set {
            tag: key + 2,
            session: "root".into(),
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Box::new(lh_core::record::Switch {
                tool: Builtin::Mcp,
                name: name.into(),
                on,
            })),
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        })]
    };
    let asked = |app: &mut App| {
        kind(app, "/mcp");
        assert!(press(app, char(' ')).is_empty());
    };

    // Before anything is sent, the session says what it has and has not.
    assert!(text(&mut app).contains("mcp: github · off: slack"));

    // Each is listed as it is now.
    asked(&mut app);
    let screen = text(&mut app);
    let row = |name: &str| screen.lines().find(|line| line.starts_with(name));
    assert!(row("github").unwrap().ends_with("on"));
    assert!(row("slack").unwrap().ends_with("off"));

    // The one chosen is turned the other way, and the list stays for the
    // next one, all of it again.
    kind(&mut app, "sl");
    assert_eq!(enter(&mut app), switch(1, "slack", true));
    assert_eq!(app.focus(), Focus::Menu);

    // The session's word of the change is what turns the row, under the
    // cursor that stays on it.
    let settings = |off: serde_json::Value| {
        serde_json::json!({
            "type": "settings", "name": null, "profile": "p", "effort": null, "shells": null,
            "off": off
        })
    };
    let rows = |app: &mut App| {
        let screen = text(app);
        let row = |name: &str| screen.lines().find(|line| line.starts_with(name));

        [row("github"), row("slack")].map(|row| row.unwrap().ends_with("on"))
    };
    assert_eq!(rows(&mut app), [true, false]);

    app.handle(recorded(0, settings(serde_json::json!({}))), 0);
    assert_eq!(rows(&mut app), [true, true]);
    assert_eq!(enter(&mut app), switch(2, "slack", false));

    kind(&mut app, "gi");
    assert_eq!(enter(&mut app), switch(3, "github", false));
    app.handle(
        recorded(1, settings(serde_json::json!({"mcp": ["github"]}))),
        0,
    );
    assert_eq!(rows(&mut app), [false, true]);

    // Whoever asked, the session says what changed: under the list too.
    assert!(text(&mut app).contains("mcp: github is off for this conversation"));

    // Whoever is done leaves the menu, not the list for the commands.
    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    assert_eq!(app.focus(), Focus::Composer);

    // The sub-agent settings are always offered; with nothing held the menu
    // still opens on model, effort and max, and asks nothing of the owner.
    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    press(&mut app, control('p'));
    kind(&mut app, "agent");
    assert!(
        listed(&mut app).iter().any(|row| row.starts_with("agent")),
        "{}",
        text(&mut app)
    );
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    let screen = text(&mut app);
    assert!(screen.contains("model"), "{screen}");
    assert!(screen.contains("effort"), "{screen}");
    assert!(screen.contains("max"), "{screen}");
}

/// Whether the palette offers `name`, asked by the query that leaves only
/// what matches it.
fn offered(app: &mut App, name: &str) -> bool {
    press(app, control('p'));
    kind(app, name);
    let found = listed(app).iter().any(|row| row.starts_with(name));
    press(app, Key::new(Code::Esc));

    found
}

/// `before` is the one command whose fact only this client keeps: the
/// session it left behind.
#[test]
fn before_is_offered_only_where_the_app_holds_the_session_it_left() {
    let mut app = following();

    // No session was left behind.
    assert!(!offered(&mut app, "before"), "before is offered");

    // A session shown and left is one to go back to.
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    choose(&mut app, "other");
    assert!(offered(&mut app, "before"));
}

/// An owner of the build before these facts existed says nothing of them:
/// what it does not state is unknown, and the command is offered.
#[test]
fn an_owner_that_does_not_state_a_fact_leaves_its_command_offered() {
    let runtime: lh_session::protocol::Runtime = serde_json::from_value(serde_json::json!({
        "can_continue": false,
        "can_compact": false,
        "defers_settings": false,
        "pending_settings": false,
    }))
    .unwrap();
    assert_eq!(runtime.can_warm, None);
    assert_eq!(runtime.moving_shells, None);

    let mut app = following();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "p".into(),
                model: "m".into(),
                shells: vec![shell("shell", &["sh", "-c"])],
                ..Glance::default()
            }),
            status: None,
            runtime,
            catchup: Vec::new(),
        }),
        0,
    );

    for name in ["warm", "shell"] {
        assert!(offered(&mut app, name), "{name} is not offered");
    }
}

#[test]
fn a_command_that_cannot_act_is_not_offered() {
    let mut app = following();

    // A session at rest, holding nothing and offering one profile and one
    // effort: each of these could only refuse or do nothing.
    for name in [
        "stop", "continue", "warm", "withdraw", "compact", "timeline", "context", "shell", "mcp",
        "detach",
    ] {
        assert!(!offered(&mut app, name), "{name} is offered");
    }

    // What it can act on stays, so the palette is not simply empty. The
    // sub-agent settings can always change, even with no agent profile held.
    for name in ["edit", "name", "recall", "new", "zoom", "agent"] {
        assert!(offered(&mut app, name), "{name} is not offered");
    }
}

#[test]
fn a_command_is_offered_once_the_session_states_what_it_acts_on() {
    let mut app = talked();
    states_with(
        &mut app,
        Some(Status {
            run: 1,
            phase: Phase::Generating,
            phase_elapsed_ms: 0,
            turn_started_unix_ms: Wall::from_millis(0),
            turn_elapsed_ms: 0,
            attempt: 1,
            retry: None,
            call: None,
        }),
        lh_session::protocol::Runtime {
            can_continue: true,
            can_compact: true,
            can_warm: Some(true),
            moving_shells: Some(vec!["shell".into()]),
            efforts: Some(vec![Effort::Low, Effort::High]),
            ..Default::default()
        },
    );
    queue_input(&mut app, 2, 1, "wait");

    for name in ["stop", "warm", "withdraw", "compact", "timeline", "context"] {
        assert!(offered(&mut app, name), "{name} is not offered");
    }

    // Two profiles and two efforts are each a choice.
    profiles(&mut app, vec![Offer::named("p"), Offer::named("work")]);
    assert!(offered(&mut app, "profile"));
    assert!(offered(&mut app, "effort"));
}

#[test]
fn the_border_leaves_out_an_effort_that_cannot_change() {
    let mut app = settled(Glance {
        profile: "p".into(),
        model: "m".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    });
    profiles(&mut app, vec![Offer::named("p")]);
    states(
        &mut app,
        lh_session::protocol::Runtime {
            efforts: Some(vec![Effort::High]),
            ..Default::default()
        },
    );

    // One effort is no change: it does not stand. The profile and model
    // always stand, whatever the offers are.
    let line = border(&mut app);
    assert!(line.contains(" p "), "{line}");
    assert!(!line.contains("high"), "{line}");
    assert!(line.contains(" m "), "{line}");

    // Another effort, and it stands again. The profile still stands for the
    // whole time: the bar names both the profile and the model.
    profiles(&mut app, vec![Offer::named("p"), Offer::named("work")]);
    states(
        &mut app,
        lh_session::protocol::Runtime {
            efforts: Some(vec![Effort::Low, Effort::High]),
            ..Default::default()
        },
    );
    let line = border(&mut app);
    assert!(line.contains(" p "), "{line}");
    assert!(line.contains("high"), "{line}");
}

#[test]
fn new_begins_at_once_with_the_one_profile_listed() {
    let mut app = following();
    profiles(&mut app, vec![Offer::named("p")]);

    press(&mut app, control('p'));
    let mut sent = Vec::new();
    for ch in "new".chars() {
        sent.extend(press(&mut app, char(ch)));
    }
    sent.extend(press(&mut app, char(' ')));

    assert!(
        matches!(&sent[..], [Intent::Send(Up::Create { profile, .. })] if profile.is_empty()),
        "{sent:?}"
    );
    assert_eq!(app.focus(), Focus::Composer);

    // With another to choose, the ask stands, as it always did.
    let mut app = following();
    profiles(&mut app, vec![Offer::named("p"), Offer::named("work")]);
    press(&mut app, control('p'));
    for ch in "new".chars() {
        let _ = press(&mut app, char(ch));
    }
    let _ = press(&mut app, char(' '));
    assert_eq!(app.focus(), Focus::Menu);
    assert!(
        border(&mut app).starts_with("─ new"),
        "{}",
        border(&mut app)
    );
}

#[test]
fn the_effort_the_session_runs_at_is_chosen_and_changes_nothing() {
    let mut app = settled(Glance {
        profile: "p".into(),
        model: "m".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    });
    states(
        &mut app,
        lh_session::protocol::Runtime {
            efforts: Some(vec![Effort::Low, Effort::High]),
            ..Default::default()
        },
    );

    // The menu opens on the effort in force: choosing it closes the menu
    // and sends nothing.
    kind(&mut app, "/effort ");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
}

/// The effort the session will run at is the staged one where a change
/// waits: choosing it is no change, and choosing the one in force sends the
/// change that takes the staged one back.
#[test]
fn an_effort_staged_for_the_next_request_is_what_a_choice_compares_with() {
    use lh_session::protocol::{PendingGlance, Runtime};

    let mut app = settled(Glance {
        profile: "p".into(),
        model: "m".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    });
    states(
        &mut app,
        Runtime {
            efforts: Some(vec![Effort::Low, Effort::High]),
            defers_settings: true,
            pending_settings: true,
            pending: PendingGlance {
                effort: Some(Some(Effort::Low)),
                ..PendingGlance::default()
            },
            ..Runtime::default()
        },
    );

    kind(&mut app, "/effort ");
    kind(&mut app, "low");
    assert!(enter(&mut app).is_empty(), "low is what it will run at");

    kind(&mut app, "/effort ");
    kind(&mut app, "high");
    let sent = enter(&mut app);
    assert!(
        matches!(
            &sent[..],
            [Intent::Send(Up::Set {
                effort: Some(Effort::High),
                ..
            })]
        ),
        "{sent:?}"
    );
}

#[test]
fn the_border_says_a_deferred_change_it_shows_and_no_notice_repeats_it() {
    use lh_front::border::Part;
    use lh_session::protocol::Runtime;

    // A border of the model alone has no part that says the effort.
    let mut origin = origin();
    origin.status.right = vec![Part::Phase, Part::Model];
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 80, 18).unwrap();
    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    kind(&mut app, "/effort high");
    enter(&mut app);
    assert!(
        text(&mut app).contains("taken on the next request"),
        "{}",
        text(&mut app)
    );
}

/// One bucket of what the stats rows are of, with what a test names.
fn spent(key: &str, attempts: u64) -> lh_session::stats::StatsBucket {
    lh_session::stats::StatsBucket {
        key: key.into(),
        attempts,
        ok_attempts: attempts,
        requests: attempts,
        prompt_tokens: 1_000_000,
        total_tokens: 1_010_000,
        cost: Some("$0.25".into()),
        ..lh_session::stats::StatsBucket::default()
    }
}

fn spend_report(buckets: &[&str]) -> lh_session::stats::StatsReport {
    let summary = spent("total", 3);

    lh_session::stats::StatsReport {
        group_by: lh_session::stats::GroupBy::Model,
        range: Some("30d".into()),
        purpose: None,
        logs_scanned: 4,
        skipped_lines: 0,
        all_time_attempts: summary.attempts,
        summary,
        buckets: buckets.iter().map(|key| spent(key, 3)).collect(),
    }
}

#[test]
fn stats_says_what_it_is_of_and_never_how_to_ask() {
    let mut app = following();
    app.handle(Occurrence::Stats(Ok(spend_report(&["qwen4"]))), 0);

    // The title is the scope and the grouping; how to ask for them is what
    // help is for, and does not sit over every reading of the numbers.
    let screen = text(&mut app);
    assert!(screen.contains("stats · 30d · model"), "{screen}");
    assert!(!screen.contains("e.g."), "{screen}");
}

#[test]
fn stats_rows_are_short_enough_to_keep_their_aside() {
    let summary = lh_session::stats::StatsBucket {
        attempts: 108_844,
        ok_attempts: 106_000,
        failed_attempts: 2_844,
        requests: 106_041,
        total_tokens: 10_670_000_000,
        prompt_tokens: 10_560_000_000,
        completion_tokens: 109_750_000,
        cache_hit_pct: 98.4,
        estimated_cost: Some("$160.72".into()),
        estimated_usd: 160.72,
        estimated: 104_255,
        unknown: 7_432,
        ttft_p50_ms: Some(1_664),
        avg_decode_tok_s: Some(109.3),
        tool_calls: 144_610,
        tool_failures: 285,
        ..lh_session::stats::StatsBucket::default()
    };
    let report = lh_session::stats::StatsReport {
        group_by: lh_session::stats::GroupBy::Model,
        range: None,
        purpose: None,
        logs_scanned: 1_711,
        skipped_lines: 0,
        all_time_attempts: summary.attempts,
        summary,
        buckets: Vec::new(),
    };
    let mut app = following();
    app.handle(Occurrence::Stats(Ok(report)), 0);

    let rows = listed(&mut app);
    let row = |name: &str| {
        rows.iter()
            .find(|row| row.starts_with(name))
            .cloned()
            .unwrap_or_default()
    };

    // A count is short, and the aside it leaves room for is still there.
    let attempts = row("attempts");
    assert!(attempts.contains("108.8K"), "{attempts}");
    assert!(attempts.contains("106,041 requests"), "{attempts}");
    assert!(!attempts.contains("108844"), "{attempts}");
    // The exact sum and the local estimate are one total; the aside says how
    // much of it was priced locally. No `≥` stands in for a total that is
    // not one, and no mark says the sum is less whole than it is.
    let cost = row("cost");
    assert!(cost.contains("$160.72"), "{cost}");
    assert!(cost.contains("104.3K local"), "{cost}");
    assert!(cost.contains("7.4K unknown"), "{cost}");
    assert!(!cost.contains("est."), "{cost}");
    assert!(!cost.contains('~'), "{cost}");
    assert!(!text(&mut app).contains('≥'), "{}", text(&mut app));
    // A latency is seconds, not milliseconds.
    assert!(row("latency").contains("1.66s"), "{:?}", row("latency"));
    // The cache writes say how long the provider keeps them, and the split
    // has a row of its own so the aside beside it survives.
    let write = row("write");
    assert!(write.contains("1h 0"), "{write}");
    assert!(write.contains("5m 0"), "{write}");
}

#[test]
fn a_provider_the_file_no_longer_names_is_a_row_and_a_saving_says_its_class() {
    let summary = lh_session::stats::StatsBucket {
        key: "total".into(),
        attempts: 10,
        ok_attempts: 10,
        requests: 10,
        // Three of them met an endpoint the configuration no longer names,
        // and nothing priced their money but a local rate.
        unmapped: 3,
        cache_hit_pct: 90.0,
        cache_saved_usd: 1.0,
        cache_saved: Some("$1.00".into()),
        estimated_cache_saved_usd: 0.5,
        estimated_cache_saved: Some("$0.50".into()),
        ..lh_session::stats::StatsBucket::default()
    };
    let report = lh_session::stats::StatsReport {
        group_by: lh_session::stats::GroupBy::Model,
        range: None,
        purpose: None,
        logs_scanned: 1,
        skipped_lines: 0,
        all_time_attempts: summary.attempts,
        summary,
        buckets: Vec::new(),
    };
    let mut app = following();
    app.handle(Occurrence::Stats(Ok(report)), 0);

    let rows = listed(&mut app);
    let row = |name: &str| {
        rows.iter()
            .find(|row| row.starts_with(name))
            .cloned()
            .unwrap_or_default()
    };

    // The row the report and the page already had: a guess is said to be one.
    let billing = row("billing");
    assert!(billing.contains("3 attempts"), "{billing}");
    assert!(billing.contains("provider not in the file"), "{billing}");
    // An exact saving and one priced locally add to one total, with no mark
    // beside it saying which part was guessed.
    let cache = row("cache");
    assert!(cache.contains("$1.50 saved"), "{cache}");
    assert!(!cache.contains("est."), "{cache}");
    assert!(!cache.contains('~'), "{cache}");
}

#[test]
fn a_plan_row_says_what_it_used_and_never_a_dollar() {
    let summary = lh_session::stats::StatsBucket {
        key: "total".into(),
        attempts: 1_350,
        ok_attempts: 1_350,
        requests: 1_350,
        total_tokens: 151_000_000,
        prompt_tokens: 149_000_000,
        completion_tokens: 2_000_000,
        plan_attempts: 1_350,
        plan_tokens: 151_000_000,
        ..lh_session::stats::StatsBucket::default()
    };
    let report = lh_session::stats::StatsReport {
        group_by: lh_session::stats::GroupBy::Model,
        range: None,
        purpose: None,
        logs_scanned: 12,
        skipped_lines: 0,
        all_time_attempts: summary.attempts,
        summary,
        buckets: Vec::new(),
    };
    let mut app = following();
    app.handle(Occurrence::Stats(Ok(report)), 0);

    // A subscription bills by the month: the row says what it used, and the
    // money it is not billed by the token is said as such, once.
    let rows = listed(&mut app);
    let plan = rows
        .iter()
        .find(|row| row.starts_with("plan"))
        .cloned()
        .unwrap_or_default();
    assert!(plan.contains("1,350 attempts"), "{plan}");
    assert!(plan.contains("151.00M"), "{plan}");
    assert!(plan.contains("not billed per token"), "{plan}");
    assert!(!text(&mut app).contains('$'), "{}", text(&mut app));
}

#[test]
fn nothing_matched_is_one_row_of_what_there_was_to_match() {
    let mut report = spend_report(&[]);
    report.summary = spent("total", 0);
    report.all_time_attempts = 111_036;

    let mut app = following();
    app.handle(Occurrence::Stats(Ok(report)), 0);

    // The one row: no summary of zeros, and no tools nobody used.
    let rows = listed(&mut app);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("no attempts match"), "{rows:?}");
    assert!(rows[0].contains("111,036 in all time"), "{rows:?}");
}

#[test]
fn stats_says_a_bucket_only_where_there_is_more_than_one() {
    let mut app = following();

    // One bucket repeats the summary: only the rows above it stand.
    app.handle(Occurrence::Stats(Ok(spend_report(&["qwen4"]))), 0);
    let rows = listed(&mut app);
    assert!(!rows.iter().any(|row| row.starts_with("qwen4")), "{rows:?}");
    assert!(rows.iter().any(|row| row.starts_with("cost")), "{rows:?}");
    press(&mut app, Key::new(Code::Esc));

    // Two buckets say what the summary cannot.
    app.handle(Occurrence::Stats(Ok(spend_report(&["qwen4", "opus"]))), 0);
    let rows = listed(&mut app);
    assert!(rows.iter().any(|row| row.starts_with("qwen4")), "{rows:?}");
    assert!(rows.iter().any(|row| row.starts_with("opus")), "{rows:?}");
}

/// Ctrl+U empties what a menu was asked for, from any caret, and the list
/// is whole again; one undo is what it was.
#[test]
fn ctrl_u_empties_what_a_menu_was_asked_for() {
    let mut app = following();
    press(&mut app, control('p'));
    kind(&mut app, "zoom");
    let asked = "write the draft in your editor";
    assert!(!text(&mut app).contains(asked));

    // From the middle of what was typed, as from its end.
    press(&mut app, Key::new(Code::Left));
    press(&mut app, control('u'));
    assert_eq!(app.focus(), Focus::Menu);

    // The list stands against the foot of the screen; up the pages to its
    // first row, which is the one this chooses.
    assert!(text(&mut app).contains(asked), "{}", text(&mut app));

    // Up the pages to the other end of it: the last command there is. One
    // that cannot act here is not in the list.
    for _ in 0..8 {
        press(&mut app, Key::new(Code::PageUp));
    }
    let top = listed(&mut app);
    assert!(
        top.first().is_some_and(|row| row.starts_with("zoom")),
        "{top:?}"
    );

    // And back to the foot, where it opened: the first of everything
    // listed, which is edit.
    for _ in 0..8 {
        press(&mut app, Key::new(Code::PageDown));
    }
    let told = app.handle(Occurrence::Key(Key::new(Code::Enter)), 0);
    assert_eq!(did(&told), [("root", "edit")]);
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_menu_clear_is_undone_as_the_draft_s_is() {
    let mut app = following();
    press(&mut app, control('p'));
    kind(&mut app, "zoom");
    press(&mut app, control('u'));

    // What was typed comes back, and the list is what it leaves.
    assert!(press(&mut app, control('z')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    let again = text(&mut app);
    assert!(!again.contains("write the draft in your editor"), "{again}");
}

#[test]
fn name_menu_is_single_line_while_compact_and_explain_allow_newlines() {
    let mut app = following();
    can_act(&mut app);

    // Name menu flattens pasted newlines to spaces and ignores Ctrl+J.
    kind(&mut app, "/name ");
    app.handle(Occurrence::Paste("my\nsession".into()), 0);
    press(&mut app, control('j'));
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Set { name, .. })] if name.as_deref() == Some("my session")),
        "{sent:?}"
    );

    // Compact menu opts out of single-line and preserves pasted newlines.
    kind(&mut app, "/compact ");
    app.handle(Occurrence::Paste("keep\ntests".into()), 0);
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Compact { focus: Some(focus), .. })] if focus == "keep\ntests"),
        "{sent:?}"
    );

    // Explain menu opts out of single-line and preserves pasted and typed newlines.
    ask(&mut app, "c1");
    press(&mut app, char('e'));
    app.handle(Occurrence::Paste("first\rsecond".into()), 0);
    press(&mut app, control('j'));
    kind(&mut app, "third");
    let sent = enter(&mut app);
    assert!(
        matches!(
            &sent[..],
            [Intent::Send(Up::Answer {
                call,
                approval: Approval::Deny,
                note: Some(note),
                ..
            })] if call == "c1" && note == "first\nsecond\nthird"
        ),
        "{sent:?}"
    );
}

#[test]
fn staged_mid_turn_settings_and_compact_appear_in_menus_and_border() {
    use lh_core::record::Switch;
    use lh_session::protocol::{Glance, PendingGlance, Runtime};

    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 110, 18).unwrap();
    app.open();

    let mut glance = Glance {
        profile: "main".into(),
        model: "m1".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    };
    glance
        .held
        .insert("mcp".into(), vec!["docs".into(), "db".into()]);
    glance
        .off
        .insert("mcp".into(), ["db".into()].into_iter().collect());
    let mut old_shell = shell("shell", &["sh", "-c"]);
    old_shell.cwd = Some("/old".into());
    let mut new_shell = shell("shell", &["sh", "-c"]);
    new_shell.cwd = Some("/new".into());
    let mut same_shell = shell("box", &["ssh", "same"]);
    same_shell.cwd = Some("/work".into());

    glance.shells = vec![old_shell, same_shell.clone()];

    let pending = PendingGlance {
        profile: Some("fast".into()),
        effort: Some(Some(Effort::Max)),
        shells: Some(vec![new_shell, same_shell]),
        switches: vec![
            Switch {
                tool: Builtin::Mcp,
                name: "docs".into(),
                on: false,
            },
            Switch {
                tool: Builtin::Mcp,
                name: "db".into(),
                on: true,
            },
        ],
        agent_model: None,
        agent_effort: None,
        agent_max: None,
        compact: true,
    };

    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: Some(lh_core::status::Status {
                run: 1,
                phase: Phase::Generating,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: Wall::from_millis(0),
                turn_elapsed_ms: 0,
                attempt: 1,
                retry: None,
                call: None,
            }),
            runtime: Runtime {
                can_compact: true,
                defers_settings: true,
                pending_settings: true,
                pending,
                moving_shells: Some(vec!["shell".into(), "box".into()]),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    // Border reflects staged profile, effort, and compaction.
    let line = border(&mut app);
    assert!(line.contains("compacting next"), "{line}");
    assert!(line.contains("main → fast"), "{line}");
    assert!(line.contains("high → max"), "{line}");

    // /effort marks committed as "now" and staged as "next".
    kind(&mut app, "/effort ");
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("high") && row.ends_with("now")),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|row| row.contains("max") && row.ends_with("next")),
        "{items:?}"
    );
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));

    // /profile marks committed as "now" and staged as "next".
    kind(&mut app, "/profile");
    let sent = press(&mut app, char(' '));
    let [Intent::Send(Up::Profiles { tag })] = sent.as_slice() else {
        panic!("expected Up::Profiles, got {sent:?}");
    };
    app.handle(
        Occurrence::Down(Down::Profiles {
            tag: *tag,
            profiles: vec![Offer::named("main"), Offer::named("fast")],
        }),
        0,
    );
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("main") && row.ends_with("now")),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|row| row.contains("fast") && row.ends_with("next")),
        "{items:?}"
    );
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));

    // /mcp shows "off (next)" / "on (next)" and toggles against effective staged state.
    kind(&mut app, "/mcp ");
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("docs") && row.ends_with("off (next)")),
        "{items:?}"
    );
    assert!(
        items
            .iter()
            .any(|row| row.contains("db") && row.ends_with("on (next)")),
        "{items:?}"
    );

    // The cursor opens at the foot, on `docs`, the first of them.
    // Selecting `docs` (committed on, staged off) toggles against effective off -> sends on: true!
    let sent = enter(&mut app);
    let [Intent::Send(Up::Set { switch, .. })] = &sent[..] else {
        panic!("{sent:?}");
    };
    let Some(switch) = switch.as_deref() else {
        panic!("no switch in {sent:?}");
    };
    assert_eq!(
        *switch,
        Switch {
            tool: Builtin::Mcp,
            name: "docs".into(),
            on: true,
        },
        "{sent:?}"
    );
    press(&mut app, Key::new(Code::Esc));

    // /shell shows where each runs, and `next` only for the one a staged
    // change moves.
    kind(&mut app, "/shell ");
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("shell") && row.contains("cwd=/new") && row.ends_with("next")),
        "{items:?}"
    );
    assert!(
        !items
            .iter()
            .any(|row| row.contains("box") && row.ends_with("next")),
        "a shell that did not move has nothing next: {items:?}"
    );
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));

    // /compact while busy tells the user it compacts on the next request.
    kind(&mut app, "/compact ");
    let _ = enter(&mut app);
    assert!(
        text(&mut app).contains("compacts on the next request"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn leading_slash_palette_allows_typing_paths_with_double_slash_or_space() {
    let mut app = following();

    // `//Users/alex` closes the slash palette on the second `/` and writes `/Users/alex`.
    kind(&mut app, "//Users/alex");
    assert_eq!(app.focus(), Focus::Composer);
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Prompt { text, .. })] if text == "/Users/alex"),
        "{sent:?}"
    );

    // `/ foo` closes the slash palette on Space and writes `/ foo`.
    kind(&mut app, "/ foo");
    assert_eq!(app.focus(), Focus::Composer);
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Prompt { text, .. })] if text == "/ foo"),
        "{sent:?}"
    );

    // Opening palette via Ctrl+P does not auto-close on `/` or Space.
    press(&mut app, control('p'));
    press(&mut app, char('/'));
    assert_eq!(app.focus(), Focus::Menu);
}

#[test]
fn multiline_empty_list_menus_support_alt_enter_and_vertical_cursor_motion() {
    let mut app = following();
    can_act(&mut app);
    let alt_enter = Key {
        alt: true,
        ..Key::new(Code::Enter)
    };

    kind(&mut app, "/compact ");
    kind(&mut app, "first");
    press(&mut app, alt_enter);
    kind(&mut app, "second");

    // Move up from line 2 to line 1 and insert text there.
    press(&mut app, Key::new(Code::Up));
    kind(&mut app, "!");

    // Move back down with Ctrl+N and append text.
    press(&mut app, control('n'));
    kind(&mut app, "?");

    let sent = enter(&mut app);
    assert!(
        matches!(
            &sent[..],
            [Intent::Send(Up::Compact { focus: Some(focus), .. })] if focus == "first!\nsecond?"
        ),
        "{sent:?}"
    );
}

#[test]
fn compact_and_settings_notices_follow_authoritative_runtime_deferral_and_connection() {
    use lh_session::protocol::Runtime;

    for (can_compact, defers_settings, expect_compact) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let mut app = following();
        app.handle(
            event(Event::Head {
                next: 0,
                glance: Box::new(Glance::default()),
                status: None,
                runtime: Runtime {
                    can_compact,
                    defers_settings,
                    ..Runtime::default()
                },
                catchup: Vec::new(),
            }),
            0,
        );
        kind(&mut app, "/compact ");
        let _ = enter(&mut app);
        assert_eq!(
            text(&mut app).contains("compacts on the next request"),
            expect_compact,
            "compact notice mismatch for can_compact={can_compact}, defers_settings={defers_settings}"
        );

        // The effort is a part of the border, which says what is staged:
        // no notice repeats it.
        kind(&mut app, "/effort high");
        let _ = enter(&mut app);
        assert!(
            !text(&mut app).contains("taken on the next request"),
            "a change the border shows is not told again"
        );
    }

    // Disconnected sessions never mask the disconnect banner with a defer notice.
    let mut disconnected = following();
    disconnected.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime {
                can_compact: true,
                defers_settings: true,
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    disconnected.handle(Occurrence::Lost(Some("disconnected".into())), 0);
    kind(&mut disconnected, "/compact ");
    let _ = enter(&mut disconnected);
    assert!(!text(&mut disconnected).contains("compacts on the next request"));
    kind(&mut disconnected, "/effort high");
    let _ = enter(&mut disconnected);
    assert!(!text(&mut disconnected).contains("taken on the next request"));
}

#[test]
fn reverted_staged_effort_and_profile_do_not_show_next_marker() {
    use lh_session::protocol::{PendingGlance, Runtime};

    let mut app = following();
    let glance = Glance {
        profile: "main".into(),
        model: "m".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    };
    let pending = PendingGlance {
        profile: Some("main".into()),
        effort: Some(Some(Effort::High)),
        ..PendingGlance::default()
    };
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Runtime {
                pending_settings: true,
                pending,
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    kind(&mut app, "/effort ");
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("high") && row.ends_with("now") && !row.contains("next")),
        "{items:?}"
    );
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, Key::new(Code::Esc));

    kind(&mut app, "/profile");
    let sent = press(&mut app, char(' '));
    let tag = match &sent[..] {
        [Intent::Send(Up::Profiles { tag })] => *tag,
        other => panic!("expected Up::Profiles, got {other:?}"),
    };
    app.handle(
        Occurrence::Down(Down::Profiles {
            tag,
            profiles: vec![Offer::named("main"), Offer::named("fast")],
        }),
        0,
    );
    let items = listed(&mut app);
    assert!(
        items
            .iter()
            .any(|row| row.contains("main") && row.ends_with("now") && !row.contains("next")),
        "{items:?}"
    );
}

#[test]
fn shell_menu_and_launch_follow_staged_profile_shells() {
    use lh_session::protocol::{PendingGlance, Runtime};

    let mut app = following();

    // 1. Committed profile has no shells, staged profile introduces `box`.
    let mut staged_box = shell("box", &["ssh", "dev"]);
    staged_box.cwd = Some("/srv".into());
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    shells: Some(vec![staged_box.clone()]),
                    ..PendingGlance::default()
                },
                moving_shells: Some(vec!["box".into(), "alpha".into(), "beta".into()]),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    kind(&mut app, "/shell ");
    let items = listed(&mut app);
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(
        items[0].contains("box") && items[0].contains("/srv") && items[0].ends_with("next"),
        "{items:?}"
    );
    kind(&mut app, "/tmp");
    let intents = press(&mut app, Key::new(Code::Enter));
    assert!(
        intents.iter().any(|intent| matches!(
            intent,
            Intent::Send(Up::Set {
                shell: Some(launch),
                ..
            }) if launch.name == "box" && launch.words == vec!["/tmp"]
        )),
        "{intents:?}"
    );

    // 2. Staged profile replaces `alpha` with `beta` (removing `alpha`).
    let mut alpha = shell("alpha", &["sh", "-c"]);
    alpha.cwd = Some("/old".into());
    let mut beta = shell("beta", &["sh", "-c"]);
    beta.cwd = Some("/new".into());
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance {
                shells: vec![alpha],
                ..Glance::default()
            }),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    shells: Some(vec![beta]),
                    ..PendingGlance::default()
                },
                moving_shells: Some(vec!["box".into(), "alpha".into(), "beta".into()]),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    kind(&mut app, "/shell ");
    let items = listed(&mut app);
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(
        items[0].contains("beta") && items[0].contains("/new") && items[0].ends_with("next"),
        "{items:?}"
    );
    kind(&mut app, "beta /work");
    let intents = press(&mut app, Key::new(Code::Enter));
    assert!(
        intents.iter().any(|intent| matches!(
            intent,
            Intent::Send(Up::Set {
                shell: Some(launch),
                ..
            }) if launch.name == "beta" && launch.words == vec!["/work"]
        )),
        "{intents:?}"
    );

    // 3. Staged profile removes all shells: menu is empty and launch refuses locally.
    let mut kept = shell("alpha", &["sh", "-c"]);
    kept.cwd = Some("/old".into());
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(Glance {
                shells: vec![kept],
                ..Glance::default()
            }),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    shells: Some(Vec::new()),
                    ..PendingGlance::default()
                },
                moving_shells: Some(vec!["box".into(), "alpha".into(), "beta".into()]),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );

    // With no shell at all there is nothing to name, and no row to press.
    kind(&mut app, "/shell ");
    assert!(listed(&mut app).is_empty(), "{}", text(&mut app));
    kind(&mut app, "/tmp");
    let intents = press(&mut app, Key::new(Code::Enter));
    assert!(
        !intents
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Set { .. }))),
        "{intents:?}"
    );
}

#[test]
fn border_shows_settings_pending_for_unshown_staged_changes() {
    use lh_core::record::Switch;
    use lh_front::border::Part;
    use lh_session::protocol::{PendingGlance, Runtime};

    let mut app = following();
    let mut old_shell = shell("shell", &["sh", "-c"]);
    old_shell.cwd = Some("/old".into());
    let mut new_shell = shell("shell", &["sh", "-c"]);
    new_shell.cwd = Some("/new".into());

    let mut glance = Glance {
        profile: "main".into(),
        model: "m1".into(),
        effort: Some(Effort::High),
        shells: vec![old_shell],
        ..Glance::default()
    };
    glance.held.insert("mcp".into(), vec!["docs".into()]);

    // 1. Staged switch surfaces "settings pending" on the border.
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    switches: vec![Switch {
                        tool: Builtin::Mcp,
                        name: "docs".into(),
                        on: false,
                    }],
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    let line = border(&mut app);
    assert!(line.contains("settings pending"), "{line}");

    // 2. Reverted switch back to committed state clears "settings pending".
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    switches: vec![Switch {
                        tool: Builtin::Mcp,
                        name: "docs".into(),
                        on: true,
                    }],
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    let line = border(&mut app);
    assert!(!line.contains("settings pending"), "{line}");

    // 3. Staged shell move surfaces "settings pending".
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    shells: Some(vec![new_shell]),
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    let line = border(&mut app);
    assert!(line.contains("settings pending"), "{line}");

    // 4. Custom border omitting Profile/Effort surfaces "settings pending" for staged profile/effort.
    let mut custom_origin = origin();
    custom_origin.status.right = vec![Part::Model];
    let mut custom = App::new(
        "root".into(),
        ME.into(),
        custom_origin,
        Env::default(),
        60,
        18,
    )
    .unwrap();
    custom.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    profile: Some("fast".into()),
                    effort: Some(Some(Effort::Max)),
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    let line = border(&mut custom);
    assert!(line.contains("settings pending"), "{line}");
}

/// The draft breaks the line with chords no binding may take, so the row that
/// says how is where help names them; the rest of the draft's chords reach no
/// command, and stand under one branch of their own, closed.
#[test]
fn help_names_the_chords_the_draft_answers_itself() {
    // A screen tall enough for the list: the branch stands at its top.
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 80, 80).unwrap();
    app.open();
    app.handle(head(0), 0);
    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);

    let rows = listed(&mut app);
    let line = rows
        .iter()
        .find(|row| row.contains("break the line"))
        .unwrap_or_else(|| panic!("the row of the line break is not listed: {rows:?}"));

    for keys in ["shift+enter", "alt+enter", "ctrl+j"] {
        assert!(line.contains(keys), "{keys} is not on the row: {line:?}");
    }

    // The model command names its one-key hotkey beside the two-key row.
    let model = rows
        .iter()
        .find(|row| row.contains("go on with another model"))
        .unwrap_or_else(|| panic!("the model row is not listed: {rows:?}"));
    assert!(model.contains("ctrl+m"), "the model row says {model:?}");

    // The chords that reach no command stand under one branch, and the
    // branch is closed: the list is the commands until it is opened.
    let branch = rows
        .iter()
        .position(|row| row.starts_with("▸ draft keys"))
        .unwrap_or_else(|| panic!("the branch is not listed: {rows:?}"));
    assert_eq!(branch, 0, "the branch stands first: {rows:?}");
    assert!(
        !rows.iter().any(|row| row.contains("one word back")),
        "a closed branch lists nothing: {rows:?}"
    );

    // Opened, it lists the draft's keys, and what each does there.
    for _ in 0..rows.len() {
        press(&mut app, Key::new(Code::Up));
    }
    press(&mut app, Key::new(Code::Right));

    let rows = listed(&mut app);
    assert!(rows[0].starts_with("▾ draft keys"), "{:?}", rows[0]);

    for (keys, does) in [
        ("alt+b", "one word back"),
        ("backspace", "the character before, gone"),
        ("ctrl+y", "what the kill took, back"),
    ] {
        assert!(
            rows.iter()
                .any(|row| key_of(row) == keys && row.contains(does)),
            "{keys} is not listed: {rows:?}"
        );
    }

    // The line-break chords are on the row that says how already, and a
    // terminal sends Ctrl+H as Backspace: the named key's row says what
    // that does, so it is no row here.
    for gone in ["alt+enter", "ctrl+j", "ctrl+h"] {
        assert!(
            !rows.iter().any(|row| key_of(row) == gone),
            "{gone} is listed: {rows:?}"
        );
    }
}

/// The key a row of help stands under, past the gutter of its tree.
fn key_of(row: &str) -> &str {
    let rest = row.trim_start();
    let end = rest.find("  ").unwrap_or(rest.len());

    &rest[..end]
}
