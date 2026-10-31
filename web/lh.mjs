// The browser's side of the lh C ABI: instantiate, send one JSON message,
// decode one packed frame. No build step and no Rust DOM framework.
export const ABI_VERSION = 1;
export const SCHEMA = 1;

const STYLE = ["plain", "user", "secondary", "accent", "name", "bold", "italic", "bold_italic", "link", "code"];
const BLOCK = ["none", "banner", "user", "reply", "call", "output", "note", "input", "status"];
const FILL = ["none", "user", "badge"];
const HIT = ["none", "latest", "session", "answer_yes", "answer_no", "jump_start", "jump_end", "cancel", "pick"];
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

/** Instantiate a module, or use an already instantiated export object. */
export async function load(source, env = {}) {
  if (source && typeof source.lh_abi_version === "function") return Guest.create(source, env);
  const module = source instanceof WebAssembly.Module
    ? source
    : await WebAssembly.compile(source);
  const instance = await WebAssembly.instantiate(module, {});
  return Guest.create(instance.exports, env);
}

/** One core instance. A guest is not safe to use after `dispose`. */
export class Guest {
  constructor(exports) {
    if (exports.lh_abi_version() !== ABI_VERSION) {
      throw new Error(`lh ABI ${exports.lh_abi_version()} is not ${ABI_VERSION}`);
    }
    this.exports = exports;
    this.id = 0;
    this.out = 0;
  }

  /** Create a core from a JSON-compatible environment. */
  static create(exports, env = {}) {
    const guest = new Guest(exports);
    const bytes = encoder.encode(JSON.stringify(env));
    const ptr = guest.#write(bytes);
    try {
      guest.id = exports.lh_new(ptr, bytes.length);
    } finally {
      exports.lh_dealloc(ptr, Math.max(1, bytes.length));
    }
    if (guest.id === 0) throw new Error("lh_new refused the environment");
    guest.out = exports.lh_alloc(4);
    if (guest.out === 0) {
      // The instance exists: a guest that cannot poll it gives it back.
      guest.dispose();
      throw new Error("lh_alloc refused the frame length");
    }
    return guest;
  }

  /**
   * Send one JSON message and return the ABI's code. What it asked the host to
   * do is read with `commands()`; an unknown message is a decode failure the
   * core reports rather than guesses at. Throws on a refused or disposed
   * instance.
   */
  dispatch(message) {
    this.#live();
    const bytes = encoder.encode(JSON.stringify(message));
    const ptr = this.#write(bytes);
    let code;
    try {
      code = this.exports.lh_dispatch(this.id, ptr, bytes.length);
    } finally {
      this.exports.lh_dealloc(ptr, Math.max(1, bytes.length));
    }
    if (code === 1) throw new Error("lh_dispatch rejected the message");
    if (code === 2) throw new Error("lh_dispatch got a disposed instance");
    if (code !== 0) throw new Error(`lh_dispatch returned ${code}`);
    return code;
  }

  /** Poll the current frame. The returned bytes are a private copy. */
  frame() {
    return decodeFrame(this.#poll(0));
  }

  /**
   * Poll the commands the last dispatch asked for, as JSON. The buffer holds
   * until the next dispatch replaces it, so reading it twice is the same read.
   */
  commands() {
    return JSON.parse(decoder.decode(this.#poll(1)));
  }

  /**
   * Poll the document the page paints: the rows of the transcript window, or
   * only the rows that follow the last poll, the window's first id, and the
   * live block when it changed. `gen` moves on a rebuild: a page that sees it
   * change drops every element it holds.
   */
  doc() {
    return JSON.parse(decoder.decode(this.#poll(3)));
  }

  /**
   * Poll the state packet: the session's facts, the turn, the status tokens,
   * the prompt, the approval that waits, and the picker.
   */
  state() {
    return JSON.parse(decoder.decode(this.#poll(2)));
  }

  /** Drop the core. A second call is a no-op. */
  dispose() {
    if (!this.id) return;
    this.exports.lh_dispose(this.id);
    this.id = 0;
    if (this.out) this.exports.lh_dealloc(this.out, 4);
    this.out = 0;
  }

  #live() {
    if (!this.id) throw new Error("lh guest is disposed");
  }

  #poll(kind) {
    this.#live();
    const ptr = this.exports.lh_poll(this.id, kind, this.out);
    if (ptr === 0) throw new Error(`lh_poll refused kind ${kind}`);
    const length = new DataView(this.exports.memory.buffer).getUint32(this.out, true);
    return new Uint8Array(this.exports.memory.buffer, ptr, length).slice();
  }

  #write(bytes) {
    const ptr = this.exports.lh_alloc(bytes.length);
    if (ptr === 0) throw new Error("lh_alloc failed");
    // Read the view after the call: a grow replaces the memory buffer.
    new Uint8Array(this.exports.memory.buffer, ptr, bytes.length).set(bytes);
    return ptr;
  }
}

/** Decode `LHS1` schema 1. Unknown schema is an error, never a guess. */
export function decodeFrame(bytes) {
  if (bytes.length < 28) throw new Error("lh frame is shorter than its header");
  if (String.fromCharCode(...bytes.subarray(0, 4)) !== "LHS1") {
    throw new Error("lh frame has no LHS1 magic");
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const schema = view.getUint32(4, true);
  if (schema !== SCHEMA) throw new Error(`lh frame schema ${schema} is not ${SCHEMA}`);
  const epoch = view.getUint32(8, true);
  const width = view.getUint16(12, true);
  const height = view.getUint16(14, true);
  const cursorRow = view.getUint16(16, true);
  const cursorColumn = view.getUint16(18, true);
  const rowCount = view.getUint32(20, true);
  const stringBytes = view.getUint32(24, true);
  const rowsAt = 28;
  const spansAt = rowsAt + rowCount * 11;
  let spanCount = 0;
  let hitCount = 0;
  const rows = [];
  for (let index = 0; index < rowCount; index += 1) {
    const at = rowsAt + index * 11;
    const row = {
      key: view.getUint32(at, true),
      block: BLOCK[bytes[at + 4]] ?? "unknown",
      fill: FILL[bytes[at + 5]] ?? "unknown",
      flags: bytes[at + 6],
      spans: [],
      hits: [],
    };
    const spans = view.getUint16(at + 7, true);
    const hits = view.getUint16(at + 9, true);
    row.spanCount = spans;
    row.hitCount = hits;
    spanCount += spans;
    hitCount += hits;
    rows.push(row);
  }
  const hitsAt = spansAt + spanCount * 9;
  const stringsAt = hitsAt + hitCount * 17;
  if (stringsAt + stringBytes !== bytes.length) {
    throw new Error("lh frame length does not match its row, span, and hit counts");
  }
  const string = (offset, length) => {
    if (offset + length > stringBytes) throw new Error("lh frame string is out of range");
    return decoder.decode(bytes.subarray(stringsAt + offset, stringsAt + offset + length));
  };
  let span = 0;
  let hit = 0;
  for (const row of rows) {
    for (let index = 0; index < row.spanCount; index += 1) {
      const at = spansAt + span * 9;
      row.spans.push({
        style: STYLE[bytes[at]] ?? "unknown",
        text: string(view.getUint32(at + 1, true), view.getUint32(at + 5, true)),
      });
      span += 1;
    }
    for (let index = 0; index < row.hitCount; index += 1) {
      const at = hitsAt + hit * 17;
      row.hits.push({
        kind: HIT[bytes[at]] ?? "unknown",
        start: view.getUint32(at + 1, true),
        end: view.getUint32(at + 5, true),
        value: string(view.getUint32(at + 9, true), view.getUint32(at + 13, true)),
      });
      hit += 1;
    }
    row.text = row.spans.map((part) => part.text).join("");
    delete row.spanCount;
    delete row.hitCount;
  }
  return {
    schema,
    epoch,
    width,
    height,
    cursor: cursorRow === 0xffff ? null : { row: cursorRow, column: cursorColumn },
    rows,
  };
}
