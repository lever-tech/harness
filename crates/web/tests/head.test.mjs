// The head of a fold, drawn as far as the reveal has written it: in plain Node,
// no browser, no daemon. A text node here is anything with a `data` the reveal
// can hold back and put back, which is all a text node is.
//
// The head of a thought is its label and the first line of what the session is
// thinking, and only the words are written a character at a time — the label
// stands whole, as the terminal draws it. What the reveal reads is what the
// page just wrote: a frame in between holds a prefix of the words, and reading
// that would take the prefix for all there is of them and keep it.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

// The transcript reads the page's motion preference as it loads; nothing here
// paints, so nothing of it is asked.
globalThis.matchMedia = () => ({ matches: false });

const { TranscriptView, headParts } = await import('../site/views/transcript.mjs');

/** A node as the page writes one: setting `textContent` makes one text node of
 *  it, which is the node the reveal reads, holds back and puts back whole. */
function box() {
  let node = null;

  return {
    get textContent() {
      return node === null ? '' : node.data;
    },
    set textContent(value) {
      node = value === '' ? null : { data: value };
    },
    get firstChild() {
      return node;
    },
  };
}

/** One fold's entry, and the frame that steps its head: a page in two nodes. */
function drawn() {
  const view = Object.assign(Object.create(TranscriptView.prototype), {
    revealing: new Set(),
    scheduleFolds() {},
    keepTail() {},
    // The page's frame, for the one head this fake entry has: `stepReveals`
    // steps the heads of every row it holds, and this page holds one.
    stepReveals(now) {
      for (const entry of this.revealing) entry.headReveal?.step(now);
    },
  });
  const entry = {
    headLabel: box(),
    headWords: box(),
    headReveal: null,
    headText: null,
    lastHead: null,
    foldDue: false,
  };

  return { view, entry };
}

/** The page drawing a head, as `paintBlock` draws it: both parts, whole. */
function paintHead(entry, head) {
  entry.headText = headParts(head);

  if (entry.lastHead === head) return;

  entry.lastHead = head;
  entry.foldDue = true;
  entry.headLabel.textContent = entry.headText.label;
  entry.headWords.textContent = entry.headText.words;
}

/** The head as a person reads it, as one line: the label and the words drawn. */
function reads(entry) {
  return entry.headLabel.textContent + entry.headWords.textContent;
}

let clock = 0;
const real = performance.now;

test.before(() => {
  performance.now = () => clock;
});
test.after(() => {
  performance.now = real;
});

test('the head of a fold is its label and the words it shows, and nothing else', () => {
  assert.deepEqual(headParts('thinking · first line'), {
    label: 'thinking · ',
    words: 'first line',
  });
  // No words yet, and no join: the label alone.
  assert.deepEqual(headParts('thinking'), { label: 'thinking', words: '' });
  // A first line that says a join of its own: the label is the head's, and the
  // words are everything after it, join and all.
  assert.deepEqual(headParts('call · a · b'), { label: 'call · ', words: 'a · b' });
});

test('only the words are written a character at a time, the label whole', () => {
  const { view, entry } = drawn();

  clock = 1_000;
  paintHead(entry, 'thinking · one two three');
  view.revealHead(entry, true);

  // The first observation of a stream says nothing about its speed: what has
  // arrived is shown whole.
  assert.equal(reads(entry), 'thinking · one two three');

  // The next lump arrives a beat later: the words are written up to the front
  // of them, and the label is not written at all.
  clock = 1_100;
  paintHead(entry, 'thinking · one two three four');
  view.revealHead(entry, true);
  entry.headReveal.step(clock);

  assert.equal(entry.headLabel.textContent, 'thinking · ');
  assert.ok(reads(entry).length < 'thinking · one two three four'.length);
  assert.ok(reads(entry).startsWith('thinking · one two'));
});

test('a head whose words did not change is read whole, not as a frame left it', () => {
  const { view, entry } = drawn();

  clock = 1_000;
  paintHead(entry, 'thinking · one two three');
  view.revealHead(entry, true);

  clock = 1_100;
  paintHead(entry, 'thinking · one two three four');
  view.revealHead(entry, true);
  // A frame in between: what stands in the node is a prefix of the words.
  assert.ok(entry.headWords.textContent.length < 'one two three four'.length);

  // The stream says more, but not of the first line — a blank delta, a line
  // that has ended — so the head is the same one, drawn on the pass before.
  clock = 1_200;
  view.revealHead(entry, true);

  // And the words are whole again under it.
  assert.equal(entry.headWords.textContent, 'one two three four');

  // When they stop being written the head stands as the owner wrote it: the
  // reveal puts back what it read, and what it read was the whole of them.
  view.revealHead(entry, false);

  assert.equal(reads(entry), 'thinking · one two three four');
});

test('a head cut by its row is put back whole once its words are whole', () => {
  const { view, entry } = drawn();

  clock = 2_000;
  paintHead(entry, 'thinking · a longer first line than the row holds');
  view.revealHead(entry, true);

  clock = 2_100;
  view.revealHead(entry, false);

  assert.equal(reads(entry), 'thinking · a longer first line than the row holds');
  assert.equal(entry.headReveal, null);
});
