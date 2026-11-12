// The composer: a textarea that is authoritative while the reader types, one
// `TextEdit` per change, and one `setRangeText` for every change the core
// makes. The core, this composer's `held`/`base`, and the textarea hold the
// prompt text; nothing else does.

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
const CODES = { Enter:"enter", Escape:"esc", Tab:"tab", Backspace:"backspace", Delete:"delete", ArrowLeft:"left", ArrowRight:"right", ArrowUp:"up", ArrowDown:"down", Home:"home", End:"end", PageUp:"page_up", PageDown:"page_down" };
/** Vocabulary translation only; the configured core decides actions. */
export function keyboard(event) {
  if (event.isComposing || event.keyCode === 229 || event.metaKey) return null;
  const name = String(event.key ?? "");
  const code = CODES[name] ?? (Array.from(name).length === 1 ? { char: name } : null);
  if (code == null) return null;
  const control=Boolean(event.ctrlKey), alt=Boolean(event.altKey);
  // A character already includes Shift/Caps Lock's text result. Match the
  // core's bare-character identity without erasing real modified shortcuts.
  const shift=Boolean(event.shiftKey) && (typeof code === "string" || control || alt);
  return { code, control, alt, shift };
}
export class Composer {
  constructor(field, { onChange, onKey, onReconcile, onApplied } = {}) {
    this.field=field;this.held=field.value??"";this.composing=false;
    this.onChange=onChange;this.onKey=onKey;this.onReconcile=onReconcile;this.onApplied=onApplied;
    this.listeners=[];
    const listen=(name,handler)=>{
      field.addEventListener(name,handler);
      this.listeners.push([name,handler]);
    };
    listen("input",()=>{if(!this.composing)this.changed();});
    listen("compositionstart",()=>{this.composing=true;this.base=this.held;});
    listen("compositionend",()=>{
      const text=String(field.value??"");const base=this.base;
      this.composing=false;
      this.onReconcile?.({base,text});this.onApplied?.();
    });
    listen("keydown",event=>{
      const key=keyboard(event);if(!key||this.composing)return;
      if(key.control&&key.code?.char==="c"&&field.selectionStart!==field.selectionEnd)return;
      const at=field.selectionStart??0;const text=String(field.value??"");
      const edge=key.code==="up"?!text.slice(0,at).includes("\n"):key.code==="down"?!text.slice(at).includes("\n"):true;
      const captured=this.onKey?.({key,cursor:bytesOf(text,at),edge});
      if(captured)event.preventDefault?.();
    });
    // Native paste/undo and composition remain textarea edits, never a second reducer.
  }
  dispose() {
    for(const [name,handler] of this.listeners)this.field.removeEventListener?.(name,handler);
    this.listeners=[];
  }
  sync(text,cursor) {
    if(text==null)return false;
    if(this.composing)return false;
    const next=String(text);const change=diff(this.field.value,next);
    if(this.field.value!==next)this.field.setRangeText?.(change.text,change.start,change.end,"preserve");
    if(typeof cursor==="number") {const at=indexOfBytes(next,cursor);this.field.setSelectionRange?.(at,at);}
    this.held=next;this.onApplied?.();return true;
  }
  changed() {
    const next=String(this.field.value??"");const at=diff(this.held,next);
    const change={start:bytesOf(this.held,at.start),end:bytesOf(this.held,at.end),text:at.text};
    this.held=next;this.onChange?.(change);
  }
}
