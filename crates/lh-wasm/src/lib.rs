//! The C ABI the browser loader speaks. One instance is one client's view of a
//! session: it folds the authority's events and encodes the frame and the state
//! the page draws. No I/O, no clock, and no secrets live here.
use lh_core::{Env as CoreEnv, Meta, Msg, SCHEMA, Scene, Size, View, state::Program};
use serde::Deserialize;
use std::{
    alloc::{Layout, alloc, dealloc},
    sync::Mutex,
};

/// The ABI the loader and the module must agree on.
pub const ABI_VERSION: u32 = 1;
/// At most this many live instances in one module.
const MAX_INSTANCES: usize = 16;
/// The page's program name when `lh_new` is given none.
const PROGRAM: &str = "lh";

struct Instance {
    view: View,
    scene: Scene<'static>,
    state: Vec<u8>,
    /// The document the last poll carried, as JSON. It is what the page
    /// paints: logical rows, and the live block beside them.
    doc: Vec<u8>,
    /// The commands the last dispatch asked for, as JSON. Stable until the
    /// next dispatch replaces them.
    commands: Vec<u8>,
    epoch: u32,
    poll: Vec<u8>,
}
impl Instance {
    /// The frame, as the view is now. The state packet is made when it is
    /// polled: it carries one-shot prompt changes, and a dispatch must not
    /// consume them before the page reads them.
    fn refresh(&mut self) {
        self.scene = self.view.scene();
    }
}

static INSTANCES: Mutex<Vec<Option<Instance>>> = Mutex::new(Vec::new());

#[derive(Deserialize, Default)]
#[serde(default)]
struct Env {
    width: Option<u16>,
    height: Option<u16>,
    meta: Meta,
    program: Option<EnvProgram>,
    /// The bytes of transcript this page keeps before its oldest rows leave.
    window: Option<usize>,
}

/// What the page says the program calls itself. The host passes the crate's own
/// text; a page without one is named after this module.
#[derive(Deserialize, Default)]
#[serde(default)]
struct EnvProgram {
    name: Option<String>,
    title: Option<String>,
    version: Option<String>,
}

/// The program's words, interned: a page sends the same three strings on every
/// load, and they must outlive the instance that reads them.
static WORDS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
/// How many distinct words are kept before each new one is simply leaked: a
/// page sends three, and a hostile one cannot grow this without bound.
const WORDS_MAX: usize = 32;

fn intern(text: String) -> &'static str {
    let mut words = WORDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(word) = words.iter().find(|word| **word == text) {
        return word;
    }
    let word: &'static str = Box::leak(text.into_boxed_str());
    if words.len() < WORDS_MAX {
        words.push(word);
    }
    word
}

fn program(facts: EnvProgram) -> Program {
    Program {
        name: intern(facts.name.unwrap_or_else(|| PROGRAM.into())),
        title: intern(facts.title.unwrap_or_else(|| PROGRAM.into())),
        version: intern(
            facts
                .version
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
        ),
    }
}

fn new_instance(env: Env) -> Instance {
    let size = Size {
        width: env.width.unwrap_or(80).max(1),
        height: env.height.unwrap_or(24).max(1),
    };
    let window = env.window;
    let mut instance = Instance {
        view: View::new(
            CoreEnv {
                meta: env.meta,
                window,
            },
            program(env.program.unwrap_or_default()),
            size,
        ),
        scene: Scene {
            size,
            rows: Vec::new(),
            cursor: None,
        },
        state: Vec::new(),
        doc: Vec::new(),
        commands: b"[]".to_vec(),
        epoch: 1,
        poll: Vec::new(),
    };
    instance.refresh();
    instance
}

fn lock() -> std::sync::MutexGuard<'static, Vec<Option<Instance>>> {
    INSTANCES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The module's ABI version.
#[unsafe(no_mangle)]
pub extern "C" fn lh_abi_version() -> u32 {
    ABI_VERSION
}

/// Create an instance from a JSON `Env`, returning its id or 0.
///
/// # Safety
/// `env` must point to `len` readable bytes, or be null when `len` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_new(env: *const u8, len: usize) -> u32 {
    let env = if len == 0 {
        Env::default()
    } else {
        // SAFETY: the caller promises a readable buffer of `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(env, len) };
        let Ok(env) = serde_json::from_slice(bytes) else {
            return 0;
        };
        env
    };
    let mut instances = lock();
    if instances.iter().flatten().count() >= MAX_INSTANCES {
        return 0;
    }
    // A slot is never reused: an id names one instance for its whole life, so
    // a page that disposes and another that is created cannot cross.
    instances.push(Some(new_instance(env)));
    instances.len() as u32
}

/// Dispatch one JSON message. Returns 0 on success, 1 on decode failure, and
/// 2 for an unknown or disposed instance.
///
/// # Safety
/// `msg` must point to `len` readable bytes, or be null when `len` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_dispatch(id: u32, msg: *const u8, len: usize) -> i32 {
    let Ok(msg) = (if len == 0 {
        Ok(Msg::Reset)
    } else {
        // SAFETY: the caller promises a readable buffer of `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(msg, len) };
        serde_json::from_slice(bytes)
    }) else {
        return 1;
    };
    let mut instances = lock();
    let Some(instance) = instances
        .get_mut(id.wrapping_sub(1) as usize)
        .and_then(Option::as_mut)
    else {
        return 2;
    };
    let commands = instance.view.dispatch(msg);
    instance.commands = serde_json::to_vec(&commands).unwrap_or_else(|_| b"[]".to_vec());
    instance.refresh();
    instance.epoch = instance.epoch.wrapping_add(1);
    0
}

/// Poll a frame (`kind = 0`), the commands the last dispatch asked for
/// (`kind = 1`, JSON), the view's state (`kind = 2`, JSON), or the document
/// the page paints (`kind = 3`, JSON). Writes the byte
/// length through `out_len` and returns a pointer valid until the next poll of
/// this instance. The command buffer holds until a dispatch replaces it, so a
/// page may read it more than once.
///
/// # Safety
/// `out_len` must point to one writable `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_poll(id: u32, kind: u32, out_len: *mut u32) -> *const u8 {
    if out_len.is_null() {
        return std::ptr::null();
    }
    let mut instances = lock();
    let Some(instance) = instances
        .get_mut(id.wrapping_sub(1) as usize)
        .and_then(Option::as_mut)
    else {
        return std::ptr::null();
    };
    let bytes = match kind {
        0 => encode(&instance.scene, instance.epoch),
        1 => instance.commands.clone(),
        2 => {
            let state =
                serde_json::to_vec(&instance.view.state()).unwrap_or_else(|_| b"{}".to_vec());
            instance.state.clone_from(&state);
            state
        }
        3 => {
            let doc = serde_json::to_vec(&instance.view.doc()).unwrap_or_else(|_| b"{}".to_vec());
            instance.doc.clone_from(&doc);
            doc
        }
        _ => return std::ptr::null(),
    };
    instance.poll = bytes;
    // SAFETY: `out_len` is writable by the caller's contract.
    unsafe { out_len.write(instance.poll.len() as u32) };
    instance.poll.as_ptr()
}

/// Drop an instance; a second call for the same id is a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn lh_dispose(id: u32) {
    let mut instances = lock();
    if let Some(slot) = instances.get_mut(id.wrapping_sub(1) as usize) {
        *slot = None;
    }
}

/// Allocate a host scratch buffer for `len` bytes. Zero still returns a valid
/// non-null pointer.
///
/// # Safety
/// The pointer must be passed back to `lh_dealloc` with the same length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_alloc(len: usize) -> *mut u8 {
    let layout = layout(len);
    // SAFETY: the layout is non-zero and one-byte aligned.
    unsafe { alloc(layout) }
}

/// Free a buffer from `lh_alloc`.
///
/// # Safety
/// `ptr` and `len` must be exactly what `lh_alloc` returned and received.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        // SAFETY: the caller promises the allocation's original layout.
        unsafe { dealloc(ptr, layout(len)) };
    }
}

fn layout(len: usize) -> Layout {
    Layout::from_size_align(len.max(1), 1).unwrap()
}

/// The packed frame: `LHS1`, schema, epoch, width, height, row count, string
/// bytes; then rows, spans, hits, and one UTF-8 string table.
fn encode(scene: &Scene<'_>, epoch: u32) -> Vec<u8> {
    let mut strings = Vec::new();
    let mut spans = Vec::new();
    let mut hits = Vec::new();
    let mut rows = Vec::new();
    for row in &scene.rows {
        let span_count = row.spans.len() as u16;
        let hit_count = row.hits.len() as u16;
        rows.extend_from_slice(&row.key.to_le_bytes());
        rows.push(row.block as u8);
        rows.push(row.fill as u8);
        rows.push(row.flags);
        rows.extend_from_slice(&span_count.to_le_bytes());
        rows.extend_from_slice(&hit_count.to_le_bytes());
        for span in &row.spans {
            let offset = strings.len() as u32;
            strings.extend_from_slice(span.text.as_bytes());
            spans.push(span.style as u8);
            spans.extend_from_slice(&offset.to_le_bytes());
            spans.extend_from_slice(&(span.text.len() as u32).to_le_bytes());
        }
        for hit in &row.hits {
            let offset = strings.len() as u32;
            strings.extend_from_slice(hit.value.as_bytes());
            hits.push(hit.kind as u8);
            hits.extend_from_slice(&hit.start.to_le_bytes());
            hits.extend_from_slice(&hit.end.to_le_bytes());
            hits.extend_from_slice(&offset.to_le_bytes());
            hits.extend_from_slice(&(hit.value.len() as u32).to_le_bytes());
        }
    }
    let mut out = Vec::with_capacity(28 + rows.len() + spans.len() + hits.len() + strings.len());
    out.extend_from_slice(b"LHS1");
    out.extend_from_slice(&SCHEMA.to_le_bytes());
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&scene.size.width.to_le_bytes());
    out.extend_from_slice(&scene.size.height.to_le_bytes());
    let (cursor_row, cursor_column) = match scene.cursor {
        Some(cursor) => (cursor.row, cursor.column),
        None => (u16::MAX, u16::MAX),
    };
    out.extend_from_slice(&cursor_row.to_le_bytes());
    out.extend_from_slice(&cursor_column.to_le_bytes());
    out.extend_from_slice(&(scene.rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    out.extend_from_slice(&rows);
    out.extend_from_slice(&spans);
    out.extend_from_slice(&hits);
    out.extend_from_slice(&strings);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::fixture;

    #[test]
    fn a_frame_round_trips_through_the_abi_layout() {
        let scene = fixture(Size {
            width: 20,
            height: 8,
        });
        let bytes = encode(&scene, 7);
        assert_eq!(&bytes[..4], b"LHS1");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), SCHEMA);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 8);
        assert_eq!(u16::from_le_bytes(bytes[16..18].try_into().unwrap()), 6);
    }

    #[test]
    fn allocation_and_disposal_are_idempotent() {
        let id = unsafe { lh_new(std::ptr::null(), 0) };
        assert_ne!(id, 0);
        lh_dispose(id);
        lh_dispose(id);
        let mut len = 0;
        assert!(unsafe { lh_poll(id, 0, &mut len) }.is_null());
    }

    #[test]
    fn a_view_folds_an_event_and_encodes_its_state() {
        let env = br#"{"width":40,"height":12,"meta":{"id":"abcd1234","name":"parser"}}"#;
        let id = unsafe { lh_new(env.as_ptr(), env.len()) };
        assert_ne!(id, 0);
        let message = br#"{"type":"authority","event":{"type":"snapshot","incarnation":"inc-7","run":null,"seen":0,"busy":false,"cursor":{"log":0,"live":0}}}"#;
        assert_eq!(
            unsafe { lh_dispatch(id, message.as_ptr(), message.len()) },
            0
        );
        let mut len = 0;
        let ptr = unsafe { lh_poll(id, 2, &mut len) };
        let state: serde_json::Value =
            serde_json::from_slice(unsafe { std::slice::from_raw_parts(ptr, len as usize) })
                .unwrap();
        assert_eq!(state["identity"]["incarnation"], "inc-7");
        assert_eq!(state["title"], "lh · parser");
        lh_dispose(id);
    }

    #[test]
    fn a_document_poll_carries_the_window_and_then_only_what_follows() {
        let id = unsafe { lh_new(std::ptr::null(), 0) };
        assert_ne!(id, 0);
        let doc = poll(id, 3);
        assert_eq!(doc["schema"], 1);
        let before = doc["gen"].as_u64().unwrap();
        assert_eq!(doc["rows"], serde_json::json!([]));
        assert_eq!(
            send(
                id,
                r#"{"type":"authority","event":{"type":"recorded","at":1,"record":{"type":"message","message":{"role":"user","content":"hello"}}}}"#
            ),
            0
        );
        let doc = poll(id, 3);
        let rows = doc["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{doc}");
        assert_eq!(rows[0]["kind"], "user");
        assert_eq!(rows[0]["id"], 0);
        assert_eq!(rows[0]["runs"][0]["s"], "user");
        // A second poll carries only what follows the first.
        let doc = poll(id, 3);
        assert_eq!(doc["rows"], serde_json::json!([]));
        assert_eq!(doc["window_first"], 0);
        // A reset moves the generation, and the whole window comes again.
        send(id, r#"{"type":"reset"}"#);
        let doc = poll(id, 3);
        assert!(doc["gen"].as_u64().unwrap() > before, "{doc}");
        assert!(doc["rows"].as_array().unwrap().is_empty(), "{doc}");
        lh_dispose(id);
    }

    fn send(id: u32, message: &str) -> i32 {
        // SAFETY: the message is a live byte slice of its own length.
        unsafe { lh_dispatch(id, message.as_ptr(), message.len()) }
    }

    fn poll(id: u32, kind: u32) -> serde_json::Value {
        let mut len = 0;
        // SAFETY: `len` is writable, and the pointer holds for the next poll.
        let ptr = unsafe { lh_poll(id, kind, &mut len) };
        assert!(!ptr.is_null());
        serde_json::from_slice(unsafe { std::slice::from_raw_parts(ptr, len as usize) }).unwrap()
    }

    #[test]
    fn a_sent_prompt_asks_for_one_command_and_keeps_it_until_the_next_message() {
        let id = unsafe { lh_new(std::ptr::null(), 0) };
        assert_ne!(id, 0);
        let snapshot = r#"{"type":"authority","event":{"type":"snapshot","incarnation":"inc-7","run":4,"seen":12,"busy":false,"cursor":{"log":0,"live":0}}}"#;
        assert_eq!(send(id, snapshot), 0);
        assert_eq!(
            send(id, r#"{"type":"edit","start":0,"end":0,"text":"hello"}"#),
            0
        );
        assert_eq!(poll(id, 1), serde_json::json!([]), "an edit asks nothing");
        assert_eq!(
            send(
                id,
                r#"{"type":"input","at_ms":1000,"input":{"key":{"code":"enter"}}}"#
            ),
            0
        );
        let sent = serde_json::json!([{
            "type": "submit",
            "id": 1,
            "text": "hello",
            "incarnation": "inc-7",
            "run": 4,
            "seen": 12,
        }]);
        assert_eq!(poll(id, 1), sent);
        assert_eq!(poll(id, 1), sent, "the buffer holds until a dispatch");
        assert_eq!(send(id, r#"{"type":"tick","now_ms":2000}"#), 0);
        assert_eq!(poll(id, 1), serde_json::json!([]));
        assert_eq!(poll(id, 2)["prompt"]["text"], "");
        lh_dispose(id);
    }

    #[test]
    fn a_wheel_notch_and_a_key_a_page_cannot_name_are_refused() {
        let id = unsafe { lh_new(std::ptr::null(), 0) };
        assert_eq!(
            send(
                id,
                r#"{"type":"input","at_ms":1,"input":{"mouse":{"code":"wheel_up","column":0,"row":0}}}"#
            ),
            0
        );
        assert_eq!(
            send(
                id,
                r#"{"type":"input","at_ms":1,"input":{"key":{"code":"f13"}}}"#
            ),
            1,
            "a key this build does not know is a decode failure"
        );
        lh_dispose(id);
    }

    #[test]
    fn an_unknown_message_is_refused_and_the_instance_survives() {
        let id = unsafe { lh_new(std::ptr::null(), 0) };
        let bad = br#"{"type":"from_a_newer_loader"}"#;
        assert_eq!(unsafe { lh_dispatch(id, bad.as_ptr(), bad.len()) }, 1);
        let mut len = 0;
        assert!(!unsafe { lh_poll(id, 0, &mut len) }.is_null());
        lh_dispose(id);
    }
}
