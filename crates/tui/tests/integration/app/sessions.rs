//! Many sessions behind one screen: the list, the ways between them, and
//! what the owner is told was looked at.
use super::*;
use lh_client::{
    record::Outcome,
    roster::{Brief, Ended},
};
use lh_front::line::Style;

/// Makes an idle session brief for surface-driven tests.
pub(super) fn brief(id: &str, active_ms: u64) -> Brief {
    Brief {
        id: id.into(),
        saved: true,
        attended: true,
        archived: false,
        name: None,
        opening: None,
        profile: "p".into(),
        model: "m".into(),
        turns: 1,
        usage: Default::default(),
        context_tokens: None,
        context_used: None,
        active_ms: Wall::from_millis(active_ms),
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
        resets_ms: None,
        resume_ms: None,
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
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    )
}

fn subscribe(session: &str) -> Intent {
    Intent::Send(Up::Subscribe {
        session: session.into(),
        after: None,
    })
}

/// The next and the previous session that needs the person.
fn waiting(way: Way) -> Key {
    match way {
        Way::On => Key::parse("alt+.").unwrap(),
        Way::Back => Key::parse("alt+,").unwrap(),
    }
}

/// Enter with Alt held, as a menu reads it.
fn alt_enter() -> Key {
    Key {
        alt: true,
        ..Key::new(Code::Enter)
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

    // Leaving a session saves what was typed in it first: the draft is the
    // owner's before the next one takes the screen.
    let saved = Intent::Send(Up::Draft {
        tag: 3,
        session: "root".into(),
        text: "for the first".into(),
        caret: 13,
        from: 0,
    });
    assert_eq!(choose(&mut app, "other"), [saved, subscribe("other")]);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(!text(&mut app).contains("for the first"));

    app.handle(head_of("other", 0), 0);
    kind(&mut app, "for the second");

    // The first was followed all along: coming back asks the owner for
    // nothing but the draft this session held, which is saved as it is left.
    let saved = Intent::Send(Up::Draft {
        tag: 4,
        session: "other".into(),
        text: "for the second".into(),
        caret: 14,
        from: 0,
    });
    assert_eq!(press(&mut app, control('o')), [saved]);
    assert!(text(&mut app).contains("for the first"));
    assert!(!text(&mut app).contains("for the second"));

    // The first was saved when it was left, so going back asks for nothing.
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
fn the_list_is_a_tree_read_upward_from_the_branch_that_comes_first() {
    // The roots, as the roster ranks them: one that asks, an end nobody saw,
    // what runs, and the rest by how lately each was active. The list is
    // read upward like every other menu, so the first of them stands last,
    // on the row against the query, and the rest climb away above it.
    let first = ["build", "docs", "tests", "recent", "older", "root"];
    let mut climbing = first;
    climbing.reverse();

    // A fork hangs under what it forked, and whether one is listed is no
    // matter to the order: each is idle, so nothing a fork holds moves the
    // branch it is in.
    let forks = || {
        [
            brief("build/lint", 3),
            brief("recent/quiet", 9),
            brief("root/helper", 1),
        ]
    };

    // The row the cursor stands on: the one the menu paints as chosen.
    let chosen = |app: &mut App| {
        let line = app
            .screen(0)
            .lines
            .into_iter()
            .find(|line| line.paper == Some(Style::Selection))
            .expect("a row is chosen");

        line.text()
    };
    let row = |screen: &str, name: &str| {
        let found = screen.lines().position(|line| line.contains(name));

        found.unwrap_or_else(|| panic!("{name} is not listed in:\n{screen}"))
    };

    for forked in [false, true] {
        let mut app = following();
        let mut roots = vec![
            at(brief("build", 3), Phase::Approval),
            done(brief("docs", 3), 4),
            at(brief("tests", 2), Phase::Tool),
            brief("recent", 9),
            brief("older", 5),
            brief("root", 1),
        ];
        if forked {
            roots.extend(forks());
        }
        known(&mut app, roots, 0);

        press(&mut app, control('s'));
        let screen = text(&mut app);

        // Every branch opens closed: the roots alone show, and the list reads
        // up to the row against the query. A fork listed under one of them
        // changes nothing of that.
        assert!(
            climbing.map(|name| row(&screen, name)).is_sorted(),
            "forked {forked}:\n{screen}"
        );
        // The cursor opens on the session shown, which is `root`, wherever
        // that stands in the list: not on the row against the query.
        let cursor = chosen(&mut app);
        let on_root = match forked {
            true => "▸ root",
            false => "root",
        };
        assert!(cursor.starts_with(on_root), "forked {forked}: {cursor:?}");

        // Down from `root` walks the list to `build`, the row against the
        // query, where the branch the rest of this test opens stands. Six
        // roots bound the walk.
        for _ in 0..6 {
            if chosen(&mut app).contains("build") {
                break;
            }
            press(&mut app, Key::new(Code::Down));
        }
        let cursor = chosen(&mut app);
        let mark = match forked {
            true => "▸ build",
            false => "build",
        };
        assert!(cursor.starts_with(mark), "forked {forked}: {cursor:?}");
        assert_eq!(
            listed(&mut app).last().map(|row| row.trim_end()),
            Some(cursor.trim_end()),
            "forked {forked}:\n{screen}"
        );
        assert!(
            !screen.contains("lint") && !screen.contains("quiet") && !screen.contains("helper"),
            "{screen}"
        );

        if !forked {
            continue;
        }

        // The branch the cursor opens on opens under it: what it holds hangs
        // right below it, nearest it, and climbs with it. The cursor stays on
        // the branch's own row, though what it holds stands against the
        // query.
        assert!(press(&mut app, Key::new(Code::Right)).is_empty());
        let screen = text(&mut app);
        assert!(
            screen.contains("▾ build") && screen.contains("    lint"),
            "{screen}"
        );
        assert_eq!(row(&screen, "lint"), row(&screen, "build") + 1, "{screen}");
        let cursor = chosen(&mut app);
        assert!(cursor.starts_with("▾ build"), "{cursor:?}");
        assert!(
            listed(&mut app)
                .last()
                .is_some_and(|row| row.contains("lint")),
            "{screen}"
        );

        // Opened from there, up the list: every root is a branch of its own,
        // an agent that needs nobody stands under its parent though it is
        // another session's, and what needs the person most is nearest the
        // query.
        for key in [
            Code::Up,
            Code::Up,
            Code::Up,
            Code::Right,
            Code::Up,
            Code::Up,
            Code::Right,
        ] {
            press(&mut app, Key::new(key));
        }

        let screen = text(&mut app);
        let whole = [
            "root", "helper", "older", "recent", "quiet", "tests", "docs", "build", "lint",
        ];
        assert!(whole.map(|name| row(&screen, name)).is_sorted(), "{screen}");
        for (parent, held) in [("root", "helper"), ("recent", "quiet"), ("build", "lint")] {
            assert_eq!(
                row(&screen, held),
                row(&screen, parent) + 1,
                "{parent} over {held}:\n{screen}"
            );
            assert!(
                screen
                    .lines()
                    .nth(row(&screen, parent))
                    .unwrap()
                    .starts_with(&format!("▾ {parent}")),
                "{screen}"
            );
        }
        assert!(
            screen
                .lines()
                .nth(row(&screen, "lint"))
                .unwrap()
                .starts_with("    lint"),
            "{screen}"
        );
        assert!(
            screen
                .lines()
                .nth(row(&screen, "docs"))
                .unwrap()
                .contains("done · unseen"),
            "{screen}"
        );
        assert!(
            screen
                .lines()
                .nth(row(&screen, "root"))
                .unwrap()
                .contains("here · idle"),
            "{screen}"
        );
    }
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
            ago("later", 3 * 3_600_000 + 12 * 60_000),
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
    assert!(ends("hour", " 1h 00m"), "{screen}");
    assert!(ends("later", " 3h 12m"), "{screen}");
    // A day is a day, however many hours it also is.
    assert!(ends("day", " 1d 00h"), "{screen}");

    // A session with a name is still told apart by its id.
    assert!(ends("the long one", " abcdef · 3d 00h"), "{screen}");
}

#[test]
fn the_cursor_stays_on_its_session_when_the_list_changes_under_it() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 1), brief("older", 5), brief("recent", 9)],
        0,
    );

    // The cursor opens on the shown session, `root`; one row down is `older`.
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

    assert!(press(&mut app, waiting(Way::On)).is_empty());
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
    assert!(text(&mut app).contains("2 asks 1 running"));

    assert_eq!(press(&mut app, waiting(Way::On)), [subscribe("asks")]);
    assert_eq!(press(&mut app, waiting(Way::On)), [subscribe("ended")]);

    // Around the end of the list, and back the other way.
    assert!(press(&mut app, waiting(Way::On)).is_empty());
    let shown = border(&mut app);
    assert!(
        shown.contains("1 asks") && shown.ends_with(" asks ─"),
        "{shown}"
    );
    assert!(press(&mut app, waiting(Way::Back)).is_empty());
    let shown = border(&mut app);
    assert!(
        shown.contains("1 asks") && shown.ends_with(" ended ─"),
        "{shown}"
    );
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
    assert_eq!(press(&mut app, waiting(Way::On)), [subscribe("other")]);

    assert_eq!(press(&mut app, waiting(Way::On)), [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
}

#[test]
fn a_new_session_is_made_where_the_client_stands_and_shown_once_made() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "new");

    // Nothing is asked first, however many profiles there are.
    assert_eq!(enter(&mut app), [create(3, "")]);
    assert_eq!(app.focus(), Focus::Composer);

    let made = Down::Created {
        tag: 3,
        session: "fresh".into(),
    };
    let sent = asked(app.handle(Occurrence::Down(made), 0));
    assert_eq!(sent, [subscribe("fresh")]);
    assert!(border(&mut app).ends_with(" fresh ─"));
}

#[test]
fn a_session_is_made_again_beside_itself_and_the_copy_is_shown() {
    let mut app = following();
    kind(&mut app, "kept");

    press(&mut app, control('p'));
    kind(&mut app, "fork");
    let fork = Up::Fork {
        tag: 3,
        session: "root".into(),
        archived: false,
    };
    assert_eq!(enter(&mut app), [Intent::Send(fork)]);

    // Nothing changes until the owner says it is made.
    assert!(border(&mut app).ends_with(" root ─"));

    let made = Down::Created {
        tag: 3,
        session: "copy".into(),
    };
    // The draft of the session shown goes before the copy takes the screen.
    let saved = Intent::Send(Up::Draft {
        tag: 4,
        session: "root".into(),
        text: "kept".into(),
        caret: 4,
        from: 0,
    });
    let sent = asked(app.handle(Occurrence::Down(made), 0));
    assert_eq!(sent, [saved, subscribe("copy")]);
    assert!(border(&mut app).ends_with(" copy ─"));

    // The draft stays with the session it was written in.
    assert!(!text(&mut app).contains("kept"));
}

fn create(tag: u64, profile: &str) -> Intent {
    Intent::Send(Up::Create {
        tag,
        profile: profile.into(),
        directory: "/work".into(),
        shells: Vec::new(),
        auto: false,
        model: None,
        effort: None,
        archived: false,
    })
}

#[test]
fn a_new_session_begins_on_what_was_last_chosen_here() {
    let mut app = following();
    let choose = |app: &mut App, command: &str, name: &str, taken: bool| {
        kind(app, command);
        press(app, char(' '));
        kind(app, name);

        let sent = enter(app);
        let [Intent::Send(Up::Set { tag, .. })] = &sent[..] else {
            panic!("a change, not {sent:?}");
        };
        let tag = *tag;
        let answer = match taken {
            true => Down::Done { tag },
            false => Down::Failed {
                tag,
                error: lh_client::protocol::WireError {
                    code: "UnknownProfile".into(),
                    summary: "no such profile".into(),
                    detail: None,
                },
            },
        };
        app.handle(Occurrence::Down(answer), 0);
    };
    let begun = |app: &mut App| {
        kind(app, "/new");

        let sent = enter(app);
        let [
            Intent::Send(Up::Create {
                tag,
                profile,
                model,
                ..
            }),
        ] = &sent[..]
        else {
            panic!("a create, not {sent:?}");
        };
        (*tag, profile.clone(), model.clone())
    };

    choose(&mut app, "/profile", "luna", true);
    choose(&mut app, "/model", "opus", true);
    // What the owner refused was no choice.
    choose(&mut app, "/profile", "nosuch", false);
    let (tag, profile, model) = begun(&mut app);
    assert_eq!((profile.as_str(), model.as_deref()), ("luna", Some("opus")));

    // A session it cannot make of them is not asked for the same way twice.
    let refused = Down::Failed {
        tag,
        error: lh_client::protocol::WireError {
            code: "UnknownProfile".into(),
            summary: "no such profile".into(),
            detail: None,
        },
    };
    app.handle(Occurrence::Down(refused), 0);
    let (_, profile, model) = begun(&mut app);
    assert_eq!((profile.as_str(), model), ("", None));
}

#[test]
fn a_session_that_cannot_be_made_says_why_and_nothing_changes() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "new");
    enter(&mut app);

    let failed = Down::Failed {
        tag: 3,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("UnknownProfile")),
    };
    assert!(app.handle(Occurrence::Down(failed), 0).is_empty());
    assert!(text(&mut app).contains("no new session: UnknownProfile"));
    let border = border(&mut app);
    assert!(
        border.contains("no new session: UnknownProfile"),
        "{border}"
    );
    assert!(!border.contains(" root "), "{border}");
}

#[test]
fn one_count_of_keys_serves_every_session() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    let prompt = |tag, session: &str, key| {
        Intent::Send(Up::Prompt {
            tag,
            session: session.into(),
            key,
            text: "go".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
    };

    kind(&mut app, "go");
    assert_eq!(enter(&mut app), [prompt(3, "root", 1)]);

    choose(&mut app, "other");
    kind(&mut app, "go");
    assert_eq!(enter(&mut app), [prompt(4, "other", 2)]);

    // What a session not on screen refuses is said with its name, and
    // waits in its draft.
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 3,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("SessionBusy")),
        }),
        0,
    );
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
    assert_eq!(press(&mut app, waiting(Way::On)), [subscribe("other")]);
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

    assert!(border(&mut app).ends_with(" … › middle › leaf ─"));

    // A parent is called by the part of its id that tells it apart, never by
    // the opening of its first prompt.
    let mut spoke = brief("top/middle", 1);
    spoke.opening = Some("read the whole tree".into());
    known(&mut app, vec![spoke], 0);

    assert!(border(&mut app).ends_with(" … › middle › leaf ─"));
    assert!(!text(&mut app).contains("read the whole tree"));

    let mut named = brief("top/middle", 1);
    named.name = Some("the reviewer".into());
    known(&mut app, vec![named], 0);

    assert!(border(&mut app).ends_with(" … › the reviewer › leaf ─"));
}

#[test]
fn the_border_calls_an_unnamed_session_by_its_short_id_and_not_by_its_first_prompt() {
    let session = "abcdefghij".to_owned();
    let mut app = App::new(session, ME.into(), origin(), Env::default(), 60, 18).unwrap();
    let opening = "rewrite the parser so that it reads the whole file at once".to_owned();
    let unnamed = Brief {
        opening: Some(opening.clone()),
        ..brief("abcdefghij", 1)
    };

    known(&mut app, vec![unnamed.clone()], 0);

    // What it said is still how the title and the list call it.
    assert!(app.screen(0).title.starts_with(&opening));
    let briefs = [unnamed.clone()]
        .map(|brief| (brief.id.clone(), brief))
        .into();
    assert_eq!(lh_view::roster::label(&briefs, "abcdefghij"), opening);

    // The border says the part of its id that tells it apart, not its prompt.
    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    let border = rows[closes(&rows)].trim_end();

    assert!(border.ends_with(" abcdef ─"), "{border}");
    assert!(!border.contains(&opening), "{border}");

    // A name it was given is what the border says.
    let named = Brief {
        name: Some("fix-login".into()),
        ..unnamed
    };
    known(&mut app, vec![named], 1);

    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    let border = rows[closes(&rows)].trim_end();

    assert!(border.ends_with(" fix-login ─"), "{border}");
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

/// The rows of the list, as the owner's roster leaves them: the list is
/// opened for them, and closed again.
fn rows_of(app: &mut App) -> Vec<String> {
    press(app, control('s'));

    let rows = listed(app);

    press(app, Key::new(Code::Esc));

    rows
}

/// A watch is answered with the whole list: it replaces what was known,
/// while a change that comes without one is added to it.
#[test]
fn the_list_after_a_watch_is_all_of_it_and_a_change_without_one_is_added() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);

    // No watch was asked for: what comes is a change.
    known(&mut app, vec![brief("third", 3)], 1);

    let rows = rows_of(&mut app);
    assert!(rows.iter().any(|row| row.contains("other")), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("third")), "{rows:?}");

    // The whole list again: what it leaves out is gone from the list.
    app.handle(Occurrence::Found, 2);
    known(&mut app, vec![brief("root", 2)], 3);

    let rows = rows_of(&mut app);
    assert!(rows.iter().any(|row| row.contains("root")), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("other")), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("third")), "{rows:?}");
}

/// A row the roster leaves out is not put back, even where it is the one on
/// screen: nothing here is added to the list, and nobody is taken out of a
/// session by a list they are not in.
#[test]
fn a_row_the_roster_leaves_out_is_gone_even_where_it_is_shown() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    choose(&mut app, "other");
    kind(&mut app, "kept");

    app.handle(Occurrence::Found, 1);
    let gone = known(&mut app, vec![brief("root", 1)], 2);

    assert!(
        !gone
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Leave { .. }))),
        "{gone:?}"
    );
    assert!(text(&mut app).contains("kept"), "{}", text(&mut app));

    let rows = rows_of(&mut app);
    assert!(!rows.iter().any(|row| row.contains("other")), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("root")), "{rows:?}");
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
    assert_eq!(
        choose(&mut app, "root"),
        [
            leave("s03"),
            Intent::Send(Up::Subscribe {
                session: "root".into(),
                after: Some(0)
            })
        ]
    );
    assert!(text(&mut app).contains("left in the first"));
}

/// An app following `root`, with `other` over its agent in the list: the
/// row the cursor begins on has something beneath it.
fn closing() -> App {
    let mut app = following();

    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("other", 2),
            brief("other/helper", 1),
        ],
        0,
    );
    press(&mut app, control('s'));
    // The cursor opens on the session shown, `root`: one `Down` reaches `other`.
    press(&mut app, Key::new(Code::Down));

    app
}

#[test]
fn enter_opens_the_session_under_the_cursor_even_over_its_agents() {
    let mut app = closing();
    // The cursor opens on `other`, the branch against the query, opened
    // over the agent beneath it.
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    let screen = text(&mut app);
    assert!(
        screen.contains("▾ other") && screen.contains("helper"),
        "{screen}"
    );

    // What stands beneath the row does not stand between it and the
    // choice: the session is shown, and the list is gone with it.
    assert_eq!(enter(&mut app), [subscribe("other")]);
    assert_eq!(app.focus(), Focus::Composer);

    // A row with nothing beneath it is the session itself, as it was.
    let mut app = closing();
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    press(&mut app, Key::new(Code::Down));
    assert_eq!(enter(&mut app), [subscribe("other/helper")]);
}

#[test]
fn left_closes_the_branch_the_cursor_is_on_and_right_opens_it_again() {
    let mut app = closing();
    // The cursor opens on `other`, the branch the arrows act on.
    // Opened where it stands: the agent shows, and the list stays with the
    // row still chosen.
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    let screen = text(&mut app);
    assert!(
        screen.contains("▾ other") && screen.contains("helper"),
        "{screen}"
    );

    // The same row closes again, and is still the one chosen.
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ other") && !screen.contains("helper"),
        "{screen}"
    );

    assert_eq!(enter(&mut app), [subscribe("other")]);
}

#[test]
fn right_goes_in_under_a_branch_and_left_comes_back_out_to_it() {
    let mut app = closing();
    // `other` opens over the agent it holds, and down onto the agent, which
    // holds nothing of its own: out of it is the branch it stands under.
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    assert!(press(&mut app, Key::new(Code::Down)).is_empty());
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    assert_eq!(enter(&mut app), [subscribe("other")]);

    // In again and down: the agent is the row, and choosing it shows it.
    let mut app = closing();
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    press(&mut app, Key::new(Code::Down));
    assert_eq!(enter(&mut app), [subscribe("other/helper")]);
}

#[test]
fn a_closed_branch_two_deep_steps_out_to_the_one_it_stands_under() {
    let mut app = following();
    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("other", 3),
            brief("other/helper", 2),
            brief("other/helper/deep", 1),
        ],
        0,
    );
    press(&mut app, control('s'));
    press(&mut app, Key::new(Code::Down));

    // `other` opens, and in under the agent it holds to the agent's own
    // agent; then out of it to the branch it is in, not to the root above
    // that.
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    press(&mut app, Key::new(Code::Down));
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    press(&mut app, Key::new(Code::Down));
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    assert_eq!(enter(&mut app), [subscribe("other/helper")]);

    // Closed, that branch is a step out again, and no deeper one.
    let mut app = following();
    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("other", 3),
            brief("other/helper", 2),
            brief("other/helper/deep", 1),
        ],
        0,
    );
    press(&mut app, control('s'));
    press(&mut app, Key::new(Code::Down));
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    press(&mut app, Key::new(Code::Down));
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ helper") && !screen.contains("deep"),
        "{screen}"
    );

    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    assert_eq!(enter(&mut app), [subscribe("other")]);
}

#[test]
fn alt_enter_is_no_key_of_the_list_and_its_row_is_unchanged() {
    let mut app = closing();
    // `other`, the branch against the query, opened over the agent it holds.
    assert!(press(&mut app, Key::new(Code::Right)).is_empty());

    // Nothing opens, and nothing folds: what the row holds stands as it
    // was, and the list stays.
    assert!(press(&mut app, alt_enter()).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    let screen = text(&mut app);
    assert!(
        screen.contains("▾ other") && screen.contains("helper"),
        "{screen}"
    );

    assert_eq!(enter(&mut app), [subscribe("other")]);
}

#[test]
fn what_is_typed_finds_a_session_closed_over_and_choosing_it_is_direct() {
    let mut app = closing();
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());
    assert!(!text(&mut app).contains("helper"));

    // Found inside the closed row, and listed flat: no chevron to press,
    // and the row is the session itself.
    kind(&mut app, "helper");
    let screen = text(&mut app);
    assert!(
        screen.contains("helper") && !screen.contains("other"),
        "{screen}"
    );
    assert!(!screen.contains("▸") && !screen.contains("▾"), "{screen}");

    assert_eq!(enter(&mut app), [subscribe("other/helper")]);
}

#[test]
fn a_query_leaves_left_and_right_to_the_caret() {
    let mut app = closing();
    kind(&mut app, "helper");

    // What a query leaves is a flat list: the arrows are the caret's, and
    // no row folds or moves. Two rows back of the end, on past, and one
    // before what stands there goes.
    for key in [Code::Left, Code::Left, Code::Right, Code::Left] {
        assert!(press(&mut app, Key::new(key)).is_empty());
    }
    press(&mut app, Key::new(Code::Backspace));

    let screen = text(&mut app);
    assert_eq!(screen.split('\n').next_back(), Some("heler"));
}

#[test]
fn the_folds_are_the_lists_and_what_is_taken_from_the_query_brings_them_back() {
    let mut app = closing();
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());

    // Searched through, and taken back: the row is closed as it was left.
    kind(&mut app, "help");
    assert!(text(&mut app).contains("helper"));
    for _ in 0..4 {
        press(&mut app, Key::new(Code::Backspace));
    }
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ other") && !screen.contains("helper"),
        "{screen}"
    );

    // Escape leaves the list, and the folds with it.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);

    // A list opened again is opened anew: every branch closed, as it is
    // when a menu opens.
    press(&mut app, control('s'));
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ other") && !screen.contains("helper"),
        "{screen}"
    );
}

#[test]
fn a_closed_row_stays_closed_as_the_owner_says_what_changed_and_opens_once_it_is_no_parent() {
    let mut app = closing();
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    assert!(press(&mut app, Key::new(Code::Left)).is_empty());

    // Another session begins to work: the rows move, the row closed is
    // still the one closed, and still closed.
    known(
        &mut app,
        vec![
            at(brief("root", 1), Phase::Tool),
            brief("other", 2),
            brief("other/helper", 1),
        ],
        0,
    );
    let screen = text(&mut app);
    assert!(
        screen.contains("▸ other") && !screen.contains("helper"),
        "{screen}"
    );

    // Its agent goes: there is nothing beneath it to close any more.
    app.handle(
        Occurrence::Down(Down::Deleted {
            sessions: vec!["other/helper".into()],
        }),
        0,
    );
    let screen = text(&mut app);
    assert!(
        !screen.contains("▸ other") && !screen.contains("▾ other"),
        "{screen}"
    );
}

#[test]
fn opening_the_session_already_on_screen_closes_the_menu() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("root/helper", 1)], 0);
    press(&mut app, control('s'));
    // Up from the foot to `root`, the session already on screen.
    press(&mut app, Key::new(Code::Up));

    assert!(enter(&mut app).is_empty());
    assert_eq!(app.session(), "root");
    assert_eq!(app.focus(), Focus::Composer);
}

/// A row says which profile a session is of only where there is another to
/// be of: with one listed, every session of the owner runs on it.
#[test]
fn a_session_row_names_its_profile_only_where_the_owner_lists_another() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);

    // Nothing is read yet: the row says what it always did.
    let rows = rows_of(&mut app);
    assert!(!rows.iter().any(|row| row.contains(" p ")), "{rows:?}");

    // One profile is no choice.
    profiles(&mut app, vec![Offer::named("p")]);
    let rows = rows_of(&mut app);
    assert!(!rows.iter().any(|row| row.contains(" p ")), "{rows:?}");

    // Another, and each row says which one it is.
    profiles(&mut app, vec![Offer::named("p"), Offer::named("work")]);
    let rows = rows_of(&mut app);
    assert_eq!(
        rows.iter().filter(|row| row.contains(" p ")).count(),
        2,
        "{rows:?}"
    );
}

#[test]
fn the_sessions_menu_opens_on_the_shown_session_and_opens_its_branches() {
    let chosen = |app: &mut App| {
        app.screen(0)
            .lines
            .into_iter()
            .find(|line| line.paper == Some(Style::Selection))
            .map(|line| line.text())
            .expect("a row is chosen")
    };

    // The shown session is a root: the cursor opens on it, not at the foot.
    let mut app = following();
    known(
        &mut app,
        vec![
            brief("root", 1),
            brief("other", 2),
            brief("other/helper", 3),
        ],
        0,
    );
    press(&mut app, control('s'));
    assert!(chosen(&mut app).contains("root"), "{:?}", chosen(&mut app));

    // The shown session is a child under closed branches: they open so the
    // child is among the rows, and the cursor opens on it.
    let mut app = App::new(
        "top/middle/leaf".into(),
        ME.into(),
        origin(),
        Env::default(),
        60,
        18,
    )
    .unwrap();
    app.open();
    app.handle(head(0), 0);
    known(
        &mut app,
        vec![
            brief("top", 1),
            brief("top/middle", 2),
            brief("top/middle/leaf", 3),
            brief("other", 4),
        ],
        0,
    );
    press(&mut app, control('s'));

    let screen = text(&mut app);
    assert!(
        screen.contains("▾ top") && screen.contains("▾ middle"),
        "{screen}"
    );
    assert!(chosen(&mut app).contains("leaf"), "{}", chosen(&mut app));

    // A shown session the list does not hold changes nothing: the cursor is
    // where it was left, on the row against the query.
    let mut app = following();
    known(&mut app, vec![brief("aaa", 1), brief("bbb", 2)], 0);
    press(&mut app, control('s'));
    assert!(chosen(&mut app).contains("bbb"), "{}", chosen(&mut app));
}
