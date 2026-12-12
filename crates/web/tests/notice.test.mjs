// The status slot's word: how long a notice stands, that another saying starts
// its time again, and what is left once it is up. The slot is taken without
// its DOM — the page hands it the time and the state's notice — so this is the
// page's own accounting of a word, with no browser and no timer.
import assert from 'node:assert/strict';
import { test } from 'node:test';

const { Slot } = await import('../site/notice.mjs');

/** A notice the coordinator could have said, at `id`. */
const said = (text, severity = 'info', id = 1, in_ms = 3_000) => ({ text, severity, id, in_ms });

test('a notice stands for the time it was given, and no longer', () => {
  const slot = new Slot();
  const notice = said('cache warmed');

  assert.deepEqual(slot.said(notice, 0), notice, 'it is said at once');
  assert.deepEqual(slot.said(notice, 2_999), notice, 'and stands a moment short of its time');
  assert.equal(slot.said(notice, 3_000), null, 'and is gone at it');
  assert.equal(slot.said(notice, 9_000), null, 'and does not come back');
});

test('what the state says again while it stands starts nothing again', () => {
  const slot = new Slot();
  const notice = said('not sent: nothing was written', 'problem');

  slot.said(notice, 100);
  // A later state carries the same saying: the page has read it once already.
  assert.deepEqual(slot.said(notice, 2_000), notice);
  assert.equal(slot.said(notice, 3_100), null, 'the time counted from the first word');
});

test('another saying replaces the one standing and restarts the time', () => {
  const slot = new Slot();
  const first = said('not sent: the session is gone', 'problem', 7);

  slot.said(first, 0);
  const second = said('cache warmed', 'info', 8);

  assert.deepEqual(slot.said(second, 2_900), second, 'the new word stands');
  assert.equal(slot.said(second, 3_000), second, 'on its own time');
  assert.equal(slot.said(second, 5_900), null);
});

test('the same words said again are another saying', () => {
  const slot = new Slot();
  const once = said('no other session was shown yet', 'info', 4);

  slot.said(once, 0);
  const again = said('no other session was shown yet', 'info', 5);

  assert.deepEqual(slot.said(again, 2_500), again, 'the second saying starts again');
  assert.equal(slot.said(again, 5_500), null);
});

test('nothing said is nothing to show, and a notice said twice over stands once', () => {
  const slot = new Slot();

  assert.equal(slot.said(null, 0), null);
  assert.equal(slot.said(undefined, 5), null);

  const notice = said('going back…');

  slot.said(notice, 10);
  assert.equal(slot.said(null, 20), null, 'the coordinator put it away');
  assert.deepEqual(slot.said(notice, 30), notice, 'and it was said again, so it stands again');
});

test('a notice given no time of its own stands until another takes its place', () => {
  const slot = new Slot();
  const notice = { text: 'the page could not read a line from the owner', severity: 'problem', id: 3 };

  assert.deepEqual(slot.said(notice, 0), notice);
  assert.deepEqual(slot.said(notice, 60_000), notice, 'nothing stated when it ends');
  assert.equal(slot.due(60_000), null, 'and the page arms no timer for it');
});

test('the instant a word is up is the state\'s to name, once', () => {
  const slot = new Slot();
  const notice = said('not sent: nothing was written', 'problem', 2, 3_000);

  assert.equal(slot.due(0), null, 'nothing stands before anything is said');

  slot.said(notice, 100);

  assert.equal(slot.due(100), 3_100, 'the word said at 100 is up at 3 100');
  assert.equal(slot.due(3_099), 3_100, 'and the instant does not move under a reading');
  assert.equal(slot.due(3_100), null, 'and there is none once it is up');
  assert.equal(slot.due(4_000), null);
});
