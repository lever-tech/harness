//! Approvals from child agents appear in every ancestor's queue in arrival
//! order, attributed by relative path, and answer back to the asking child.
use super::*;
use lh_core::conversation::Call;
use lh_session::protocol::Asked;

fn wide() -> App {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 100, 18).unwrap();

    app.open();
    sessions::known(
        &mut app,
        vec![
            sessions::brief("root", 1),
            sessions::brief("root/a", 1),
            sessions::brief("root/b", 1),
        ],
        0,
    );
    app.handle(head(0), 0);
    app
}

fn child_ask(session: &str, call_id: &str, cmd: &str, why: &str) -> Occurrence {
    Occurrence::Down(Down::Asked {
        session: session.into(),
        asked: Some(Asked {
            call: Call::shell(
                call_id.into(),
                serde_json::json!({"command": cmd}).to_string(),
            ),
            why: why.into(),
            loads: Vec::new(),
        }),
    })
}

fn child_clear(session: &str) -> Occurrence {
    Occurrence::Down(Down::Asked {
        session: session.into(),
        asked: None,
    })
}

#[test]
fn root_and_branch_queue_descendant_approvals_in_arrival_order_and_scope_out_siblings() {
    let mut app = wide();

    // Unrelated sessions (including prefix-similar "root2/leaf4") must never
    // appear in "root"'s queue.
    assert!(
        app.handle(child_ask("other/leaf3", "c0", "echo other", "rule"), 0)
            .is_empty()
    );
    assert!(
        app.handle(child_ask("root2/leaf4", "c0b", "echo root2", "rule"), 0)
            .is_empty()
    );
    assert_eq!(app.focus(), Focus::Composer);

    // First descendant approval takes focus with DiscardInput.
    let intents = app.handle(
        child_ask("root/a/leaf1", "c1", "rm -rf target", "writes disk"),
        0,
    );
    assert_eq!(intents, [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(
        text(&mut app).contains("allow? a/leaf1 · rm -rf target"),
        "{}",
        text(&mut app)
    );

    // Second descendant joins behind the first without stealing focus.
    let intents = app.handle(
        child_ask("root/b/leaf2", "c2", "git push origin main", "pushes"),
        0,
    );
    assert!(intents.is_empty(), "{intents:?}");
    let screen = text(&mut app);
    assert!(
        screen.contains("allow (1/2)? a/leaf1 · rm -rf target"),
        "{screen}"
    );
    assert!(screen.contains("writes disk"), "{screen}");

    // Opening review shows the child attribution, queue count, and full command.
    assert!(press(&mut app, Key::parse("alt+a").unwrap()).is_empty());
    let screen = text(&mut app);
    assert!(screen.contains("tool · shell · a/leaf1 (1/2)"), "{screen}");
    assert!(screen.contains("rm -rf target"), "{screen}");

    // External editor read emits the child's formatted request.
    let read = press(&mut app, control('g'));
    assert!(
        matches!(read.as_slice(), [Intent::Read(body)]
            if body.contains("tool · shell · a/leaf1 (1/2)") && body.contains("rm -rf target")),
        "{read:?}"
    );

    // Allowing routes the answer to root/a/leaf1, advances to root/b/leaf2,
    // closes the prior review, and discards buffered input for safety.
    let answered = press(&mut app, char('y'));
    assert_eq!(
        answered,
        [
            Intent::Send(Up::Answer {
                session: "root/a/leaf1".into(),
                call: "c1".into(),
                approval: Approval::AllowOnce,
                note: None,
            }),
            Intent::DiscardInput,
        ]
    );
    assert_eq!(app.focus(), Focus::Question);
    let screen = text(&mut app);
    assert!(!screen.contains("tool · shell"), "{screen}");
    assert!(
        screen.contains("allow? b/leaf2 · git push origin main"),
        "{screen}"
    );

    // Switching to intermediate branch root/b shows leaf2 relative to root/b.
    sessions::choose(&mut app, "b");
    assert_eq!(app.session(), "root/b");
    assert_eq!(app.focus(), Focus::Question);
    assert!(
        text(&mut app).contains("allow? leaf2 · git push origin main"),
        "{}",
        text(&mut app)
    );

    // Switching to sibling branch root/a sees no waiting approvals.
    sessions::choose(&mut app, "a");
    assert_eq!(app.session(), "root/a");
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn deferring_advances_through_queue_and_counts_deferred_in_border() {
    let mut app = wide();
    app.handle(child_ask("root/a", "c1", "echo one", "first"), 0);
    app.handle(child_ask("root/b", "c2", "echo two", "second"), 0);
    assert!(text(&mut app).contains("allow (1/2)? a · echo one"));

    // Deferring the first advances to the second with DiscardInput.
    let intents = press(&mut app, Key::new(Code::Esc));
    assert_eq!(intents, [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(text(&mut app).contains("allow? b · echo two"));

    // Deferring the second returns to the composer and counts both in border.
    assert!(press(&mut app, Key::new(Code::Esc)).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    let line = border(&mut app);
    assert!(line.contains("approval deferred (2)"), "{line}");
    assert!(!line.contains("review"), "{line}");

    // Opening a menu reports the plural count without key teaching.
    press(&mut app, control('p'));
    let menu_screen = text(&mut app);
    assert!(menu_screen.contains("2 approvals wait"), "{menu_screen}");
    assert!(!menu_screen.contains("alt+a review"), "{menu_screen}");

    // alt+a un-defers and opens review on the first waiting child.
    let intents = press(&mut app, Key::parse("alt+a").unwrap());
    assert_eq!(intents, [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(
        text(&mut app).contains("tool · shell · a (1/2)"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn explain_is_bound_to_its_child_and_closes_if_that_child_clears() {
    let mut app = wide();
    app.handle(child_ask("root/a", "c1", "echo one", "first"), 0);
    app.handle(child_ask("root/b", "c2", "echo two", "second"), 0);

    // Open explain on root/a.
    press(&mut app, char('e'));
    assert_eq!(app.focus(), Focus::Menu);
    assert!(
        text(&mut app).contains("deny a · what to do instead"),
        "{}",
        text(&mut app)
    );
    kind(&mut app, "do not run one");

    // root/a is resolved externally while the user is typing: the explain
    // prompt closes so submitting cannot accidentally deny root/b.
    let intents = app.handle(child_clear("root/a"), 0);
    assert_eq!(intents, [Intent::DiscardInput]);
    assert_eq!(app.focus(), Focus::Question);
    assert!(text(&mut app).contains("allow? b · echo two"));

    // Explaining on root/b sends the denial note specifically to root/b.
    press(&mut app, char('e'));
    assert!(
        text(&mut app).contains("deny b · what to do instead"),
        "{}",
        text(&mut app)
    );
    kind(&mut app, "use rg instead");
    let intents = press(&mut app, Key::new(Code::Enter));
    assert_eq!(
        intents,
        [Intent::Send(Up::Answer {
            session: "root/b".into(),
            call: "c2".into(),
            approval: Approval::Deny,
            note: Some("use rg instead".into()),
        })]
    );
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn departed_and_disconnected_sessions_clear_child_approvals() {
    let mut app = wide();
    app.handle(child_ask("root/a", "c1", "echo one", "first"), 0);
    assert_eq!(app.focus(), Focus::Question);

    app.handle(
        Occurrence::Down(Down::Gone {
            sessions: vec!["root/a".into()],
        }),
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);

    app.handle(child_ask("root/b", "c2", "echo two", "second"), 0);
    assert_eq!(app.focus(), Focus::Question);

    app.handle(Occurrence::Lost(None), 0);
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn descendant_approvals_are_not_double_counted_in_title_border_or_next_waiting_jump() {
    let mut app = wide();

    // Before `Down::Asked` arrives, a descendant brief marked Asking is not yet
    // surfaced inline, so it still counts as waiting until `Down::Asked` arrives.
    sessions::known(
        &mut app,
        vec![
            sessions::brief("root", 1),
            sessions::at(sessions::brief("root/a", 1), Phase::Approval),
        ],
        0,
    );
    assert!(
        app.screen(0).title.starts_with("(1) "),
        "{}",
        app.screen(0).title
    );

    // Once `Down::Asked` surfaces `root/a` inline, title/border stop double-counting it.
    app.handle(child_ask("root/a", "c1", "echo child", "rule"), 0);

    // Title and border must not count `root/a` as another waiting session.
    let screen = app.screen(0);
    assert!(!screen.title.starts_with("(1)"), "{}", screen.title);
    assert!(
        !border(&mut app).contains("waiting"),
        "{}",
        border(&mut app)
    );

    // Deferring `root/a` and jumping to next waiting restores `root/a` in place
    // rather than switching sessions when no other session needs attention.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    press(
        &mut app,
        Key {
            alt: true,
            ..char(']')
        },
    );
    assert_eq!(app.session(), "root");
    assert_eq!(app.focus(), Focus::Question);

    // Adding an unrelated waiting session counts as (1), and `alt+]` jumps to it.
    sessions::known(
        &mut app,
        vec![
            sessions::brief("root", 1),
            sessions::at(sessions::brief("root/a", 1), Phase::Approval),
            sessions::at(sessions::brief("other", 1), Phase::Approval),
        ],
        0,
    );
    let screen = app.screen(0);
    assert!(screen.title.starts_with("(1) "), "{}", screen.title);
    assert!(
        border(&mut app).contains("1 waiting"),
        "{}",
        border(&mut app)
    );

    // Defer `root/a` again so Composer bindings work, then jump to `other`.
    press(&mut app, Key::new(Code::Esc));
    press(
        &mut app,
        Key {
            alt: true,
            ..char(']')
        },
    );
    assert_eq!(app.session(), "other");
}
