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
        "Agents you started ended a turn you did not wait for:\n\n\
         review (reviewer): done · 1 turn\n\n\
         {\"wait\": [\"review\"]} gives what they said\n"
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

    // A second child, stopped: whoever stopped it knows.
    stage.says(&root, running(2));
    let (told, said) = reply();
    stage.post(send(&root, "other", "work", 3, 4, told));
    let other = stage.child("other");
    stage.mailed(&other);
    assert!(said.try_recv().unwrap().is_ok());
    stage.says(&other, running(1));

    rest(&mut stage, &root, 6);
    assert!(stage.mailed(&root).is_empty());

    let mut stopped = done(1, 4, "half");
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
