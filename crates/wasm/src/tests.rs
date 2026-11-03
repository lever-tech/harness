//! Literal acceptance sources for ABI3. Raw ranges are lookup keys, never
//! dereferenced by tests; allocator's aggregate/ownership oracles live beside it.
use super::*;
fn labelled(program: EnvProgram) -> Env {
    let program = Some(program);
    Env {
        program,
        ..Default::default()
    }
}
/// Steps `message` into a fresh instance with `draft` and Enter's packet.
fn entered(draft: String) -> (Instance, bool) {
    let mut instance = Instance::new(Env::default(), Program::default());
    instance.view.core.prompt.set(draft);
    let input = lh_front::input::Input::Key(lh_core::keys::Key::new(lh_core::keys::Code::Enter));
    let (_, _, more) = instance.step(Some(Msg::Input { at_ms: 0, input })).unwrap();
    (instance, more)
}
/// The whole packet, stepping until no more output is pending.
fn drained(instance: &mut Instance, mut more: bool) -> serde_json::Value {
    let mut bytes = instance.output.clone();
    while more {
        let (_, length, next) = instance.step(None).unwrap();
        assert!(length <= 64 * 1024);
        bytes.extend_from_slice(&instance.output);
        more = next;
    }
    serde_json::from_slice(&bytes).unwrap()
}
#[test]
fn version_pins_the_compact_fragment_input_contract() {
    assert_eq!(ABI_VERSION, 3);
    assert_eq!(lh_abi_version(), 3);
    assert_eq!(lh_front::view::SCHEMA, 2);
}
#[test]
fn sixteen_slots_reuse_generations_and_refuse_stale_or_double_close() {
    let mut abi = Abi::new();
    let ids: Vec<_> = (0..16).map(|_| abi.create(Env::default())).collect();
    assert_eq!(ids, (16..32).collect::<Vec<_>>());
    assert_eq!(abi.create(Env::default()), 0);
    for id in ids {
        assert_eq!(abi.dispose(id), 0);
        assert_eq!(abi.dispose(id), 2);
        assert!(abi.instance(id).is_none());
    }
    for generation in 2..1000 {
        let id = abi.create(Env::default());
        assert_eq!(id, generation << 4);
        assert!(abi.instance(16).is_none());
        assert_eq!(abi.dispose(id), 0);
    }
}
#[test]
fn exhausted_generation_retires_without_aliasing() {
    let mut abi = Abi::new();
    abi.slots[0].generation = LAST_GENERATION;
    let id = abi.create(Env::default());
    assert_eq!(id, 0xffff_fff0);
    assert_eq!(abi.dispose(id), 0);
    assert_eq!(abi.slots[0].generation, 0);
    assert_eq!(abi.create(Env::default()), 17);
}
#[test]
fn owned_labels_churn_without_a_static_pool_and_fail_before_creation() {
    let mut abi = Abi::new();
    for n in 0..1000 {
        let name = Some(format!("label{n}"));
        let id = abi.create(labelled(EnvProgram {
            name,
            ..Default::default()
        }));
        assert_ne!(id, 0);
        assert_eq!(
            abi.instance(id).unwrap().view.program.name,
            format!("label{n}")
        );
        assert_eq!(abi.dispose(id), 0);
    }
    for label in ["é".repeat(129), "bad\nlabel".into()] {
        let title = Some(label);
        let env = labelled(EnvProgram {
            title,
            ..Default::default()
        });
        assert_eq!(abi.create(env), 0);
    }
}
#[test]
fn actual_packet_has_only_commands_document_and_ui_and_literal_prompt_clear() {
    let (mut instance, more) = entered("literal draft".into());
    let packet = drained(&mut instance, more);
    assert_eq!(packet.as_object().unwrap().len(), 3);
    assert_eq!(packet["commands"][0]["type"], "submit");
    assert_eq!(packet["commands"][0]["text"], "literal draft");
    assert_eq!(packet["ui"]["prompt"]["text"], "");
    assert!(packet.get("scene").is_none());
}
#[test]
fn incomplete_output_blocks_new_input_without_losing_a_command() {
    let (mut instance, more) = entered("é\\\"".repeat(100_000));
    assert!(more);
    let id = 1;
    assert!(instance.step(Some(Msg::Reset)).is_none());
    let packet = drained(&mut instance, more);
    assert_eq!(packet["commands"].as_array().unwrap().len(), 1);
    assert_eq!(packet["commands"][0]["id"], id);
}
#[test]
fn foreign_ranges_invalid_output_and_decode_do_not_fold() {
    let _guard = lh_core::lock(&ABI_TEST);
    // SAFETY: this test serializes host writes and only writes owned scratch.
    unsafe {
        let input = lh_alloc(128);
        let out = lh_alloc(8);
        let message = br#"{"type":"edit","start":0,"end":0,"text":"unchanged on refusal"}"#;
        lock()
            .memory
            .bytes_mut(input, message.len())
            .unwrap()
            .copy_from_slice(message);
        let id = lh_new(std::ptr::null(), 0);
        assert_ne!(id, 0);
        let foreign = std::ptr::without_provenance_mut(1);
        assert!(lh_step(id, input, message.len(), foreign).is_null());
        assert_eq!(lock().instance(id).unwrap().view.core.prompt.text, "");
        assert!(lh_step(id, foreign, 8, out).is_null());
        assert!(lh_step(id, input, usize::MAX, out).is_null());
        assert!(lh_step(id, input.wrapping_add(127), 2, out).is_null());
        assert!(!lh_step(id, input, message.len(), out).is_null());
        assert_eq!(
            lock().instance(id).unwrap().view.core.prompt.text,
            "unchanged on refusal"
        );
        let previous = lock().instance(id).unwrap().output.clone();
        lock().memory.bytes_mut(input, 1).unwrap()[0] = 0xff;
        assert!(lh_step(id, input, 1, out).is_null());
        assert_eq!(lock().instance(id).unwrap().output, previous);
        assert_eq!(lh_dispose(id), 0);
        assert!(lh_step(id, std::ptr::null(), 0, out).is_null());
        assert_eq!(lh_dispose(id), 2);
        assert_eq!(lh_dealloc(input, 128), 0);
        assert_eq!(lh_dealloc(out, 8), 0);
    }
}
static ABI_TEST: Mutex<()> = Mutex::new(());
