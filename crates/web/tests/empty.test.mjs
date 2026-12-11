// What a session that has said nothing is drawn as, in plain Node: the mark
// takes the pane only where the owner says the log holds no turn and the page
// has nothing to draw.
//
// A queued prompt is a block before any turn has begun, and a window whose
// records have not arrived draws nothing while the log holds plenty: neither
// is a session that has said nothing, and a pane hidden for one is a pane
// hidden over a conversation.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

// The transcript reads the page's motion preference as it loads; nothing of
// what the mark is drawn from needs one.
globalThis.matchMedia = () => ({ matches: false });

const { saysNothing } = await import('../site/views/transcript.mjs');

const block = { id: '2:user', kind: 'you' };

test('a session that has said nothing is the mark', () => {
  assert.equal(saysNothing({ ready: true, older: false, blank: true }, []), true);
});

test('a queued prompt is drawn before any turn, and the pane stays', () => {
  assert.equal(saysNothing({ ready: true, older: false, blank: true }, [block]), false);
});

test('a window whose records are still to come is no mark', () => {
  assert.equal(saysNothing({ ready: true, older: true, blank: false }, []), false);
});

test('a session that has said something is no mark', () => {
  assert.equal(saysNothing({ ready: true, older: false, blank: false }, [block]), false);
});

test('a page the owner has not answered for yet is no mark', () => {
  assert.equal(saysNothing({ ready: false, older: false, blank: false }, []), false);
  assert.equal(saysNothing(undefined, []), false);
});
