// Pure Wasm C-ABI bridge to `lh-web`: zero DOM, bounded exchange.

export const OUTPUT_LIMIT = 2 * 1024 * 1024;
export const INPUT_SLACK = 64 * 1024;

const ENCODER = new TextEncoder();
const DECODER = new TextDecoder();

export class Bridge {
  constructor(exports) {
    this.exports = exports;
    this.memory = exports.memory;

    if (!this.memory) throw new Error('the module has no memory');
    if (typeof exports.lh_room !== 'function' || typeof exports.lh_take !== 'function') {
      throw new Error('the module has no lh_room and lh_take');
    }

    this.limit = exports.lh_line_limit?.();
    this.draftLimit = exports.lh_draft_limit?.();
    this.markdownLimit = exports.lh_markdown_limit?.();

    if (!Number.isInteger(this.limit) || this.limit <= 0) {
      throw new Error('the module named no line limit');
    }
    if (!Number.isInteger(this.draftLimit) || this.draftLimit <= 0 || this.draftLimit > this.limit) {
      throw new Error('the module named no draft limit');
    }
    if (
      !Number.isInteger(this.markdownLimit) ||
      this.markdownLimit <= 0 ||
      this.markdownLimit > this.limit ||
      typeof exports.lh_markdown !== 'function'
    ) {
      throw new Error('the module has no Markdown projection');
    }

    this.commands = this.read(exports.lh_commands?.() ?? 0);

    if (!Array.isArray(this.commands)) {
      throw new Error('the module named no commands');
    }
  }

  static async open(url) {
    const response = await fetch(url, {
      cache: 'no-cache',
      credentials: 'same-origin',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
    });

    if (!response.ok) throw new Error(`web.wasm answered ${response.status}`);

    const type = response.headers?.get?.('content-type') ?? '';
    const streaming =
      typeof WebAssembly.instantiateStreaming === 'function' &&
      type.toLowerCase().includes('application/wasm');
    const { instance } = streaming
      ? await WebAssembly.instantiateStreaming(response, {})
      : await WebAssembly.instantiate(await response.arrayBuffer(), {});

    return new Bridge(instance.exports);
  }

  /** Send `!action` JSON or `+line` daemon bytes; returns `{ up, state, ... }`. */
  call(input) {
    const answer = this.exchange(input, this.exports.lh_take);

    // An action the module did not recognize answers nothing: the page says
    // so and stays alive instead of treating silence as a broken exchange.
    if (answer === null) return null;
    if (typeof answer !== 'object' || !answer.state) {
      throw new Error('an answer without state');
    }

    return answer;
  }

  /** Encode a page action as `!{json}` bytes and invoke `lh_take`. */
  action(payload) {
    return this.call(ENCODER.encode(`!${JSON.stringify(payload)}`));
  }

  /** Feed one raw daemon wire line (`+` + bytes) into `lh_take`. */
  line(bytes) {
    const framed = new Uint8Array(bytes.length + 1);

    framed[0] = 0x2b; // '+'
    framed.set(bytes, 1);

    return this.call(framed);
  }

  /** Project Markdown text into a bounded safe token stream. */
  markdown(text) {
    if (text.length === 0 || text.length > this.markdownLimit) return null;

    const input = ENCODER.encode(text);

    if (input.length > this.markdownLimit) return null;

    return this.exchange(input, this.exports.lh_markdown);
  }

  exchange(input, take) {
    if (!(input instanceof Uint8Array)) throw new Error('bytes in');
    if (input.length === 0 || input.length > this.limit + INPUT_SLACK) {
      throw new Error(`an input of ${input.length} bytes`);
    }

    const room = this.exports.lh_room(input.length);

    if (!room) throw new Error('the adapter refused the size');

    const writable = new Uint8Array(this.memory.buffer);

    if (room + input.length > writable.length) {
      throw new Error('the adapter gave no room for it');
    }

    writable.set(input, room);

    return this.read(take(input.length));
  }

  read(framed) {
    if (!framed) return null;

    const view = new DataView(this.memory.buffer);
    const length = view.getUint32(framed, true);
    const start = framed + 4;

    if (length === 0 || length > OUTPUT_LIMIT) {
      throw new Error(`an answer of ${length} bytes`);
    }
    if (start + length > this.memory.buffer.byteLength) {
      throw new Error('an answer past its memory');
    }

    const slice = new Uint8Array(this.memory.buffer, start, length);

    return JSON.parse(DECODER.decode(slice));
  }
}
