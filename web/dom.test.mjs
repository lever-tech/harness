// A hand-rolled DOM shared by the client tests: just enough element, text and
// listener behavior for the painter, the composer and the page shell. No
// browser, no jsdom.
export class Node {
  constructor(tagName) {
    this.tagName = tagName;
    this.childNodes = [];
    this.parentNode = null;
    this.content = "";
    this.attributes = new Map();
    this.className = "";
    this.classList = { add: (name) => { this.className = `${this.className} ${name}`.trim(); } };
    const values = new Map();
    this.style = { values, setProperty: (k, v) => values.set(k, v), removeProperty: (k) => values.delete(k) };
    this.listeners = new Map();
    Object.assign(this, { scrollTop: 0, scrollHeight: 0, clientHeight: 0, hidden: false, disabled: false, tabIndex: 0, value: "", selectionStart: 0, selectionEnd: 0 });
  }
  get children() { return this.childNodes; }
  get textContent() { return this.content + this.childNodes.map((child) => child.textContent).join(""); }
  set textContent(value) {
    for (const child of [...this.childNodes]) child.remove();
    this.content = String(value);
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node == null) continue;
      node.remove?.();
      node.parentNode = this;
      this.childNodes.push(node);
    }
  }
  appendChild(node) { this.append(node); return node; }
  remove() {
    if (!this.parentNode) return;
    const at = this.parentNode.childNodes.indexOf(this);
    if (at >= 0) this.parentNode.childNodes.splice(at, 1);
    this.parentNode = null;
  }
  replaceChildren(...nodes) {
    for (const child of [...this.childNodes]) child.remove();
    this.append(...nodes);
  }
  insertBefore(node, before) {
    // A node already here moves: it leaves first, as in the DOM.
    node.remove?.();
    const at = this.childNodes.indexOf(before);
    if (at < 0) return this.appendChild(node);
    node.parentNode = this;
    this.childNodes.splice(at, 0, node);
    return node;
  }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  addEventListener(name, handler) { this.listeners.set(name, handler); }
  removeEventListener(name) { this.listeners.delete(name); }
  fire(name, event = {}) { return this.listeners.get(name)?.({ preventDefault() {}, ...event }); }
  focus() { this.focused = true; globalThis.__active = this; }
  contains(node) { return node === this || this.childNodes.some((child) => child.contains(node)); }
  querySelector(selector) {
    if (selector.startsWith("#")) return this.all().find((child) => child.getAttribute("id") === selector.slice(1)) ?? null;
    return this.querySelectorAll(selector)[0] ?? null;
  }
  querySelectorAll(selector) { return this.all(selector.toUpperCase()); }
  all(tag) {
    const out = [];
    for (const child of this.childNodes) {
      if (!tag || child.tagName === tag) out.push(child);
      out.push(...child.all(tag));
    }
    return out;
  }
  setRangeText(text, start, end) { this.value = `${this.value.slice(0, start)}${text}${this.value.slice(end)}`; }
  setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; }
}

/** A fresh document whose `#lh` is `root`. */
export function page() {
  const root = new Node("div");
  root.setAttribute("id", "lh");
  const listeners = new Map();
  const document = {
    body: new Node("body"),
    activeElement: null,
    visibilityState: "visible",
    documentElement: { style: new Node("html").style, clientWidth: 1024 },
    title: "",
    createElement: (tag) => new Node(tag),
    createTextNode: (text) => Object.assign(new Node("#text"), { content: String(text) }),
    querySelector: (selector) => (selector === "#lh" ? root : null),
    addEventListener: (name, handler) => listeners.set(name, handler),
    removeEventListener: (name) => listeners.delete(name),
    listeners,
  };
  return { root, document };
}

export const find = (node, test) => node.all().find(test) ?? null;
