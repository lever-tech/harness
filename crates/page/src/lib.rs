//! A page as a client of lh: the view behind two functions a script calls.
//!
//! A page is a surface, as the terminal is: it says what happened and
//! paints what comes back. Both travel as JSON through the module's own
//! memory, so the script needs no generated glue and the module imports
//! nothing: [`lh_room`] gives room for what happened, [`lh_take`] takes it
//! and answers with what to do and what to show.
//!
//! The page greets the owner and makes or opens its session by the lines
//! any client sends; from there on every key, fold and question is the
//! terminal's, because it is the same [`lh_view::app::App`].
mod client;

use std::cell::RefCell;

thread_local! {
    /// The one page of this module: a module in a browser has one thread.
    static PAGE: RefCell<client::Page> = RefCell::default();

    /// Its last answer, which a script reads before it calls again.
    static SAID: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// What happened, as JSON, answered by what to do and show, as JSON.
pub fn take(happened: &str) -> String {
    PAGE.with_borrow_mut(|page| page.take(happened))
}

/// Room for `len` bytes of what happened, which `lh_take` takes back.
#[unsafe(no_mangle)]
pub extern "C" fn lh_room(len: usize) -> *mut u8 {
    let mut room = Vec::<u8>::with_capacity(len.max(1));
    let at = room.as_mut_ptr();

    std::mem::forget(room);
    at
}

/// Takes the `len` bytes written into the room at `at`, and answers with
/// where the answer is: its length as four bytes, low byte first, then
/// the JSON. The answer stays until the next call.
///
/// # Safety
/// `at` is what `lh_room(len)` returned, with `len` bytes written, and is
/// not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lh_take(at: *mut u8, len: usize) -> *const u8 {
    // SAFETY: the caller hands back the room `lh_room` made for `len`
    // bytes, all of them written, and keeps no other use of it.
    let happened = unsafe { Vec::from_raw_parts(at, len, len.max(1)) };
    let answer = take(&String::from_utf8_lossy(&happened));

    let length = u32::try_from(answer.len()).unwrap_or(u32::MAX);

    SAID.with_borrow_mut(|said| {
        said.clear();
        said.extend_from_slice(&length.to_le_bytes());
        said.extend_from_slice(answer.as_bytes());
        said.as_ptr()
    })
}
