// A session's stored files as `blob:` addresses: in plain Node, no browser.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { Objects, objectPath } from '../site/objects.mjs';

const SHA = 'ab'.repeat(32);

/** A server that answers `found` paths, and the requests it was asked. */
function server(found) {
  const asked = [];
  const made = [];
  const revoked = [];

  const request = async (url) => {
    asked.push(url.href);
    const ok = found.has(url.pathname);

    return { ok, blob: async () => ({ from: url.pathname }) };
  };
  const blobs = {
    createObjectURL: (blob) => {
      const address = `blob:${made.length}:${blob.from}`;
      made.push(address);
      return address;
    },
    revokeObjectURL: (address) => revoked.push(address),
  };
  const url = (path) => new URL(path, 'https://h.test/k/');

  return { asked, made, revoked, request, blobs, url };
}

test('a child session names its own store, segment by segment', () => {
  assert.equal(objectPath('7k2m0q1a', SHA), `object/7k2m0q1a/${SHA}`);
  assert.equal(objectPath('7k2m0q1a/fix tests', SHA), `object/7k2m0q1a/fix%20tests/${SHA}`);
});

test('a file is fetched once while held, under the page\'s directory', async () => {
  const path = `/k/object/s1/${SHA}`;
  const peer = server(new Set([path]));
  const objects = new Objects(peer);

  const first = await objects.address('s1', SHA);
  const again = await objects.address('s1', SHA);

  assert.equal(first, `blob:0:${path}`);
  assert.equal(again, first);
  assert.deepEqual(peer.asked, [`https://h.test${path}`]);
});

test('a file the server lacks is null, and asked again next time', async () => {
  const peer = server(new Set());
  const objects = new Objects(peer);

  assert.equal(await objects.address('s1', SHA), null);
  assert.equal(await objects.address('s1', SHA), null);
  assert.equal(peer.asked.length, 2);
  assert.equal(peer.made.length, 0);
});

test('past the bound the oldest goes, and its address is revoked', async () => {
  const shas = ['01', '02', '03'].map((byte) => byte.repeat(32));
  const peer = server(new Set(shas.map((sha) => `/k/object/s1/${sha}`)));
  const objects = new Objects({ ...peer, most: 2 });

  const first = await objects.address('s1', shas[0]);
  await objects.address('s1', shas[1]);
  // Asking for the first again makes the second the oldest.
  await objects.address('s1', shas[0]);
  await objects.address('s1', shas[2]);
  await Promise.resolve();

  assert.equal(objects.held.size, 2);
  assert.deepEqual(peer.revoked, [`blob:1:/k/object/s1/${shas[1]}`]);
  assert.equal(await objects.address('s1', shas[0]), first);

  objects.clear();
  await Promise.resolve();
  assert.equal(objects.held.size, 0);
  assert.equal(peer.revoked.length, 3);
});
