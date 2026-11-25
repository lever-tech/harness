//! A parent's turn that rests for the agents it started.
use super::*;
use lh_daemon::registry::CHILDREN;

/// A stage whose root runs a turn and has started the child `name`.
fn resting(name: &str) -> (Stage, String, String) {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "go"),
    });
    stage.says(&root, running(1));

    let (told, said) = reply();
    stage.post(send(&root, name, "work", 2, 4, told));

    let child = stage.child(name);
    stage.says(&child, running(1));
    stage.mailed(&root);
    stage.mailed(&child);
    assert!(said.try_recv().unwrap().is_ok());

    (stage, root, child)
}

fn rest(stage: &mut Stage, parent: &str, key: u64) {
    stage.post(Post::Rest {
        parent: parent.into(),
        key,
    });
}

#[test]
fn a_rest_is_answered_when_a_child_ends_and_names_it_without_its_words() {
    let (mut stage, root, child) = resting("review");

    // While the child runs, the parent's turn stays open.
    rest(&mut stage, &root, 5);
    assert!(stage.mailed(&root).is_empty());

    stage.says(&child, done(1, 9, "the child's own words"));

    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [
        Mail::Input(Input::Prompt {
            own: None,
            attended: false,
            client,
            key: 5,
            text,
            files: _,
            origin: InputOrigin::Children,
            grant: None,
        }),
        Mail::Mark(2),
    ] = &mail[..]
    else {
        panic!("a prompt from the children and its mark");
    };
    assert_eq!(client, CHILDREN);
    assert_eq!(
        text,
        "Agents finished while unwaited (use `wait` to read):\n\
         review (reviewer): done · 1 turn\n"
    );

    // Told once: with none running, the next rest lets the turn end.
    stage.says(&root, running(2));
    rest(&mut stage, &root, 6);
    assert_eq!(stage.mailed(&root), ["rested 6", "mark 3"]);
}

#[test]
fn a_child_its_parent_waited_for_or_that_was_stopped_is_no_news() {
    let (mut stage, root, child) = resting("review");

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review"], None, told));
    stage.says(&child, done(1, 9, "found it"));
    assert!(said.try_recv().unwrap().unwrap().contains("found it"));

    rest(&mut stage, &root, 5);
    assert_eq!(stage.mailed(&root), ["rested 5", "mark 2"]);

    // A second child stopped by its parent (`Ask::Stop`) is no news.
    stage.says(&root, running(2));
    let (told, said) = reply();
    stage.post(send(&root, "other", "work", 3, 4, told));
    let other = stage.child("other");
    stage.mailed(&other);
    assert!(said.try_recv().unwrap().is_ok());
    stage.says(&other, running(1));

    let (told, stopped_reply) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "stop-other".into(),
        ask: Ask::Stop {
            name: "other".into(),
        },
        reply: told,
    });
    assert!(
        stopped_reply
            .try_recv()
            .unwrap()
            .unwrap()
            .contains("is stopping")
    );
    assert_eq!(stage.mailed(&other), ["stop", "mark 2"]);

    rest(&mut stage, &root, 6);
    assert!(stage.mailed(&root).is_empty());

    let mut stopped = done(2, 4, "half");
    stopped.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&other, stopped);
    assert_eq!(stage.mailed(&root), ["rested 6", "mark 3"]);
}

#[test]
fn a_rest_of_a_turn_that_ended_is_forgotten() {
    let (mut stage, root, child) = resting("review");

    rest(&mut stage, &root, 5);
    stage.says(&root, idle(1));

    stage.says(&child, done(1, 9, "late"));
    assert!(stage.mailed(&root).is_empty());
}

#[test]
fn externally_cancelled_child_surfaces_as_news_in_rest_and_wait() {
    let (mut stage, root, child) = resting("review");

    // A user stops the child directly (Post::Stop, not parent's Ask::Stop).
    rest(&mut stage, &root, 5);
    assert!(stage.mailed(&root).is_empty());

    stage.post(Post::Stop {
        id: child.clone(),
        children: false,
    });
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);

    let mut cancelled = done(2, 9, "");
    cancelled.answer = None;
    cancelled.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&child, cancelled);

    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    let [
        Mail::Input(Input::Prompt {
            key: 5,
            text,
            origin: InputOrigin::Children,
            ..
        }),
        Mail::Mark(2),
    ] = &mail[..]
    else {
        panic!(
            "expected children notice for externally cancelled child, got {} mail items",
            mail.len()
        );
    };
    assert!(
        text.contains("review (reviewer): stopped · 1 turn"),
        "{text}"
    );

    // Also verify wait immediately surfaces an externally cancelled child while
    // another child is still running.
    stage.says(&root, running(2));
    for (name, rec) in [("a", 3), ("b", 4)] {
        let (told, said) = reply();
        stage.post(send(&root, name, "work", rec, 4, told));
        stage.mailed(&stage.child(name));
        assert!(said.try_recv().unwrap().is_ok());
        stage.says(&stage.child(name), running(1));
    }

    let a = stage.child("a");
    stage.post(Post::Stop {
        id: a.clone(),
        children: false,
    });
    assert_eq!(stage.mailed(&a), ["stop", "mark 2"]);
    let mut a_cancelled = done(2, 10, "");
    a_cancelled.answer = None;
    a_cancelled.ended.as_mut().unwrap().outcome = Outcome::Cancelled;
    stage.says(&a, a_cancelled);

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b"], None, told));
    let text = said.try_recv().unwrap().unwrap();
    assert!(text.contains("a (reviewer): stopped · 1 turn"), "{text}");
    assert!(text.contains("b (reviewer): running"), "{text}");
}

#[test]
fn parent_stop_raced_with_normal_completion_still_surfaces_as_news() {
    let (mut stage, root, child) = resting("review");

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "stop".into(),
        ask: Ask::Stop {
            name: "review".into(),
        },
        reply: told,
    });
    assert!(stopped.try_recv().unwrap().unwrap().contains("is stopping"));
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);

    rest(&mut stage, &root, 5);
    assert!(stage.mailed(&root).is_empty());

    // The child completed normally before processing Stop: outcome is Completed, not Cancelled.
    stage.says(&child, done(2, 9, "finished in time"));

    let mail: Vec<_> = stage.registry.host().mail[&root].try_iter().collect();
    assert!(matches!(
        &mail[..],
        [
            Mail::Input(Input::Prompt {
                key: 5,
                origin: InputOrigin::Children,
                ..
            }),
            Mail::Mark(2),
        ]
    ));
}
