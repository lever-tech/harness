//! Many sessions behind one screen: the list, the ways between them, and
//! what the owner is told was looked at.
use super::*;
use lh_session::{
    record::Outcome,
    roster::{Brief, Ended},
};

/// Makes an idle session brief for surface-driven tests.
pub(super) fn brief(id: &str, active_ms: u64) -> Brief {
    Brief {
        id: id.into(),
        saved: true,
        name: None,
        profile: "p".into(),
        model: "m".into(),
        turns: 1,
        usage: Default::default(),
        context_tokens: None,
        active_ms,
        phase: None,
        call: None,
        ended: None,
        seen: None,
        fault: None,
    }
}

/// Puts a session in the phase reported by its owner.
pub(super) fn at(mut brief: Brief, phase: Phase) -> Brief {
    brief.phase = Some(phase);
    brief
}

/// A session whose last turn ended well with the record `seq`.
pub(super) fn done(mut brief: Brief, seq: u64) -> Brief {
    brief.ended = Some(Ended {
        seq,
        outcome: Outcome::Completed,
        error: None,
        said: None,
    });
    brief
}

/// Delivers the owner's session updates to the app.
pub(super) fn known(app: &mut App, briefs: Vec<Brief>, now_ms: u64) -> Vec<Intent> {
    app.handle(Occurrence::Down(Down::Briefs { briefs }), now_ms)
}

fn event_in(session: &str, event: Event) -> Occurrence {
    Occurrence::Down(Down::Event {
        session: session.into(),
        event,
    })
}

fn head_of(session: &str, next: u64) -> Occurrence {
    event_in(
        session,
        Event::Head {
            next,
            glance: Box::new(Glance::default()),
            status: None,
        },
    )
}

fn subscribe(session: &str) -> Intent {
    Intent::Send(Up::Subscribe {
        session: session.into(),
    })
}

fn alt(ch: char) -> Key {
    Key {
        alt: true,
        ..char(ch)
    }
}

/// Opens the list and chooses the session whose row holds `words`.
pub(super) fn choose(app: &mut App, words: &str) -> Vec<Intent> {
    assert!(press(app, control('s')).is_empty());
    kind(app, words);

    enter(app)
}

#[test]
fn another_session_is_shown_and_each_keeps_its_draft() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    kind(&mut app, "for the first");

    assert_eq!(choose(&mut app, "other"), [subscribe("other")]);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(!text(&mut app).contains("for the first"));

    app.handle(head_of("other", 0), 0);
    kind(&mut app, "for the second");

    // The first was followed all along: coming back asks for nothing.
    assert!(press(&mut app, control('o')).is_empty());
    assert!(text(&mut app).contains("for the first"));
    assert!(!text(&mut app).contains("for the second"));

    assert!(press(&mut app, control('o')).is_empty());
    assert!(text(&mut app).contains("for the second"));
}

#[test]
fn before_any_other_session_was_shown_there_is_none_to_go_back_to() {
    let mut app = following();

    assert!(press(&mut app, control('o')).is_empty());
    assert!(text(&mut app).contains("no other session was shown yet"));
}

#[test]
fn the_list_is_a_tree_with_what_needs_the_person_first() {
    let mut app = following();
    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("root/helper", 1),
            brief("older", 5),
            brief("recent", 9),
            brief("recent/quiet", 9),
            at(brief("tests", 2), Phase::Tool),
            done(brief("docs", 3), 4),
            at(brief("build", 3), Phase::Agents),
            at(brief("build/lint", 3), Phase::Approval),
        ],
        0,
    );

    press(&mut app, control('s'));
    let screen = text(&mut app);
    let row = |name: &str| {
        let found = screen.lines().position(|line| line.contains(name));
        found.unwrap_or_else(|| panic!("{name} is not listed in:\n{screen}"))
    };

    // An agent that asks brings its parent up with it; an end nobody saw
    // comes before what runs; the rest by when it was last active.
    let order = [
        "build", "lint", "docs", "tests", "recent", "older", "root", "helper",
    ];
    assert!(order.map(row).is_sorted(), "{screen}");

    // Another session's agent that needs nobody is found from its parent.
    assert!(!screen.contains("quiet"));

    assert!(screen.lines().nth(row("lint")).unwrap().contains("  lint"));
    assert!(
        screen
            .lines()
            .nth(row("lint"))
            .unwrap()
            .contains("asks you")
    );
    assert!(
        screen
            .lines()
            .nth(row("docs"))
            .unwrap()
            .contains("done · unseen")
    );
    assert!(
        screen
            .lines()
            .nth(row("root"))
            .unwrap()
            .contains("here · idle")
    );
}

#[test]
fn a_row_says_how_long_its_session_has_run_or_rested() {
    let mut app = following();
    let now = 10 * DAY_MS + 5_000;
    let ago = |id, ms| brief(id, now - ms);
    let named = Brief {
        name: Some("the long one".into()),
        ..brief("abcdefgh", now - 3 * DAY_MS)
    };

    known(
        &mut app,
        vec![
            ago("fresh", 59_000),
            ago("minute", 60_000),
            ago("hour", 3_600_000),
            ago("day", DAY_MS),
            named,
        ],
        5_000,
    );
    app.handle(Occurrence::Key(control('s')), 5_000);
    let screen = text(&mut app);
    let ends = |name: &str, with: &str| {
        let row = screen.lines().find(|line| line.contains(name));
        row.is_some_and(|row| row.trim_end().ends_with(with))
    };

    assert!(ends("fresh", " now"), "{screen}");
    assert!(ends("minute", " 1m"), "{screen}");
    assert!(ends("hour", " 1h"), "{screen}");
    assert!(ends("day", " 24h"), "{screen}");

    // A session with a name is still told apart by its id.
    assert!(ends("the long one", " abcdef · 3d"), "{screen}");
}

#[test]
fn the_cursor_stays_on_its_session_when_the_list_changes_under_it() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 1), brief("older", 5), brief("recent", 9)],
        0,
    );

    press(&mut app, control('s'));
    press(&mut app, Key::new(Code::Down));

    // The one under the cursor begins to ask, and so moves to the top.
    known(&mut app, vec![at(brief("older", 5), Phase::Approval)], 0);
    assert!(text(&mut app).contains("asks you"));

    assert_eq!(enter(&mut app), [subscribe("older")]);
}

#[test]
fn the_next_session_that_needs_the_person_is_one_key_away() {
    let mut app = following();

    assert!(press(&mut app, alt(']')).is_empty());
    assert!(text(&mut app).contains("no other session needs you"));

    known(
        &mut app,
        vec![
            brief("root", 1),
            at(brief("asks", 2), Phase::Approval),
            done(brief("ended", 3), 4),
            at(brief("works", 9), Phase::Tool),
        ],
        0,
    );
    assert!(text(&mut app).contains("root · 2 waiting · 1 running"));

    assert_eq!(press(&mut app, alt(']')), [subscribe("asks")]);
    assert_eq!(press(&mut app, alt(']')), [subscribe("ended")]);

    // Around the end of the list, and back the other way.
    assert!(press(&mut app, alt(']')).is_empty());
    assert!(text(&mut app).contains("asks · 1 waiting"));
    assert!(press(&mut app, alt('[')).is_empty());
    assert!(text(&mut app).contains("ended · 1 waiting"));
}

#[test]
fn a_question_put_off_is_asked_again_on_coming_back_for_it() {
    let mut app = following();
    known(
        &mut app,
        vec![
            at(brief("root", 1), Phase::Approval),
            at(brief("other", 2), Phase::Approval),
        ],
        0,
    );
    ask(&mut app, "call-1");
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    // With another that needs the person, the key goes there first.
    assert_eq!(press(&mut app, alt(']')), [subscribe("other")]);

    assert_eq!(press(&mut app, alt(']')), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
}

#[test]
fn a_new_session_is_made_where_the_client_stands_and_shown_once_made() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "new");
    assert_eq!(enter(&mut app), [Intent::Send(Up::Profiles { tag: 2 })]);
    kind(&mut app, "sol");

    assert_eq!(enter(&mut app), [create(3, "sol")]);

    let made = Down::Created {
        tag: 3,
        session: "fresh".into(),
    };
    let sent = asked(app.handle(Occurrence::Down(made), 0));
    assert_eq!(sent, [subscribe("fresh")]);
    assert!(text(&mut app).contains("─ fresh "));
}

#[test]
fn a_session_is_made_again_beside_itself_and_the_copy_is_shown() {
    let mut app = following();
    kind(&mut app, "kept");

    press(&mut app, control('p'));
    kind(&mut app, "fork");
    let fork = Up::Fork {
        tag: 2,
        session: "root".into(),
    };
    assert_eq!(enter(&mut app), [Intent::Send(fork)]);

    // Nothing changes until the owner says it is made.
    assert!(text(&mut app).contains("─ root "));

    let made = Down::Created {
        tag: 2,
        session: "copy".into(),
    };
    let sent = asked(app.handle(Occurrence::Down(made), 0));
    assert_eq!(sent, [subscribe("copy")]);
    assert!(text(&mut app).contains("─ copy "));

    // The draft stays with the session it was written in.
    assert!(!text(&mut app).contains("kept"));
}

fn create(tag: u64, profile: &str) -> Intent {
    Intent::Send(Up::Create {
        tag,
        profile: profile.into(),
        directory: "/work".into(),
        auto: false,
    })
}

#[test]
fn a_new_session_is_of_a_profile_the_owner_lists_or_of_one_that_is_typed() {
    let offered = || {
        Occurrence::Down(Down::Profiles {
            tag: 2,
            profiles: vec!["sol".into(), "luna".into(), "opus".into()],
        })
    };
    let asked = || {
        let mut app = following();
        kind(&mut app, "/new");

        let asks = [Intent::Send(Up::Profiles { tag: 2 })];
        assert_eq!(press(&mut app, char(' ')), asks);
        app
    };

    // Before the owner has said, and with nothing typed: its default.
    let mut app = asked();
    assert_eq!(enter(&mut app), [create(3, "")]);

    // The list comes under the question, the owner's default first.
    let mut app = asked();
    assert!(app.handle(offered(), 0).is_empty());
    let screen = text(&mut app);
    assert!(screen.find("sol").unwrap() < screen.find("luna").unwrap());
    assert_eq!(enter(&mut app), [create(3, "sol")]);

    // What is typed chooses among them, also when it was typed first.
    let mut app = asked();
    kind(&mut app, "lu");
    app.handle(offered(), 0);
    assert!(!text(&mut app).contains("opus"));
    assert_eq!(enter(&mut app), [create(3, "luna")]);

    // A profile the owner does not list is still one by its name.
    let mut app = asked();
    app.handle(offered(), 0);
    kind(&mut app, "child/sol");
    assert_eq!(enter(&mut app), [create(3, "child/sol")]);

    // A list that comes when nobody asks any more changes nothing.
    let mut app = following();
    let before = text(&mut app);
    assert!(app.handle(offered(), 0).is_empty());
    assert_eq!(text(&mut app), before);
}

#[test]
fn a_session_that_cannot_be_made_says_why_and_nothing_changes() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "new");
    enter(&mut app);
    enter(&mut app);

    let failed = Down::Failed {
        tag: 3,
        error: "UnknownProfile".into(),
    };
    assert!(app.handle(Occurrence::Down(failed), 0).is_empty());
    assert!(text(&mut app).contains("no new session: UnknownProfile"));
    assert!(text(&mut app).contains("─ root "));
}

#[test]
fn one_count_of_keys_serves_every_session() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    let prompt = |session: &str, key| {
        Intent::Send(Up::Prompt {
            session: session.into(),
            key,
            text: "go".into(),
            load: Vec::new(),
        })
    };

    kind(&mut app, "go");
    assert_eq!(enter(&mut app), [prompt("root", 1)]);

    choose(&mut app, "other");
    kind(&mut app, "go");
    assert_eq!(enter(&mut app), [prompt("other", 2)]);

    // What a session not on screen refuses is said with its name, and
    // waits in its draft.
    let refused = Event::Refused {
        client: ME.into(),
        key: 1,
        error: "SessionBusy".into(),
    };
    app.handle(event_in("root", refused), 0);
    assert!(text(&mut app).contains("root: not sent: the session is at work"));

    press(&mut app, control('o'));
    assert!(text(&mut app).contains("go"));
}

#[test]
fn an_end_in_sight_for_a_second_is_seen_and_said_once() {
    let mut app = app();
    app.open();
    app.handle(head(5), 0);
    let seen = [Intent::Send(Up::Seen {
        session: "root".into(),
        seq: 4,
    })];

    assert!(known(&mut app, vec![done(brief("root", 1), 4)], 100).is_empty());
    assert_eq!(app.due(100), Some(1_100));

    assert!(app.handle(Occurrence::Due, 1_099).is_empty());
    assert_eq!(app.handle(Occurrence::Due, 1_100), seen);

    // The owner has not said so yet: it is not told again.
    assert!(app.handle(Occurrence::Due, 5_000).is_empty());
    assert_eq!(app.due(5_000), None);
}

#[test]
fn passing_through_or_looking_away_marks_nothing() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 1), done(brief("other", 2), 4)],
        0,
    );

    // Through it, and out before a second is over.
    assert_eq!(press(&mut app, alt(']')), [subscribe("other")]);
    app.handle(head_of("other", 5), 100);
    assert_eq!(app.due(100), Some(1_100));
    app.handle(Occurrence::Key(control('o')), 600);
    assert!(app.handle(Occurrence::Due, 2_000).is_empty());

    // There, with the terminal out of focus, then behind a menu.
    app.handle(Occurrence::Focused(false), 2_000);
    app.handle(Occurrence::Key(control('o')), 2_000);
    assert!(app.handle(Occurrence::Due, 4_000).is_empty());

    app.handle(Occurrence::Key(control('p')), 4_000);
    app.handle(Occurrence::Focused(true), 4_000);
    assert!(app.handle(Occurrence::Due, 6_000).is_empty());

    // Looked at, at last.
    app.handle(Occurrence::Key(Key::new(Code::Esc)), 6_000);
    assert_eq!(app.due(6_000), Some(7_000));
    assert_eq!(app.handle(Occurrence::Due, 7_000).len(), 1);
}

#[test]
fn the_border_names_the_parent_and_only_says_there_are_more_above() {
    let session = "top/middle/leaf".to_owned();
    let mut app = App::new(session, ME.into(), origin(), Env::default(), 60, 18).unwrap();

    assert!(text(&mut app).contains("─ … › middle › leaf "));

    let mut named = brief("top/middle", 1);
    named.name = Some("the reviewer".into());
    known(&mut app, vec![named], 0);

    assert!(text(&mut app).contains("─ … › the reviewer › leaf "));
}

#[test]
fn an_id_shows_six_symbols_and_more_only_where_another_root_begins_alike() {
    let known = |ids: &[&str]| -> std::collections::BTreeMap<String, Brief> {
        ids.iter().map(|id| ((*id).into(), brief(id, 0))).collect()
    };
    let short = lh_view::roster::short;

    let with_agent = known(&["abcdefgh", "abcdefgh/helper"]);
    assert_eq!(short(&with_agent, "abcdefgh"), "abcdef");
    assert_eq!(short(&with_agent, "abcdefgh/helper"), "helper");

    let alike = known(&["abcdefgh", "abcdefxy"]);
    assert_eq!(short(&alike, "abcdefgh"), "abcdefg");
}

/// The list tells whether to go to a session, without going there.
#[test]
fn a_row_says_what_its_session_asks_about_runs_ran_into_or_said() {
    let mut app = following();

    let mut asks = at(brief("asks", 1), Phase::Approval);
    asks.call = Some("rm -rf target\necho gone".into());

    let mut runs = at(brief("runs", 1), Phase::Tool);
    runs.call = Some("cargo test".into());

    let mut said = done(brief("said", 1), 4);
    said.ended.as_mut().unwrap().said = Some("\n## Fixed\n\nThe parser reads".into());

    let mut failed = done(brief("failed", 1), 4);
    let ended = failed.ended.as_mut().unwrap();
    ended.outcome = Outcome::Failed;
    ended.error = Some("ProviderError".into());
    ended.said = Some("I was about to".into());

    let mut broken = brief("broken", 1);
    broken.fault = Some("IoError".into());

    known(&mut app, vec![asks, runs, said, failed, broken], 0);
    press(&mut app, control('s'));
    let screen = text(&mut app);

    for words in [
        "asks you · rm -rf target",
        "tool · cargo test",
        "done · unseen · Fixed",
        "failed · unseen · ProviderError",
        "failed · IoError",
    ] {
        assert!(screen.contains(words), "{words}: {screen}");
    }

    // One line of it, and of an end the error before the words.
    assert!(!screen.contains("echo gone") && !screen.contains("The parser"));
    assert!(!screen.contains("I was about to"));

    // What a row says is what a query finds it by.
    kind(&mut app, "cargo");
    let screen = text(&mut app);
    assert!(screen.contains("runs") && !screen.contains("asks you"));
}

#[test]
fn only_the_sessions_left_last_are_followed_and_the_others_keep_their_draft() {
    let mut app = following();
    let ids: Vec<String> = (0..20).map(|n| format!("s{n:02}")).collect();
    let mut briefs = vec![brief("root", 0)];
    briefs.extend(ids.iter().map(|id| brief(id, 0)));
    known(&mut app, briefs, 0);

    kind(&mut app, "left in the first");

    let mut asked = Vec::new();
    for id in &ids {
        asked.extend(choose(&mut app, id));
        app.handle(head_of(id, 0), 0);
    }

    // Twenty were left; the four left first are let go, in that order.
    let left: Vec<&Intent> = asked
        .iter()
        .filter(|intent| matches!(intent, Intent::Send(Up::Leave { .. })))
        .collect();
    let leave = |id: &str| Intent::Send(Up::Leave { session: id.into() });
    assert_eq!(
        left,
        [&leave("root"), &leave("s00"), &leave("s01"), &leave("s02")]
    );

    // Coming back follows it anew, and the draft is as it was left.
    assert_eq!(choose(&mut app, "root"), [leave("s03"), subscribe("root")]);
    assert!(text(&mut app).contains("left in the first"));
}
