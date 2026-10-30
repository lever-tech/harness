//! What a turn adds to the transcript: streamed text, messages, calls and
//! their results, and the records a turn writes. The fold is the core's; these
//! bridges give it this view's clock.
use super::*;

impl State {
    /// Apply an event a reader took from the session's files: a turn this
    /// view did not start shows as running here, timed from the clock the
    /// record carries.
    pub fn followed(&mut self, event: Event) {
        if let Event::Record(Record::Started { at_ms }) = &event
            && self.since.is_none()
            && !self.following
        {
            let since = self.clock.moment_of_wall(*at_ms);
            self.core.running(since);
        }
        self.update(event);
    }
    pub fn update(&mut self, event: Event) {
        let now = self.clock.moment();
        self.core.update(event, now)
    }
}
