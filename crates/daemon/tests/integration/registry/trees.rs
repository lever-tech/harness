//! Tree admission and stop, with reports delivered in a deliberate order.
use super::*;

fn started(stage: &mut Stage, parent: &str, name: &str, record: u64, limit: usize) -> String {
    let (told, said) = reply();
    stage.post(send(parent, name, "work", record, limit, told));
    let id = format!("{parent}/{name}");
    stage.says(&id, running(1));
    stage.mailed(&id);
    assert!(said.try_recv().unwrap().is_ok());
    id
}

#[test]
fn grandchildren_count() {
    let mut stage = Stage::new(16);
    let root = stage.root.clone();
    let child = started(&mut stage, &root, "child", 1, 2);
    let grandchild = started(&mut stage, &child, "grandchild", 2, 2);

    let (told, said) = reply();
    stage.post(send(&root, "other", "work", 3, 2, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        format!(
            "2 agents already running under {root}, the most its profile allows: wait for one first"
        )
    );
    assert_eq!(stage.starts(&format!("{root}/other")), 0);

    stage.says(&grandchild, idle(1));
    let (told, said) = reply();
    stage.post(send(&root, "other", "work", 4, 2, told));
    stage.mailed(&format!("{root}/other"));
    assert!(said.try_recv().unwrap().is_ok());
}

#[test]
fn stop_reaches_grandchildren() {
    let mut stage = Stage::new(16);
    let root = stage.root.clone();
    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "work"),
    });
    stage.says(&root, running(1));
    stage.mailed(&root);
    let child = started(&mut stage, &root, "child", 1, 8);
    let grandchild = started(&mut stage, &child, "grandchild", 2, 8);

    // A similarly named root is neither a descendant nor part of its budget.
    let other = format!("{root}x");
    let (reply, made) = channel();
    stage.post(Post::Create {
        tree: None,
        directory: None,
        id: Some(other.clone()),
        profile: "default".into(),
        shells: Vec::new(),
        reply: reply.into(),
    });
    assert_eq!(made.try_recv().unwrap().unwrap(), other);
    stage.post(Post::Mail {
        id: other.clone(),
        mail: prompt(1, "independent"),
    });
    stage.says(&other, running(1));
    stage.mailed(&other);

    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Input(Input::Stop),
    });
    for id in [&root, &child, &grandchild] {
        assert_eq!(stage.mailed(id), ["stop", "mark 2"]);
    }
    assert!(stage.mailed(&other).is_empty());
}

#[test]
fn stopping_blocks_sends_until_idle() {
    let mut stage = Stage::new(16);
    let root = stage.root.clone();
    let child = started(&mut stage, &root, "child", 1, 8);
    let grandchild = started(&mut stage, &child, "grandchild", 2, 8);

    stage.post(Post::Agent {
        parent: root.clone(),
        call: "stop".into(),
        ask: Ask::Stop {
            name: "child".into(),
        },
        reply: Box::new(|answer| {
            assert!(answer.unwrap().text().contains("is stopping"));
            true
        }),
    });
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);
    assert_eq!(stage.mailed(&grandchild), ["stop", "mark 2"]);

    for parent in [&child, &grandchild] {
        let (told, said) = reply();
        stage.post(send(parent, "new", "work", 3, 8, told));
        assert_eq!(
            said.try_recv().unwrap().unwrap_err(),
            format!("{child} is stopping: no agent starts under it until it is idle")
        );
    }

    // An idle report preceding the stop's mark does not clear it.
    stage.says(&child, idle(1));
    let (told, said) = reply();
    stage.post(send(&child, "new", "work", 4, 8, told));
    assert!(
        said.try_recv()
            .unwrap()
            .unwrap_err()
            .contains("is stopping")
    );

    stage.says(&child, idle(2));
    let (told, said) = reply();
    stage.post(send(&child, "new", "work", 5, 8, told));
    stage.mailed(&format!("{child}/new"));
    assert!(said.try_recv().unwrap().is_ok());
}

#[test]
fn primary_only_stop_leaves_children_running_until_children_stop_is_sent() {
    let mut stage = Stage::new(16);
    let root = stage.root.clone();
    stage.says(&root, running(1));
    let child = started(&mut stage, &root, "child", 1, 8);
    let grandchild = started(&mut stage, &child, "grandchild", 2, 8);

    // Primary-only stop reaches only root, leaving child and grandchild untouched.
    stage.post(Post::Stop {
        id: root.clone(),
        children: false,
    });
    assert_eq!(stage.mailed(&root), ["stop", "mark 1"]);
    assert!(stage.mailed(&child).is_empty());
    assert!(stage.mailed(&grandchild).is_empty());

    // Once children stop is sent, busy descendants receive stop too.
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);
    assert_eq!(stage.mailed(&grandchild), ["stop", "mark 2"]);
}
