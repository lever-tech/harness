// The page's one answer to "which server, with which credential": an address,
// a token where an app holds one, and the fetch that uses both.
//
// A page served by lh is same-origin and carries a cookie: nothing here
// changes for it. A page an app loads from its own bundle is not, and has no
// cookie to carry: it is given a bearer by the code it paired with, and every
// request is one that no other page could have made, since a header is not
// ambient.
//
// No DOM, no JSON: this module is testable in plain Node.

/** How a server is addressed in a page's URL, once: `?server=https://host/k/`
 *  is the app's way in, and `?pair=CODE` the code it was given. */
const SERVER = 'server';
const PAIR = 'pair';

/** Where the token of a server is kept, per origin: one app, many servers. */
const TOKEN_KEY = 'lh.link.v1:';

/** Whether a string is an address a page may be pointed at: `http` or `https`
 *  and nothing else. `javascript:` in a navigation is script running as this
 *  origin, which is the whole class of bug this module exists to keep shut. */
export function address(value) {
  let url;

  try {
    url = new URL(String(value));
  } catch {
    return null;
  }

  return url.protocol === 'http:' || url.protocol === 'https:' ? url : null;
}

/** A server URL as every path is built on: a directory, so that `new URL('up/x',
 *  base)` lands beside the page and not off it, and never a query or a
 *  fragment, which name a moment rather than a place. */
function directory(url) {
  const base = new URL(url.href);

  base.search = '';
  base.hash = '';
  if (!base.pathname.endsWith('/')) base.pathname += '/';

  return base;
}

export class Link {
  /**
   * `base` is the address every request is made against, and `token` the
   * credential an app holds for it: null for a page that is paired by a
   * cookie, and null for one that has not paired yet.
   */
  constructor({ base, token = null, fetch = globalThis.fetch }) {
    this.base = directory(base);
    this.token = token;
    // `fetch` belongs to the global it was read from, and a call made as a
    // method of this link is another receiver: a browser refuses it as an
    // illegal invocation, and a page that retried the refusal opened no
    // stream at all.
    this.fetch = fetch.bind(globalThis);
    this.origin = this.base.origin;
  }

  /** Whether this link is to the page's own server, where a cookie carries
   *  the credential and nothing has to be added to a request. */
  sameOrigin() {
    return this.origin === globalThis.location?.origin;
  }

  /** The address of `path` on this server. */
  url(path) {
    return new URL(path, this.base);
  }

  /**
   * `fetch` for this server. A same-origin request is exactly the page's own:
   * its cookie goes, and the `init` the caller wrote is the one sent. A
   * request to another server carries the bearer instead, and no cookie — a
   * cross-origin cookie is one this page never had.
   *
   * A request to another server with no token throws before it is made: it
   * would be refused, and a page retrying an answer it can never get is worse
   * than one that says what is missing.
   */
  request(input, init = {}) {
    const same = this.sameOrigin();

    if (this.token === null) {
      if (same) return this.fetch(input, init);

      throw new Error('no token for another server');
    }

    const headers = new Headers(init.headers ?? {});

    headers.set('authorization', `bearer ${this.token}`);

    return this.fetch(input, {
      ...init,
      headers,
      credentials: same ? (init.credentials ?? 'same-origin') : 'omit',
    });
  }

  /**
   * The link a page boots on, in the order a page is told where its server is:
   * a token kept for the address in its URL; the `?server=` an app or a chat
   * link opened it with, honoured once and then erased; and otherwise this
   * document's own base.
   *
   * A `?server=` that is not an http address is refused and the page stays
   * where it is: the address bar is the one place a person can type something
   * that becomes a request.
   */
  static boot({ fetch = globalThis.fetch, storage = safeStorage(), href = globalThis.location?.href } = {}) {
    const here = href === undefined ? null : address(href);
    const asked = here === null ? null : new URL(href).searchParams.get(SERVER);

    if (asked !== null) {
      const wanted = address(asked);

      if (wanted !== null) {
        const token = storage.get(`${TOKEN_KEY}${wanted.origin}`);

        erase(SERVER, PAIR, href);

        return new Link({ base: wanted, token, fetch });
      }
      erase(SERVER);
    }

    const base = here ?? new URL('http://localhost/');
    const token = storage.get(`${TOKEN_KEY}${base.origin}`);

    return new Link({ base, token, fetch });
  }

  /** Keeps `token` for `server`, as an app does once it has paired: the pair
   *  code is spent, and the bearer is what is left of it. */
  keep(token) {
    this.token = token;

    return this;
  }
}

/** Storage that may refuse: a page with no storage keeps nothing, and says so
 *  by keeping nothing rather than by failing. */
function safeStorage() {
  const none = { get: () => null, set: () => {}, remove: () => {} };

  try {
    const store = globalThis.localStorage;
    const probe = `${TOKEN_KEY}probe`;

    store.setItem(probe, '1');
    store.removeItem(probe);

    return {
      get: (key) => store.getItem(key),
      set: (key, value) => store.setItem(key, value),
      remove: (key) => store.removeItem(key),
    };
  } catch {
    return none;
  }
}

/** Erases `names` from the address bar, leaving everything else as it was: a
 *  code and a server name are read once and are not kept in a history. */
function erase(...names) {
  const history = globalThis.history;

  if (!history || typeof history.replaceState !== 'function') return;

  try {
    const url = new URL(globalThis.location.href);

    for (const name of names) url.searchParams.delete(name);
    history.replaceState(history.state, '', `${url.pathname}${url.search}${url.hash}`);
  } catch {
    // A page that cannot rewrite its own address keeps it: the code is spent
    // either way, and a spent code in a history is worth nothing.
  }
}
