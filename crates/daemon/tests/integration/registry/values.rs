//! Only a wait explicitly naming one idle child carries its exact answer.
use super::*;
use lh_daemon::registry::agents::Answer;

fn answer() -> (Reply, Receiver<std::result::Result<Answer, String>>) {
    let (sender, receiver) = channel();
    (
        Box::new(move |answer| {
            let _ = sender.send(answer);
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
    assert!(sent.try_recv().unwrap().unwrap().value.is_none());
    stage.says(&stage.child("a"), done(1, 6, "\nanswer  \n"));

    let (told, said) = answer();
    stage.post(wait(&root, "one", &["a"], None, told));
    let said = said.try_recv().unwrap().unwrap();
    assert_eq!(said.value.as_deref(), Some("\nanswer  \n"));
    assert_eq!(said.text, "a (reviewer): done · 1 turn\n\nanswer  \n\n");

    for names in [&["a", "ghost"][..], &[][..]] {
        let (told, said) = answer();
        stage.post(wait(&root, "many", names, None, told));
        assert!(said.try_recv().unwrap().unwrap().value.is_none());
    }
    let (told, stopped) = answer();
    stage.post(Post::Agent {
        parent: root,
        call: "stop".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert!(stopped.try_recv().unwrap().unwrap().value.is_none());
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
    assert!(said.try_recv().unwrap().unwrap().value.is_none());
    let (told, said) = answer();
    stage.post(wait(&root, "late", &["a"], Some(1), told));
    assert!(said.try_recv().is_err());
    stage.registry.deliver(Post::Tick, at(1000));
    assert!(said.try_recv().unwrap().unwrap().value.is_none());
}
