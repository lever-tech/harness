// What a prompt handed back to a draft becomes, in plain Node: no packages,
// no browser, no daemon.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { giveBack, makeOpening, Visits, NEW_SESSION } from '../site/drafts.mjs';

const fakeStorage = () => ({ getItem: () => null, setItem: () => {}, removeItem: () => {} });

test('a prompt given back to an empty draft is the draft', () => {
  assert.deepEqual(giveBack('', 'one', 'rewound'), { draft: 'one', added: false });
  assert.deepEqual(giveBack('  \n ', 'one', 'not sent'), { draft: 'one', added: false });
});

test('text given back unsent follows what is written, below a blank line', () => {
  for (const why of ['withdrawn', 'not sent']) {
    assert.deepEqual(giveBack('kept', 'one', why), {
      draft: 'kept\n\none',
      added: true,
    });
  }
});

test('a prompt the owner recalls is in recall where a draft is begun', () => {
  // Held by the recall the owner last sent: the draft begun is not touched.
  assert.equal(giveBack('kept', 'one', 'rewound', true), null);

  // Past that window it is nowhere else, so it follows what is written.
  assert.deepEqual(giveBack('kept', 'one', 'rewound', false), {
    draft: 'kept\n\none',
    added: true,
  });
});

test('a session the roster has not caught up with is not forgotten', () => {
  // A session made a moment ago: the page was told of it, the list of what
  // to return to has not caught up, and the text typed for it is the page's
  // alone until its save comes back.
  const visits = new Visits('k', fakeStorage());

  visits.touch('made').draft = 'A single handheld prompt';
  visits.touch('gone').draft = '';
  visits.touch('there').draft = '';

  visits.tidy(['there']);

  assert.equal(visits.get('made')?.draft, 'A single handheld prompt', 'kept');
  assert.equal(visits.get('there') !== null, true, 'listed');
  assert.equal(visits.get('gone'), null, 'nothing of it left to keep');

  // The session on screen stays even where nothing is typed for it.
  visits.touch(NEW_SESSION);
  visits.tidy(['there'], 'there');
  assert.equal(visits.get('there') !== null, true, 'a session on screen is not forgotten');

  // What the owner holds, and what the roster no longer lists, goes.
  const settled = visits.touch('settled');

  settled.draft = '';
  settled.saved = '';
  visits.tidy(['there'], 'there');
  assert.equal(visits.get('settled'), null);
});

test('the first session a page is told of while making one is the one it made', () => {
  const making = { phase: 'making' };

  // An answer that brings the selection is the made session, whatever it was
  // before: the page asked for one session, and this is it.
  assert.deepEqual(makeOpening(making, 'made', false), { phase: 'made', session: 'made' });
  assert.deepEqual(makeOpening(making, 'made', true), { phase: 'made', session: 'made' });

  // No session and the owner still making it: nothing has moved.
  assert.deepEqual(makeOpening(making, null, true), making);

  // No session and the owner done making: nothing was made, and the draft
  // stays the person's.
  assert.equal(makeOpening(making, null, false), null);

  // A session already made keeps it.
  const made = { phase: 'made', session: 'made' };

  assert.deepEqual(makeOpening(made, 'made', true), made);
  assert.equal(makeOpening(null, 'made', true), null);
});
