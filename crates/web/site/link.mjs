// The page's one answer to "which server, with which credential": an address,
// a token where an app holds one, and the fetch that uses both.
//
// A page served by lh is same-origin and carries a cookie: nothing here
// changes for it. A page an app loads from its own bundle is not, and has no
// cookie to carry: it is given a bearer by the code it paired with, and every
// request is one that no other page could have made, since a header is not
// ambient. One app holds many servers, each under its own address, so the
// token of one is never sent to another.
//
// No DOM, no JSON: this module is testable in plain Node.

/** How a server is addressed in a page's URL, once: `?server=https://host/k/`
 *  is the app's way in, and `?pair=CODE` the code it was given. */
const SERVER = 'server';
const PAIR = 'pair';

/** Where the token and base URL of each paired server are kept, per origin:
 *  one app, many servers, and credentials that outlive the page. */
const TOKEN_KEY = 'lh.link.v1:';
const SERVER_KEY = 'lh.server.v1:';
const PROBE_KEY = `${TOKEN_KEY}probe`;

/** Whether a string is an address a page may be pointed at: `http` or `https`
 *  and nothing else. `javascript:` in a navigation is script running as this
 *  origin, which is the whole class of bug this module exists to keep shut. */
export function address(value) {
  const url = parsed(value);

  return url !== null && (url.protocol === 'http:' || url.protocol === 'https:') ? url : null;
}

/** What `value` is as an address, whatever its scheme, or null where it is no
 *  address at all. A page's own address is read for what it was opened with
 *  even where it is no server's: an app's bundle is `tauri://localhost`, and
 *  the `?server=` it was opened on is still the page's. */
function parsed(value) {
  try {
    return new URL(String(value));
  } catch {
    return null;
  }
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

/** Whether `url` is an address that carries the key `lh serve` puts in it: the
 *  key is the whole of its path, one segment of the alphabet a key is drawn
 *  from and long enough to be one. A key is a credential of its own — every
 *  path under it is admitted by being under it — so a page an app opened on
 *  such an address asks with no bearer, and one opened on any other address
 *  has none to give. */
function keyed(url) {
  const segments = url.pathname.split('/').filter((part) => part !== '');

  return segments.length === 1 && segments[0].length >= 32 && /^[A-Za-z0-9_-]+$/.test(segments[0]);
}

export class Link {
  /**
   * `base` is the address every request is made against, and `token` the
   * credential an app holds for it: null for a page that is paired by a
   * cookie, and null for one that has not paired yet. `pending` is the code
   * the page was opened with, before `pair` spends it, and `storage` is where
   * a token is kept for the next page.
   */
  constructor({ base, token = null, pending = null, storage = safeStorage(), fetch = globalThis.fetch }) {
    this.base = directory(base);
    this.token = token;
    this.pending = pending;
    this.storage = storage;
    // `fetch` belongs to the global it was read from, and a call made as a
    // method of this link is another receiver: a browser refuses it as an
    // illegal invocation, and a page that retried the refusal opened no
    // stream at all.
    this.fetch = fetch.bind(globalThis);
    this.origin = this.base.origin;
    // The address itself may be the credential, as the address of a server on
    // this machine is: its key is in the path, and nothing else is needed.
    this.keyed = keyed(this.base);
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

  /** Where drafts for this server live: isolated per server in a bundled app,
   *  and unchanged (`pathname`) for a same-origin browser tab. */
  /**
   * Where the one draft the page alone keeps - the new session's - is held.
   * A session's draft is the owner's, and no name of this server's.
   */
  newDraftKey(pathname = globalThis.location?.pathname ?? '/') {
    return `lh.new-draft.v1:${this.sameOrigin() ? pathname : this.base.href}`;
  }

  /**
   * `fetch` for this server. A same-origin request is exactly the page's own:
   * its cookie goes, and the `init` the caller wrote is the one sent. A
   * request to another server carries the bearer instead, and no cookie — a
   * cross-origin cookie is one this page never had.
   *
   * A request to another server with no token throws before it is made: it
   * would be refused, and a page retrying an answer it can never get is worse
   * than one that says what is missing. An address that carries its own key is
   * the one exception, because there the path is the credential.
   */
  request(input, init = {}) {
    const same = this.sameOrigin();

    if (this.token === null) {
      if (same || this.keyed) return this.fetch(input, init);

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
   * document's own base, where it is one a request can be made to. The
   * `?pair=` code the same link carries is kept as `pending` and erased with
   * it, for `pair` to spend.
   *
   * The query is read from the page's own address whatever its scheme — an
   * app's bundle is loaded from `tauri://localhost`, which is no server's
   * address and is still the page that was opened on a server. A `?server=`
   * that is not an http address is refused and the page stays where it is: the
   * address bar is the one place a person can type something that becomes a
   * request.
   */
  static boot({ fetch = globalThis.fetch, storage = safeStorage(), href = globalThis.location?.href } = {}) {
    const opened = parsed(href);
    const here = opened === null ? null : address(opened);
    const asked = opened === null ? null : opened.searchParams.get(SERVER);
    const pending = opened === null ? null : opened.searchParams.get(PAIR);

    if (asked !== null) {
      const wanted = address(asked);

      if (wanted !== null) {
        const token = storage.get(`${TOKEN_KEY}${wanted.origin}`);

        erase(SERVER, PAIR, href);

        return new Link({ base: wanted, token, pending, storage, fetch });
      }
      erase(SERVER);
    }

    const base = here ?? new URL('http://localhost/');
    const token = storage.get(`${TOKEN_KEY}${base.origin}`);

    return new Link({ base, token, pending, storage, fetch });
  }

  /**
   * Trades the code this page was opened with for a bearer, and keeps it: an
   * app pairs once and holds the token from then on, so the next page it opens
   * on that server asks with the bearer already. The request says it reads
   * JSON, which is what tells a code handed to an app from one handed to a
   * browser — a browser's camera is given a page and a cookie instead.
   */
  async pair() {
    if (this.pending === null) throw new Error('no pair code');

    const code = this.pending;

    // One code is one trade, whatever the answer: a refused one is not worth
    // another request.
    this.pending = null;

    const response = await this.fetch(this.url(`pair/${encodeURIComponent(code)}`), {
      headers: { accept: 'application/json' },
      cache: 'no-store',
      credentials: 'omit',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
    });

    if (!response.ok) throw new Error(`pairing refused (${response.status})`);

    // A carrier in front of the server can answer with anything: what is read
    // here is one document with one token in it, and nothing else is a pairing.
    const answer = await response.json().catch(() => null);
    const token = answer?.token;

    if (typeof token !== 'string' || token === '') throw new Error('pairing answered no token');

    return this.keep(token);
  }

  /**
   * Keeps `token` for this server, as an app does once it has paired: the pair
   * code is spent, the bearer is what is left of it, and it is written down for
   * this address alone — another server is another entry.
   */
  keep(token) {
    this.token = token;

    try {
      this.storage.set(`${TOKEN_KEY}${this.origin}`, token);
      this.storage.set(`${SERVER_KEY}${this.origin}`, this.base.href);
    } catch {
      throw new Error('this page has nowhere to keep the credential it paired for');
    }

    return this;
  }

  /** Every server this device holds a bearer for, sorted by host and path. */
  saved() {
    return Link.saved(this.storage).map((entry) => ({
      ...entry,
      active: entry.origin === this.origin,
    }));
  }

  /** Removes the stored bearer and address for `origin`. */
  forget(origin) {
    this.storage.remove(`${TOKEN_KEY}${origin}`);
    this.storage.remove(`${SERVER_KEY}${origin}`);
    if (origin === this.origin) this.token = null;
  }

  /** Enumerates saved servers from `storage`, tolerating legacy token-only keys. */
  static saved(storage = safeStorage()) {
    const keys = typeof storage.keys === 'function' ? storage.keys() : [];
    const entries = [];

    for (const key of keys) {
      if (!key.startsWith(TOKEN_KEY) || key === PROBE_KEY) continue;

      const origin = key.slice(TOKEN_KEY.length);
      const token = storage.get(key);
      const fallback = address(origin);

      if (fallback === null || typeof token !== 'string' || token === '') continue;

      const stored = storage.get(`${SERVER_KEY}${origin}`);
      const parsedBase = stored ? address(stored) : null;
      const base = directory(parsedBase && parsedBase.origin === origin ? parsedBase : fallback);

      entries.push({ origin, base: base.href, host: base.host, path: base.pathname });
    }

    return entries.sort((a, b) => a.host.localeCompare(b.host) || a.path.localeCompare(b.path));
  }

  /** Navigation URL on the current page that switches to `base`. */
  static target(href, base) {
    const current = parsed(href);
    const wanted = address(base);

    if (current === null || wanted === null) return null;

    const next = new URL(current.href);

    next.hash = '';
    next.searchParams.delete(PAIR);
    next.searchParams.set(SERVER, directory(wanted).href);

    return `${next.pathname}${next.search}`;
  }
}

/** Storage that may refuse: a page with no storage keeps nothing, and says so
 *  by keeping nothing rather than by failing. */
function safeStorage() {
  const none = { get: () => null, set: () => {}, remove: () => {}, keys: () => [] };

  try {
    const store = globalThis.localStorage;

    store.setItem(PROBE_KEY, '1');
    store.removeItem(PROBE_KEY);

    return {
      get: (key) => store.getItem(key),
      set: (key, value) => store.setItem(key, value),
      remove: (key) => store.removeItem(key),
      keys: () => {
        const out = [];

        for (let i = 0; i < store.length; i += 1) {
          const key = store.key(i);

          if (key !== null) out.push(key);
        }

        return out;
      },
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
