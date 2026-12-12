// The pace a reply is shown at, in plain Node: no browser, no daemon, no clock.
//
// The same rules the terminal keeps in `crates/view/src/reveal.rs`, read here
// so the page and the terminal cannot disagree about how fast a reply arrives.
//
// A node here is `{ data }`, which is all of a text node this module touches;
// every rewrite makes fresh ones, as the page's does.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { Front, count, prefix } from '../site/reveal.mjs';

/** The boxes an answer is drawn in: one box of `texts`, with no element of its
 *  own, as text drawn straight into a body is. */
const drew = (...texts) => [{ el: null, nodes: texts.map((data) => ({ data })) }];

/** A box Markdown drew: an element to take out of the page, and `texts` in it. */
const block = (...texts) => ({ el: { hidden: false }, nodes: texts.map((data) => ({ data })) });

/** What the boxes say, which is all of the page a person gets. */
const said = (boxes) => boxes.flatMap((box) => box.nodes).map((node) => node.data);

/** Whether each box of an answer drawn with `block` stands in the page. */
const shown = (boxes) => boxes.map((box) => box.el === null || !box.el.hidden);

/** One box with `n` units in it: an answer drawn all in one place. */
const drawn = (n) => drew('x'.repeat(n));

// --- what a visible unit is

test('half a cluster is never shown', () => {
  const family = `a\u{1f469}\u200d\u{1f469}\u200d\u{1f467}b`;

  assert.equal(count(family), 3);
  assert.equal(prefix(family, 0), '');
  assert.equal(prefix(family, 1), 'a');
  assert.equal(prefix(family, 2), `a\u{1f469}\u200d\u{1f469}\u200d\u{1f467}`);
  assert.equal(prefix(family, 9), family, 'and asking for more than there is says all');

  // A mark without the letter it marks is never shown either.
  assert.equal(prefix('e\u{301}x', 1), 'e\u{301}');
  assert.equal(count('e\u{301}x'), 2);
});

// --- the pace: the stream's own speed, delayed and smoothed

test('the first observation of a reply is shown whole', () => {
  const front = new Front();

  front.collect(drawn(500), 0);

  assert.equal(front.shown(0), 500, 'a page has no pace to recover');
  assert.equal(front.step(0), false, 'and nothing to catch');
});

test('an observation is shown over the span the stream took', () => {
  const front = new Front();

  front.collect(drawn(10), 0);
  front.collect(drawn(20), 100);

  // The stream took 100ms for those 10 units; half of that, half of them.
  assert.equal(front.shown(150), 15);
  assert.equal(front.shown(200), 20, "whole by the next observation's time");
  assert.equal(front.shown(10_000), 20, 'and never ahead of what arrived');
});

test('a page is asked for no frame once the front has caught up', () => {
  const front = new Front();

  front.collect(drawn(10), 0);
  assert.equal(front.step(0), false, 'nothing has a span to be shown over yet');

  front.collect(drawn(20), 100);
  assert.equal(front.step(100), true, 'the new units do');

  front.collect(drawn(20), 1_000);
  assert.equal(front.step(1_000), false, 'and text that did not grow says nothing new');
});

test('looking at the front leaves it where it was', () => {
  const front = new Front();

  for (let at = 0; at < 5; at += 1) front.collect(drawn((at + 1) * 4), at * 100);

  // A page may look as often as its display frames and a frame that comes late
  // asks again: none of that moves the front, so a 240Hz display shows a unit
  // at a time and a 30Hz one shows as much as its frames allow.
  const held = front.shown(450);

  for (let look = 0; look < 1_000; look += 1) {
    assert.equal(front.shown(450), held, 'no look spends the front');
  }
});

test('a stream that speeds up is caught up within a span', () => {
  const front = new Front();

  // 4 units per 100ms, then everything at once.
  for (let at = 0; at < 5; at += 1) front.collect(drawn((at + 1) * 4), at * 100);
  front.collect(drawn(204), 500);

  assert.ok(front.shown(500) < 204, 'the backlog is not shown at once');
  assert.equal(front.shown(600), 204, 'and the whole of it within the span');
});

test('one stall or one batch leaves the span where it was', () => {
  const front = new Front();

  for (let at = 0; at < 8; at += 1) front.collect(drawn((at + 1) * 4), at * 20);

  // A proxy holds a batch for five seconds, then the stream goes on.
  const held = front.shown(5_000);

  front.collect(drawn(held + 400), 5_000);

  // The middle of eight gaps is unmoved by that one: the batch is shown over
  // the 20ms the stream has been taking, and not over the five seconds it
  // waited. Half of it is there after half of that.
  assert.ok(front.shown(5_010) > 200, "the front runs at the stream's own pace");
  assert.equal(front.shown(5_020), held + 400, 'whole within one span');
});

test('text that got shorter is shown whole again', () => {
  const front = new Front();

  front.collect(drawn(10), 0);
  front.collect(drawn(20), 100);
  front.collect(drawn(0), 120);

  front.collect(drawn(8), 200);
  assert.equal(front.shown(200), 8);

  front.collect(drawn(16), 300);
  assert.equal(front.shown(340), 11, 'and paced again from the gap');
});

test('a gap the clock never crossed says nothing about speed', () => {
  const front = new Front();

  front.collect(drawn(10), 0);
  front.collect(drawn(20), 0);

  assert.equal(front.shown(0), 20, 'so it is shown, not held back');
  assert.equal(front.step(0), false);

  front.collect(drawn(30), 50);
  assert.equal(front.shown(75), 25, 'measured over the gap there was');
});

test('a stalled stream holds the front at what arrived', () => {
  const front = new Front();

  front.collect(drawn(4), 0);
  front.collect(drawn(8), 100);
  front.collect(drawn(12), 200);

  // Nothing more comes: the front reaches the twelfth unit and stops there for
  // as long as the session takes.
  assert.equal(front.shown(250), 10);
  assert.equal(front.shown(20_000), 12);
});

// --- the front put to work on the boxes an answer is drawn in

test('a box the front has not reached is out of the page', () => {
  const sentence = 'The quick brown fox.';
  const answer = [block(sentence)];
  const front = new Front();

  front.collect(answer, 0);
  assert.equal(front.step(0), false, 'whole, and no frame to ask for');
  assert.deepEqual(shown(answer), [true]);

  // The next lump brings a code block and a list. The front is at the end of
  // the sentence, so neither of them is in the page yet: not its frame, not
  // its length, not the room it would take.
  const grown = [block(sentence), block('fn main() {'), block('first item')];

  front.collect(grown, 100);
  assert.equal(front.step(100), true);
  assert.deepEqual(shown(grown), [true, false, false]);
  assert.deepEqual(
    said(grown),
    [sentence, 'fn main() {', 'first item'],
    'the words are kept, out of sight, to be shown as the front comes to them',
  );
});

test('a box comes into the page when the front reaches it', () => {
  const grown = [block('one '), block('two '), block('three more')];
  const front = new Front();

  front.collect([block('one ')], 0);

  // Four units were whole; fourteen more have a 100ms span before them.
  front.collect(grown, 100);

  assert.equal(front.step(100), true);
  assert.deepEqual(shown(grown), [true, false, false], 'none of them yet');

  assert.equal(front.shown(120), 6, 'two units into the second box');
  assert.equal(front.step(120), true);
  assert.deepEqual(shown(grown), [true, true, false]);

  assert.equal(front.step(170), true);
  assert.deepEqual(shown(grown), [true, true, true], 'and the last when it is due');

  front.restore();
  assert.deepEqual(shown(grown), [true, true, true], 'settled: every box back');
  assert.deepEqual(said(grown), ['one ', 'two ', 'three more']);
});

test('a box with no text of its own is out of the page too', () => {
  const rule = { el: { hidden: false }, nodes: [] };
  const grown = [block('one two '), rule, block('three')];
  const front = new Front();

  front.collect([block('one two ')], 0);
  front.collect(grown, 100);

  // A rule between two paragraphs says where a section of the answer is, so
  // until the front has passed it there is no rule in the page.
  assert.equal(front.step(110), true);
  assert.equal(front.shown(110), 8, 'at the end of the first box, so none of the next');
  assert.deepEqual(shown(grown), [true, false, false]);

  assert.equal(front.shown(160), 11, 'three units of the second box');
  assert.equal(front.step(160), true);
  assert.deepEqual(shown(grown), [true, true, true], 'and in again once it is past');

  assert.equal(front.step(200), false, 'whole');
});

test('a frame does not touch the boxes it has no reason to', () => {
  const answer = [block('one '), block('two '), block('three')];
  const front = new Front();
  const writes = [];

  // An element that says every time it is told to hide: a frame at 240Hz must
  // not spend the answer's whole structure on every one of them.
  for (const [where, box] of answer.entries()) {
    box.el = {
      hidden: false,
      set hidden(value) {
        writes.push(`${where}=${value}`);
      },
    };
  }

  front.collect(answer, 0);
  front.collect([block('one '), block('two '), block('three more')], 100);
  const swept = writes.length;

  for (let at = 100; at < 140; at += 1) front.step(at);

  assert.equal(writes.length, swept, 'the same boxes, told the same thing once');
});

test('a frame writes the node the front stands in and the ones behind it', () => {
  const front = new Front();
  const first = drew('ab', 'cd', 'ef', 'gh');
  const second = drew('ab', 'cd', 'ef', 'gh', 'ij', 'kl');

  front.collect(first, 0);
  assert.deepEqual(said(first), ['ab', 'cd', 'ef', 'gh'], 'whole, and no frame');
  assert.equal(front.step(0), false);

  front.collect(second, 100);
  assert.equal(front.step(150), true, 'half of what came in that span shows by now');
  assert.deepEqual(said(second), ['ab', 'cd', 'ef', 'gh', 'ij', '']);
  assert.equal(front.step(200), false, 'whole by the end of that span');
  assert.deepEqual(said(second), ['ab', 'cd', 'ef', 'gh', 'ij', 'kl']);
});

test('what is past the front is out of the page, not painted over it', () => {
  const front = new Front();

  front.collect(drew('one ', 'two '), 0);

  const nodes = drew('one ', 'two ', 'three ', 'four ', 'five');

  front.collect(nodes, 100);
  assert.equal(front.step(100), true, 'the stream has two more words to show yet');
  assert.deepEqual(said(nodes), ['one ', 'two ', '', '', ''], 'and the words past it are not there');

  front.restore();
  assert.deepEqual(said(nodes), ['one ', 'two ', 'three ', 'four ', 'five'], 'settled: all back');
});

test('a rewrite holds back the new text it brought', () => {
  const front = new Front();

  front.collect(drew('one ', 'two '), 0);
  front.collect(drew('one ', 'two ', 'three ', 'four '), 100);
  assert.equal(front.step(100), true);

  // The page drew the answer again with more in it: new nodes, same front.
  const again = drew('one ', 'two ', 'three ', 'four ', 'five ');

  front.collect(again, 100);
  assert.equal(front.step(100), true);
  assert.deepEqual(said(again), ['one ', 'two ', '', '', '']);
});

test('a rewrite that brought nothing new leaves the front where it stood', () => {
  const front = new Front();

  front.collect(drew('one ', 'two '), 0);
  front.collect(drew('one ', 'two ', 'three'), 100);

  // The same text drawn again for another reason measures no new span: the
  // front is still the stream's, and the nodes are held back as they were.
  const again = drew('one ', 'two ', 'three');

  front.collect(again, 150);
  assert.equal(front.shown(150), 10, 'half of the five it owes, over the span there was');
  assert.equal(front.step(150), true);
  assert.deepEqual(said(again), ['one ', 'two ', 'th']);
});

test('a front is arriving until a gap of its own stream has gone by', () => {
  const front = new Front();

  // The first observation has no gap in front of it: there is no rhythm to
  // hold anything against, and what came is whole.
  front.collect(drew('one '), 0);
  assert.equal(front.arriving(0), false);

  front.collect(drew('one ', 'two '), 100);

  // Four units over the hundred the stream took: the front has them to show,
  // and it is arriving a hundred more past the moment it catches up.
  assert.equal(front.arriving(100), true, 'four units still to show');
  assert.equal(front.arriving(200), true, 'caught up, and the stream one gap silent');
  assert.equal(front.arriving(201), false, 'a stream a gap behind has stopped');
  assert.equal(front.step(200), false, 'and the words themselves are whole by then');
});

test('restoring an answer that never moved is nothing', () => {
  const front = new Front();
  const nodes = drew('whole', ' already');

  front.collect(nodes, 0);
  front.step(0);
  front.restore();

  assert.deepEqual(said(nodes), ['whole', ' already']);
});
