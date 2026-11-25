//! Byte- and count-bounded edit snapshots, with contiguous typing coalesced.
use std::collections::VecDeque;

const BYTES: usize = 1024 * 1024;
const COUNT: usize = 128;

pub(super) struct State {
    pub text: String,
    pub cursor: usize,
}

#[derive(Default)]
pub(super) struct Undo {
    past: VecDeque<State>,
    future: VecDeque<State>,
    bytes: usize,
    typing: bool,
}

impl Undo {
    /// Begin a new undo step unless typing continues without an intervening action.
    pub(super) fn record(&mut self, text: &str, cursor: usize, typing: bool) {
        for state in self.future.drain(..) {
            self.bytes -= state.text.len();
        }
        if !(typing && self.typing) {
            self.past.push_back(State {
                text: text.into(),
                cursor,
            });
            self.bytes += text.len();
        }
        self.typing = typing;
        self.trim();
    }

    /// A motion, paste, yank or command ends the current typing run without a clock.
    pub(super) fn separate(&mut self) {
        self.typing = false;
    }

    /// Replace the redo stack with one snapshot, leaving past history intact.
    pub(super) fn replace_future(&mut self, text: &str, cursor: usize) {
        self.typing = false;
        for state in self.future.drain(..) {
            self.bytes -= state.text.len();
        }
        self.future.push_back(State {
            text: text.into(),
            cursor,
        });
        self.bytes += text.len();
        self.trim();
    }

    /// Transfer the current state to the opposite stack and return the nearest saved state.
    pub(super) fn restore(&mut self, text: &str, cursor: usize, redo: bool) -> Option<State> {
        self.typing = false;
        let (source, destination) = if redo {
            (&mut self.future, &mut self.past)
        } else {
            (&mut self.past, &mut self.future)
        };
        let state = source.pop_back()?;
        self.bytes -= state.text.len();
        destination.push_back(State {
            text: text.into(),
            cursor,
        });
        self.bytes += text.len();
        self.trim();
        Some(state)
    }

    /// Drop the furthest history, never retaining more than one MiB or 128 snapshots.
    fn trim(&mut self) {
        while self.bytes > BYTES || self.past.len() + self.future.len() > COUNT {
            let gone = self.past.pop_front().or_else(|| self.future.pop_front());
            if let Some(state) = gone {
                self.bytes -= state.text.len();
            }
        }
    }
}
