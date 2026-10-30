// The page's authorized transport: one session base, the capability this tab
// was handed, the event stream the core folds, and the three POSTs its
// commands name. A capability never enters a URL, an error message, or a log
// line; every failure is a plain one-line `Error`.

const CAPABILITY = /^[A-Za-z0-9_-]{43}$/;
// The stream's cursor: the authority that wrote the session, the log length,
// and the live file's run and offset. Opaque, so it is checked, never read.
const CURSOR = /^[A-Za-z0-9_-]{43}(:[0-9]{1,20}){3}$/;
/** Where a tab keeps the capability it was handed, per origin. */
const KEY = "lh:capability";

/** One record is at most 16 MiB (`session.rs::RECORD_LIMIT`); its envelope and cursor add 4 KiB. */
export const FRAME_LIMIT = 16 * 1024 * 1024 + 4 * 1024;
/** The first wait before a lost stream is reopened, and the longest one. */
export const BACKOFF_MIN = 500;
export const BACKOFF_MAX = 10_000;

/** The session `session()` armed: what `request` and `stream` speak for. */
let armed = { base: "", capability: null, local: true, fetch: null };

/** The session one page is: its base, its capability, and how it is authorized. */
export function session(location = globalThis.location, realm = {}) {
  const pathname = location && typeof location.pathname === "string" ? location.pathname : "";
  const base = baseOf(pathname);
  if (!base) throw new Error("this page is not a session page");
  const document = realm.document ?? globalThis.document;
  const history = realm.history ?? globalThis.history;
  const storage = realm.storage ?? browserStorage();
  const meta = document?.querySelector?.('meta[name="lh-access"]') ?? null;
  const local = (meta?.getAttribute?.("content") ?? "capability") !== "proxy";
  // The fragment is the startup secret. It is stored and stripped before any
  // request or message can name it, in that order and no other.
  const fragment = typeof location.hash === "string" ? location.hash : "";
  if (fragment) {
    if (local && fragment.startsWith("#cap=") && CAPABILITY.test(fragment.slice(5))) {
      try {
        storage?.setItem?.(KEY, fragment.slice(5));
      } catch (error) {
        // Storage may be off. Reading it below says so; the URL keeps nothing.
      }
    }
    history?.replaceState?.(null, "", pathname + (location.search ?? ""));
  }
  let capability = null;
  if (local) {
    try {
      capability = storage?.getItem?.(KEY) ?? null;
    } catch (error) {
      throw new Error("browser session storage is unavailable: enable it and reopen the private startup link");
    }
    if (!CAPABILITY.test(capability ?? "")) {
      throw new Error("open the private startup link printed by lh to authorize this tab");
    }
  }
  armed = { base, capability, local, fetch: realm.fetch ?? null };
  return { base, capability, local };
}

/**
 * One authorized request. A local page names its capability as a bearer
 * header, never as a cookie another listener shares; the response is never
 * cached, followed, or attributed to a referrer.
 */
export function request(path, options = {}) {
  if (armed.local && !armed.capability) {
    throw new Error("open the private startup link to authorize this tab");
  }
  const headers = { ...(options.headers ?? {}) };
  if (armed.local) headers.authorization = `Bearer ${armed.capability}`;
  const send = armed.fetch ?? ((...args) => globalThis.fetch(...args));
  return send(path, {
    ...options,
    headers,
    credentials: armed.local ? "omit" : "same-origin",
    cache: "no-store",
    redirect: "error",
    referrerPolicy: "no-referrer",
  });
}

/**
 * The frame parser of `text/event-stream`, as bytes arrive in any split. A
 * frame is bounded: one record plus its envelope, and a client that reads a
 * larger one stops rather than buffering forever. `data:` lines join with a
 * newline, an `id:` is one cursor, and a comment (`:` ping) says nothing.
 */
export function sse({ onEvent, onCursor } = {}) {
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let line = [];
  let size = 0;
  let data = [];
  let id = "";
  const frame = () => {
    size = 0;
    const json = data.join("\n");
    const cursor = id;
    data = [];
    id = "";
    if (!json) return;
    let event;
    try {
      event = JSON.parse(json);
    } catch (error) {
      throw new Error("the stream frame is not JSON");
    }
    // Validated only now: a frame that parses is what reaches the core.
    if (!event || typeof event !== "object" || typeof event.type !== "string") {
      throw new Error("the stream frame is not an event");
    }
    onEvent?.(event);
    if (cursor) onCursor?.(cursor);
  };
  const text = (value) => {
    if (value === "") {
      frame();
    } else if (value.startsWith(":")) {
      // A comment keeps the connection warm and carries nothing else.
    } else if (value.startsWith("data:")) {
      data.push(value.slice(5).replace(/^ /, ""));
    } else if (value.startsWith("id:")) {
      const cursor = value.slice(3).replace(/^ /, "");
      if (!CURSOR.test(cursor)) throw new Error("the stream sent an invalid cursor");
      id = cursor;
    }
  };
  return (bytes) => {
    let start = 0;
    while (start < bytes.length) {
      const end = bytes.indexOf(10, start);
      const through = end < 0 ? bytes.length : end + 1;
      size += through - start;
      if (size > FRAME_LIMIT) throw new Error("the stream frame exceeds the limit");
      // A newline never falls inside a UTF-8 sequence, so a line decodes here.
      line.push(decoder.decode(bytes.subarray(start, end < 0 ? through : end), { stream: true }));
      if (end >= 0) {
        const whole = line.join("");
        line = [];
        text(whole.endsWith("\r") ? whole.slice(0, -1) : whole);
      }
      start = through;
    }
  };
}

/**
 * Read `GET {base}/view` until the signal aborts, folding every event into
 * `onEvent`. A lost or refused stream is reopened with a backoff capped at
 * 10 s, and the place it read to travels as both `?from=` and `Last-Event-ID`,
 * so a reconnect resumes instead of replaying.
 *
 * `onOpen` and `onLost(ms)` say what the stream itself is doing; `onCursor`
 * receives each frame's cursor after its event was folded.
 */
export async function stream({
  from = "0",
  signal,
  onEvent,
  onOpen,
  onLost,
  onCursor,
  min = BACKOFF_MIN,
  max = BACKOFF_MAX,
} = {}) {
  let cursor = typeof from === "string" && (from === "0" || CURSOR.test(from)) ? from : "0";
  let wait = 0;
  for (;;) {
    if (signal?.aborted) return;
    const control = new AbortController();
    const abort = () => control.abort();
    signal?.addEventListener?.("abort", abort);
    try {
      const response = await request(
        `${armed.base}/view?from=${encodeURIComponent(cursor)}`,
        {
          signal: control.signal,
          headers: cursor === "0" ? {} : { "last-event-id": cursor },
        },
      );
      if (!response.ok) throw new Error(`the stream was refused (${response.status})`);
      const type = String(response.headers?.get?.("content-type") ?? "").split(";")[0].trim().toLowerCase();
      if (type !== "text/event-stream") throw new Error("the stream is not an event stream");
      const wire = response.headers?.get?.("x-lh-wire");
      if (wire && wire !== "lh-wire-1") throw new Error("the stream speaks a wire this page does not");
      const reader = response.body.getReader();
      wait = 0;
      onOpen?.();
      const consume = sse({ onEvent, onCursor: (id) => { cursor = id; onCursor?.(id); } });
      try {
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          consume(value);
        }
      } finally {
        await reader.cancel?.().catch?.(() => {});
      }
    } catch (error) {
      // A refused, dropped, or unreadable stream is the same news: reopen it.
      // Network detail and the request itself never reach a message.
    } finally {
      signal?.removeEventListener?.("abort", abort);
    }
    if (signal?.aborted) return;
    wait = wait ? Math.min(wait * 2, max) : min;
    onLost?.(wait);
    await sleep(wait, signal);
  }
}

/** A prompt, or a `/` command, with the identity this view observed. */
export function prompt(base, text, target) {
  const body = { text: String(text ?? "") };
  if (target) {
    body.target = {
      incarnation: target.incarnation,
      run: target.run ?? null,
      seen: target.seen,
    };
  }
  return post(`${base}/prompt`, body);
}

/** The answer to one waiting call: the authority's word, not the core's. */
export function answer(base, { incarnation, run, id, choice } = {}) {
  const word = { allow_once: "allow", deny: "deny", cancelled: "cancel" }[choice];
  if (!word) throw new Error("the core asked for an answer this page cannot send");
  return post(`${base}/answer`, { incarnation, run, id, choice: word });
}

/** Stop one observed run; never a newer process's. */
export function cancel(base, { incarnation, run } = {}) {
  return post(`${base}/cancel`, { incarnation, run });
}

async function post(path, body) {
  const response = await request(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const text = typeof response.text === "function" ? await response.text() : "";
  let parsed = null;
  try {
    parsed = text ? JSON.parse(text) : null;
  } catch (error) {
    parsed = null;
  }
  if (!response.ok) {
    const name = parsed && typeof parsed.error === "string" ? parsed.error : `the request failed (${response.status})`;
    throw new Error(name);
  }
  return parsed ?? {};
}

/**
 * The base of a session page: `/s/ID/`, `/s/ID` and `/s/ID/app.html` are the
 * same session, and nothing else is one. A landing link opens the first.
 */
export function baseOf(pathname) {
  // A session's id may hold a parent: `/s/parent/child/` is one page. The
  // page file is the last segment's, and a segment never starts with a dot.
  const path = String(pathname ?? "").replace(/\/app\.html$/, "");
  const match = /^\/s\/((?:[A-Za-z0-9_-][A-Za-z0-9_.-]*\/)*[A-Za-z0-9_-][A-Za-z0-9_.-]*)\/?$/.exec(path);
  return match ? `/s/${match[1]}` : null;
}

function browserStorage() {
  try {
    return globalThis.sessionStorage ?? null;
  } catch (error) {
    return null;
  }
}

function sleep(ms, signal) {
  return new Promise((resolve) => {
    const done = () => {
      clearTimeout(at);
      signal?.removeEventListener?.("abort", done);
      resolve();
    };
    const at = setTimeout(done, ms);
    signal?.addEventListener?.("abort", done);
  });
}
