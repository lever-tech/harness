// What a fold says under the head its row drew: in plain Node, no browser.
//
// A page's summary is one line however narrow the page is, so a head too long
// for it ends in an ellipsis nothing opens. The fold under it is the one place
// that head is read whole, and the owner's detail says the request already
// where the row that cut the head was the terminal's.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

// The transcript reads the page's motion preference as it loads; nothing of
// what a fold says needs one.
globalThis.matchMedia = () => ({ matches: false });

const { foldText } = await import('../site/views/transcript.mjs');

/** A head whose request runs past the row a page draws it in. */
const HEAD = 'db select * from the-table-whose-name-also-runs-past-the-row';

test('a row that holds its head says nothing under it', () => {
  assert.equal(foldText(HEAD, '', false), '');
  assert.equal(foldText(HEAD, 'model saw this', false), 'model saw this');
});

test('a head the row cut is read whole above what the fold holds', () => {
  assert.equal(foldText(HEAD, '', true), HEAD);
  assert.equal(foldText(HEAD, 'model saw this', true), `${HEAD}\nmodel saw this`);
});

test('a detail that carries the request already is not said twice', () => {
  const carried = `outside workspace\nrequest · ${HEAD}\nmodel saw this`;

  assert.equal(foldText(HEAD, carried, true), carried);

  // The words stand on a line of their own: a line that merely holds them is
  // no request the owner carried.
  const inline = `model saw request · ${HEAD}`;

  assert.equal(foldText(HEAD, inline, true), `${HEAD}\n${inline}`);
});
