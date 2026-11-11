//! These tests fix the delivery protocol alone, with no model, provider or tool
//! fixture: a receipt is not completion, and recovery must never construct work.
use super::*;
fn attached(state: &mut State, id: &str, receiver: Receiver) {
    state.views.insert(
        id.into(),
        View {
            name: None,
            returned_through: 0,
            returned_acknowledged: 0,
            receiver,
            offer: None,
            run: None,
            ended: None,
        },
    );
}
fn pending(state: &mut State, input: u64, text: &str, fenced: bool) {
    state.project_returned(VecDeque::from([Prompt {
        recipient: None,
        receipt: Receipt {
            input,
            client: "0123456789abcdef".into(),
            id: input,
        },
        text: Arc::from(text),
        parent: false,
        fenced,
    }]));
}
#[test]
fn passive_never_claims_frozen_exact_ids_repeat_until_applied_and_detach_invalidates() {
    let mut state = State::default();
    attached(&mut state, "status", Receiver::Passive);
    attached(&mut state, "terminal", Receiver::Terminal);
    attached(&mut state, "other", Receiver::Terminal);
    attached(&mut state, "script", Receiver::Own);
    pending(&mut state, 1, "same text", false);
    assert!(state.recover("status", true).unwrap().is_empty());
    assert!(state.recover("script", true).unwrap().is_empty());
    let first = state.recover("terminal", true).unwrap();
    assert_eq!(
        first
            .iter()
            .map(|r| (r.receipt.input, r.text.as_str(), r.fenced))
            .collect::<Vec<_>>(),
        vec![(1, "same text", false)]
    );
    pending(&mut state, 2, "same text", true);
    assert_eq!(
        state.recover("terminal", true).unwrap(),
        first,
        "new recoveries cannot extend a frozen offer"
    );
    let second = state.recover("other", true).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].receipt.input, 2);
    assert!(second[0].fenced);
    assert_ne!(first[0].sequence, second[0].sequence);
    assert_eq!(
        state
            .acknowledgement("other", first[0].sequence)
            .unwrap_err()
            .name(),
        "RecoveryObsolete"
    );
    assert_eq!(
        state
            .acknowledgement("terminal", first[0].sequence)
            .unwrap(),
        vec![first[0].receipt.clone()]
    );
    state.views.remove("terminal");
    for r in &mut state.returned {
        if r.recipient.as_deref() == Some("terminal") {
            r.recipient = None;
        }
    }
    attached(&mut state, "replacement", Receiver::Terminal);
    let reoffered = state.recover("replacement", true).unwrap();
    assert_eq!(reoffered[0].receipt, first[0].receipt);
    assert_ne!(reoffered[0].sequence, first[0].sequence);
    assert_eq!(
        state
            .acknowledgement("replacement", first[0].sequence)
            .unwrap_err()
            .name(),
        "RecoveryObsolete"
    );
    assert_eq!(
        state.returned.len(),
        2,
        "observation and obsolete acks retire nothing"
    );
    assert!(state.pending.is_empty());
    assert!(state.busy.is_none());
}
#[test]
fn completed_generation_is_idempotent_and_parent_origins_never_become_human_drafts() {
    let mut state = State::default();
    attached(&mut state, "receiver", Receiver::Terminal);
    pending(&mut state, 1, "draft", false);
    let offer = state.recover("receiver", true).unwrap();
    let generation = offer[0].sequence;
    assert!(state.acknowledge("receiver", generation).unwrap());
    assert!(!state.acknowledge("receiver", generation).unwrap());
    assert!(state.returned.is_empty());
    pending(&mut state, 2, "delegated", true);
    state.returned.back_mut().unwrap().parent = true;
    assert!(state.recover("receiver", true).unwrap().is_empty());
    assert_eq!(state.returned.len(), 1);
}

/// The journal file alone defines both identities, so the test writes literal journals rather than
/// calling admission or recovery helpers.
#[test]
fn an_old_generation_never_acknowledges_a_replacement_ledgers_same_numeric_input() {
    use std::io::Write;
    let header = format!(
        "{}\n{}",
        serde_json::json!({"type":"session","version":lh_host::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":0}),
        concat!(
            "{\"type\":\"frame\",\"endpoint\":\"http://127.0.0.1:1/model\",\"wire\":\"chat_completions\",",
            "\"model\":\"fixture\",\"effort\":null,\"max_tokens\":null,\"instructions\":\"x\",",
            "\"tools\":[],\"extra_body\":null,\"cache_ttl\":null}\n",
        ),
    );
    let a = format!(
        "{header}{{\"type\":\"accepted\",\"input\":1,\"client\":\"000000000000000a\",\"id\":11,\"text\":\"old\",\"at_ms\":0}}\n"
    );
    let b = format!(
        "{header}{{\"type\":\"accepted\",\"input\":1,\"client\":\"000000000000000b\",\"id\":22,\"text\":\"new\",\"at_ms\":0}}\n"
    );
    for replace_inode in [true, false] {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let directory = lh_host::file::Directory::create(&path).unwrap();
        directory
            .file(LOG, lh_host::file::Open::New)
            .unwrap()
            .write_all(a.as_bytes())
            .unwrap();
        let owner = Session::new(path.clone(), tmp.path().join("sessions"), Clock::test(None));
        owner.attach("receiver", None).unwrap();
        owner.receive("receiver").unwrap();
        let old = owner.status("receiver", 0, 0, true).unwrap().returned;
        assert_eq!(old.len(), 1);
        assert_eq!(
            (
                old[0].receipt.input,
                old[0].receipt.id,
                old[0].text.as_str()
            ),
            (1, 11, "old")
        );
        if replace_inode {
            directory
                .file("replacement", lh_host::file::Open::New)
                .unwrap()
                .write_all(b.as_bytes())
                .unwrap();
            std::fs::rename(path.join("replacement"), path.join(LOG)).unwrap();
        } else {
            std::fs::write(path.join(LOG), &b).unwrap();
        }
        assert_eq!(
            owner
                .acknowledge("receiver", old[0].sequence)
                .unwrap_err()
                .name(),
            "RecoveryObsolete"
        );
        assert_eq!(
            std::fs::read(path.join(LOG)).unwrap(),
            b.as_bytes(),
            "obsolete capability wrote Acked to a never-offered input"
        );
        let fresh = owner.status("receiver", 0, 0, true).unwrap().returned;
        assert_eq!(fresh.len(), 1);
        assert_ne!(fresh[0].sequence, old[0].sequence);
        assert_eq!(
            fresh[0].receipt,
            Receipt {
                input: 1,
                client: "000000000000000b".into(),
                id: 22
            }
        );
        assert_eq!(fresh[0].text, "new");
        let version = owner.signal.version();
        assert_eq!(
            owner.status("receiver", 0, 0, true).unwrap().returned,
            fresh
        );
        assert_eq!(
            owner.signal.version(),
            version,
            "unchanged recovery must not wake its own watch"
        );
        owner.acknowledge("receiver", fresh[0].sequence).unwrap();
        let acknowledged = std::fs::read(path.join(LOG)).unwrap();
        owner.acknowledge("receiver", fresh[0].sequence).unwrap();
        assert_eq!(std::fs::read(path.join(LOG)).unwrap(), acknowledged);
        let records = lh_testkit::records(&path.join(LOG));
        let acked: Vec<_> = records.iter().filter(|r| r["type"] == "acked").collect();
        assert_eq!(acked.len(), 1);
        assert_eq!(acked[0]["inputs"], serde_json::json!([1]));
        assert!(!owner.status("receiver", 0, 0, true).unwrap().log_failed);
        owner.detach("receiver");
    }
}
