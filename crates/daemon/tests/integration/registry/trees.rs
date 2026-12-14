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
        model: None,
        archived: false,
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
        reply: Box::new(|answer, ack| {
            assert!(answer.unwrap().text().contains("is stopping"));
            ack.confirm();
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

#[test]
fn primary_only_stop_allows_running_descendants_to_spawn_until_upgraded_to_tree_stop() {
    let mut stage = Stage::new(16);
    let root = stage.root.clone();
    stage.says(&root, running(1));
    let child = started(&mut stage, &root, "child", 1, 8);

    // Primary-only stop blocks root itself from starting new agents...
    stage.post(Post::Stop {
        id: root.clone(),
        children: false,
    });
    assert_eq!(stage.mailed(&root), ["stop", "mark 1"]);

    let (told, said) = reply();
    stage.post(send(&root, "blocked", "work", 2, 8, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        format!("{root} is stopping: no agent starts under it until it is idle")
    );

    // ...but running descendants under root/ can still spawn sub-agents.
    let (told, said) = reply();
    stage.post(send(&child, "sub", "work", 3, 8, told));
    let sub = format!("{child}/sub");
    stage.says(&sub, running(1));
    stage.mailed(&sub);
    assert!(said.try_recv().unwrap().is_ok());

    // Upgrading to children: true blocks both root and descendants from spawning.
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.mailed(&root), ["stop", "mark 2"]);
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);
    assert_eq!(stage.mailed(&sub), ["stop", "mark 2"]);

    // Sending a subsequent SelfOnly stop does not downgrade Tree back to SelfOnly.
    stage.post(Post::Stop {
        id: root.clone(),
        children: false,
    });

    for parent in [&root, &child, &sub] {
        let (told, said) = reply();
        stage.post(send(parent, "after-upgrade", "work", 4, 8, told));
        assert!(
            said.try_recv()
                .unwrap()
                .unwrap_err()
                .contains("is stopping"),
            "expected {parent} to be blocked after tree stop upgrade"
        );
    }
}

#[test]
fn live_only_control_signals_do_not_cold_wake_retired_or_idle_sessions() {
    use lh_core::policy::Approval;

    let mut stage = Stage::new(1);
    let root = stage.root.clone();

    // Start a child and retire root so root is no longer in self.live.
    let child = started(&mut stage, &root, "child", 1, 8);
    assert_eq!(stage.mailed(&root), ["retire"]);
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);
    assert_eq!(stage.starts(&root), 1);

    // Live-only control signals for non-live root must drop without waking root.
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Input(Input::Steer),
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Input(Input::Withdraw { inputs: vec![1] }),
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Input(Input::Answer {
            call: "c1".into(),
            approval: Approval::Deny,
            note: None,
        }),
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Leave,
    });
    stage.post(Post::Stop {
        id: root.clone(),
        children: false,
    });
    assert_eq!(stage.starts(&root), 1);
    assert!(stage.mailed(&child).is_empty());

    // Tree stop on non-live root skips waking root while still stopping busy descendants.
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.starts(&root), 1);
    assert_eq!(stage.mailed(&child), ["stop", "mark 2"]);
    stage.says(&child, idle(2));

    // Ask::Stop on a retired child with a busy grandchild stops only the grandchild
    // and never cold-wakes the retired child.
    let grandchild = started(&mut stage, &child, "grandchild", 2, 8);
    assert_eq!(stage.mailed(&child), ["retire"]);
    let mut child_gone = idle(2);
    child_gone.gone = true;
    stage.says(&child, child_gone);
    assert_eq!(stage.starts(&child), 1);

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "stop-retired-child".into(),
        ask: Ask::Stop {
            name: "child".into(),
        },
        reply: told,
    });
    assert!(stopped.try_recv().unwrap().unwrap().contains("is stopping"));
    assert_eq!(
        stage.starts(&child),
        1,
        "retired child must not be cold-woken"
    );
    assert_eq!(stage.mailed(&grandchild), ["stop", "mark 2"]);
}

#[test]
fn stopping_clears_at_its_mark_even_when_a_new_turn_is_already_queued() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    // Turn 1 starts at mark 1.
    stage.says(&root, running(1));

    // Stop is issued at mark 2 (`entry.stopping = Some((Tree, 2))`).
    stage.post(Post::Stop {
        id: root.clone(),
        children: true,
    });
    assert_eq!(stage.mailed(&root), ["stop", "mark 1"]);

    // Before the actor reports idle for mark 1, a new prompt advances mark to 2.
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Input(Input::Continue { attended: true }),
    });
    assert_eq!(stage.mailed(&root), ["input", "mark 2"]);

    // Actor finishes stopping Turn 1 at mark 1, then immediately starts Turn 2 at mark 2.
    stage.says(&root, idle(1));
    stage.says(&root, running(2));

    // `entry.stopping` cleared when idle(1) reached the stop mark (1), so
    // starting a child agent during Turn 2 must succeed instead of staying stuck.
    let (told, said) = reply();
    stage.post(send(&root, "worker", "go", 1, 4, told));
    let _ = stage.mailed(&stage.child("worker"));
    assert!(
        said.try_recv().unwrap().is_ok(),
        "entry.stopping remained stuck into the next turn"
    );
}
