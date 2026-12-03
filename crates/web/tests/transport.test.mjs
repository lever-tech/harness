// The carrier's bounds, in plain Node: no packages, no browser, no daemon.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  POST_DEADLINE_MS,
  QUEUED_LINE_LIMIT,
  RETRY_LIMIT,
  SLOW_RETRY_MS,
  SSE_IDLE_MS,
  SseDecoder,
  SseError,
  PostQueue,
  Transport,
  backoffDelay,
} from '../site/transport.mjs';

const encoder = new TextEncoder();
const decoder = new TextDecoder();

const bytes = (text) => encoder.encode(text);

// --- the parser: bytes in, whole frames out, and nothing cut

test('a frame is handed on only when a blank line closes it', () => {
  const frames = new SseDecoder(64);

  assert.deepEqual(frames.push(bytes('data: abc')), []);
  assert.deepEqual(frames.push(bytes('\n')), []);
  assert.equal(frames.held, 0);

  const events = frames.push(bytes('\n'));

  assert.equal(events.length, 1);
  assert.equal(events[0].kind, 'data');
  assert.equal(decoder.decode(events[0].bytes), 'abc');
});

test('a comment is the keep-alive, not a line', () => {
  const frames = new SseDecoder(64);

  assert.deepEqual(
    frames.push(bytes(':\n\n')).map((event) => event.kind),
    ['comment'],
  );
  assert.equal(frames.held, 0);
});

test('two frames in one chunk are two lines, in order', () => {
  const frames = new SseDecoder(64);
  const events = frames.push(bytes('data: a\n\ndata: b\n\n'));

  assert.deepEqual(
    events.map((event) => decoder.decode(event.bytes)),
    ['a', 'b'],
  );
});

test('a line at the bound is one line and one byte more ends the stream', () => {
  const exact = new SseDecoder(4);
  const events = exact.push(bytes('data: abcd\n\n'));

  assert.equal(decoder.decode(events[0].bytes), 'abcd');

  const over = new SseDecoder(4);

  assert.throws(
    () => over.push(bytes('data: abcde\n\n')),
    (error) => error instanceof SseError && error.kind === 'oversize',
  );
});

test('a line that never ends is bounded while it is held', () => {
  const frames = new SseDecoder(4);

  assert.throws(
    () => frames.push(bytes(`data: ${'x'.repeat(64)}`)),
    (error) => error.kind === 'oversize',
  );
});

test('a frame cut short is never folded into the next', () => {
  const event = new SseDecoder(64);

  event.push(bytes('data: abc\n'));
  assert.throws(
    () => event.end(),
    (error) => error.kind === 'truncated',
  );

  const line = new SseDecoder(64);

  line.push(bytes('data: abc'));
  assert.throws(
    () => line.end(),
    (error) => error.kind === 'truncated',
  );

  const whole = new SseDecoder(64);

  whole.push(bytes('data: abc\n\n'));
  assert.doesNotThrow(() => whole.end());
});

test('a frame this stream never sends is malformed', () => {
  const field = new SseDecoder(64);

  assert.throws(
    () => field.push(bytes('event: x\n\n')),
    (error) => error.kind === 'malformed',
  );

  const twice = new SseDecoder(64);

  assert.throws(
    () => twice.push(bytes('data: a\ndata: b\n\n')),
    (error) => error.kind === 'malformed',
  );

  const empty = new SseDecoder(64);

  assert.throws(
    () => empty.push(bytes('data:\n\n')),
    (error) => error.kind === 'malformed',
  );
});

test('a carriage return before the end of a line is framing', () => {
  const frames = new SseDecoder(64);
  const events = frames.push(bytes('data: abc\r\n\r\n'));

  assert.equal(decoder.decode(events[0].bytes), 'abc');
});

test('a payload is handed on as the bytes it came as, never decoded', () => {
  const frames = new SseDecoder(64);
  const payload = Uint8Array.of(0x7b, 0xff, 0x7d);
  const chunk = new Uint8Array(6 + payload.length + 2);

  chunk.set(bytes('data: '), 0);
  chunk.set(payload, 6);
  chunk.set(Uint8Array.of(0x0a, 0x0a), 6 + payload.length);

  const events = frames.push(chunk);

  assert.deepEqual(Array.from(events[0].bytes), [0x7b, 0xff, 0x7d]);
});

test('a line the relay held across a keep-alive arrives whole', () => {
  const frames = new SseDecoder(64);

  // The relay writes its comment between frames, never inside one.
  assert.deepEqual(frames.push(bytes(':\n\ndata: ab')), [{ kind: 'comment' }]);

  const events = frames.push(bytes('cd\n\n'));

  assert.equal(decoder.decode(events[0].bytes), 'abcd');
});

test('a limit of no bytes is refused', () => {
  assert.throws(() => new SseDecoder(0), RangeError);
});

// --- the writes: one at a time, and bounded

test('only one write is open and lines keep their order', async () => {
  const posted = [];
  const gate = deferred();
  const queue = new PostQueue({
    send: (body, lines) => {
      posted.push({ body, lines });

      return gate.promise;
    },
  });

  assert.equal(queue.push(['one']), true);

  await settle();

  assert.equal(posted.length, 1);
  assert.equal(posted[0].body, 'one\n');

  assert.equal(queue.push(['two', 'three']), true);
  assert.equal(posted.length, 1);

  gate.resolve();
  await settle();

  assert.equal(posted.length, 2);
  assert.equal(posted[1].body, 'two\nthree\n');
  assert.equal(queue.queued, 0);
});

test('at most 32 lines wait, and more is said rather than dropped quietly', async () => {
  const gate = deferred();
  const posted = [];
  let overflow = null;
  const queue = new PostQueue({
    limit: QUEUED_LINE_LIMIT,
    send: (body, lines) => {
      posted.push({ body, lines });

      return gate.promise;
    },
    onOverflow: (detail) => {
      overflow = detail;
    },
  });

  queue.push(['open']);

  for (let at = 0; at < QUEUED_LINE_LIMIT; at += 1) assert.equal(queue.push([`line-${at}`]), true);

  assert.equal(queue.queued, QUEUED_LINE_LIMIT);
  assert.equal(posted.length, 1);

  assert.equal(queue.push(['one-more']), false);
  assert.equal(queue.queued, 0);
  assert.match(overflow, /33 lines over a queue of 32/);
  assert.equal(posted.length, 1);
});

test('the queued bytes are bounded too', async () => {
  let overflow = null;
  const queue = new PostQueue({
    byteLimit: 8,
    send: () => new Promise(() => {}),
    onOverflow: (detail) => {
      overflow = detail;
    },
  });

  assert.equal(queue.push(['1234']), true);
  assert.equal(queue.push(['5678', '9abc']), false);
  assert.equal(queue.queued, 0);
  assert.match(overflow, /bytes over a queue of 8/);
});

test('a write that fails empties the queue and says so', async () => {
  let failed = null;
  const queue = new PostQueue({
    send: () => Promise.reject(new Error('gone')),
    onFailure: (error) => {
      failed = error.message;
    },
  });

  queue.push(['a']);
  await settle();

  assert.equal(failed, 'gone');
  assert.equal(queue.queued, 0);
  assert.equal(queue.busy, false);
});

// --- the waits

test('the outage waits grow from half a second and stop at eight', () => {
  assert.deepEqual(
    Array.from({ length: RETRY_LIMIT }, (unused, at) => backoffDelay(at + 1)),
    [500, 1000, 2000, 4000, 8000, 8000, 8000, 8000],
  );
  assert.equal(RETRY_LIMIT, 8);

  assert.throws(() => backoffDelay(0), RangeError);
  assert.throws(() => backoffDelay(1.5), RangeError);
});

// --- the stream

test('headers open one route down and up, and a line follows them', async () => {
  const clock = fakeClock();
  const urls = [];
  const bodies = [];
  const seen = [];
  const asked = [];

  const fetchImpl = async (url, init) => {
    urls.push(String(url));

    if (init.method === 'POST') {
      bodies.push(init.body);

      return response({ status: 204, type: 'text/plain; charset=utf-8' });
    }

    asked.push(init);

    return response({ body: streamOf(['data: {"type":"hello"}\n', '\n']) });
  };

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 1024,
    fetch: fetchImpl,
    timers: clock.timers,
    random: () => 'abc123',
    hooks: {
      onHeaders: () => {
        seen.push('headers');
        transport.sendUp(['{"type":"hello"}']);
      },
      onLine: (line) => seen.push(`line:${decoder.decode(line)}`),
      onLost: () => seen.push('lost'),
    },
  });

  transport.start();
  await clock.settle();

  assert.equal(urls[0], 'http://127.0.0.1:10804/k/down/abc123');
  assert.equal(urls[1], 'http://127.0.0.1:10804/k/up/abc123');
  assert.equal(bodies[0], '{"type":"hello"}\n');
  assert.deepEqual(seen, ['headers', 'line:{"type":"hello"}']);

  assert.equal(asked[0].headers.accept, 'text/event-stream');
  assert.equal(asked[0].cache, 'no-store');
  assert.equal(asked[0].redirect, 'error');
  assert.equal(asked[0].referrerPolicy, 'no-referrer');
  assert.equal(asked[0].credentials, 'same-origin');

  transport.close();
});

test('an outage is retried eight times, the person asked, then slowly for half an hour', async () => {
  const clock = fakeClock();
  const waits = [];
  let attempts = 0;

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: async () => {
      attempts += 1;

      throw new Error('refused');
    },
    timers: clock.timers,
    random: () => 'r',
    hooks: {
      onWaiting: ({ retry, delay }) => waits.push([retry, delay]),
      onExhausted: () => waits.push('exhausted'),
    },
  });

  transport.start();
  await clock.settle();

  assert.equal(attempts, 1);

  for (const delay of [500, 1000, 2000, 4000, 8000, 8000, 8000, 8000]) {
    assert.equal(clock.nextDelay(), delay);

    await clock.advance(delay);
  }

  assert.equal(attempts, 1 + RETRY_LIMIT);
  assert.deepEqual(waits.at(-1), 'exhausted');

  for (let slow = 0; slow < 60; slow += 1) {
    assert.equal(clock.nextDelay(), SLOW_RETRY_MS);

    await clock.advance(SLOW_RETRY_MS);
  }

  assert.equal(attempts, 1 + RETRY_LIMIT + 60);
  assert.equal(clock.pending(), 0);

  transport.close();
});

test('a loss the page is told of is one attempt: a reconnect asked for then waits for the retry', async () => {
  const clock = fakeClock();
  const lost = [];
  let opens = 0;
  let asks = 0;

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    // A browser refuses a call made on the wrong receiver in the turn it is
    // made: no promise, no stream, and the loss is known at once.
    fetch: () => {
      opens += 1;

      throw new TypeError("Failed to execute 'fetch' on 'Window': Illegal invocation");
    },
    timers: clock.timers,
    random: () => 'r',
    hooks: {
      onLost: ({ kind, attempt }) => {
        lost.push([kind, attempt]);

        // The coordinator's `reconnect`, which the page acts on for every
        // answer it renders while offline. Bounded here so an unbounded
        // transport fails this test instead of hanging it.
        if (asks < 3) {
          asks += 1;
          transport.reconnect();
        }
      },
    },
  });

  transport.start();
  await clock.settle();

  assert.equal(opens, 1, 'one attempt per loss, whatever the page asks for while it is told');
  assert.deepEqual(lost, [['broken', 0]], 'the page hears of the loss once');
  assert.equal(clock.nextDelay(), 500, 'the retry is the transport\'s, at its own backoff');

  await clock.advance(500);

  assert.equal(opens, 2, 'the scheduled retry is the next attempt, and nothing else is');

  transport.reconnect({ manual: true });

  assert.equal(opens, 3, 'a person\'s reconnect opens at once');

  transport.close();
});

test('a ladder that is spent is a person\'s to restart, never a page\'s to spin', async () => {
  const clock = fakeClock();
  let opens = 0;
  let asks = 0;

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: () => {
      opens += 1;

      throw new TypeError("Failed to execute 'fetch' on 'Window': Illegal invocation");
    },
    timers: clock.timers,
    random: () => 'r',
    hooks: {
      onLost: () => {
        // The page answers a loss by asking for a connection again, bounded
        // here so that a ladder walked past fails this test instead of
        // hanging it.
        if (asks < 2) {
          asks += 1;
          transport.reconnect();
        }
      },
    },
  });

  transport.start();
  await clock.settle();

  // Every attempt the ladder has: the burst, then the slow ones, and one
  // more timer for each, until it arms none.
  const bound = RETRY_LIMIT + 60 + 1;

  for (let step = 0; step < bound && clock.nextDelay() !== null; step += 1) {
    await clock.advance(clock.nextDelay());
  }

  assert.equal(clock.pending(), 0, 'the ladder is spent');
  assert.equal(opens, 1 + RETRY_LIMIT + 60, 'every attempt of it was made');

  const spent = opens;

  asks = 0;
  transport.reconnect();
  await clock.settle();

  assert.equal(opens, spent, 'no attempt follows a spent ladder, however often the page asks');

  transport.reconnect({ manual: true });
  await clock.settle();

  assert.equal(opens, spent + 1, 'a person\'s reconnect opens all the same');

  transport.close();
});

test('only a coordinator that says online resets the outage burst', async () => {
  const clock = fakeClock();
  const delays = [];
  let behaviour = 'refuse';

  const fetchImpl = async (url, init) => {
    if (init?.method === 'POST') return response({ status: 204, type: 'text/plain' });

    if (behaviour === 'refuse') throw new Error('refused');

    return response({ body: streamOf([], { end: true }) });
  };

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: fetchImpl,
    timers: clock.timers,
    random: () => 'r',
    hooks: { onWaiting: ({ delay }) => delays.push(delay) },
  });

  transport.start();
  await clock.settle();
  await clock.advance(500);

  assert.deepEqual(delays, [500, 1000]);
  assert.equal(transport.attempts, 2);

  // Headers arrive and the stream ends at once: no reset on headers.
  behaviour = 'open';

  await clock.advance(1000);

  assert.equal(transport.attempts, 3);
  assert.deepEqual(delays, [500, 1000, 2000]);

  transport.noteOnline();

  assert.equal(transport.attempts, 0);

  behaviour = 'refuse';

  transport.reconnect();
  await clock.settle();

  assert.equal(delays.at(-1), 500);

  transport.close();
});

test('returning to the page keeps its stream but cannot prevent idle detection', async () => {
  const clock = fakeClock();
  const lost = [];
  let opened = 0;

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: async () => {
      opened += 1;
      return response({ body: streamOf([':\n\n'], { end: false }) });
    },
    timers: clock.timers,
    random: () => 'r',
    hooks: {
      onHeaders: () => transport.noteOnline(),
      onLost: ({ kind }) => lost.push(kind),
    },
  });

  transport.start();
  await clock.settle();

  assert.deepEqual(lost, []);

  await clock.advance(SSE_IDLE_MS - 1);
  transport.resume();
  assert.equal(opened, 1, 'the current reader stays open');

  assert.deepEqual(lost, []);

  await clock.advance(1);

  assert.deepEqual(lost, ['silent']);

  transport.resume();
  await clock.settle();
  assert.equal(opened, 2, 'returning after a loss reopens the reader');

  // A sleep runs no timer, but the wall clock tells the stream went silent.
  clock.sleep(SSE_IDLE_MS + 1);
  transport.resume();
  await clock.settle();
  assert.equal(opened, 3, 'a stream silent across a sleep is reopened');

  transport.close();
});

test('a write still open after 30 s is let go and never sent again', async () => {
  const clock = fakeClock();
  const lost = [];
  const writes = [];

  const fetchImpl = (url, init) => {
    if (init.method === 'POST') {
      writes.push(String(url));

      return new Promise((resolve, reject) => {
        init.signal.addEventListener('abort', () => reject(new Error('aborted')));
      });
    }

    return Promise.resolve(response({ body: streamOf([], { end: false }) }));
  };

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: fetchImpl,
    timers: clock.timers,
    random: () => 'r',
    hooks: {
      onHeaders: () => {
        transport.noteOnline();
        transport.sendUp(['{"type":"prompt"}']);
      },
      onLost: ({ kind }) => lost.push(kind),
    },
  });

  transport.start();
  await clock.settle();

  assert.equal(writes.length, 1);
  assert.equal(writes[0], 'http://127.0.0.1:10804/k/up/r');

  await clock.advance(POST_DEADLINE_MS - 1);

  assert.deepEqual(lost, []);

  await clock.advance(1);

  assert.deepEqual(lost, ['write']);
  assert.equal(writes.length, 1);

  transport.close();
});

test('a frame this stream never sends ends the stream, never folds it', async () => {
  const clock = fakeClock();
  const lost = [];

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: async () => response({ body: streamOf(['event: nope\n\n'], { end: false }) }),
    timers: clock.timers,
    random: () => 'r',
    hooks: { onLost: ({ kind }) => lost.push(kind) },
  });

  transport.start();
  await clock.settle();

  assert.deepEqual(lost, ['malformed']);

  transport.close();
});

test('a page with no stream takes no lines', async () => {
  const clock = fakeClock();
  const undeliverable = [];

  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: async () => {
      throw new Error('refused');
    },
    timers: clock.timers,
    random: () => 'r',
    hooks: { onUndeliverable: ({ lines }) => undeliverable.push(lines) },
  });

  assert.equal(transport.sendUp(['{"type":"watch"}']), false);
  assert.deepEqual(undeliverable, [1]);

  transport.close();
});

test('headers and a keepalive cannot indefinitely defer the daemon greeting', async () => {
  const clock = fakeClock();
  const lost = [];
  const transport = new Transport({
    base: new URL('http://127.0.0.1:10804/k/'),
    lineLimit: 64,
    fetch: async () => response({ body: streamOf([':\n\n'], { end: false }) }),
    timers: clock.timers,
    random: () => 'r',
    hooks: { onLost: ({ kind }) => lost.push(kind) },
  });
  transport.start();
  await clock.settle();
  await clock.advance(POST_DEADLINE_MS - 1);
  assert.deepEqual(lost, []);
  await clock.advance(1);
  assert.deepEqual(lost, ['handshake']);
  transport.close();
});

// --- the harness: a clock that never sleeps, and streams a test drives

function deferred() {
  let resolve;
  const promise = new Promise((done) => {
    resolve = done;
  });

  return { promise, resolve };
}

async function settle() {
  for (let turn = 0; turn < 8; turn += 1) await new Promise((done) => setImmediate(done));
}

function fakeClock() {
  let now = 0;
  let counted = 0;

  const armed = new Map();
  const timers = {
    setTimeout(callback, delay = 0) {
      counted += 1;
      armed.set(counted, { callback, at: now + Math.max(0, delay) });

      return counted;
    },
    clearTimeout(id) {
      armed.delete(id);
    },
    now: () => now,
  };

  function nextDelay() {
    let soonest = null;

    for (const timer of armed.values()) {
      if (soonest === null || timer.at < soonest) soonest = timer.at;
    }

    return soonest === null ? null : soonest - now;
  }

  async function advance(ms) {
    const target = now + ms;

    for (;;) {
      let due = null;

      for (const [id, timer] of armed) {
        if (timer.at > target) continue;
        if (due === null || timer.at < due[1].at) due = [id, timer];
      }

      if (due === null) break;

      armed.delete(due[0]);
      now = due[1].at;
      due[1].callback();
      await settle();
    }

    now = target;
    await settle();
  }

  const sleep = (ms) => {
    now += ms;
  };

  return { timers, advance, sleep, nextDelay, pending: () => armed.size, settle };
}

function response({ status = 200, type = 'text/event-stream', body = null } = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: (name) => (name.toLowerCase() === 'content-type' ? type : null) },
    body,
  };
}

/** A stream that gives `chunks` and then waits, or ends, as the test says. */
function streamOf(chunks, options = {}) {
  const queue = chunks.map((chunk) => (typeof chunk === 'string' ? bytes(chunk) : chunk));
  const end = options.end === true;

  return {
    getReader() {
      let stopped = false;

      return {
        read() {
          if (stopped) return new Promise(() => {});
          if (queue.length > 0) return Promise.resolve({ value: queue.shift(), done: false });
          if (end) return Promise.resolve({ value: undefined, done: true });

          return new Promise(() => {});
        },
        cancel() {
          stopped = true;
        },
      };
    },
  };
}
