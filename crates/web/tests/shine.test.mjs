// The light of work still going and where it stands: in plain Node, no
// browser, no daemon, no clock.
//
// A thought's head is the first line of what the session is thinking, drawn up
// to the front of it a character at a time on the pace of the reply itself. The
// light is held at that front while the words are still being written, and once
// they are whole — or the row cuts them — it lets go and goes on from the cell
// it stood on rather than from wherever a clock shared with other rows has it.
// It never goes back to a front it has let go of.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

// The transcript reads the page's motion preference as it loads; nothing of
// where a light stands needs one.
globalThis.matchMedia = () => ({ matches: false });

const { lightAt, shineFrom } = await import('../site/views/transcript.mjs');

test('a thought whose words are still being written holds the light at the front', () => {
  assert.equal(lightAt({ kind: 'thought', writing: true, cut: false, at: null }), 'front');
  assert.equal(lightAt({ kind: 'thought', writing: true, cut: false, at: 'front' }), 'front');
});

test('no other row is held, and a row that cuts its words is not either', () => {
  // A call's head says what the call is, whole, the moment the log knows it.
  assert.equal(lightAt({ kind: 'call', writing: false, cut: false, at: null }), 'sweep');
  assert.equal(lightAt({ kind: 'answer', writing: false, cut: false, at: null }), 'sweep');

  // The words run past the row they are drawn in: there is no front of them a
  // person can see, so the light crosses what the row holds.
  assert.equal(lightAt({ kind: 'thought', writing: true, cut: true, at: 'front' }), 'sweep');
});

test('a light lets go of the front once the words are whole, and never goes back', () => {
  assert.equal(lightAt({ kind: 'thought', writing: false, cut: false, at: 'front' }), 'sweep');

  // The words come again — a stream that paused and went on, a fold opened
  // over the same block — and the light goes on sweeping the row: a front let
  // go of is no front again.
  assert.equal(lightAt({ kind: 'thought', writing: true, cut: false, at: 'sweep' }), 'sweep');
});

test('a sweep that let go of a front starts under the last cell of the words', () => {
  // The tile is 48ch and its crown stands at its middle, 24ch in: a light that
  // begins a tile's half and one cell before the width the head was drawn in
  // has its crown on the last of the words, and goes on from there at a cell a
  // frame.
  assert.equal(shineFrom(320), 'calc(320px - 25ch)');

  // A light that never held a front starts a tile before the row, and comes in
  // from the left of it.
  assert.equal(shineFrom(null), '-48ch');
  assert.equal(shineFrom(0), '-48ch');
});
