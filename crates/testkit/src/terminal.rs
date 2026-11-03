//! Stateful observation of the real terminal writer's frames, for `mk perf`.
//! No terminal emulation or renderer: frame boundaries plus bounded literal
//! content evidence. All time is supplied, so split/quiet behavior is testable.
use std::{collections::VecDeque, time::Duration};

pub const CAPTURE: usize = 64 * 1024;
// Observe the native writer's synchronized-output transaction, not a cursor
// toggle (hidden at its beginning) or the charset reset used when lending.
const START: &[u8] = b"\x1b[?2026h";
const END: &[u8] = b"\x1b[?2026l";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub sequence: u64,
    pub at: Duration,
}

#[derive(Default)]
pub struct Observer {
    sequence: u64,
    active: bool,
    start: usize,
    end: usize,
    frame_start: u64,
    expected: Vec<u8>,
    matched: usize,
    evidence: bool,
    completed: Option<Frame>,
    contentful: Option<(Frame, u64)>,
    last_byte: Option<Duration>,
    captured: VecDeque<u8>,
    discarded: u64,
}
impl Observer {
    /// Begin a new observation without dropping a partial escape or frame. A
    /// frame that began before this opaque byte fence cannot satisfy it. Byte
    /// positions also distinguish a split begin from a split end or an
    /// unrelated escape sharing its prefix; none may skip the next new frame.
    pub fn expect(&mut self, text: &[u8]) -> u64 {
        assert!(text.len() <= 256, "performance sentinel is bounded");
        self.expected = text.to_vec();
        self.matched = 0;
        self.evidence = text.is_empty();
        self.contentful = None;
        self.discarded + self.captured.len() as u64
    }
    pub fn feed(&mut self, bytes: &[u8], at: Duration) {
        for &byte in bytes {
            if self.captured.len() == CAPTURE {
                self.captured.pop_front();
                self.discarded += 1;
            }
            self.captured.push_back(byte);
            self.last_byte = Some(at);
            if marker(START, &mut self.start, byte) {
                self.active = true;
                self.sequence = self.sequence.checked_add(1).expect("frame sequence");
                self.frame_start = self.discarded + self.captured.len() as u64 - START.len() as u64;
                self.end = 0;
                self.matched = 0;
                self.evidence = self.expected.is_empty();
                continue;
            }
            if !self.active {
                continue;
            }
            if !self.evidence {
                // Unlike escape markers, an arbitrary sentinel can overlap
                // itself. The bounded prefix is its own small KMP fallback.
                self.matched = prefix(&self.expected, self.matched, byte);
                self.evidence = self.matched == self.expected.len();
            }
            if marker(END, &mut self.end, byte) {
                let frame = Frame {
                    sequence: self.sequence,
                    at,
                };
                self.completed = Some(frame);
                if self.evidence {
                    self.contentful = Some((frame, self.frame_start));
                }
                self.active = false;
            }
        }
    }
    pub fn frame_after(&self, fence: u64) -> Option<Frame> {
        self.contentful
            .filter(|(_, start)| *start >= fence)
            .map(|(frame, _)| frame)
    }
    /// A complete frame followed by a real quiet interval; temporary EAGAIN
    /// is not a settled baseline. Any trailing bytes restart that interval.
    pub fn quiet(&self, now: Duration, interval: Duration) -> bool {
        !self.active
            && self.start == 0
            && self.completed.is_some()
            && self
                .last_byte
                .is_some_and(|at| now.saturating_sub(at) >= interval)
    }
    pub fn captured(&self) -> (Vec<u8>, u64) {
        (self.captured.iter().copied().collect(), self.discarded)
    }
}
fn marker(pattern: &[u8], matched: &mut usize, byte: u8) -> bool {
    *matched = if pattern[*matched] == byte {
        *matched + 1
    } else {
        usize::from(byte == pattern[0])
    };
    if *matched == pattern.len() {
        *matched = 0;
        true
    } else {
        false
    }
}
fn prefix(pattern: &[u8], matched: usize, byte: u8) -> usize {
    if pattern[matched] == byte {
        return matched + 1;
    }
    for n in (1..=matched).rev() {
        if pattern[n - 1] == byte && pattern[..n - 1] == pattern[matched + 1 - n..matched] {
            return n;
        }
    }
    0
}
