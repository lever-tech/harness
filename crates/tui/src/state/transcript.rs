//! What a turn adds to the transcript: streamed text, messages, calls and their
//! results, and the records a turn writes. The core owns the fold; these bridges
//! give it this view's clock.
use super::*;

impl State {
    /// Applies an event a reader took from the session's files: a turn this view
    /// did not start still shows as running, timed from the clock the record
    /// carries.
    pub(crate) fn followed(&mut self, event: Event, end: u64) {
        if let Event::Record(Record::Started { at_ms, .. }) = &event
            && self.since.is_none()
            && !self.following
        {
            let since = self.clock.moment_of_wall(*at_ms);
            self.view.core.running(since);
        }
        match event {
            Event::Record(record) => {
                self.view
                    .core
                    .followed_record(record, end, self.clock.moment())
            }
            other => self.update(other),
        }
    }
    pub(crate) fn followed_live(
        &mut self,
        event: Event,
        at: u64,
        position: lh_core::projection::LivePosition,
    ) {
        self.view
            .core
            .followed_live(event, at, position, self.clock.moment());
    }
    pub(crate) fn update(&mut self, event: Event) {
        if matches!(event, Event::Reset) {
            self.view.invalidate_presentation();
        }
        let now = self.clock.moment();
        self.view.core.update(event, now)
    }
}
