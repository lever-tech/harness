// Showing a reply a little more of itself as the stream takes its time.
//
// The daemon sends text in the lumps the transport delivers it in, which are
// not the words it is made of. A page that draws every lump whole draws text
// in jumps; a page that draws it at a pace of its own invention lies about how
// fast the session is writing. So the shown front here is the arrived front,
// delayed and smoothed, by the same rules the terminal keeps in
// `crates/view/src/reveal.rs` and for the same reason: it is never ahead of
// what has arrived, and every observation of the stream is shown over the span
// *the stream* took to deliver an observation.
//
// Nothing here names a frame rate, and nothing here paints. `shown(at)` is a
// reading of the clock the page is asked on, so a display at 240Hz moves the
// front a grapheme at a time, one at 30Hz moves it as much as is due, and a
// frame that arrives late loses nothing but shows more. The page drives this
// from `requestAnimationFrame`, which is the display's own cadence, and stops
// when the front has nothing left to catch.
//
// The two clients count their units differently, on purpose. A terminal moves
// its front through bytes and stops only at a boundary the screen can render,
// because there the byte offset *is* the position; a page hands the text to the
// browser and gets back laid-out nodes, so the only position it can address
// without reparsing is a grapheme. The units differ; the span they are counted
// over is the stream's, so an answer is whole on both at the same moment. Where
// they can differ is inside a span, at which step of it the front stands, and by
// no more than a unit.
//
// What a client shows out is the answer. The terminal lays a thought into the
// transcript line by line and so moves its front too; a page's thought is a
// fold the person opens, and the part of it that has arrived is what it holds.
//
// What a client did not watch arrive is shown whole: the first observation of
// a reply, and any reply that arrived while the page was elsewhere.
//
// A [`Front`] is one of these paces put to work: the page tells it which nodes
// its answer is drawn in whenever it draws the answer, and asks it for the
// nodes' text on every frame of the display until the front has nothing left to
// catch. What is past the front is taken out of the nodes rather than painted
// over, so nothing a person cannot see can be selected or read out to them.
// Nothing here reaches for a document: a node is anything with a readable and
// writable `data`, which is all a text node is.

/** How many recent gaps the span is measured over, in observations rather
 *  than in time: a stream that changes speed within a reply is followed, and
 *  one batch a proxy coalesced or one stall is outvoted by the rest. */
const SPAN_OF = 8;

const segmenter = Intl.Segmenter ? new Intl.Segmenter(undefined, { granularity: 'grapheme' }) : null;

/** The visible units of `text`: joined emoji and a mark with its base are one
 *  of them, so half a cluster is never shown. Code points stand in where the
 *  platform has no segmenter. */
export function units(text) {
  if (segmenter === null) return Array.from(text);

  return Array.from(segmenter.segment(text), (unit) => unit.segment);
}

/** `text` as far as `count` of its visible units. */
export function prefix(text, count) {
  const seen = units(text);

  return count >= seen.length ? text : seen.slice(0, Math.max(count, 0)).join('');
}

/** How many visible units `text` holds. */
export function count(text) {
  return units(text).length;
}

/** One run of arriving text: how much has arrived, when the page learned of
 *  each part of it, and how far the page has shown. Sizes are in visible
 *  units; times are on whatever clock the page reads. */
class Pace {
  constructor() {
    this.arrived = 0;
    this.at = 0;
    this.gaps = [];
    // How the front moves until the next observation says otherwise: from
    // `from` units at `at`, `span` more of them over `over` ms.
    this.run = null;
  }

  /** Records that `arrived` units of this text are now known, at `now`. Text
   *  that got shorter was replaced — the stream was dropped, the session went
   *  back, the answer was rewritten — so the pace begins again and shows what
   *  comes of it whole until a gap can be measured. */
  observe(now, arrived) {
    if (arrived < this.arrived) {
      this.arrived = 0;
      this.gaps = [];
      this.run = null;
    }

    if (arrived === this.arrived) return;

    // The first observation says nothing about speed: there is no gap in
    // front of it. A gap the clock never crossed says nothing either.
    if (this.arrived > 0) {
      const gap = now - this.at;

      if (gap > 0) {
        this.gaps.push(gap);
        if (this.gaps.length > SPAN_OF) this.gaps.shift();
      }
    }

    const from = this.shown(now);
    const span = arrived - from;
    const over = spanOf(this.gaps);

    this.run = over !== null && span > 0 && this.arrived > 0 ? { at: now, from, span, over } : null;
    this.arrived = arrived;
    this.at = now;
  }

  /** How much of what has arrived is shown at `now`. */
  shown(now) {
    if (this.run === null) return this.arrived;

    const held = Math.max(now - this.run.at, 0);
    const more = Math.min(Math.floor((this.run.span * held) / this.run.over), this.run.span);

    return Math.min(this.run.from + more, this.arrived);
  }

  /** Whether this run is still arriving at `now`: it has more to show, or the
   *  stream has not yet missed the rhythm it has been keeping. A run no gap
   *  was ever measured in has no rhythm to hold anything against, and is not
   *  arriving: what came is shown whole, and stays whole.
   *
   *  This is the rule the terminal keeps in `crates/view/src/reveal.rs`, for
   *  the same reason: the mark of work still going is held at the front of the
   *  words while they arrive, and a front that has caught up between two lumps
   *  of one stream is still a front the stream is writing. */
  arriving(now) {
    const span = spanOf(this.gaps);

    if (span === null) return false;
    if (this.shown(now) < this.arrived) return true;

    return now <= this.at + span;
  }
}

/**
 * Where a page has shown of one arriving text: the pace the stream sets, the
 * boxes that text is drawn in, and where the front stands among them.
 *
 * A page collects its boxes whenever it draws the text, steps the front on
 * every frame until it says it has nothing left to catch, and restores them
 * when the text is settled, opened in full, or left with the block it was
 * drawn in. Nothing past the front is left in the page at all: the box it
 * would stand in goes out of the document, so an answer cannot show the shape,
 * the length or the structure of the reply that has not been written yet — an
 * empty code frame with its copy button, a list of bullets, a table of borders
 * — and where text has no box of its own its nodes are emptied instead.
 *
 * Nothing here reaches for a document: a run's node is anything with a
 * readable and writable `data`, and a box's `el` is anything with a writable
 * `hidden` or is `null` where there is no element to put out of the page.
 */
export class Front {
  constructor() {
    this.pace = new Pace();
    // Each box the text is drawn in, with the runs of it and where they begin.
    this.boxes = [];
    // Every run in reading order: the node, the whole of what it says, how
    // many units that is, and which box it is drawn in.
    this.runs = [];
    // The first run that may be short and the units of the runs ahead of it,
    // so a frame reads the two or three runs the front stands in rather than
    // the whole answer.
    this.at = 0;
    this.before = 0;
    // The last box brought into the page, and the first one taken out of it:
    // the front only moves forward, so each box crosses each of these once.
    this.reached = -1;
    this.hiddenFrom = 0;
  }

  /** The page drew the whole of what has arrived into these `boxes` — `[{el,
   *  nodes}]` in reading order — at `now`. Read it now, before any of it is
   *  held back again: runs are only ever whole here, which is what puts them
   *  back.
   *
   *  Text that came further is a new observation and gets its span; a rewrite
   *  of the same text is not, so a repaint for any other reason leaves the
   *  front where it stands. */
  collect(boxes, now) {
    const runs = [];
    let number = 0;

    this.boxes = boxes.map(({ el, nodes }) => {
      const mine = nodes.map((node, where) => ({
        node,
        text: node.data,
        count: count(node.data),
        box: number,
        inBox: where,
      }));

      number += 1;

      for (const run of mine) runs.push(run);

      return { el, runs: mine, emptied: false };
    });

    this.runs = runs;
    this.at = 0;
    this.before = 0;
    // Nothing has been brought in, and nothing taken out: the page has just
    // drawn the whole of what arrived, and every box of it stands in the page.
    this.reached = -1;
    this.hiddenFrom = this.boxes.length;
    this.pace.observe(
      now,
      runs.reduce((sum, run) => sum + run.count, 0),
    );
  }

  /** How much of what has arrived the front shows at `now`. */
  shown(now) {
    return this.pace.shown(now);
  }

  /** Whether the stream this front is paced by is still arriving at `now`:
   *  the front has more to show, or the stream's own rhythm is still running.
   *  Whoever holds a light at the front lets go when this says no. */
  arriving(now) {
    return this.pace.arriving(now);
  }

  /** Brings every box and node to what the front shows at `now`, and says
   *  whether the front has anything further to catch. */
  step(now) {
    const front = this.pace.shown(now);
    const runs = this.runs;

    let at = this.at;
    let before = this.before;

    // Every run the front has gone through stands whole in the page again.
    while (at < runs.length && front >= before + runs[at].count) {
      if (runs[at].node.data !== runs[at].text) runs[at].node.data = runs[at].text;

      before += runs[at].count;
      at += 1;
    }

    if (at >= runs.length) {
      this.comeTo(this.boxes.length);

      this.at = at;
      this.before = before;

      return false;
    }

    // A front standing at a boundary has shown nothing of the box ahead of it:
    // that box stays out of the page until a unit of it is due, which is what
    // keeps a code frame or a bullet from standing ready for text to come.
    const where = front === before ? (at > 0 ? runs[at - 1].box : -1) : runs[at].box;
    const box = this.boxes[runs[at].box];

    this.comeTo(where);

    // What is past the front has to leave the page. Where the boxes ahead have
    // elements of their own they go out whole, and only the box the front
    // stands in has words to take out of its nodes; where it has no element —
    // text drawn straight into the body — its own nodes are emptied of
    // everything past the front instead. Either way once per box, since the
    // front only moves forward and the runs behind it are put back whole.
    if (!box.emptied && (box.el === null || front > before)) {
      for (const rest of box.runs.slice(runs[at].inBox + (front > before ? 1 : 0))) {
        if (rest.node.data !== '') rest.node.data = '';
      }

      box.emptied = true;
    }

    if (front > before) {
      const shown = prefix(runs[at].text, front - before);

      if (runs[at].node.data !== shown) runs[at].node.data = shown;
    }

    this.at = at;
    this.before = before;

    return true;
  }

  /** Brings the boxes up to `at` into the page and keeps every box past it
   *  out. The front only moves forward, so the tail is put out once and each
   *  box is taken in once, whatever the frame rate asks for. */
  comeTo(at) {
    for (let box = this.reached + 1; box <= at && box < this.boxes.length; box += 1) {
      const el = this.boxes[box].el;

      if (el !== null && el.hidden) el.hidden = false;
    }

    this.reached = Math.max(this.reached, at);

    // The boxes between are the ones this frame has newly left behind; past
    // them the page has already been emptied of the answer's shape.
    if (this.hiddenFrom > at + 1) {
      for (let box = at + 1; box < this.hiddenFrom; box += 1) {
        const el = this.boxes[box].el;

        if (el !== null && !el.hidden) el.hidden = true;
      }

      this.hiddenFrom = at + 1;
    }
  }

  /** Puts every box back in the page and every node back to the whole of what
   *  it says. */
  restore() {
    for (const box of this.boxes) {
      if (box.el !== null && box.el.hidden) box.el.hidden = false;

      for (const run of box.runs) {
        if (run.node.data !== run.text) run.node.data = run.text;
      }
    }

    this.reached = this.boxes.length;
    this.hiddenFrom = this.boxes.length;
  }
}

/** The middle of the gaps seen, which one batch or one stall does not move, in
 *  either direction. */
function spanOf(gaps) {
  if (gaps.length === 0) return null;

  const seen = [...gaps].sort((left, right) => left - right);
  const high = seen[Math.floor(seen.length / 2)];
  const low = seen[Math.floor((seen.length - 1) / 2)];

  return (high + low) / 2;
}
