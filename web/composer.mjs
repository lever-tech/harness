// The composer: a textarea that is authoritative while the reader types, one
// `TextEdit` per change, and one `setRangeText` for every change the core
// makes. No prompt text is kept anywhere but the core and this field.

/** The UTF-8 bytes one code point takes: the core counts prompt offsets in
 * bytes, and the field counts them in UTF-16 code units. */
const width = (code) =>
  code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;

/** The bytes `text` takes before its `index`-th code unit. A character is
 * counted whole, so an index inside a surrogate pair names its end. */
export function bytesOf(text, index) {
  const all = String(text ?? "");
  let bytes = 0;
  let at = 0;
  while (at < index && at < all.length) {
    const code = all.codePointAt(at) ?? 0;
    bytes += width(code);
    at += code > 0xffff ? 2 : 1;
  }
  return bytes;
}

/** The bytes `text` takes, whole. */
export function byteLength(text) {
  return bytesOf(text, String(text ?? "").length);
}

/** The code unit a byte offset lands on, rounded down to a whole character:
 * an offset a host should never name still picks a caret it can hold. */
export function indexOfBytes(text, offset) {
  const all = String(text ?? "");
  let bytes = 0;
  let at = 0;
  while (at < all.length) {
    const code = all.codePointAt(at) ?? 0;
    const next = bytes + width(code);
    if (next > offset) return at;
    bytes = next;
    at += code > 0xffff ? 2 : 1;
  }
  return all.length;
}

/** The change between what the core holds and what the field says, as code
 * units; `#changed` turns the two offsets into the bytes the core counts. */
export function diff(before, after) {
  const a = Array.from(String(before ?? ""));
  const b = Array.from(String(after ?? ""));
  let start = 0;
  const least = Math.min(a.length, b.length);
  while (start < least && a[start] === b[start]) start += 1;
  let suffix = 0;
  while (suffix < least - start && a[a.length - 1 - suffix] === b[b.length - 1 - suffix]) suffix += 1;
  // Offsets and text stay on whole code points: a change that lands inside a
  // surrogate pair would hand the core half a character.
  const startAt = a.slice(0, start).join("").length;
  const endAt = a.slice(0, a.length - suffix).join("").length;
  return { start: startAt, end: endAt, text: b.slice(start, b.length - suffix).join("") };
}

/**
 * One field, its draft as the core last said it, and the keys it keeps for
 * itself. Everything else is the core's: history, completion, the palette and
 * the queue are one fold, and the field only shows what it says.
 */
export class Composer {
  constructor(field, { onChange, onSend, onKey, onEscape, onCancel } = {}) {
    this.field = field;
    this.held = field.value ?? "";
    this.composing = false;
    this.pending = null;
    this.onChange = onChange;
    this.onSend = onSend;
    this.onKey = onKey;
    this.onEscape = onEscape;
    this.onCancel = onCancel;
    this.cancelledAt = 0;

    field.addEventListener("input", () => {
      if (this.composing) return;
      this.#changed();
    });
    field.addEventListener("compositionstart", () => {
      this.composing = true;
    });
    field.addEventListener("compositionend", () => {
      // Composition never reaches the core: one diff says what it left. A
      // core change that arrived while the reader composed is the authority,
      // and applies here rather than being dropped.
      this.composing = false;
      const pending = this.pending;
      this.pending = null;
      if (pending) this.sync(pending[0], pending[1]);
      else this.#changed();
    });
    field.addEventListener("keydown", (event) => this.#key(event));
    field.addEventListener("paste", (event) => {
      // The core owns the prompt: a paste is its insert, never ours.
      const text = event.clipboardData?.getData?.("text/plain") ?? "";
      if (!text) return;
      event.preventDefault?.();
      this.onKey?.({ paste: text });
    });
  }

  /**
   * The core's draft, as a change the field applies in one edit. A poll that
   * says what the field already says touches no text and no caret: the reader
   * typing is the one who decides where the caret is.
   */
  sync(text, cursor) {
    // A steady state poll carries no draft: the field keeps the one it has.
    if (text == null) return;
    // A composition owns the field until it ends: keep the latest core text
    // and apply it then, or the reader's composition would hide it forever.
    if (this.composing) {
      this.pending = [String(text), typeof cursor === "number" ? cursor : null];
      return;
    }
    const next = String(text);
    if (next === this.field.value) {
      this.held = next;
      return;
    }
    const change = diff(this.field.value, next);
    this.field.setRangeText?.(change.text, change.start, change.end, "preserve");
    if (typeof cursor === "number") {
      const at = indexOfBytes(next, cursor);
      this.field.setSelectionRange?.(at, at);
    }
    this.held = next;
  }

  /** The draft the core holds, before this field changed it: a `TextEdit`
   * whose offsets are bytes of the core's own prompt. */
  #changed() {
    const next = String(this.field.value ?? "");
    const at = diff(this.held, next);
    const change = {
      start: bytesOf(this.held, at.start),
      end: bytesOf(this.held, at.end),
      text: at.text,
    };
    this.held = next;
    this.onChange?.(change);
  }

  #key(event) {
    // An input method owns Enter while it composes: the keystroke that ends a
    // candidate list is not a send.
    if (event.isComposing || event.keyCode === 229) return;
    const noModifiers = !event.ctrlKey && !event.metaKey && !event.altKey && !event.shiftKey;
    // Enter sends; Shift-Enter and Ctrl-J keep the newline.
    if (event.key === "Enter" && !event.shiftKey && !event.ctrlKey && !event.metaKey) {
      event.preventDefault?.();
      this.onSend?.();
      return;
    }
    if (event.key === "Enter" && (event.shiftKey || event.ctrlKey) && !event.metaKey) {
      if (event.key === "Enter" && event.ctrlKey) event.preventDefault?.();
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault?.();
      this.onEscape?.();
      return;
    }
    if (event.key === "Tab") {
      // Tab is the browser's unless a completion applies or a list is open:
      // the page says which, and it says so before the key moves focus.
      if (this.onKey?.({ capture: true, key: { code: "tab" } }) === true) {
        event.preventDefault?.();
        this.onKey?.({ key: { code: "tab" } });
      }
      return;
    }
    if (event.ctrlKey && !event.metaKey && !event.altKey) {
      const code = event.key.toLowerCase();
      if (code === "c") {
        // A selection is the browser's to copy; otherwise Ctrl-C cancels,
        // and twice within a second clears the draft.
        if (String(this.field.value ?? "") !== "" && this.field.selectionStart !== this.field.selectionEnd) {
          return;
        }
        event.preventDefault?.();
        const now = Date.now();
        const twice = now - this.cancelledAt < 1000;
        this.cancelledAt = now;
        if (twice) {
          this.field.value = "";
          this.#changed();
          return;
        }
        this.onCancel?.();
        return;
      }
      if (code === "j") {
        event.preventDefault?.();
        const start = this.field.selectionStart ?? this.field.value.length;
        const end = this.field.selectionEnd ?? start;
        this.field.setRangeText?.("\n", start, end, "end");
        this.#changed();
        return;
      }
      if (code === "k" || code === "p") {
        event.preventDefault?.();
        this.onKey?.({ key: { code: { char: code }, control: true } });
        return;
      }
      if (code === "a") return;
      // Ctrl-W and Ctrl-U are the prompt's own keys: the page sends them and
      // keeps the browser's tab-closing shortcuts out of it.
      if (code === "w" || code === "u") {
        event.preventDefault?.();
        this.onKey?.({ key: { code: { char: code }, control: true } });
        return;
      }
    }
    if (noModifiers && (event.key === "ArrowUp" || event.key === "ArrowDown")) {
      const up = event.key === "ArrowUp";
      // A list open under the prompt owns the arrows, wherever the caret is.
      if (this.onKey?.({ capture: true, key: { code: up ? "up" : "down" } }) === true) {
        event.preventDefault?.();
        this.onKey?.({ key: { code: up ? "up" : "down" } });
        return;
      }
      // Otherwise history is the core's only at the first and last row;
      // inside the draft the caret is the browser's.
      const at = this.field.selectionStart ?? 0;
      const text = String(this.field.value ?? "");
      const edge = up ? !text.slice(0, at).includes("\n") : !text.slice(at).includes("\n");
      if (edge) {
        event.preventDefault?.();
        this.onKey?.({ key: { code: up ? "up" : "down" } });
      }
      return;
    }
  }
}
