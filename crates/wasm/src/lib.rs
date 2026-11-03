//! The browser's C ABI over the existing portable View. Handles carry slot
//! generations; host scratch is owned and range-checked before decoding. No
//! foreign pointer is dereferenced or reconstructed into an owned allocation.
mod memory;
mod stream;

use lh_core::Meta;
use lh_front::{Env as CoreEnv, Msg, Size, View, state::Program};
use serde::Deserialize;
use std::sync::Mutex;

/// Six-export ABI3: one fold, bounded encoding continuations, no polls.
pub const ABI_VERSION: u32 = 3;
const MAX_INSTANCES: usize = 16;
const SLOT_BITS: u32 = 4;
const LAST_GENERATION: u32 = u32::MAX >> SLOT_BITS;
const ENV_BYTES: usize = 64 * 1024;
const LABEL_BYTES: usize = 256;
const PROGRAM: &str = "lh";

struct Instance {
    view: View,
    output: Vec<u8>,
    pending: Option<lh_front::Packet>,
    stream: Option<stream::Stream>,
}
impl Instance {
    fn new(env: Env, program: Program) -> Self {
        let size = env.size();
        Self {
            view: View::new(
                CoreEnv {
                    meta: env.meta,
                    window: env.window,
                    settings: env.settings,
                },
                program,
                size,
            ),
            output: Vec::new(),
            pending: None,
            stream: None,
        }
    }
    fn step(&mut self, message: Option<Msg>) -> Option<(*const u8, u32, bool)> {
        if let Some(message) = message {
            if self.pending.is_some() || self.stream.is_some() {
                return None;
            }
            self.pending = Some(self.view.step(message));
        }
        if self.stream.is_none() {
            let value = serde_json::to_value(self.pending.as_ref()?).ok()?;
            self.stream = Some(stream::Stream::new(value));
            self.pending = None;
        }
        let (bytes, more) = self.stream.as_mut()?.chunk();
        let length = u32::try_from(bytes.len()).ok()?;
        self.output = bytes;
        if !more {
            self.stream = None;
        }
        Some((self.output.as_ptr(), length, more))
    }
}

struct Slot {
    generation: u32,
    instance: Option<Instance>,
}
struct Abi {
    slots: [Slot; MAX_INSTANCES],
    memory: memory::Memory,
}
impl Abi {
    const fn new() -> Self {
        Self {
            slots: [const {
                Slot {
                    generation: 1,
                    instance: None,
                }
            }; MAX_INSTANCES],
            memory: memory::Memory::new(),
        }
    }
    fn create(&mut self, mut env: Env) -> u32 {
        if !size_ok(env.size())
            || env
                .window
                .is_some_and(|n| n > lh_front::state::WINDOW_BYTES)
        {
            return 0;
        }
        if env
            .settings
            .keys
            .as_ref()
            .is_some_and(|keys| lh_core::keys::Bindings::parse(keys).is_err())
            || lh_core::command::Aliases::new(&env.settings.commands).is_err()
        {
            return 0;
        }
        let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.instance.is_none() && slot.generation != 0)
        else {
            return 0;
        };
        let Some(program) = env.program.take().unwrap_or_default().program() else {
            return 0;
        };
        let slot = &mut self.slots[index];
        slot.instance = Some(Instance::new(env, program));
        (slot.generation << SLOT_BITS) | u32::try_from(index).expect("fixed slot index")
    }
    fn slot(&mut self, id: u32) -> Option<&mut Slot> {
        let generation = id >> SLOT_BITS;
        let index = usize::try_from(id & ((1 << SLOT_BITS) - 1)).ok()?;
        self.slots.get_mut(index).filter(|slot| {
            generation != 0 && slot.generation == generation && slot.instance.is_some()
        })
    }
    fn instance(&mut self, id: u32) -> Option<&mut Instance> {
        self.slot(id)?.instance.as_mut()
    }
    fn dispose(&mut self, id: u32) -> i32 {
        let Some(slot) = self.slot(id) else { return 2 };
        slot.instance = None;
        slot.generation = if slot.generation == LAST_GENERATION {
            0
        } else {
            slot.generation + 1
        };
        0
    }
}
static ABI: Mutex<Abi> = Mutex::new(Abi::new());
fn lock() -> std::sync::MutexGuard<'static, Abi> {
    lh_core::lock(&ABI)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Env {
    width: Option<u16>,
    height: Option<u16>,
    meta: Meta,
    program: Option<EnvProgram>,
    window: Option<usize>,
    settings: lh_front::env::UiSettings,
}
impl Env {
    fn size(&self) -> Size {
        Size {
            width: self.width.unwrap_or(80).max(1),
            height: self.height.unwrap_or(24).max(1),
        }
    }
}
fn size_ok(size: Size) -> bool {
    size.width <= 4096
        && size.height <= 512
        && usize::from(size.width)
            .checked_mul(usize::from(size.height))
            .is_some_and(|cells| cells <= 256 * 1024)
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct EnvProgram {
    name: Option<String>,
    title: Option<String>,
    version: Option<String>,
}

impl EnvProgram {
    fn program(self) -> Option<Program> {
        let labels = [
            self.name.unwrap_or_else(|| PROGRAM.into()),
            self.title.unwrap_or_else(|| PROGRAM.into()),
            self.version
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
        ];
        if labels
            .iter()
            .any(|s| s.len() > LABEL_BYTES || s.chars().any(char::is_control))
        {
            return None;
        }
        let [name, title, version] = labels.map(std::borrow::Cow::Owned);
        Some(Program {
            name,
            title,
            version,
        })
    }
}

/// The module's ABI version.
#[unsafe(no_mangle)]
pub extern "C" fn lh_abi_version() -> u32 {
    ABI_VERSION
}

/// Create a view from JSON in live lh_alloc scratch, or defaults for len0.
/// Returns0 for invalid ranges/JSON/labels/sizes or exhausted slots.
///
/// # Safety
/// The host must serialize its own writes to live scratch with ABI calls.
/// Arbitrary pointers are refused, never dereferenced. Null/len0 selects defaults.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_new(env: *const u8, len: usize) -> u32 {
    if len > ENV_BYTES {
        return 0;
    }
    let mut abi = lock();
    let env = if len == 0 {
        Env::default()
    } else {
        let Some(bytes) = abi.memory.bytes(env, len) else {
            return 0;
        };
        let Ok(env) = serde_json::from_slice(bytes) else {
            return 0;
        };
        env
    };
    abi.create(env)
}

/// Fold one complete message and return the first JSON packet chunk. A zero
/// input length ONLY continues that packet. `out` is eight owned scratch bytes:
/// little-endian length then more(0/1). Drain with zero-length calls before any
/// next message. Refusals return null and preserve state/output. Output lives
/// until the next successful step or disposal on THIS exact instance.
///
/// # Safety
/// Host writes/free must be serialized with calls and confined to live scratch.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_step(id: u32, input: *const u8, len: usize, out: *mut u8) -> *const u8 {
    let mut abi = lock();
    if abi.memory.bytes(out, 8).is_none() || len > memory::INPUT_BYTES {
        return std::ptr::null();
    }
    let message = if len == 0 {
        None
    } else {
        let Some(bytes) = abi.memory.bytes(input, len) else {
            return std::ptr::null();
        };
        let Ok(message) = serde_json::from_slice::<Msg>(bytes) else {
            return std::ptr::null();
        };
        if matches!(&message,Msg::Resize(size) if !size_ok(*size)) {
            return std::ptr::null();
        }
        Some(message)
    };
    let Some(instance) = abi.instance(id) else {
        return std::ptr::null();
    };
    let Some((ptr, length, more)) = instance.step(message) else {
        return std::ptr::null();
    };
    let mut result = [0; 8];
    result[..4].copy_from_slice(&length.to_le_bytes());
    result[4..].copy_from_slice(&u32::from(more).to_le_bytes());
    abi.memory
        .bytes_mut(out, 8)
        .expect("checked scratch")
        .copy_from_slice(&result);
    ptr
}

/// Close the exact generation:0=closed,2=stale/unknown/already closed. A slot is
/// retired at generation exhaustion, never wrapped to an old handle. The current
/// JS wrapper may ignore this result and remain idempotent itself.
#[unsafe(no_mangle)]
pub extern "C" fn lh_dispose(id: u32) -> i32 {
    lock().dispose(id)
}

/// Allocate initialized owned scratch.0 bytes normalizes to1. Null means length,
/// aggregate capacity, allocation count or allocator exhaustion; no panic.
///
/// # Safety
/// Hosts may write only within the live allocation and must serialize access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_alloc(len: usize) -> *mut u8 {
    lock().memory.alloc(len)
}

/// Release exact owned scratch:0=freed,1=unknown/interior/wrong length/double free.
/// Zero normalizes to1 as in lh_alloc and the existing loader. Neither borrowed
/// poll output nor arbitrary addresses are converted to allocations. A raw address
/// is not a generation token: callers must not retain freed scratch pointers.
///
/// # Safety
/// The host must stop using an allocation after freeing it and serialize access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_dealloc(ptr: *mut u8, len: usize) -> i32 {
    if lock().memory.free(ptr, len) { 0 } else { 1 }
}

#[cfg(test)]
mod tests;
