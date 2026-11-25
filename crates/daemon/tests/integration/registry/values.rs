//! Only a wait explicitly naming one idle child carries its exact answer.
use super::*;
use lh_daemon::registry::agents::Answer;

fn answer() -> (Reply, Receiver<std::result::Result<Answer, String>>) {
    answer_with(true)
}

fn answer_with(delivered: bool) -> (Reply, Receiver<std::result::Result<Answer, String>>) {
    let (sender, receiver) = channel();
    (
        Box::new(move |answer, ack| {
            let _ = sender.send(answer);
            if delivered {
                ack.confirm();
            }
        }),
        receiver,
    )
}

#[test]
fn one_idle_child_has_an_exact_value_but_multiple_or_all_have_none() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    let (told, sent) = answer();
    stage.post(send(&root, "a", "work", 1, 4, told));
    stage.mailed(&stage.child("a"));
    assert!(sent.try_recv().unwrap().unwrap().value().is_none());
    stage.says(&stage.child("a"), done(1, 6, "\nanswer  \n"));

    let (told, said) = answer();
    stage.post(wait(&root, "one", &["a"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.value(), Some("\nanswer  \n"));
    assert_eq!(said.text(), "a (reviewer): done · 1 turn\n\nanswer  \n\n");

    for names in [&["a", "ghost"][..], &[][..]] {
        let (told, said) = answer();
        stage.post(wait(&root, "many", names, None, told));
        assert!(said.try_recv().unwrap().unwrap().value().is_none());
    }
    let (told, stopped) = answer();
    stage.post(Post::Agent {
        parent: root,
        call: "stop".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert!(stopped.try_recv().unwrap().unwrap().value().is_none());
}

#[test]
fn running_child_has_no_value_even_when_an_older_answer_exists() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    let id = stage.child("a");
    let (told, _sent) = answer();
    stage.post(send(&root, "a", "first", 1, 4, told));
    stage.says(&id, done(1, 6, "old answer"));
    let (told, _sent) = answer();
    stage.post(send(&root, "a", "next", 2, 4, told));
    let mut busy = running(2);
    busy.answer = Some("old answer".into());
    stage.says(&id, busy);

    let (told, said) = answer();
    stage.post(wait(&root, "now", &["a"], Some(0), told));
    assert!(said.try_recv().unwrap().unwrap().value().is_none());
    let (told, said) = answer();
    stage.post(wait(&root, "late", &["a"], Some(1), told));
    assert!(said.try_recv().is_err());
    stage.registry.deliver(Post::Tick, at(1000));
    assert!(said.try_recv().unwrap().unwrap().value().is_none());
}

#[test]
fn multi_child_wait_parts_follow_known_given_suppression() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    for name in ["a", "b"] {
        let (told, _sent) = answer();
        stage.post(send(&root, name, "work", 1, 4, told));
        stage.mailed(&stage.child(name));
    }
    stage.says(&stage.child("a"), done(1, 6, "first a"));
    stage.says(&stage.child("b"), done(1, 6, "first b"));

    // First multi-child wait yields both newly-given answers as parts, with no single value.
    let (told, said) = answer();
    stage.post(wait(&root, "w1", &["a", "b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert!(said.value().is_none());
    assert_eq!(said.parts(), vec![("a", "first a"), ("b", "first b")]);

    // Second multi-child wait suppresses already-given answers, so parts is empty.
    let (told, said) = answer();
    stage.post(wait(&root, "w2", &["a", "b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert!(said.value().is_none());
    assert!(said.parts().is_empty());
    assert_eq!(said.text(), "already given: a, b\n");

    // A new turn on `a` makes only `a` appear in parts on the next multi-child wait.
    let (told, _sent) = answer();
    stage.post(send(&root, "a", "again", 2, 4, told));
    stage.mailed(&stage.child("a"));
    stage.says(&stage.child("a"), done(2, 12, "second a"));

    let (told, said) = answer();
    stage.post(wait(&root, "w3", &["a", "b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert!(said.value().is_none());
    assert_eq!(said.parts(), vec![("a", "second a")]);

    // A single-child wait on `b` still repeats its answer as `value` (and no `parts`).
    let (told, said) = answer();
    stage.post(wait(&root, "w4", &["b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.value(), Some("first b"));
    assert!(said.parts().is_empty());
}

#[test]
fn duplicate_wait_names_are_deduplicated_and_keep_single_child_value() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    let (told, _sent) = answer();
    stage.post(send(&root, "a", "work", 1, 4, told));
    stage.mailed(&stage.child("a"));
    stage.says(&stage.child("a"), done(1, 6, "exact answer"));

    let (told, said) = answer();
    stage.post(wait(&root, "dup", &["a", "a"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.value(), Some("exact answer"));
    assert!(said.parts().is_empty());
    assert!(!said.text().contains("already given"));
}

#[test]
fn failed_delivery_does_not_mark_answer_as_given() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    for name in ["a", "b"] {
        let (told, _sent) = answer();
        stage.post(send(&root, name, "work", 1, 4, told));
        stage.mailed(&stage.child(name));
    }
    stage.says(&stage.child("a"), done(1, 6, "first a"));
    stage.says(&stage.child("b"), done(1, 6, "first b"));

    // Simulate output persistence failure (reply returns false).
    let (told, said) = answer_with(false);
    stage.post(wait(&root, "w_fail", &["a", "b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.parts(), vec![("a", "first a"), ("b", "first b")]);

    // Subsequent multi-child wait must still receive both answers instead of suppressing them.
    let (told, said) = answer();
    stage.post(wait(&root, "w_retry", &["a", "b"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.parts(), vec![("a", "first a"), ("b", "first b")]);
    assert!(!said.text().contains("already given"));
}

#[test]
fn failed_delivery_does_not_commit_told_either() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    for (name, rec) in [("a", 1), ("b", 2)] {
        let (told, _sent) = answer();
        stage.post(send(&root, name, "work", rec, 4, told));
        stage.mailed(&stage.child(name));
        stage.says(&stage.child(name), running(1));
    }
    stage.says(&stage.child("a"), done(1, 6, "a's answer"));

    // First wait fails to deliver (ack is not confirmed).
    let (told, said) = answer_with(false);
    stage.post(wait(&root, "w_fail", &["a", "b"], None, told));
    assert!(said.try_recv().unwrap().is_ok());

    // Because `a`'s `told` was not committed, the next wait while `b` still runs
    // must still see `a` as news and return immediately with `a`'s answer.
    let (told, said) = answer();
    stage.post(wait(&root, "w_retry", &["a", "b"], None, told));
    let retry = said.try_recv().unwrap().unwrap();
    assert_eq!(retry.parts(), vec![("a", "a's answer")]);
}

#[test]
fn undelivered_children_past_parts_limit_are_not_marked_already_given() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();
    for name in ["a", "b"] {
        let (told, _sent) = answer();
        stage.post(send(&root, name, "work", 1, 4, told));
        stage.mailed(&stage.child(name));
    }
    stage.says(&stage.child("a"), done(1, 6, "first a"));
    stage.says(&stage.child("b"), done(1, 6, "first b"));

    // Simulate `b` being omitted past `PARTS_LIMIT` without inline text or a stored Part.
    let (sender, said) = channel();
    let reply: Reply = Box::new(move |result, ack| {
        let _ = sender.send(result);
        ack.deliver(vec!["b".into()], || true);
    });
    stage.post(wait(&root, "w1", &["a", "b"], None, reply));
    let first = said.try_recv().unwrap().unwrap();
    assert_eq!(first.parts(), vec![("a", "first a"), ("b", "first b")]);

    // Next multi-child wait marks `a` as already given, while `b` is still delivered.
    let (told, said) = answer();
    stage.post(wait(&root, "w2", &["a", "b"], None, told));
    let second = said.try_recv().unwrap().unwrap();
    assert_eq!(second.parts(), vec![("b", "first b")]);
    assert_eq!(
        second.text(),
        "b (reviewer): done · 1 turn\nfirst b\n\nalready given: a\n"
    );
}
