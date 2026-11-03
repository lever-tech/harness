// Native JSON owns the grammar. Supported hosts provide source-context revivers
// and rawJSON (Node 24 / current browsers); there is no compatibility parser.
export function parse(text) {
  return JSON.parse(text, (_key, value, context) => {
    if (typeof value !== "number") return value;
    if (!Number.isFinite(value)) throw new RangeError("JSON nonfinite number");
    if (Number.isSafeInteger(value)) return value;
    const source = context.source;
    // The native parser has already validated this number. Decimal integer
    // tokens, unlike costs with a fraction/exponent, carry exact identities.
    return !source.includes(".") && !source.includes("e") && !source.includes("E")
      ? BigInt(source) : value;
  });
}
export function stringify(value) {
  return JSON.stringify(value, (_key, item) =>
    typeof item === "bigint" ? JSON.rawJSON(item.toString()) : item);
}

// Charged transport scratch, NOT another JSON engine. One native parse follows
// a finite UTF-8 assembly. Callers must provide both byte and continuation bounds.
export class Assembly {
  constructor({bytes, parts}) {
    if (!Number.isSafeInteger(bytes) || bytes <= 0 || !Number.isSafeInteger(parts) || parts <= 0)
      throw new RangeError("JSON assembly budget");
    this.left = bytes; this.partsLeft = parts;
    this.decoder = new TextDecoder("utf-8", {fatal:true}); this.parts = [];
    this.closed = false;
  }
  push(bytes) {
    if (this.closed || bytes.byteLength === 0 || bytes.byteLength > this.left || this.partsLeft === 0)
      throw new RangeError("JSON assembly limit");
    this.left -= bytes.byteLength; this.partsLeft--;
    this.parts.push(this.decoder.decode(bytes, {stream:true}));
  }
  finish() {
    if (this.closed) throw new Error("JSON assembly closed");
    this.closed = true;
    try {
      const tail = this.decoder.decode();
      if (tail) this.parts.push(tail);
      const text = this.parts.join("");
      this.parts = [];
      return parse(text);
    } finally { this.parts = []; }
  }
}
