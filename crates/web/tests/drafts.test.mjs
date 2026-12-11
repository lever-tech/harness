// What a prompt handed back to a draft becomes, in plain Node: no packages,
// no browser, no daemon.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { giveBack } from '../site/drafts.mjs';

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
