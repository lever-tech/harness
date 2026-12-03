// Which server a page talks to, and with what: in plain Node, no browser.
//
// The page a server serves is same-origin and carries a cookie; a page an app
// loads from its own bundle is neither, and carries a bearer instead.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { Link, address } from '../site/link.mjs';

/** A place and a history to boot in, as a browser has: the address a page was
 *  opened at, and the one it is left at. */
function place(href, { storage = {} } = {}) {
  const kept = new Map(Object.entries(storage));
  const navigated = [];

  globalThis.location = { href, origin: new URL(href).origin, pathname: new URL(href).pathname, search: '', hash: '' };
  globalThis.history = {
    state: null,
    replaceState: (_state, _title, url) => {
      navigated.push(url);
      globalThis.location.href = new URL(url, href).href;
    },
  };

  return {
    navigated,
    storage: {
      get: (key) => kept.get(key) ?? null,
      set: (key, value) => kept.set(key, value),
      remove: (key) => kept.delete(key),
    },
  };
}

/** A `fetch` that says what it was asked and answers with nothing. */
function asked() {
  const calls = [];

  return {
    calls,
    fetch: async (input, init) => {
      calls.push({ url: String(input), init });

      return { ok: true, status: 200, text: async () => '' };
    },
  };
}

test('a page served by its own server asks it as itself, with nothing added', async () => {
  place('https://lh.example.com/k/');
  const real = asked();
  const link = Link.boot({ fetch: real.fetch });

  assert.equal(link.sameOrigin(), true);
  assert.equal(link.base.href, 'https://lh.example.com/k/');
  assert.equal(link.url('api/preferences').href, 'https://lh.example.com/k/api/preferences');
  assert.equal(link.url('up/abc').href, 'https://lh.example.com/k/up/abc');

  // The caller's `init` is the caller's: the transport's own credentials and
  // headers reach the server exactly as they were written.
  await link.request('https://lh.example.com/k/down/abc', { credentials: 'same-origin', headers: { accept: 'text/event-stream' } });
  assert.equal(real.calls.length, 1);
  assert.equal(real.calls[0].init.credentials, 'same-origin');
  assert.equal(real.calls[0].init.headers.accept, 'text/event-stream');
  assert.equal(real.calls[0].init.headers.authorization, undefined);
});

test('the page\'s own fetch is called as the global it belongs to', async () => {
  place('https://lh.example.com/k/');

  const real = globalThis.fetch;
  const calls = [];

  // A browser's `fetch` refuses any receiver but its own global, which is why
  // a link that keeps it as a field and calls it as a method of itself makes
  // no request at all.
  globalThis.fetch = function (input, init) {
    if (this !== globalThis) throw new TypeError("Failed to execute 'fetch' on 'Window': Illegal invocation");

    calls.push({ url: String(input), init });

    return Promise.resolve({ ok: true, status: 200 });
  };

  try {
    const link = Link.boot();

    await link.request('https://lh.example.com/k/down/abc', { headers: { accept: 'text/event-stream' } });

    assert.equal(calls.length, 1);
    assert.equal(calls[0].url, 'https://lh.example.com/k/down/abc');
  } finally {
    globalThis.fetch = real;
  }
});

test('an app pointed at another server carries a bearer and no cookie', async () => {
  place('tauri://localhost/');
  const base = address('https://lh.example.com/workspace/');
  const token = 'id.secret';
  const real = asked();
  const link = new Link({ base, token, fetch: real.fetch });

  assert.equal(link.sameOrigin(), false);
  assert.equal(link.url('down/abc').href, 'https://lh.example.com/workspace/down/abc');

  await link.request(link.url('down/abc'), { credentials: 'same-origin', headers: { accept: 'text/event-stream' } });
  assert.equal(real.calls.length, 1);
  assert.equal(real.calls[0].init.credentials, 'omit');
  assert.equal(real.calls[0].init.headers.get('authorization'), `bearer ${token}`);
  assert.equal(real.calls[0].init.headers.get('accept'), 'text/event-stream');
});

test('another server with no token is refused before the request, never after', async () => {
  place('tauri://localhost/');
  const real = asked();
  const link = new Link({ base: address('https://lh.example.com/'), fetch: real.fetch });

  assert.throws(() => link.request('https://lh.example.com/down/abc', {}), /no token/);
  assert.equal(real.calls.length, 0, 'nothing was sent');
});

test('a server named in the address is honoured once and then erased', async () => {
  const world = place('https://lh.example.com/?server=https%3A%2F%2Fother.example%2Fk%2F&pair=CODE', {
    storage: { 'lh.link.v1:https://other.example': 'kept.secret' },
  });
  const link = Link.boot({ storage: world.storage, fetch: async () => ({}) });

  assert.equal(link.base.href, 'https://other.example/k/');
  assert.equal(link.token, 'kept.secret', 'the token of that server, and no other');
  assert.equal(world.navigated.length, 1, 'the address bar is cleaned');
  assert.equal(world.navigated[0], '/', 'of the server name and the code');
});

test('a server that is no http address is refused and the page stays where it is', async () => {
  for (const wrong of ['javascript:alert(1)', 'data:text/html,x', 'file:///etc/passwd', 'not a url']) {
    const world = place(`https://lh.example.com/k/?server=${encodeURIComponent(wrong)}`);
    const link = Link.boot({ storage: world.storage, fetch: async () => ({}) });

    assert.equal(link.base.href, 'https://lh.example.com/k/', wrong);
  }

  // And the check itself is the one thing every navigation goes through.
  assert.equal(address('javascript:alert(1)'), null);
  assert.equal(address('file:///etc/passwd'), null);
  assert.equal(address('https://h/p').href, 'https://h/p');
  assert.equal(address('http://h:1/').href, 'http://h:1/');
});

test('a base without its last slash is a directory all the same', async () => {
  place('https://lh.example.com/');
  const link = new Link({ base: new URL('https://h.example/workspace'), fetch: async () => ({}) });

  assert.equal(link.base.href, 'https://h.example/workspace/');
  assert.equal(link.url('api/preferences').href, 'https://h.example/workspace/api/preferences');
  assert.equal(link.url('/absolute').href, 'https://h.example/absolute');
});
