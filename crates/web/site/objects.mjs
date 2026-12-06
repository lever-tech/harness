// A session's stored files, as addresses the page's own elements can use.
//
// A file is fetched through the page's link, so it carries whatever that link
// is let in with: the page's cookie, an app's bearer, or the key in the path.
// An `<img src>` could carry only the first, so each file becomes a `blob:`
// address the page holds instead. No DOM: the page makes the elements.

/** The most files held at once: the oldest goes, and its address with it. */
export const HELD_MOST = 64;

/** The largest image the page draws where it stands: a bigger one is a file
 *  to save, which is fetched only when asked for. */
export const DRAWN_MOST = 32 * 1024 * 1024;

/** The images a page draws: the raster kinds the server says an image is. */
export const DRAWN = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);

/** Where `sha256` of `session` is on the server, relative to the page. */
export function objectPath(session, sha256) {
  const segments = session.split('/').map(encodeURIComponent);

  return `object/${segments.join('/')}/${sha256}`;
}

export class Objects {
  /**
   * `request` is the link's `fetch`, `url` makes a path an address on its
   * server, and `blobs` makes and forgets `blob:` addresses (the browser's
   * `URL` in a page).
   */
  constructor({ request, url, blobs = URL, most = HELD_MOST }) {
    this.request = request;
    this.url = url;
    this.blobs = blobs;
    this.most = most;
    // Newest last: a `Map` keeps the order things were put in.
    this.held = new Map();
  }

  /**
   * The `blob:` address of the file, fetched once while it is held: null
   * where the server had no such file or could not be reached.
   */
  address(session, sha256) {
    const key = `${session}/${sha256}`;
    const held = this.held.get(key);

    if (held !== undefined) {
      this.held.delete(key);
      this.held.set(key, held);
      return held;
    }

    const fetched = this.fetched(session, sha256);

    this.held.set(key, fetched);
    // A failure is not kept: the next ask tries again.
    void fetched.then((address) => {
      if (address === null && this.held.get(key) === fetched) this.held.delete(key);
    });
    this.evict();

    return fetched;
  }

  async fetched(session, sha256) {
    try {
      const response = await this.request(this.url(objectPath(session, sha256)));

      if (!response.ok) return null;

      return this.blobs.createObjectURL(await response.blob());
    } catch {
      return null;
    }
  }

  /** Forgets the oldest until at most `most` are held. */
  evict() {
    while (this.held.size > this.most) {
      const [key, oldest] = this.held.entries().next().value;

      this.held.delete(key);
      void oldest.then((address) => {
        if (address !== null) this.blobs.revokeObjectURL(address);
      });
    }
  }

  /** Forgets everything: a page that changed servers holds nothing of the last. */
  clear() {
    const all = [...this.held.values()];

    this.held.clear();
    for (const held of all) {
      void held.then((address) => {
        if (address !== null) this.blobs.revokeObjectURL(address);
      });
    }
  }
}
