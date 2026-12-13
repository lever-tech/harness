// Which server a page talks to, and with what: in plain Node, no browser.
//
// The page a server serves is same-origin and carries a cookie; a page an app
// loads from its own bundle is neither, and carries a bearer instead.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import { Link, address, pairing as handed } from '../site/link.mjs';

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
      keys: () => [...kept.keys()],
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

test('a server on this machine is asked with the key its own address carries', async () => {
  // The app's bundle, opened on the server it started: the `?server=` is a
  // loopback address whose whole path is the key `lh serve` admits by.
  const key = 'ztPGuRpaYE--g9ltYsigQvOYuUy2I_MmqqvXr94d9Xw';
  const world = place(`tauri://localhost/index.html?server=${encodeURIComponent(`http://127.0.0.1:44935/${key}/`)}`);
  const real = asked();
  const link = Link.boot({ storage: world.storage, fetch: real.fetch });

  assert.equal(link.base.href, `http://127.0.0.1:44935/${key}/`);
  assert.equal(link.token, null, 'a key is no bearer');
  assert.equal(link.sameOrigin(), false, 'the app is no server of its own');
  assert.equal(link.keyed, true);

  await link.request(link.url('down/abc'), { headers: { accept: 'text/event-stream' } });

  assert.equal(real.calls.length, 1);
  assert.equal(real.calls[0].url, `http://127.0.0.1:44935/${key}/down/abc`);
  assert.equal(real.calls[0].init.headers.authorization, undefined, 'the path is the credential');
});

test('a path that is no key is no credential', async () => {
  const real = asked();
  const long = 'a'.repeat(32);

  for (const base of [
    'https://lh.example.com/workspace/',
    'https://lh.example.com/k/',
    `http://127.0.0.1:44935/${'a'.repeat(31)}/`,
    `http://127.0.0.1:44935/${long}/x/`,
  ]) {
    place('tauri://localhost/');
    const link = new Link({ base: address(base), fetch: real.fetch });

    assert.equal(link.keyed, false, base);
    assert.throws(() => link.request(`${base}down/abc`, {}), /no token/, base);
  }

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

/** A `fetch` that answers one pairing with `token`, and says what it was asked. */
function pairing(token, { ok = true, status = 200 } = {}) {
  const calls = [];

  return {
    calls,
    fetch: async (input, init) => {
      calls.push({ url: String(input), init });

      return { ok, status, json: async () => (token === null ? {} : { token, server_url: '/k/', label: 'app' }) };
    },
  };
}

test('a code an app was opened with is spent for a bearer the next page keeps', async () => {
  const world = place('https://lh.example.com/?server=https%3A%2F%2Fother.example%2Fk%2F&pair=CODE');
  const app = pairing('id.secret');
  const link = Link.boot({ storage: world.storage, fetch: app.fetch });

  // The page the app bundles is no server of its own, and it holds no token
  // yet: the code is the whole of what it was given.
  assert.equal(link.sameOrigin(), false);
  assert.equal(link.token, null);
  assert.equal(link.pending, 'CODE');
  assert.equal(world.navigated[0], '/', 'the code is not left in the address bar');

  await link.pair();

  assert.equal(app.calls.length, 1);
  assert.equal(app.calls[0].url, 'https://other.example/k/pair/CODE');
  assert.equal(app.calls[0].init.headers.accept, 'application/json', 'an app asks for JSON, a browser for a page');
  assert.equal(app.calls[0].init.credentials, 'omit', 'a code is spent with no cookie');
  assert.equal(app.calls[0].init.redirect, 'error');

  assert.equal(link.token, 'id.secret');
  assert.equal(link.pending, null, 'one code is one trade');

  // Kept for that address and no other, so the next page asks with the bearer
  // already, and pairing again is what a person does on purpose.
  assert.equal(world.storage.get('lh.link.v1:https://other.example'), 'id.secret');

  const next = Link.boot({
    href: 'https://lh.example.com/?server=https%3A%2F%2Fother.example%2Fk%2F',
    storage: world.storage,
    fetch: app.fetch,
  });

  assert.equal(next.base.href, 'https://other.example/k/');
  assert.equal(next.token, 'id.secret', 'the token outlives the page it was paired in');
  assert.equal(next.pending, null);

  // Every request after carries it, and no cookie: one server never asks with
  // the credential of another.
  await next.request(next.url('down/abc'), {});

  assert.equal(app.calls.length, 2);
  assert.equal(app.calls[1].init.credentials, 'omit');
  assert.equal(app.calls[1].init.headers.get('authorization'), 'bearer id.secret');
});

test('a pairing that is refused says so once and keeps no token', async () => {
  const world = place('https://lh.example.com/?server=https%3A%2F%2Fother.example%2F&pair=SPENT');
  const app = pairing(null, { ok: false, status: 404 });
  const link = Link.boot({ storage: world.storage, fetch: app.fetch });

  await assert.rejects(() => link.pair(), /pairing refused \(404\)/);

  assert.equal(app.calls.length, 1, 'a spent code is not worth another request');
  assert.equal(link.token, null);
  assert.equal(link.pending, null);
  assert.equal(world.storage.get('lh.link.v1:https://other.example'), null);

  // And a page opened with no code at all has nothing to spend.
  const bare = Link.boot({ href: 'https://lh.example.com/', storage: world.storage, fetch: app.fetch });

  await assert.rejects(() => bare.pair(), /no pair code/);
  assert.equal(app.calls.length, 1);
});

test('a token is kept for the address it was paired with, and no other', async () => {
  const world = place('https://lh.example.com/');
  const app = pairing('id.one');
  const one = new Link({ base: address('https://one.example/'), storage: world.storage, fetch: app.fetch });
  const two = new Link({ base: address('https://two.example/'), storage: world.storage, fetch: app.fetch });

  one.keep('id.one');

  assert.equal(world.storage.get('lh.link.v1:https://one.example'), 'id.one');
  assert.equal(world.storage.get('lh.link.v1:https://two.example'), null);
  assert.equal(two.token, null);
  assert.throws(() => two.request('https://two.example/down/a', {}), /no token/);
});

test('a credential that cannot be written down says so rather than looking kept', () => {
  place('https://lh.example.com/');
  const refusing = {
    get: () => null,
    set: () => {
      throw new Error('QuotaExceededError');
    },
    remove: () => {},
  };
  const link = new Link({ base: address('https://other.example/'), storage: refusing, fetch: async () => ({}) });

  assert.throws(() => link.keep('id.secret'), /nowhere to keep the credential/);
});

test('saved servers enumerate stored paths, tolerate legacy tokens, and forget cleanly', () => {
  const world = place('tauri://localhost/', {
    storage: {
      'lh.link.v1:https://legacy.example': 'id.legacy',
      'lh.link.v1:probe': '1',
      'lh.link.v1:javascript:alert(1)': 'bad',
    },
  });
  const mounted = new Link({
    base: address('https://alpha.example/workspace/'),
    storage: world.storage,
    fetch: async () => ({}),
  });

  mounted.keep('id.alpha');

  assert.deepEqual(mounted.saved(), [
    {
      origin: 'https://alpha.example',
      base: 'https://alpha.example/workspace/',
      host: 'alpha.example',
      path: '/workspace/',
      active: true,
    },
    {
      origin: 'https://legacy.example',
      base: 'https://legacy.example/',
      host: 'legacy.example',
      path: '/',
      active: false,
    },
  ]);

  mounted.forget('https://legacy.example');
  assert.equal(mounted.saved().length, 1);
  assert.equal(world.storage.get('lh.link.v1:https://legacy.example'), null);

  mounted.forget('https://alpha.example');
  assert.equal(mounted.token, null);
  assert.equal(mounted.saved().length, 0);
});

test('switching target strips stale pair/hash and draftsKey isolates cross-origin servers', () => {
  place('tauri://localhost/index.html?pair=OLD#s1');
  assert.equal(
    Link.target('tauri://localhost/index.html?pair=OLD#s1', 'https://other.example/k'),
    '/index.html?server=https%3A%2F%2Fother.example%2Fk%2F',
  );
  assert.equal(Link.target('tauri://localhost/', 'javascript:alert(1)'), null);

  const remote = new Link({ base: address('https://other.example/k/'), fetch: async () => ({}) });
  assert.equal(remote.newDraftKey('/'), 'lh.new-draft.v1:https://other.example/k/');

  place('https://other.example/k/');
  const own = new Link({ base: address('https://other.example/k/'), fetch: async () => ({}) });
  assert.equal(own.newDraftKey('/k/'), 'lh.new-draft.v1:/k/');
});

test('what a person hands an app is read as a server and a code', () => {
  const read = (text) => {
    const got = handed(text);

    return got === null ? null : { server: got.server.href, code: got.code };
  };

  // The address `lh serve --public-url` prints under its QR code.
  assert.deepEqual(read('https://lh.example.com/workspace/pair/AbC-_9'), {
    server: 'https://lh.example.com/workspace/',
    code: 'AbC-_9',
  });
  assert.deepEqual(read('  https://lh.example.com/pair/X\n'), { server: 'https://lh.example.com/', code: 'X' },
    'what a paste brings around it is not the address');

  // The deep link a chat or a camera opens.
  assert.deepEqual(read('lh://pair?url=https%3A%2F%2Fh.example%2Fk%2F&code=Q'), { server: 'https://h.example/k/', code: 'Q' });

  // A server's address alone: one whose key is its path, or one paired before.
  assert.deepEqual(read('http://100.64.0.2:10804/k'), { server: 'http://100.64.0.2:10804/k/', code: null });

  for (const wrong of ['', 'lh serve', 'javascript:alert(1)', 'lh://other?url=https%3A%2F%2Fh%2F&code=A',
    'lh://pair?url=file%3A%2F%2F%2Fetc&code=A', 'lh://pair?url=https%3A%2F%2Fh%2F', 'ftp://h/pair/A']) {
    assert.equal(handed(wrong), null, `${JSON.stringify(wrong)} is no way to a server`);
  }
});

test('the page that pairs is the one boot reads, and a code is not kept in it once read', () => {
  const server = address('https://lh.example.com/k/');

  assert.equal(Link.paired('tauri://localhost/index.html', server, 'C D'),
    '/index.html?server=https%3A%2F%2Flh.example.com%2Fk%2F&pair=C+D');
  assert.equal(Link.paired('tauri://localhost/index.html?pair=OLD#x', server, null),
    '/index.html?server=https%3A%2F%2Flh.example.com%2Fk%2F', 'with no code, an old one is not carried');

  const world = place('tauri://localhost/index.html?server=https%3A%2F%2Flh.example.com%2Fk%2F&pair=C+D');
  const link = Link.boot({ storage: world.storage, fetch: asked().fetch });

  assert.equal(link.base.href, 'https://lh.example.com/k/');
  assert.equal(link.pending, 'C D');
});

test('an app opened from its icon goes back to the server it was on', () => {
  const world = place('tauri://localhost/?server=https%3A%2F%2Flh.example.com%2Fk%2F');

  world.storage.set('lh.link.v1:https://lh.example.com', 'id.secret');
  Link.boot({ storage: world.storage, fetch: asked().fetch });

  // Started again with no word of a server.
  const again = Link.boot({ href: 'tauri://localhost/', storage: world.storage, fetch: asked().fetch });

  assert.equal(again.base.href, 'https://lh.example.com/k/');
  assert.equal(again.token, 'id.secret');
  assert.equal(again.reachable(), true);

  // A server forgotten is not gone back to: the app asks which instead.
  again.forget('https://lh.example.com');

  const after = Link.boot({ href: 'tauri://localhost/', storage: world.storage, fetch: asked().fetch });

  assert.equal(after.reachable(), false, 'an app that holds nothing asks which server');
});

test('a server is remembered as the last one only by an app, never by a tab', () => {
  const world = place('https://lh.example.com/?server=https%3A%2F%2Fother.example%2F');

  Link.boot({ storage: world.storage, fetch: asked().fetch });

  assert.equal(world.storage.get('lh.last.v1'), null);
});

test('a page some server served can always reach it; an app pointed at nothing cannot', () => {
  place('https://lh.example.com/k/');
  assert.equal(Link.boot({ fetch: asked().fetch }).reachable(), true);

  const world = place('tauri://localhost/');

  assert.equal(Link.boot({ storage: world.storage, fetch: asked().fetch }).reachable(), false);
  // On Android and Windows the bundle is an http origin, and the page is at
  // it: it is still no server, though a request to it is a same-origin one.
  place('http://tauri.localhost/');
  assert.equal(Link.boot({ storage: world.storage, fetch: asked().fetch }).reachable(), false,
    'the bundle on Android and Windows is no server either');
});
