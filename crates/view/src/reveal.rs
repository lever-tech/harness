//! How far a client has shown of what is arriving.
//!
//! A reply reaches a client in the lumps the transport delivers it in, which
//! are not the words it is made of. A client that draws every lump whole
//! draws text in jumps; a client that draws it at a pace of its own invention
//! tells a lie about how fast the session is writing. So the shown front here
//! is the arrived front, delayed and smoothed, with two rules and no pace of
//! the client's own: it is never ahead of what has arrived, and every
//! observation of the stream is shown over the span *the stream* took to
//! deliver an observation.
//!
//! Because the span is measured and the client's clock is handed in at every
//! look, the same state is right on any surface: one that paints 240 times a
//! second shows a cluster at a time, one that paints twice a second shows as
//! much of it as is due, and each shows the whole of the reply at the moment
//! the stream's own speed says it should. A frame that comes late loses
//! nothing: the front is where the clock says it is.
//!
//! What is not watched arrive is shown whole. A view that joins a session
//! mid-reply, or one that is told the stream was dropped, has no pace to
//! recover and no text to withhold.

use lh_front::width::clusters;
use lh_session::protocol::Stream;

/// How many recent gaps the span is measured over, in observations rather
/// than in time: a stream that changes speed within a reply is followed, and
/// one batch a proxy coalesced or one stall is outvoted by the rest.
const SPAN_OF: usize = 8;

/// A run of the shown front: from `from` bytes at `at`, `span` more bytes
/// over `over` milliseconds.
#[derive(Clone, Copy, Debug)]
struct Run {
    at: u64,
    from: usize,
    span: usize,
    over: u64,
}

/// One run of text that is arriving: how much has arrived, when the client
/// learned of each part of it, and how far the client has shown.
#[derive(Clone, Copy, Default)]
pub(crate) struct Pace {
    /// How much has arrived.
    arrived: usize,
    /// When the newest observation arrived.
    at: u64,
    /// The gaps between the observations, as the stream's own speed.
    gaps: Gaps,
    /// How the front moves until the next observation says otherwise.
    run: Option<Run>,
}

impl Pace {
    /// Records that `arrived` bytes of this text are now known, at `now_ms`.
    /// Text that got shorter was replaced — the stream was dropped, or the
    /// session went back — so the pace begins again and shows what comes of it
    /// whole until a gap can be measured.
    pub(crate) fn observe(&mut self, now_ms: u64, arrived: usize) {
        if arrived < self.arrived {
            *self = Self::default();
        }

        if arrived == self.arrived {
            return;
        }

        // The first observation says nothing about speed: there is no gap in
        // front of it, and a view that joined mid-reply has all of it at once.
        if self.arrived > 0 {
            let gap = now_ms.saturating_sub(self.at);

            // A gap the client's clock never crossed is not a slow stream.
            if gap > 0 {
                self.gaps.add(gap);
            }
        }

        let from = self.shown(now_ms);
        let span = arrived - from;

        self.run = match (self.arrived > 0, self.gaps.span(), span) {
            (true, Some(over), span) if span > 0 => Some(Run {
                at: now_ms,
                from,
                span,
                over,
            }),
            _ => None,
        };
        self.arrived = arrived;
        self.at = now_ms;
    }

    /// How much of what has arrived is shown at `now_ms`.
    pub(crate) fn shown(&self, now_ms: u64) -> usize {
        let Some(run) = self.run else {
            return self.arrived;
        };

        let held = now_ms.saturating_sub(run.at);
        let more = (run.span as u128 * u128::from(held) / u128::from(run.over))
            .min(run.span as u128) as usize;

        (run.from + more).min(self.arrived)
    }

    /// When the shown front next has more to show, if it has any. A front
    /// with nothing left to catch is not a reason to paint again.
    ///
    /// This is the earliest moment there is anything new to draw, not a promise
    /// that the client draws then: a client that cannot draw that often draws
    /// later and shows more of the front when it does, since the front is a
    /// reading of the clock and not a tally of frames.
    pub(crate) fn due(&self, now_ms: u64) -> Option<u64> {
        let run = self.run?;
        let shown = self.shown(now_ms);

        if shown >= self.arrived {
            return None;
        }

        // The moment the next cluster appears, rounded up: the step is earned
        // once that much of the span has gone, and a wake a fraction before it
        // would repaint what the last frame already showed.
        let steps = (shown - run.from + 1) as u128;
        let over = (steps * u128::from(run.over))
            .div_ceil(run.span as u128)
            .min(u64::MAX as u128) as u64;

        // Never due before the next tick of the clock it was asked on: a front
        // faster than the clock has nothing new to show twice in a row.
        Some(run.at.saturating_add(over).max(now_ms.saturating_add(1)))
    }

    /// When the front of this run paints something else at `now_ms`, while its
    /// words are still arriving: more of them, or none at all, where the
    /// stream stops keeping the rhythm it has kept.
    ///
    /// A front is held only against a rhythm: a run the client never measured
    /// a gap in — the first thing it saw, or a view that joined mid-reply —
    /// has no pace of its own to hold a light against, and none is made up.
    /// Where the front has nothing left to show, the stream is still the one
    /// thing that can give it any, and it is arriving until one of its own
    /// gaps has gone by with nothing new.
    pub(crate) fn arriving(&self, now_ms: u64) -> Option<u64> {
        let span = self.gaps.span()?;

        match self.due(now_ms) {
            Some(due) => Some(due),
            // The beat has been and gone: the stream has stopped, and what is
            // shown of it stands.
            None if now_ms <= self.at.saturating_add(span) => {
                Some(self.at.saturating_add(span).saturating_add(1))
            }
            None => None,
        }
    }
}

/// The recent gaps a span is measured over, oldest replaced by newest.
#[derive(Clone, Copy, Default)]
struct Gaps {
    seen: [u64; SPAN_OF],
    at: usize,
    len: usize,
}

impl Gaps {
    fn add(&mut self, gap: u64) {
        self.seen[self.at] = gap;
        self.at = (self.at + 1) % SPAN_OF;
        self.len = (self.len + 1).min(SPAN_OF);
    }

    /// The middle of the gaps seen, which one batch or one stall does not
    /// move, in either direction.
    fn span(&self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }

        let mut seen = self.seen;
        let seen = &mut seen[..self.len];
        seen.sort_unstable();

        let low = u128::from(seen[(self.len - 1) / 2]);
        let high = u128::from(seen[self.len / 2]);

        Some(u64::try_from((low + high) / 2).unwrap_or(u64::MAX))
    }
}

/// The two runs of text a session can be in the middle of saying.
#[derive(Clone, Copy, Default)]
pub(crate) struct Reveal {
    text: Pace,
    reasoning: Pace,
}

impl Reveal {
    /// Records what the client now knows of each part that is arriving.
    pub(crate) fn observe(&mut self, now_ms: u64, stream: &Stream) {
        self.text.observe(now_ms, stream.text.len());
        self.reasoning.observe(now_ms, stream.reasoning.len());
    }

    /// How much of each a surface shows at `now_ms`.
    pub(crate) fn shown(&self, now_ms: u64) -> crate::page::Shown {
        crate::page::Shown {
            text: self.text.shown(now_ms),
            reasoning: self.reasoning.shown(now_ms),
        }
    }

    /// When the reasoning that is arriving paints something else at `now_ms`,
    /// while it is still arriving: the row of a thought is drawn up to this
    /// front, and a light is held at it until the moment it names.
    pub(crate) fn arriving(&self, now_ms: u64) -> Option<u64> {
        self.reasoning.arriving(now_ms)
    }

    /// When the shown text next grows, if it is going to.
    pub(crate) fn due(&self, now_ms: u64) -> Option<u64> {
        [self.text.due(now_ms), self.reasoning.due(now_ms)]
            .into_iter()
            .flatten()
            .min()
    }
}

/// `text` as far as `bytes`, ending where a display cluster ends: half a
/// joined emoji or a mark without its base is never shown.
pub fn prefix(text: &str, bytes: usize) -> &str {
    if bytes >= text.len() {
        return text;
    }

    let mut whole = 0;

    for cluster in clusters(text) {
        if whole + cluster.len() > bytes {
            break;
        }

        whole += cluster.len();
    }

    &text[..whole]
}

#[cfg(test)]
mod tests {
    use super::{Pace, Reveal, SPAN_OF, prefix};
    use lh_session::protocol::Stream;

    #[test]
    fn the_first_observation_of_a_run_is_shown_whole() {
        let mut pace = Pace::default();
        pace.observe(0, 500);

        assert_eq!(pace.shown(0), 500, "a view has no pace to recover");
        assert_eq!(pace.due(0), None, "and nothing to catch");
    }

    #[test]
    fn an_observation_is_shown_over_the_span_the_stream_took() {
        let mut pace = Pace::default();
        pace.observe(0, 10);
        pace.observe(100, 20);

        // The stream took 100ms for 10 bytes; half of that, half of them.
        assert_eq!(pace.shown(150), 15);
        assert_eq!(pace.shown(200), 20, "whole by the next observation's time");
        assert_eq!(pace.shown(10_000), 20, "and never ahead of what arrived");
    }

    #[test]
    fn the_front_wakes_when_it_has_the_next_byte_to_show() {
        let mut pace = Pace::default();
        pace.observe(0, 10);
        pace.observe(100, 20);

        assert_eq!(pace.due(100), Some(110), "one byte per 10ms");
        assert_eq!(pace.due(199), Some(200));
        assert_eq!(pace.due(200), None, "nothing left to show");
    }

    #[test]
    fn a_front_is_held_only_against_the_rhythm_of_its_own_stream() {
        let mut pace = Pace::default();

        // No gap measured is no pace of its own: what arrived is shown whole,
        // and no light is held against a rhythm the stream never showed.
        pace.observe(0, 10);
        assert_eq!(pace.arriving(0), None);

        pace.observe(100, 20);

        // A hundred for ten bytes: the front catches up over the hundred, and
        // it is arriving until one of the stream's own gaps has gone by with
        // nothing new.
        assert_eq!(pace.arriving(100), Some(110));
        assert_eq!(
            pace.arriving(150),
            Some(160),
            "the front still has to catch"
        );
        assert_eq!(
            pace.arriving(200),
            Some(201),
            "caught up, the stream is one gap silent"
        );
        assert_eq!(
            pace.arriving(201),
            None,
            "and a stream a gap behind has stopped"
        );
    }

    #[test]
    fn a_front_faster_than_the_clock_wakes_once_a_tick() {
        let mut pace = Pace::default();
        pace.observe(0, 1);
        pace.observe(10, 1001);

        // 100 bytes per ms: the screen cannot be asked 100 times in a tick,
        // and each tick's frame shows what the clock says is due.
        assert_eq!(pace.due(10), Some(11));
        assert_eq!(pace.shown(11), 101);
        assert_eq!(pace.shown(20), 1001);
    }

    #[test]
    fn looking_at_the_front_leaves_it_where_it_was() {
        let mut pace = Pace::default();

        for at in 0..5 {
            pace.observe(at * 100, (at as usize + 1) * 4);
        }

        // A surface may look as often as it paints, and a frame that comes
        // late asks again: none of that moves the front, so a client that
        // paints 240 times a second and one that paints twice a second read
        // the same text at the same time.
        let held = pace.shown(450);

        for at in 0..1_000 {
            assert_eq!(pace.shown(at), pace.shown(at), "a look is not a step");
        }

        assert_eq!(pace.shown(450), held);
    }

    #[test]
    fn a_stream_that_speeds_up_is_caught_up_within_a_span() {
        let mut pace = Pace::default();

        // 4 bytes per 100ms, then everything at once.
        for at in 0..5 {
            pace.observe(at * 100, (at as usize + 1) * 4);
        }
        pace.observe(500, 204);

        let median = 100;
        assert!(pace.shown(500) < 204, "the backlog is not shown at once");
        assert_eq!(
            pace.shown(500 + median),
            204,
            "and the whole of it by the span the stream has been taking"
        );
    }

    #[test]
    fn one_stall_or_one_batch_leaves_the_span_where_it_was() {
        let mut pace = Pace::default();

        for at in 0..SPAN_OF as u64 {
            pace.observe(at * 20, (at as usize + 1) * 4);
        }

        // A proxy holds a batch for five seconds, then the stream goes on.
        let held = pace.shown(5_000);

        pace.observe(5_000, held + 400);

        // The middle of eight gaps is unmoved by that one: the batch is shown
        // over the 20ms the stream has been taking, and not over the five
        // seconds it waited. Half of it is there after half of that.
        assert!(pace.shown(5_010) > 200, "the stream's own pace");
        assert_eq!(pace.shown(5_020), held + 400, "whole within one span");
    }

    #[test]
    fn text_that_got_shorter_is_shown_whole_again() {
        let mut pace = Pace::default();
        pace.observe(0, 10);
        pace.observe(100, 20);
        pace.observe(120, 0); // the stream was dropped

        pace.observe(200, 8);
        assert_eq!(pace.shown(200), 8);

        pace.observe(300, 16);
        assert_eq!(pace.shown(340), 11, "and paced again from the gap");
    }

    #[test]
    fn a_gap_the_clock_never_crossed_says_nothing_about_speed() {
        let mut pace = Pace::default();
        pace.observe(0, 10);
        pace.observe(0, 20); // the same tick: no gap to measure

        assert_eq!(pace.shown(0), 20, "so it is shown, not held back");
        assert_eq!(pace.due(0), None);

        pace.observe(50, 30);
        assert_eq!(pace.shown(75), 25, "measured over the gap there was");
    }

    #[test]
    fn both_arriving_parts_are_paced_apart() {
        let mut reveal = Reveal::default();
        let mut stream = Stream {
            reasoning: "thought".into(),
            ..Default::default()
        };

        reveal.observe(0, &stream);
        stream.text = "said".into();
        reveal.observe(100, &stream);

        let shown = reveal.shown(100);
        assert_eq!((shown.text, shown.reasoning), (4, 7));

        stream.text.push_str(" more");
        reveal.observe(200, &stream);

        let shown = reveal.shown(250);
        assert_eq!((shown.text, shown.reasoning), (6, 7));
        assert_eq!(reveal.due(200), Some(220), "only the text has to catch");
    }

    #[test]
    fn a_prefix_ends_where_a_display_cluster_does() {
        let joined = "a\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}b";
        let mother = "\u{1f469}";

        assert_eq!(prefix(joined, 0), "");
        assert_eq!(prefix(joined, joined.len()), joined);
        assert_eq!(prefix(joined, 1), "a");

        // Anywhere inside the joined family, and on its parts: the family
        // whole or not at all, never a lone zero-width joiner.
        for at in 2..joined.len() - 1 {
            let shown = prefix(joined, at);

            assert!(
                shown == "a" || shown == format!("a{mother}\u{200d}{mother}\u{200d}\u{1f467}"),
                "cut at {at} left {shown:?}"
            );
        }

        // The same for a two-byte letter, and for a mark that belongs to
        // the letter before it: part of a cluster is not shown, so a mark
        // never stands on its own.
        assert_eq!(prefix("\u{e9}x", 1), "");
        assert_eq!(prefix("e\u{301}x", 1), "");
        assert_eq!(prefix("e\u{301}x", 2), "");
        assert_eq!(prefix("e\u{301}x", 3), "e\u{301}");
    }
}
