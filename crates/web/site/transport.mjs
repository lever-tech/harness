// The page's carrier to `lh serve`: one byte stream down, serialized writes
// up, and the bounds that keep both honest.
//
// Nothing here knows the wire. A down line leaves as the bytes it arrived as,
// and an up line leaves as the text the coordinator made: no JSON is parsed or
// made here. There is no DOM here either, so the parser and the queues run in
// plain Node with scripted streams.

const ENCODER = new TextEncoder();

/** The most lines waiting for one write. */
export const QUEUED_LINE_LIMIT = 32;

/** The most bytes waiting for one write: the carrier's own POST bound. */
export const POST_BYTE_LIMIT = 8 * 1024 * 1024;

/** The longest the stream may say nothing, keep-alive comments included. */
export const SSE_IDLE_MS = 45_000;

/** The longest one write may stay open. */
export const POST_DEADLINE_MS = 30_000;

/** The first wait after a lost stream. */
export const RETRY_BASE_MS = 500;

/** The longest wait after a lost stream. */
export const RETRY_CEILING_MS = 8_000;

/** How many times an outage is retried before the person is asked. */
export const RETRY_LIMIT = 8;

/** After them, one slow retry every half minute, for half an hour. */
export const SLOW_RETRY_MS = 30_000;
const SLOW_RETRIES = 60;

/** How many attempts one outage is worth before only a person restarts it. */
const AUTO_ATTEMPTS = RETRY_LIMIT + SLOW_RETRIES;

/** Room for the framing around one daemon line: `data: ` and a carriage return. */
const FRAMING_BYTES = 8;
const READ_BATCH = 64 * 1024;

const DATA_FIELD = Uint8Array.of(0x64, 0x61, 0x74, 0x61, 0x3a);

/** A frame the daemon never sends, or one past its bounds, ended the stream. */
export class SseError extends Error {
  constructor(kind, detail) {
    super(`${kind}: ${detail}`);
    this.name = 'SseError';
    this.kind = kind;
  }
}

/** The carrier itself refused or dropped what was asked of it. */
export class TransportError extends Error {
  constructor(kind, detail) {
    super(`${kind}: ${detail}`);
    this.name = 'TransportError';
    this.kind = kind;
  }
}

/** How long to wait before the `retry`th automatic attempt, counting from one. */
export function backoffDelay(retry) {
  if (!Number.isInteger(retry) || retry < 1) throw new RangeError('a retry counts from one');

  return Math.min(RETRY_CEILING_MS, RETRY_BASE_MS * 2 ** (retry - 1));
}

/**
 * The daemon's events, decoded from bytes and never from text.
 *
 * A line arrives as its own bytes; an event is only ever handed on when a
 * blank line closed it, so a cut frame is never folded into the next. A
 * comment is the keep-alive: it counts as bytes, not as a line. A payload
 * past `limit` bytes ends the stream instead of being cut to fit.
 */
export class SseDecoder {
  constructor(limit) {
    if (!Number.isInteger(limit) || limit <= 0) throw new RangeError('a line limit counts bytes');

    this.limit = limit;
    this.partial = new Uint8Array(0);
    this.stored = 0;
    this.event = null;
  }

  /** The bytes of a line begun and not ended yet. */
  get held() {
    return this.stored;
  }

  /** The events `chunk` completed: `{kind: "data", bytes}` or `{kind: "comment"}`. */
  push(chunk) {
    if (!(chunk instanceof Uint8Array)) throw new TypeError('bytes in');

    const events = [];
    let start = 0;

    while (start < chunk.length) {
      const end = chunk.indexOf(0x0a, start);
      if (end < 0) {
        this.hold(chunk.subarray(start));
        break;
      }

      const line = chunk.subarray(start, end);
      if (this.stored === 0) {
        this.takeLine(line, events);
      } else {
        this.hold(line);
        this.takeLine(this.partial.subarray(0, this.stored), events);
        this.stored = 0;
        if (this.partial.length > READ_BATCH) this.partial = new Uint8Array(0);
      }
      start = end + 1;
    }

    return events;
  }

  hold(bytes) {
    const needed = this.stored + bytes.length;
    const cap = this.limit + FRAMING_BYTES;
    if (needed > cap) throw new SseError('oversize', `a line past ${this.limit} bytes`);

    // Grow geometrically: a large legal page can arrive in many small chunks.
    if (needed > this.partial.length) {
      const room = Math.min(cap, Math.max(needed, 256, this.partial.length * 2));
      const grown = new Uint8Array(room);
      grown.set(this.partial.subarray(0, this.stored));
      this.partial = grown;
    }
    this.partial.set(bytes, this.stored);
    this.stored = needed;
  }

  /** The end of the stream: nothing held may be handed on. */
  end() {
    if (this.stored > 0) throw new SseError('truncated', 'a line cut short');

    if (this.event !== null) throw new SseError('truncated', 'an event cut short');
  }

  takeLine(raw, events) {
    if (raw.length > this.limit + FRAMING_BYTES) {
      throw new SseError('oversize', `a line past ${this.limit} bytes`);
    }
    let line = raw;

    if (line.length > 0 && line[line.length - 1] === 0x0d) line = line.subarray(0, line.length - 1);

    if (line.length === 0) {
      if (this.event === null) return;

      events.push({ kind: 'data', bytes: this.event });
      this.event = null;

      return;
    }

    if (line[0] === 0x3a) {
      events.push({ kind: 'comment' });

      return;
    }

    if (!startsWith(line, DATA_FIELD)) throw new SseError('malformed', 'a field this stream never sends');

    let payload = line.subarray(DATA_FIELD.length);

    if (payload.length > 0 && payload[0] === 0x20) payload = payload.subarray(1);
    if (this.event !== null) throw new SseError('malformed', 'two data lines in one frame');
    if (payload.length === 0) throw new SseError('malformed', 'a frame with no line');
    if (payload.length > this.limit) throw new SseError('oversize', `a line past ${this.limit} bytes`);

    this.event = payload.slice();
  }
}

/**
 * One write at a time, in the order the coordinator made the lines, and no
 * more than the carrier takes: 32 lines waiting and one POST in flight.
 *
 * A line that would not fit is never dropped quietly: the overflow empties the
 * queue and says so, and the connection that carried it is let go, because a
 * line the daemon never got leaves its view of the session behind.
 */
export class PostQueue {
  constructor(options) {
    if (typeof options?.send !== 'function') throw new TypeError('a way to send is required');

    this.send = options.send;
    this.limit = options.limit ?? QUEUED_LINE_LIMIT;
    this.byteLimit = options.byteLimit ?? POST_BYTE_LIMIT;
    this.onOverflow = options.onOverflow ?? null;
    this.onFailure = options.onFailure ?? null;
    this.waiting = [];
    this.bytes = 0;
    this.busy = false;
    this.closed = false;
  }

  get queued() {
    return this.waiting.length;
  }

  /** Queues `lines`, or refuses them whole and reports why. */
  push(lines) {
    if (this.closed) return false;
    if (!Array.isArray(lines) || lines.length === 0) return true;

    if (this.waiting.length + lines.length > this.limit) {
      this.overflow(`${this.waiting.length + lines.length} lines over a queue of ${this.limit}`);

      return false;
    }

    const bytes = lines.reduce((count, line) => count + ENCODER.encode(line).length + 1, 0);

    if (this.bytes + bytes > this.byteLimit) {
      this.overflow(`${this.bytes + bytes} bytes over a queue of ${this.byteLimit}`);

      return false;
    }

    for (const line of lines) this.waiting.push(line);
    this.bytes += bytes;
    this.drain();

    return true;
  }

  overflow(detail) {
    this.clear();
    this.onOverflow?.(detail);
  }

  clear() {
    this.waiting = [];
    this.bytes = 0;
  }

  close() {
    this.closed = true;
    this.clear();
  }

  drain() {
    if (this.busy || this.closed || this.waiting.length === 0) return;

    const lines = this.waiting;

    this.waiting = [];
    this.bytes = 0;
    this.busy = true;

    const body = `${lines.join('\n')}\n`;

    this.send(body, lines.length).then(
      () => {
        this.busy = false;
        this.drain();
      },
      (error) => {
        this.busy = false;
        this.clear();
        this.onFailure?.(error);
      },
    );
  }
}

/**
 * The stream, its writes, and the eight retries that follow a loss.
 *
 * A loss of any kind is one loss: the reader is cancelled, the writes waiting
 * are let go, the coordinator is told, and a fresh route is tried after the
 * next backoff. The burst is counted from the last `noteOnline`, so only a
 * coordinator that says the connection is up resets it.
 */
export class Transport {
  constructor(options) {
    if (!(options?.base instanceof URL)) throw new TypeError('the page\'s directory is required');
    if (!Number.isInteger(options.lineLimit) || options.lineLimit <= 0) throw new RangeError('the daemon line limit is required');
    if (typeof options.fetch !== 'function') throw new TypeError('a way to fetch is required');

    this.base = options.base;
    this.lineLimit = options.lineLimit;
    this.fetch = options.fetch;
    this.timers = options.timers ?? REAL_TIMERS;
    this.random = options.random ?? randomHex;
    this.hooks = options.hooks ?? {};
    this.attempts = 0;
    this.generation = 0;
    this.active = null;
    this.retry = null;
    this.closed = false;
    this.queue = new PostQueue({
      send: (body) => this.write(body),
      onOverflow: (detail) => this.fail('overflow', detail),
      onFailure: (error) => this.fail('write', messageOf(error)),
    });
  }

  /** The stream this transport has, if it has one open. */
  get live() {
    return this.active !== null && this.active.live && !this.active.ended;
  }

  /** Begins, unless something is already under way. */
  start() {
    if (this.active !== null || this.closed) return;

    this.open();
  }

  /**
   * Asks for a fresh stream: a person's choice opens at once, and a
   * coordinator's — the page makes one on every answer it renders while
   * offline — waits for an attempt this transport already owns. Opening over
   * one would turn a loss into a loop that never yields to a paint.
   */
  reconnect(options = {}) {
    if (this.closed) return;

    if (options.manual !== true) {
      // A retry waiting is this transport's next attempt, and a ladder that
      // is spent is the person's to restart: opening over either would let a
      // page that asks on every answer it renders open a stream, fail, and
      // ask again in the same turn, without end.
      if (this.retry !== null || this.attempts >= AUTO_ATTEMPTS) return;

      this.open();

      return;
    }

    this.attempts = 0;
    this.open();
  }

  /**
   * Coming back to the page, or to the network, reopens a lost stream, not a
   * live one. A machine that slept ran no timer: a stream silent too long by
   * the wall clock is lost too.
   */
  resume() {
    const state = this.active;
    // The wall clock, unlike a timer, counts the time the machine slept.
    const silent = state !== null && this.timers.now() - state.heard > SSE_IDLE_MS;

    if (state === null || state.ended || silent) this.reconnect({ manual: true });
  }

  /** The coordinator is up: only this resets the outage burst. */
  noteOnline() {
    if (this.active !== null) this.clearLead(this.active);
    this.attempts = 0;

    if (this.retry !== null) {
      this.timers.clearTimeout(this.retry);
      this.retry = null;
    }
  }

  /** Queues lines for the daemon, if this stream can still carry them. */
  sendUp(lines) {
    if (this.closed) return false;

    if (!this.live) {
      this.hooks.onUndeliverable?.({ lines: lines.length });

      return false;
    }

    return this.queue.push(lines);
  }

  close() {
    this.closed = true;

    if (this.retry !== null) this.timers.clearTimeout(this.retry);

    this.retry = null;
    this.queue.close();

    const state = this.active;

    this.active = null;
    if (state !== null) this.stop(state);
  }

  /** One attempt: a new route, a new reader, nothing kept from the last. */
  open() {
    if (this.closed) return;

    if (this.retry !== null) {
      this.timers.clearTimeout(this.retry);
      this.retry = null;
    }

    if (this.active !== null) this.stop(this.active);
    this.queue.clear();

    this.generation += 1;

    const route = this.random(24);
    const controller = new AbortController();
    const state = {
      generation: this.generation,
      route,
      up: new URL(`up/${route}`, this.base),
      controller,
      decoder: new SseDecoder(this.lineLimit),
      reader: null,
      idle: null,
      heard: this.timers.now(),
      lead: null,
      post: null,
      live: false,
      ended: false,
    };

    this.active = state;

    state.lead = this.timers.setTimeout(() => {
      state.lead = null;
      this.lose(state, 'handshake', `the daemon did not become ready within ${Math.round(POST_DEADLINE_MS / 1000)} s`);
    }, POST_DEADLINE_MS);

    if (this.attempts <= RETRY_LIMIT) this.hooks.onAttempt?.({ attempt: this.attempts, route });
    this.read(state).catch((error) => this.lose(state, kindOf(error), messageOf(error)));
  }

  async read(state) {
    const response = await this.fetch(new URL(`down/${state.route}`, this.base), {
      method: 'GET',
      headers: { accept: 'text/event-stream' },
      cache: 'no-store',
      credentials: 'same-origin',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
      signal: state.controller.signal,
    });

    if (state.ended) return;
    if (!response || !response.ok) throw new TransportError('status', `the stream answered ${response?.status ?? 'nothing'}`);

    const type = (response.headers?.get?.('content-type') ?? '').toLowerCase();

    if (!type.startsWith('text/event-stream')) throw new TransportError('content', `the stream is ${type || 'untyped'}`);

    const body = response.body;

    if (!body || typeof body.getReader !== 'function') throw new TransportError('content', 'the stream has no bytes');

    state.live = true;

    const reader = body.getReader();

    state.reader = reader;
    this.hooks.onHeaders?.({ generation: state.generation });
    this.armIdle(state);

    for (;;) {
      let step;

      try {
        step = await reader.read();
      } catch (error) {
        if (state.ended) return;

        throw new TransportError('closed', messageOf(error));
      }

      if (state.ended) return;

      if (step.done) {
        state.decoder.end();

        throw new TransportError('closed', 'the stream ended');
      }

      const value = step.value;

      if (!value || value.length === 0) continue;

      this.armIdle(state);

      for (let at = 0; at < value.length; at += READ_BATCH) {
        for (const event of state.decoder.push(value.subarray(at, at + READ_BATCH))) {
          if (state.ended) return;
          if (event.kind === 'data') this.hooks.onLine?.(event.bytes);
        }
      }
    }
  }

  async write(body) {
    const state = this.active;

    if (state === null || state.ended) throw new TransportError('closed', 'no stream to write on');

    const controller = new AbortController();
    const deadline = this.timers.setTimeout(() => controller.abort(), POST_DEADLINE_MS);

    state.post = controller;

    try {
      const response = await this.fetch(state.up, {
        method: 'POST',
        body,
        headers: { 'content-type': 'text/plain;charset=utf-8' },
        cache: 'no-store',
        credentials: 'same-origin',
        redirect: 'error',
        referrerPolicy: 'no-referrer',
        signal: controller.signal,
      });

      if (state.ended) return;
      if (response.status === 410) throw new TransportError('gone', 'the stream is gone');
      if (!response.ok) throw new TransportError('status', `a write answered ${response.status}`);
    } catch (error) {
      // A write of a stream already let go is not this stream's loss: it is
      // indeterminate, and it is never sent again.
      if (state.ended || this.active !== state) return;

      throw error;
    } finally {
      this.timers.clearTimeout(deadline);

      if (state.post === controller) state.post = null;
    }
  }

  /**
   * Sends one file's bytes for `session`, under the number the coordinator
   * gave the upload, on the stream that carries the owner's answer: only a
   * route the daemon still holds takes one.
   *
   * Nothing here parses an answer: a status is all the carrier says, and it is
   * worded as the person reads it. `{ ok, status, text }`.
   */
  async uploadFile({ session, name, tag, file }) {
    const state = this.active;

    if (this.closed || state === null || state.ended) {
      return { ok: false, status: 0, text: 'connection lost' };
    }

    const controller = new AbortController();
    const deadline = this.timers.setTimeout(() => controller.abort(), POST_DEADLINE_MS);

    try {
      const response = await this.fetch(new URL(`upload/${state.route}`, this.base), {
        method: 'POST',
        body: file,
        headers: {
          'x-lh-session': String(session),
          'x-lh-name': encodeURIComponent(String(name)),
          'x-lh-tag': String(tag),
        },
        cache: 'no-store',
        credentials: 'same-origin',
        redirect: 'error',
        referrerPolicy: 'no-referrer',
        signal: controller.signal,
      });

      return { ok: response.ok, status: response.status, text: uploadSentence(response.status) };
    } catch {
      // No answer is no evidence the file arrived: the stream is what carries
      // the owner's word, and it is gone.
      return { ok: false, status: 0, text: 'connection lost' };
    } finally {
      this.timers.clearTimeout(deadline);
    }
  }

  clearLead(state) {
    if (state.lead === null) return;

    this.timers.clearTimeout(state.lead);
    state.lead = null;
  }

  armIdle(state) {
    if (state.idle !== null) this.timers.clearTimeout(state.idle);

    state.heard = this.timers.now();

    state.idle = this.timers.setTimeout(() => {
      state.idle = null;

      if (state.ended) return;

      this.lose(state, 'silent', `no bytes for ${Math.round(SSE_IDLE_MS / 1000)} s`);
    }, SSE_IDLE_MS);
  }

  /** One loss for one generation: cancelled, let go, told, and retried. */
  lose(state, kind, detail) {
    if (state.ended) return;

    state.ended = true;
    state.live = false;

    this.stop(state);
    this.queue.clear();

    // The next attempt is armed before the page is told of the loss, so that
    // a page which opens again on the news finds a retry waiting rather than
    // an open door: a connection that failed in the turn it was made in would
    // otherwise be opened again in that same turn, without end, and the page
    // would never paint again. What the wait is comes after the loss, which
    // is what a person reads first.
    const attempt = this.attempts;
    const waiting = this.arm();

    this.hooks.onLost?.({ kind, detail, attempt });
    waiting?.();
  }

  fail(kind, detail) {
    const state = this.active;

    if (state !== null) this.lose(state, kind, detail);
  }

  stop(state) {
    this.clearLead(state);

    if (state.idle !== null) {
      this.timers.clearTimeout(state.idle);
      state.idle = null;
    }

    if (state.post !== null) {
      state.post.abort();
      state.post = null;
    }

    state.ended = true;
    state.live = false;

    try {
      state.reader?.cancel().catch(() => {});
    } catch (error) {
      void error;
    }

    state.controller.abort();
  }

  /**
   * The next attempt one loss is worth: its wait armed, and the words that
   * say so to the page, or `null` where the ladder has nothing left to give.
   */
  arm() {
    if (this.closed) return null;

    if (this.retry !== null) {
      this.timers.clearTimeout(this.retry);
      this.retry = null;
    }

    if (this.attempts >= AUTO_ATTEMPTS) return null;

    const spent = this.attempts === RETRY_LIMIT;

    this.attempts += 1;

    const retry = this.attempts;
    const slow = retry > RETRY_LIMIT;
    const delay = slow ? SLOW_RETRY_MS : backoffDelay(retry);

    this.retry = this.timers.setTimeout(() => {
      this.retry = null;
      this.open();
    }, delay);

    return () => {
      if (spent) this.hooks.onExhausted?.({ attempts: retry - 1 });
      if (!slow) this.hooks.onWaiting?.({ retry, delay });
    };
  }
}

const REAL_TIMERS = {
  setTimeout: (callback, delay) => globalThis.setTimeout(callback, delay),
  clearTimeout: (id) => globalThis.clearTimeout(id),
  now: () => Date.now(),
};

/** A route name the carrier takes: alphanumerics, one to sixty-four of them. */
export function randomHex(length) {
  const bytes = new Uint8Array(Math.ceil(length / 2));

  globalThis.crypto.getRandomValues(bytes);

  let name = '';

  for (const byte of bytes) name += byte.toString(16).padStart(2, '0');

  return name.slice(0, length);
}

function startsWith(bytes, prefix) {
  if (bytes.length < prefix.length) return false;

  for (let at = 0; at < prefix.length; at += 1) {
    if (bytes[at] !== prefix[at]) return false;
  }

  return true;
}

/** What a status of the carrier's says to the person, in one line. */
function uploadSentence(status) {
  if (status >= 200 && status < 300) return '';

  if (status === 413) return 'file is larger than 8 MiB';
  if (status === 403) return 'not from this page';
  if (status === 400) return 'the daemon took no such upload';
  if (status === 410) return 'connection lost';

  return `upload answered ${status}`;
}

function kindOf(error) {
  if (error instanceof SseError || error instanceof TransportError) return error.kind;

  return 'broken';
}

function messageOf(error) {
  const said = error?.message;

  if (typeof said === 'string' && said.length > 0) return said;

  return String(error);
}
