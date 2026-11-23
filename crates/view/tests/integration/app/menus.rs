//! The one menu as the app fills it: the palette, a command's argument,
//! the points a rewind goes back to, a denial's words, and help.
use super::*;

fn set(key: u64, name: Option<&str>, effort: Option<Effort>) -> Vec<Intent> {
    vec![Intent::Send(Up::Set {
        tag: key + 2,
        session: "root".into(),
        name: name.map(str::to_owned),
        effort,
        profile: None,
        shell: None,
        switch: None,
    })]
}

fn rewind(key: u64, to: u64) -> Vec<Intent> {
    vec![Intent::Send(Up::Rewind {
        tag: key + 2,
        session: "root".into(),
        to,
    })]
}

#[test]
fn a_slash_on_an_empty_draft_is_a_command_and_its_name_and_a_space_ask_its_argument() {
    let mut app = following();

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
    assert!(text(&mut app).contains(" p · m · low ─"));

    // During a turn either waits for its end, and that is said.
    let [working, _] = asking("c1");
    app.handle(working, 0);
    kind(&mut app, "/name ");
    kind(&mut app, "later");
    enter(&mut app);
    assert!(text(&mut app).contains("taken when this turn ends"));
}

#[test]
fn a_rewind_from_the_history_is_confirmed_and_gives_a_prompt_back() {
    let mut app = talked();
    press(&mut app, Key::new(Code::Esc));

    // The cursor moves on what was drawn. On a reply: it is the last
    // thing kept.
    text(&mut app);
    kind(&mut app, "ggj");
    assert!(press(&mut app, char('r')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).contains("back to here"));

    // Escape leaves everything as it was.
    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    assert_eq!(app.focus(), Focus::History);

    press(&mut app, char('r'));
    assert_eq!(enter(&mut app), rewind(1, 2));

    // On a prompt: to before it.
    kind(&mut app, "gg");
    press(&mut app, char('r'));
    assert!(text(&mut app).contains("back to before this prompt"));
    assert_eq!(enter(&mut app), rewind(2, 0));

    // The prompt comes back when the session has gone back, not before.
    assert_eq!(app.focus(), Focus::History);
    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 0})),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(enter(&mut app).len(), 1, "the draft holds the prompt");

    // From the rewind itself: forward again, to the last of what it left.
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    press(&mut app, char('r'));
    assert_eq!(enter(&mut app), rewind(4, 6));
}

#[test]
fn going_on_is_one_command_and_its_refusal_is_said_in_words() {
    let going = |key: u64| {
        vec![Intent::Send(Up::Continue {
            tag: key + 2,
            session: "root".into(),
        })]
    };
    let mut app = talked();

    kind(&mut app, "/continue");
    assert_eq!(enter(&mut app), going(1));

    let refused = Occurrence::Down(Down::Failed {
        tag: 3,
        error: lh_session::protocol::WireError::from(&lh_core::Error::new("NothingToContinue")),
    });
    app.handle(refused, 0);
    assert!(text(&mut app).contains("nothing to go on with"));

    // And one key from the history.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(press(&mut app, char('c')), going(2));
}

#[test]
fn a_rewind_from_the_palette_lists_the_prompts_and_a_refusal_gives_nothing_back() {
    let mut app = talked();

    kind(&mut app, "/rewind ");
    assert_eq!(listed(&mut app), ["two", "one"]);

    press(&mut app, Key::new(Code::Down));
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("back to before this prompt"));
    assert_eq!(enter(&mut app), rewind(1, 0));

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

    // With no prompt to go back to, no menu is offered.
    let mut empty = following();
    kind(&mut empty, "/rewind ");
    assert_eq!(empty.focus(), Focus::Composer);
    assert!(text(&mut empty).contains("there is no prompt to go back to yet"));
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
    press(&mut app, Key::new(Code::Esc));
    press(&mut app, char('?'));

    assert!(border(&mut app).starts_with("─ keys ─"));

    let first = listed(&mut app)[0].clone();
    assert!(first.starts_with("enter  ") && first.contains("  send the draft  "));
    assert!(first.ends_with("  in the draft"));

    kind(&mut app, "question deny");
    let left = listed(&mut app);
    assert_eq!(left.len(), 2);
    assert!(left[0].starts_with("n  deny") && left[0].ends_with("at a question"));
    assert!(left[1].starts_with("e  deny"));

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
        profiles: vec!["sol".into(), "luna".into()],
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
    let asked = |app: &mut App| {
        kind(app, "/shell");
        assert!(press(app, char(' ')).is_empty());
    };

    // The shells are listed, each with what it runs through now.
    asked(&mut app);
    let screen = text(&mut app);
    let row = |name: &str| screen.lines().find(|line| line.starts_with(name));
    assert!(row("shell").unwrap().contains("env -C /work sh -c"));
    assert!(row("db").unwrap().contains("psql -c (cwd: /srv)"));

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

    // With nothing typed, the shell the cursor is on: where it runs now.
    asked(&mut app);
    press(&mut app, Key::new(Code::Down));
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
    let mut app = settled(Glance {
        profile: "p".into(),
        model: "m".into(),
        held: [
            ("mcp".to_owned(), names(["github", "slack"]).to_vec()),
            ("agent".to_owned(), Vec::new()),
        ]
        .into(),
        off: [("mcp".to_owned(), ["slack".to_owned()].into())].into(),
        ..Glance::default()
    });
    let switch = |key: u64, name: &str, on| {
        vec![Intent::Send(Up::Set {
            tag: key + 2,
            session: "root".into(),
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(lh_core::record::Switch {
                tool: "mcp".into(),
                name: name.into(),
                on,
            }),
        })]
    };
    let asked = |app: &mut App| {
        kind(app, "/mcp");
        assert!(press(app, char(' ')).is_empty());
    };

    // Before anything is sent, the session says what it has and has not.
    assert!(text(&mut app).contains("mcp servers: github · off: slack"));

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

    // With nothing held there is nothing to ask for.
    kind(&mut app, "/agent");
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("this session has no profile for agents"));
    assert_eq!(app.focus(), Focus::Composer);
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
    assert!(text(&mut app).contains(asked), "{}", text(&mut app));

    // The cursor is on the first of everything listed, which is edit.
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
