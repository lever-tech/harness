// What a page holds of a session while its document lives: its draft, the
// caret, and where it was left reading.
//
// The text of a session's draft is the owner's. It keeps one per session
// beside that session's log, so nothing here is the only copy of anything:
// this holds what the page was told or has typed and not saved yet, so that
// coming back to a session shows its draft before the owner's answer does.
// The one draft with no session to hold it yet, `NEW_SESSION`, is the page's
// alone, and is kept in storage so that a reload does not take it.

/** The key of the draft written before its session is made. */
export const NEW_SESSION = '';

const ENCODER = new TextEncoder();

export function utf8Length(text) {
  return ENCODER.encode(text).length;
}

/**
 * A new session on its way: what the page is told of the owner decides
 * whether the session it asked for was made. The first selection after the
 * ask is that session — the answer that carries it may be any answer, since
 * the page answers its own saves while it works — and an owner that made
 * nothing says so, leaving the draft the person's.
 */
export function makeOpening(opening, selected, creating) {
  if (opening?.phase !== 'making') return opening;
  if (selected !== null && selected !== undefined) return { phase: 'made', session: selected };
  if (creating) return opening;

  return null;
}

/**
 * What a prompt handed back to a session's draft becomes: the draft and
 * whether it follows what was written, or `null` where the prompt is to stay
 * where it is and the draft is not to be touched.
 *
 * Text given back unsent — withdrawn, or a send the owner refused — is
 * nowhere else, and follows what is written below a blank line. A prompt the
 * session was given before and has gone back before is held by the recall the
 * owner last sent, and is in the person's hands there: it is put nowhere
 * while the draft has something of the person's in it. One past that window
 * is nowhere else, and follows what is written too.
 */
export function giveBack(current, text, why, recalled = false) {
  if (current.trim() === '') return { draft: text, added: false };
  if (why === 'rewound' && recalled) return null;

  return { draft: `${current}\n\n${text}`, added: true };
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

/**
 * What one document holds of each session. An entry is made the first time a
 * session is shown, and dropped when the list no longer holds it: nothing
 * outlives the session it speaks of but the draft with none.
 */
export class Visits {
  constructor(storageKey, storage = globalThis.sessionStorage) {
    this.storageKey = storageKey;
    this.storage = storage;
    this.visits = new Map();
    this.tick = 0;
  }

  /**
   * Holds `id`, and returns its entry. `saved` is the text the owner is known
   * to hold, at the revision `revision`: what is typed and neither in it nor
   * on its way (`sent`) is the page's alone.
   */
  touch(id) {
    const entry = this.visits.get(id);

    if (entry) {
      entry.seen = ++this.tick;

      return entry;
    }

    const fresh = {
      draft: '',
      saved: '',
      sent: null,
      tries: 0,
      revision: 0,
      start: 0,
      end: 0,
      scrollTop: null,
      followTail: true,
      seen: ++this.tick,
    };

    this.visits.set(id, fresh);

    return fresh;
  }

  get(id) {
    return this.visits.get(id) ?? null;
  }

  /** Every session this document holds something of. */
  all() {
    return [...this.visits.values()];
  }

  /** Forgets the session `id`: it is gone for good, and so is what was here. */
  forget(id) {
    this.visits.delete(id);
  }

  /**
   * Keeps what the list still holds, and the draft that has no session yet.
   * What the list has not caught up with is kept too: a session made a
   * moment ago is not in it until the owner's roster is read again, and what
   * is typed for it is the page's alone until its save comes back. `kept`
   * names the session on screen, which no list takes.
   */
  tidy(knownIds, kept = null) {
    const known = new Set(knownIds);

    for (const id of [...this.visits.keys()]) {
      if (id === NEW_SESSION || id === kept) continue;
      if (known.has(id)) continue;

      const entry = this.visits.get(id);

      // The owner does not hold what is written here: it is the only copy.
      if (entry.saved !== entry.draft) continue;

      this.visits.delete(id);
    }
  }

  /** The new session's draft, as the last document left it. */
  load(limit) {
    try {
      const raw = this.storage?.getItem(this.storageKey);

      if (!raw) return;

      const parsed = JSON.parse(raw);
      const text = typeof parsed?.text === 'string' ? parsed.text : '';

      if (text === '' || !wellFormed(text) || utf8Length(text) > limit) return;

      const entry = this.touch(NEW_SESSION);

      entry.draft = text;
      entry.start = text.length;
      entry.end = text.length;
    } catch {
      // Ignore corrupt or unavailable storage.
    }
  }

  /**
   * Stores the one draft the page is the only keeper of, and reports why it
   * kept nothing instead of failing quietly.
   */
  save() {
    try {
      const text = this.get(NEW_SESSION)?.draft ?? '';

      if (text === '') this.storage?.removeItem(this.storageKey);
      else this.storage?.setItem(this.storageKey, JSON.stringify({ text }));

      return { ok: true };
    } catch (error) {
      return {
        ok: false,
        reason: error instanceof Error && error.name !== '' ? error.name : 'storage',
      };
    }
  }
}
