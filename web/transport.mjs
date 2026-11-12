import { parse, stringify } from "./json.mjs";

const CAPABILITY = /^[A-Za-z0-9_-]{43}$/;
const CURSOR = /^[A-Za-z0-9_-]{43}(:[0-9]{1,20}){3}$/;
const KEY = "lh:capability";
const NAME = /^[A-Z][A-Za-z0-9]{0,127}$/;

export const FRAME_LIMIT = 16 * 1024 * 1024 + 4 * 1024;
export const FRAME_LINES = 1024;
export const REQUEST_LIMIT = 8;
export const BODY_LIMIT = 1_576_960;
export const REQUEST_MS = 30_000;
export const IDLE_MS = 60_000;
export const RETRY_MS = 300_000;
export const BACKOFF_MIN = 500;
export const BACKOFF_MAX = 10_000;

export const clock = {
  now: () => performance.now(),
  wall: () => Date.now(),
  random: () => Math.random(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: id => clearTimeout(id),
};

class TransportError extends Error {}

function failure(name, status = 0) {
  const error = new TransportError(NAME.test(name) ? name : "TransportFailed");
  error.status = status;
  error.uncertain = status === 0 || status >= 500;
  if (name === "RuntimeDisconnected") error.uncertain = false;
  return error;
}

export function startupError(error) {
  const messages = {
    AuthorizationRequired: "Reopen the private startup file printed by lh to authorize this tab.",
    StorageUnavailable: "Enable browser session storage, then reopen the private startup file.",
    InvalidSession: "Open a session using the private startup file printed by lh.",
    Unauthorized: "Authorization expired. Reopen the private startup file printed by lh.",
    RequestTimeout: "lh did not respond in time. Check the connection, then reload this page.",
    RequestAborted: "Connection closed. Reload this page to reconnect.",
    ClientMissing: "This build has no browser core. Rebuild lh with the WebAssembly artifact.",
    UiSettings: "Could not load UI settings. Check the running lh server, then reload.",
  };
  return messages[error?.message] ?? "Could not start the browser client. Check the lh build and connection, then reload.";
}

export function baseOf(pathname) {
  if (typeof pathname !== "string" || pathname.length > 2048) return null;
  const path = pathname.replace(/\/app\.html$/, "");
  const match = /^\/s\/((?:[A-Za-z0-9_-][A-Za-z0-9_.-]*\/)*[A-Za-z0-9_-][A-Za-z0-9_.-]*)\/?$/.exec(path);
  return match ? `/s/${match[1]}` : null;
}

/** One page owns its credentials, requests, recipient and cancellation. */
export function session(location = globalThis.location, realm = {}) {
  const pathname = typeof location?.pathname === "string" ? location.pathname : "";
  const base = baseOf(pathname);
  if (!base || pathname.length > 2048) throw failure("InvalidSession");

  const document = realm.document ?? globalThis.document;
  const history = realm.history ?? globalThis.history;
  const local = document?.querySelector?.('meta[name="lh-access"]')?.getAttribute?.("content") !== "proxy";
  let storage;
  try {
    storage = realm.storage ?? globalThis.sessionStorage;
  } catch {
    storage = null;
  }

  const fragment = typeof location.hash === "string" ? location.hash : "";
  let capability = null;
  let unavailable = false;
  try {
    if (local && fragment.length === 48 && fragment.startsWith("#cap=") && CAPABILITY.test(fragment.slice(5))) {
      if (!storage?.setItem) throw failure("StorageUnavailable");
      storage.setItem(KEY, fragment.slice(5));
    }
    if (local) {
      if (!storage?.getItem) throw failure("StorageUnavailable");
      capability = storage.getItem(KEY);
    }
  } catch {
    unavailable = true;
  } finally {
    // Strip even when storage fails. Never send the fragment to a request.
    if (fragment) history?.replaceState?.(null, "", pathname + (location.search ?? ""));
  }
  if (unavailable) throw failure("StorageUnavailable");
  if (local && !CAPABILITY.test(capability ?? "")) throw failure("AuthorizationRequired");

  return new Transport(base, capability, local, realm);
}

class Transport {
  constructor(base, capability, local, realm) {
    this.base = base;
    this.capability = capability;
    this.local = local;
    this.fetch = realm.fetch ?? globalThis.fetch;
    this.clock = realm.clock ?? clock;
    this.recipient = null;
    this.pending = new Set();
    this.streamControl = null;
    this.closed = false;
  }

  cancel() {
    this.streamControl?.abort();
    for (const scope of this.pending) scope.abort(failure("RequestAborted"));
  }

  dispose() {
    this.closed = true;
    this.cancel();
    this.capability = null;
    this.recipient = null;
  }

  scope(signal, ms) {
    if (this.closed || signal?.aborted) throw failure("RequestAborted");
    if (this.pending.size >= REQUEST_LIMIT) throw failure("ClientCapacity");
    const control = new AbortController();
    let reject;
    let timer = null;
    const cancelled = new Promise((_, fail) => { reject = fail; });
    const abort = error => {
      if (control.signal.aborted) return;
      control.abort(error);
      reject(error);
    };
    const external = () => abort(failure("RequestAborted"));
    const scope = {
      signal: control.signal,
      abort,
      arm: delay => {
        this.clock.clearTimeout(timer);
        timer = this.clock.setTimeout(() => abort(failure("RequestTimeout")), delay);
      },
      run: async work => {
        try {
          if (control.signal.aborted) throw control.signal.reason;
          return await Promise.race([cancelled, Promise.resolve().then(() => {
            if (control.signal.aborted) throw control.signal.reason;
            return work(control.signal);
          })]);
        } finally {
          this.clock.clearTimeout(timer);
          signal?.removeEventListener("abort", external);
          this.pending.delete(scope);
        }
      },
    };
    signal?.addEventListener("abort", external, { once: true });
    this.pending.add(scope);
    scope.arm(ms);
    return scope;
  }

  headers(options) {
    const headers = { ...options.headers };
    if (this.recipient) headers["x-lh-view"] = this.recipient;
    if (this.local) headers.authorization = `Bearer ${this.capability}`;
    return headers;
  }

  async send(path, options, signal, asset = false) {
    if (!asset) {
      const url = new URL(path, "http://lh.invalid");
      if (!path.startsWith(`${this.base}/`) || url.pathname !== path.split("?")[0]) {
        throw failure("InvalidRequest");
      }
    }
    try {
      const fetch = this.fetch;
      return await fetch(path, {
        ...options,
        signal,
        headers: asset ? {} : this.headers(options),
        mode: "same-origin",
        credentials: this.local ? "omit" : "same-origin",
        cache: "no-store",
        redirect: "error",
        referrerPolicy: "no-referrer",
      });
    } catch {
      throw failure("TransportFailed");
    }
  }

  /** Finite responses are read under the same deadline as their headers. */
  async request(path, options = {}, timeout = REQUEST_MS) {
    if (options.body != null && (typeof options.body !== "string" || options.body.length > BODY_LIMIT || new TextEncoder().encode(options.body).length > BODY_LIMIT)) {
      throw failure("RequestTooLong", 400);
    }
    const scope = this.scope(options.signal, timeout);
    return scope.run(async signal => {
      const response = await this.send(path, options, signal);
      return this.buffer(response, signal);
    });
  }

  async asset(path, { signal } = {}) {
    const scope = this.scope(signal, REQUEST_MS);
    return scope.run(async signal => {
      const response = await this.send(path, {}, signal, true);
      if (!response.ok) throw failure("ClientMissing");
      const bytes = await readBody(response, signal);
      return bytes;
    });
  }

  async buffer(response, signal) {
    const bytes = await readBody(response, signal);
    return {
      ok: response.ok,
      status: response.status,
      headers: response.headers,
      text: async () => new TextDecoder("utf-8", { fatal: true }).decode(bytes),
      blob: async () => new Blob([bytes]),
    };
  }

  async post(path, body, { signal, timeout = REQUEST_MS } = {}) {
    const response = await this.request(path, {
      method: "POST",
      signal,
      headers: { "content-type": "application/json" },
      body: stringify(body),
    }, timeout);
    return result(response, this.clock);
  }

  prompt(text, target) {
    return this.post(`${this.base}/prompt`, { text: String(text ?? ""), target });
  }

  answer({ incarnation, run, id, choice }) {
    const word = { allow_once: "allow", deny: "deny", cancelled: "cancel" }[choice];
    if (!word) throw failure("InvalidAnswer");
    return this.post(`${this.base}/answer`, { incarnation, run, id, choice: word });
  }

  cancelRun(target) {
    return this.post(`${this.base}/cancel`, target);
  }

  sendNow(target) {
    return this.post(`${this.base}/send-now`, target);
  }

  acknowledge(ack) {
    return this.post(`${this.base}/ack`, ack);
  }

  async receive(signal, timeout) {
    const answer = await this.post(`${this.base}/receive`, this.recipient, { signal, timeout });
    if (!CAPABILITY.test(answer.recipient ?? "")) throw failure("InvalidStream", 400);
    if (!signal.aborted && !this.closed) this.recipient = answer.recipient;
  }

  /** Discovery and reads retry; admissions, answers and cancellation never do. */
  async stream({ from = "0", signal, onEvent, onOpen, onLost, onRefused, onCursor } = {}) {
    this.streamControl?.abort();
    const lifetime = new AbortController();
    this.streamControl = lifetime;
    const abort = () => lifetime.abort();
    signal?.addEventListener("abort", abort, { once: true });
    if (signal?.aborted) abort();
    let cursor = from === "0" || CURSOR.test(from) ? from : "0";
    let wait = 0;
    let outage = null;
    const alive = () => !this.closed && !lifetime.signal.aborted;
    try {
      while (alive()) {
        const began = this.clock.now();
        let opened = false;
        let retryAfter = 0;
        const remaining = () => outage === null ? RETRY_MS : RETRY_MS - (this.clock.now() - outage);
        if (remaining() <= 0) {
          onRefused?.("ReconnectExpired");
          return;
        }
        try {
          await this.receive(lifetime.signal, Math.min(REQUEST_MS, remaining()));
          if (!alive()) return;
          const scope = this.scope(lifetime.signal, Math.min(REQUEST_MS, remaining()));
          await scope.run(async signal => {
            const response = await this.send(`${this.base}/view?from=${encodeURIComponent(cursor)}`, {
              headers: cursor === "0" ? {} : { "last-event-id": cursor },
            }, signal);
            if (!alive() || signal.aborted) {
              void response.body?.cancel?.().catch(() => {});
              return;
            }
            if (!response.ok) {
              const reply = await this.buffer(response, signal);
              await result(reply, this.clock);
            }
            const type = response.headers?.get("content-type")?.split(";")[0].trim().toLowerCase();
            if (type !== "text/event-stream") {
              void response.body?.cancel?.().catch(() => {});
              throw failure("InvalidStream", 400);
            }
            const wire = response.headers?.get("x-lh-wire");
            if (wire && wire !== "lh-wire-1") {
              void response.body?.cancel?.().catch(() => {});
              throw failure("IncompatibleStream", 400);
            }
            scope.arm(IDLE_MS);
            opened = true;
            onOpen?.();
            const consume = sse({
              onFrame: () => scope.arm(IDLE_MS),
              onEvent: event => { if (alive() && !signal.aborted) onEvent?.(event); },
              onCursor: id => {
                if (!alive() || signal.aborted) return;
                if (id !== cursor) {
                  wait = 0;
                  outage = null;
                }
                cursor = id;
                onCursor?.(id);
              },
            });
            await withReader(response, signal, async reader => {
              while (alive() && !signal.aborted) {
                const { value, done } = await reader.read();
                if (!alive() || signal.aborted || done) return;
                try {
                  consume(value);
                } catch {
                  throw failure("InvalidStream", 400);
                }
              }
            });
          });
        } catch (error) {
          if (!alive() || error.message === "RequestAborted") return;
          const status = error.status;
          const transient = !status || status >= 500 || [408, 425, 429].includes(status) || error.message === "RuntimeCursor";
          if (!transient) {
            onRefused?.(NAME.test(error.message) ? error.message : "StreamRefused");
            return;
          }
          retryAfter = error.retryAfter ?? 0;
        }
        if (!alive()) return;
        outage ??= opened ? this.clock.now() : began;
        wait = wait ? Math.min(wait * 2, BACKOFF_MAX) : BACKOFF_MIN;
        const delay = Math.max(Math.floor(wait * (0.5 + this.clock.random() * 0.5)), retryAfter);
        if (delay >= remaining()) {
          onRefused?.("ReconnectExpired");
          return;
        }
        onLost?.(delay);
        if (!alive()) return;
        // The wait itself is owned, so dispose also cancels a sleeping stream.
        const scope = this.scope(lifetime.signal, delay);
        try {
          await scope.run(() => new Promise(() => {}));
        } catch (error) {
          if (error.message !== "RequestTimeout") return;
        }
      }
    } finally {
      signal?.removeEventListener("abort", abort);
      lifetime.abort();
      if (this.streamControl === lifetime) this.streamControl = null;
    }
  }
}

async function result(response, clock) {
  let value;
  try {
    value = parse(await response.text());
  } catch {
    throw failure("InvalidResponse", response.ok ? 400 : response.status);
  }
  if (!response.ok) {
    const error = failure(NAME.test(value?.error ?? "") ? value.error : "RequestRefused", response.status);
    const after = response.headers?.get("retry-after");
    if (after) {
      const ms = /^\d+$/.test(after) ? Number(after) * 1000 : Date.parse(after) - clock.wall();
      if (Number.isFinite(ms)) error.retryAfter = Math.max(0, ms);
    }
    throw error;
  }
  return value;
}

async function withReader(response, signal, work) {
  const reader = response.body.getReader();
  const cancel = () => { void reader.cancel().catch(() => {}); };
  signal.addEventListener("abort", cancel, { once: true });
  try {
    if (signal.aborted) throw failure("RequestAborted");
    return await work(reader);
  } catch (error) {
    if (signal.aborted) throw signal.reason;
    if (error instanceof TransportError) throw error;
    throw failure("TransportFailed");
  } finally {
    signal.removeEventListener("abort", cancel);
    cancel();
  }
}

/** Fixed slabs charge bytes rather than the network's arbitrary chunk count. */
async function readBody(response, signal) {
  return withReader(response, signal, async reader => {
    const parts = [];
    let length = 0;
    let used = 0;
    let part;
    for (;;) {
      const { value, done } = await reader.read();
      if (signal.aborted) throw failure("RequestAborted");
      if (done) break;
      if (value.length > FRAME_LIMIT - length) throw failure("ResponseTooLong", 400);
      length += value.length;
      for (let at = 0; at < value.length;) {
        if (!part || used === part.length) {
          part = new Uint8Array(Math.min(64 * 1024, FRAME_LIMIT - (length - value.length + at)));
          parts.push(part);
          used = 0;
        }
        const count = Math.min(part.length - used, value.length - at);
        part.set(value.subarray(at, at + count), used);
        used += count;
        at += count;
      }
    }
    const bytes = new Uint8Array(length);
    let at = 0;
    for (const part of parts) {
      const count = Math.min(part.length, length - at);
      bytes.set(part.subarray(0, count), at);
      at += count;
    }
    return bytes;
  });
}

/** A frame and its line count are bounded even when input arrives one byte at a time. */
export function sse({ onEvent, onCursor, onFrame } = {}) {
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let bytes = new Uint8Array(4096);
  let length = 0;
  let start = 0;
  let lines = 0;
  return input => {
    for (let at = 0; at < input.length;) {
      const newline = input.indexOf(10, at);
      const end = newline < 0 ? input.length : newline + 1;
      const count = end - at;
      if (count > FRAME_LIMIT - length) throw failure("FrameTooLong", 400);
      if (length + count > bytes.length) {
        const grown = new Uint8Array(Math.min(FRAME_LIMIT, Math.max(length + count, bytes.length * 2)));
        grown.set(bytes.subarray(0, length));
        bytes = grown;
      }
      bytes.set(input.subarray(at, end), length);
      length += count;
      at = end;
      if (newline < 0) continue;
      if (++lines > FRAME_LINES) throw failure("FrameTooLong", 400);
      const blank = length - start === 1 || (length - start === 2 && bytes[start] === 13);
      start = length;
      if (!blank) continue;
      const text = decoder.decode(bytes.subarray(0, length));
      const data = [];
      let id = "";
      for (const line of text.split(/\r?\n/)) {
        if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
        if (line.startsWith("id:")) {
          id = line.slice(3).replace(/^ /, "");
          if (!CURSOR.test(id)) throw failure("InvalidStream", 400);
        }
      }
      if (data.length) {
        const event = parse(data.join("\n"));
        if (!event || typeof event !== "object" || typeof event.type !== "string") throw failure("InvalidStream", 400);
        onEvent?.(event);
        if (id) onCursor?.(id);
      }
      length = 0;
      start = 0;
      lines = 0;
      onFrame?.();
    }
  };
}
