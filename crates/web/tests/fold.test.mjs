// What a fold says under the head its row drew, and what a row says of it: in
// plain Node, no browser.
//
// A page's summary is one line however narrow the page is, so a head too long
// for it ends in an ellipsis nothing opens. The fold under it is the one place
// that head is read whole — unless the owner's own detail already carries the
// request, which the owner says of the text it sent, and the page never reads
// those words to guess it.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

// The transcript reads the page's motion preference as it loads; nothing of
// what a fold says needs one.
globalThis.matchMedia = () => ({ matches: false });

const { foldText, rowCut, rowDue } = await import('../site/views/transcript.mjs');

/** A head whose request runs past the row a page draws it in. */
const HEAD = 'db select * from the-table-whose-name-also-runs-past-the-row';

test('a row that holds its head says nothing under it', () => {
  assert.equal(foldText(HEAD, '', false, false), '');
  assert.equal(foldText(HEAD, 'model saw this', false, false), 'model saw this');
});

test('a head the row cut is read whole above what the fold holds', () => {
  assert.equal(foldText(HEAD, '', true, false), HEAD);
  assert.equal(foldText(HEAD, 'model saw this', true, false), `${HEAD}\nmodel saw this`);
});

test('a detail the owner says carries the request is not said twice', () => {
  const text = 'outside workspace\nrequest · db select * from t\nmodel saw this';

  assert.equal(foldText(HEAD, text, true, true), text);
  // The owner says it of the text it sent: the words in a detail are no
  // evidence either way.
  assert.equal(foldText(HEAD, text, true, false), `${HEAD}\n${text}`);
});

test('a row no page measures leaves its fold as it was', () => {
  const closed = { isConnected: true, clientWidth: 0, scrollWidth: 0 };
  const gone = { isConnected: false, clientWidth: 40, scrollWidth: 90 };

  assert.equal(rowCut(closed), null);
  assert.equal(rowCut(gone), null);
});

test('a measured row says its width and what it cuts', () => {
  const wide = { isConnected: true, clientWidth: 40, scrollWidth: 90 };
  const held = { isConnected: true, clientWidth: 40, scrollWidth: 40 };

  assert.deepEqual(rowCut(wide), { width: 40, cut: true });
  assert.deepEqual(rowCut(held), { width: 40, cut: false });
});

test('a row no page measures asks nothing again, and a wider one asks once', () => {
  const unread = { foldDue: true, cutWidth: 40 };
  const same = { width: 40, cut: false };
  const other = { width: 30, cut: true };

  // Inside a fold that is closed, or out of the page: the fold stops asking.
  assert.equal(rowDue(unread, null), false);
  // A head or text that changed asks; so does a width no row was read at.
  assert.equal(rowDue({ foldDue: true, cutWidth: 40 }, same), true);
  assert.equal(rowDue({ foldDue: false, cutWidth: 30 }, same), true);
  assert.equal(rowDue({ foldDue: false, cutWidth: null }, other), true);
  // Nothing changed: nothing is read.
  assert.equal(rowDue({ foldDue: false, cutWidth: 40 }, same), false);
});
