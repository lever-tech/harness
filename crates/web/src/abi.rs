//! How a page and this module exchange bytes.
//!
//! A module owns its buffers and a page copies in and out of them. It asks
//! [`lh_room`] for somewhere to write `len` bytes and is given an address;
//! it writes exactly those bytes there, and calls [`lh_take`] with the same
//! length. The answer's address is a four-byte little-endian length followed
//! by that many bytes of UTF-8 JSON. Nothing a page can say names a pointer:
//! the room is this module's, so a stale or forged address cannot be read
//! as one. A page copies the answer before it calls again, because the next
//! answer is written over it.
//!
//! Zero means nothing: the length was not one this module takes, or what was
//! written was not a known frame or page action. It is said before anything
//! is applied, so a rejected room leaves the coordinator as it was. The room
//! is taken all the same: a page never sends the same bytes twice.
use crate::{coordinator::Coordinator, markdown};
use std::cell::RefCell;

/// The most one line of the owner's may be, byte for byte: the daemon's own
/// bound, four records and the framing around them.
pub const LINE_LIMIT: u32 = lh_client::protocol::LINE_LIMIT as u32;

/// The most an input may be: one line, and the room the adapter is given on
/// top of it for what it frames with.
pub const ROOM_MOST: u32 = LINE_LIMIT + 64 * 1024;

/// The most one answer may be, before blocks give way. A page renders what
/// fits, and reads the rest a page at a time.
pub const ANSWER_MOST: usize = 2 * 1024 * 1024;

/// The module's state: the coordinator, the room a page writes in, and the
/// answer it reads.
#[derive(Default)]
pub struct Engine {
    coordinator: Coordinator,
    room: Vec<u8>,
    /// The length of the room given out and not yet taken.
    given: Option<usize>,
    answer: Vec<u8>,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn with_pool_bytes(pool_bytes: usize) -> Self {
        Self {
            coordinator: Coordinator::with_pool_bytes(pool_bytes),
            ..Self::default()
        }
    }

    /// The writable room for `len` bytes of input, or nothing where that is
    /// no length to write. A room not taken is lost.
    pub fn room(&mut self, len: u32) -> Option<&mut [u8]> {
        self.given = None;

        let len = usize::try_from(len)
            .ok()
            .filter(|len| (1..=usize::try_from(ROOM_MOST).unwrap_or(usize::MAX)).contains(len))?;

        self.room.clear();
        self.room.resize(len, 0);
        self.given = Some(len);

        Some(&mut self.room)
    }

    /// Takes the room of `len` bytes and answers what it was, framed. The
    /// room is taken whatever the bytes are: `len` is the room's whole
    /// length, and only a length that is the room's is read.
    pub fn take(&mut self, len: u32) -> Option<&[u8]> {
        self.take_room(len)?;
        let answer = self.coordinator.take(&self.room)?;
        self.frame(&answer.bytes)
    }

    /// Read a Markdown room without sending it to the coordinator.
    pub fn markdown(&mut self, len: u32) -> Option<&[u8]> {
        self.take_room(len)?;
        let answer = markdown::project(&self.room)?;
        self.frame(&answer)
    }

    fn take_room(&mut self, len: u32) -> Option<()> {
        let given = self.given.take()?;

        (usize::try_from(len).ok() == Some(given)).then_some(())
    }

    fn frame(&mut self, answer: &[u8]) -> Option<&[u8]> {
        let size = u32::try_from(answer.len()).ok()?;

        self.answer.clear();
        self.answer.extend_from_slice(&size.to_le_bytes());
        self.answer.extend_from_slice(answer);

        Some(&self.answer)
    }
}

thread_local! {
    /// The one state of this module in this thread. A page is one thread,
    /// and so is a test.
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
}

/// With the module's state, made on first use.
fn engine<T>(with: impl FnOnce(&mut Engine) -> T) -> T {
    ENGINE.with(|state| {
        let mut state = state.borrow_mut();

        with(state.get_or_insert_with(Engine::new))
    })
}

/// Where `bytes` begin in the module's memory, which a page reads as an
/// address of thirty-two bits. Off the web an address is wider, and nothing
/// there calls this: zero is not an address a page may write to.
fn address(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.as_ptr() as usize).unwrap_or(0)
}

/// A writable room for `len` bytes of input, at the address given back, or
/// zero where that length is not one of this module's.
#[unsafe(no_mangle)]
pub extern "C" fn lh_room(len: u32) -> u32 {
    engine(|engine| engine.room(len).map_or(0, |room| address(&room[..])))
}

/// Takes the room of `len` bytes: the address of the answer, four bytes of
/// its length and then its JSON, or zero where the bytes are not one input.
#[unsafe(no_mangle)]
pub extern "C" fn lh_take(len: u32) -> u32 {
    engine(|engine| engine.take(len).map_or(0, address))
}

/// The palette's commands, framed as an answer is: the same for every page.
#[unsafe(no_mangle)]
pub extern "C" fn lh_commands() -> u32 {
    let commands = crate::coordinator::commands::commands();

    engine(|engine| engine.frame(&commands).map_or(0, address))
}

/// The most one raw line of the owner's may be, byte for byte.
#[unsafe(no_mangle)]
pub extern "C" fn lh_line_limit() -> u32 {
    LINE_LIMIT
}

/// The maximum encoded size of one draft, shared with prompt admission.
#[unsafe(no_mangle)]
pub extern "C" fn lh_draft_limit() -> u32 {
    lh_core::conversation::PROMPT_LIMIT as u32
}

/// Takes a Markdown room instead of a coordinator action.
#[unsafe(no_mangle)]
pub extern "C" fn lh_markdown(len: u32) -> u32 {
    engine(|engine| engine.markdown(len).map_or(0, address))
}

/// The maximum number of bytes sent to one Markdown projection.
#[unsafe(no_mangle)]
pub extern "C" fn lh_markdown_limit() -> u32 {
    markdown::INPUT_MOST as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_consumes_a_room_once_without_touching_the_coordinator() {
        let mut engine = Engine::new();
        engine.room(6).unwrap().copy_from_slice(b"**ok**");
        assert!(engine.markdown(5).is_none());
        assert!(engine.markdown(6).is_none());

        engine.room(6).unwrap().copy_from_slice(b"**ok**");
        let frame = engine.markdown(6).unwrap();
        let size = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(size, frame[4..].len());
        assert!(std::str::from_utf8(&frame[4..]).unwrap().contains("strong"));
        assert!(engine.take(6).is_none());
    }
}
