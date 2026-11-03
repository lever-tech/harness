// Six-export C ABI3 adapter. A step folds once, then drains bounded encoding
// continuations into one lossless JSON parser. No packed frame or output polls.
import { Assembly, stringify } from "./json.mjs";
export const ABI_VERSION = 3;
export const SCHEMA = 2;
const encoder = new TextEncoder();
export async function load(source, env = {}) {
  if (source && typeof source.lh_abi_version === "function") return Guest.create(source, env);
  if (source && typeof source.arrayBuffer === "function") {
    if (typeof WebAssembly.instantiateStreaming === "function" && String(source.headers?.get?.("content-type")??"").split(";")[0].trim()==="application/wasm") {
      const result=await WebAssembly.instantiateStreaming(source, {});
      return Guest.create(result.instance.exports, env);
    }
    source=await source.arrayBuffer();
  }
  const module = source instanceof WebAssembly.Module ? source : await WebAssembly.compile(source);
  return Guest.create((await WebAssembly.instantiate(module, {})).exports, env);
}
export class Guest {
  constructor(exports) {
    if (exports.lh_abi_version() !== ABI_VERSION) throw new Error("ABI version");
    this.exports = exports; this.id = 0; this.out = 0;
  }
  static create(exports, env = {}) {
    const guest = new Guest(exports);
    const bytes = encoder.encode(stringify(env));
    const input = guest.write(bytes);
    try { guest.id = exports.lh_new(input, bytes.length); }
    finally { exports.lh_dealloc(input, Math.max(1, bytes.length)); }
    if (!guest.id) throw new Error("ABI environment");
    guest.out = exports.lh_alloc(8);
    if (!guest.out) { guest.dispose(); throw new Error("ABI scratch"); }
    return guest;
  }
  step(message) {
    if (!this.id) throw new Error("ABI disposed");
    const bytes = encoder.encode(stringify(message));
    const input = this.write(bytes);
    let assembly = null;
    try {
      let first = true;
      for (;;) {
        const ptr = this.exports.lh_step(this.id, first ? input : 0, first ? bytes.length : 0, this.out);
        first = false;
        if (!ptr) throw new Error("ABI step refused");
        // Every call can grow memory. Validate and read only the new buffer.
        const buffer = this.exports.memory.buffer;
        if (this.out > buffer.byteLength - 8) throw new Error("ABI metadata range");
        const metadata = new DataView(buffer, this.out, 8);
        const length = metadata.getUint32(0, true);
        const more = metadata.getUint32(4, true);
        if (length > 64 * 1024 || ptr > buffer.byteLength - length || more > 1) throw new Error("ABI packet range");
        // A complete serde_json::Value packet was resident in WASM before
        // this first chunk. JSON escaping costs at most six bytes per owned
        // UTF-8 byte; Value/container allocations cover all structural bytes.
        // Linear memory never shrinks, so 6 * this high-water size bounds the
        // entire encoding without imposing a smaller transcript/packet cap.
        // Non-final ABI chunks use >= 64KiB-64 bytes (literal/escape slack).
        if (!assembly) {
          const bytes = 6 * buffer.byteLength;
          assembly = new Assembly({bytes,parts:Math.ceil(bytes/(64*1024-64))+1});
        }
        if (more && length < 64*1024-64) throw new Error("ABI continuation progress");
        assembly.push(new Uint8Array(buffer, ptr, length));
        if (!more) break;
      }
      return assembly.finish();
    } finally { this.exports.lh_dealloc(input, Math.max(1, bytes.length)); }
  }
  dispose() {
    if (this.id) this.exports.lh_dispose(this.id);
    this.id = 0;
    if (this.out) this.exports.lh_dealloc(this.out, 8);
    this.out = 0;
  }
  write(bytes) {
    const ptr = this.exports.lh_alloc(bytes.length);
    if (!ptr) throw new Error("ABI allocation");
    const buffer = this.exports.memory.buffer;
    if (ptr > buffer.byteLength - bytes.length) { this.exports.lh_dealloc(ptr, Math.max(1, bytes.length)); throw new Error("ABI input range"); }
    new Uint8Array(buffer, ptr, bytes.length).set(bytes);
    return ptr;
  }
}
