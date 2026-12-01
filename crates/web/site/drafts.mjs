// Bounded per-session drafts & visit LRU (zero DOM at import time).

export const MAX_VISITED = 16;
export const DRAFTS_STORAGE_LIMIT = 256 * 1024;

/** The key of the draft written before its session is made. */
export const NEW_SESSION = '';

const ENCODER = new TextEncoder();

export function utf8Length(text) {
  return ENCODER.encode(text).length;
}

export function wellFormed(text) {
  if (typeof text !== 'string') return false;
  if (typeof text.isWellFormed === 'function') return text.isWellFormed();

  for (let i = 0; i < text.length; i += 1) {
    const c = text.charCodeAt(i);

    if (c >= 0xd800 && c <= 0xdbff) {
      const next = text.charCodeAt(i + 1);

      if (!(next >= 0xdc00 && next <= 0xdfff)) return false;
      i += 1;
    } else if (c >= 0xdc00 && c <= 0xdfff) {
      return false;
    }
  }

  return true;
}

export class DraftStore {
  constructor(storageKey, storage = globalThis.sessionStorage) {
    this.storageKey = storageKey;
    this.storage = storage;
    this.visits = new Map();
    this.tick = 0;
  }

  /** Whether `id` can be visited without breaking the sixteen-session bound. */
  canHold(id) {
    if (this.visits.has(id)) return true;
    if (this.visits.size < MAX_VISITED) return true;

    for (const entry of this.visits.values()) {
      if (entry.draft === '') return true;
    }

    return false;
  }

  /**
   * Visits `id`, evicting empty drafts oldest-first when the bound is reached.
   * Returns `null` when every held session has text: a draft is never dropped
   * to make room, and the caller shows the explicit no-slot reason.
   */
  touch(id) {
    const entry = this.visits.get(id);

    if (entry) {
      entry.seen = ++this.tick;

      return entry;
    }

    if (this.visits.size >= MAX_VISITED) {
      const emptied = [...this.visits]
        .filter(([, visit]) => visit.draft === '')
        .sort(([, left], [, right]) => left.seen - right.seen);

      for (const [victim] of emptied) {
        if (this.visits.size < MAX_VISITED) break;
        this.visits.delete(victim);
      }

      if (this.visits.size >= MAX_VISITED) return null;
    }

    const fresh = { draft: '', start: 0, end: 0, scrollTop: null, followTail: true, seen: ++this.tick };

    this.visits.set(id, fresh);

    return fresh;
  }

  get(id) {
    return this.visits.get(id) ?? null;
  }

  /**
   * Text held for sessions the list does not show, except the one on screen:
   * `[{ session, text }]`, in visit order. The draft of a session not made
   * yet (`NEW_SESSION`) is no session's, and the new-session row holds it.
   */
  heldDrafts(selected, listedIds) {
    const held = [];
    const listed = listedIds instanceof Set ? listedIds : new Set(listedIds ?? []);

    for (const [session, entry] of this.visits) {
      if (entry.draft === '' || session === NEW_SESSION) continue;
      if (session === selected || listed.has(session)) continue;
      held.push({ session, text: entry.draft });
    }

    return held;
  }

  /** Forgets one held draft, saving the remainder. */
  discard(id) {
    this.visits.delete(id);

    return this.save();
  }

  tidy(knownIds) {
    const known = new Set(knownIds);

    for (const [id, entry] of this.visits) {
      if (!known.has(id) && entry.draft === '') {
        this.visits.delete(id);
      }
    }
  }

  load(draftLimit) {
    try {
      const raw = this.storage?.getItem(this.storageKey);

      if (!raw || raw.length > DRAFTS_STORAGE_LIMIT) return;

      const parsed = JSON.parse(raw);

      if (!parsed || typeof parsed !== 'object') return;

      for (const [id, text] of Object.entries(parsed)) {
        if (this.visits.size >= MAX_VISITED) break;
        if (typeof text !== 'string' || text === '' || !wellFormed(text)) continue;
        if (utf8Length(text) > draftLimit) continue;

        const entry = this.touch(id);

        if (!entry) break;

        entry.draft = text;
        entry.start = text.length;
        entry.end = text.length;
      }
    } catch {
      // Ignore corrupt or unavailable storage.
    }
  }

  /** Stores drafts; reports why nothing was kept instead of failing quietly. */
  save() {
    try {
      const out = {};
      let size = 2;

      for (const [id, entry] of this.visits) {
        if (!entry.draft) continue;

        // The bound is bytes the storage writes, not UTF-16 code units: a
        // non-ASCII draft of `limit` characters is not `limit` bytes.
        const chunk =
          utf8Length(JSON.stringify(id)) + utf8Length(JSON.stringify(entry.draft)) + 2;

        if (size + chunk > DRAFTS_STORAGE_LIMIT) break;
        out[id] = entry.draft;
        size += chunk;
      }

      if (Object.keys(out).length === 0) {
        this.storage?.removeItem(this.storageKey);
      } else {
        this.storage?.setItem(this.storageKey, JSON.stringify(out));
      }

      return { ok: true };
    } catch (error) {
      return { ok: false, reason: error instanceof Error && error.name !== '' ? error.name : 'storage' };
    }
  }
}
