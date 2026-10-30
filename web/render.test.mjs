import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { mount } from "./render.mjs";

// A hand-rolled DOM: just enough element, event, and scroll behavior for the
// renderer's textContent, class, attribute, listener, and ordering writes.
class Element {
  constructor(ownerDocument, tagName) {
    this.ownerDocument = ownerDocument;
    this.nodeType = 1;
    this.tagName = tagName.toUpperCase();
    this.parentNode = null;
    this.childNodes = [];
    this.content = "";
    this.attributes = new Map();
    this.dataset = {};
    this.style = { left: "", width: "" };
    this.listeners = new Map();
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
  }

  get children() { return this.childNodes; }
  get firstChild() { return this.childNodes[0] ?? null; }
  get nextSibling() {
    if (!this.parentNode) return null;
    const nodes = this.parentNode.childNodes;
    return nodes[nodes.indexOf(this) + 1] ?? null;
  }
  get textContent() {
    return this.content + this.childNodes.map((child) => child.textContent).join("");
  }
  set textContent(value) {
    for (const child of [...this.childNodes]) child.remove();
    this.content = String(value);
  }
  get className() { return this.getAttribute("class") ?? ""; }
  set className(value) { this.setAttribute("class", String(value)); }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  hasAttribute(name) { return this.attributes.has(name); }
  removeAttribute(name) { this.attributes.delete(name); }

  matches(selector) {
    const [tag, ...classes] = selector.split(".");
    const names = this.className.split(/\s+/).filter(Boolean);
    return (!tag || this.tagName === tag.toUpperCase())
      && classes.every((name) => names.includes(name));
  }
  closest(selector) {
    let node = this;
    while (node) {
      if (node.matches?.(selector)) return node;
      node = node.parentNode;
    }
    return null;
  }

  appendChild(child) {
    child.remove();
    child.parentNode = this;
    this.childNodes.push(child);
    return child;
  }
  insertBefore(child, reference) {
    if (!reference) return this.appendChild(child);
    child.remove();
    const at = this.childNodes.indexOf(reference);
    if (at < 0) throw new Error("insertBefore lost its reference");
    child.parentNode = this;
    this.childNodes.splice(at, 0, child);
    return child;
  }
  remove() {
    if (!this.parentNode) return;
    const nodes = this.parentNode.childNodes;
    nodes.splice(nodes.indexOf(this), 1);
    this.parentNode = null;
  }
  focus() { this.ownerDocument.activeElement = this; }

  addEventListener(type, handler) {
    const handlers = this.listeners.get(type) ?? [];
    handlers.push(handler);
    this.listeners.set(type, handlers);
  }
  removeEventListener(type, handler) {
    const handlers = (this.listeners.get(type) ?? []).filter((each) => each !== handler);
    if (handlers.length) this.listeners.set(type, handlers);
    else this.listeners.delete(type);
  }
  dispatch(type, init = {}) {
    const event = { type, target: this, defaultPrevented: false, ...init };
    event.preventDefault ??= function preventDefault() { this.defaultPrevented = true; };
    event.stopPropagation ??= function stopPropagation() { this.propagationStopped = true; };
    for (let node = this; node; node = node.parentNode) {
      for (const handler of [...(node.listeners.get(type) ?? [])]) handler(event);
      if (event.propagationStopped) break;
    }
    return event;
  }
  click() { return this.dispatch("click"); }
}

class Document {
  constructor() {
    this.nodeType = 9;
    this.activeElement = null;
  }
  createElement(tagName) { return new Element(this, tagName); }
}

const scene = (rows, { width = 40, height = rows.length, cursor = null } = {}) => ({
  width,
  height,
  cursor,
  rows: rows.map((row) => {
    const spans = row.spans ?? [];
    return {
      key: row.key,
      block: row.block ?? "none",
      fill: row.fill ?? "none",
      flags: row.flags ?? 0,
      spans: spans.map((span) => ({ style: span.style ?? "plain", text: span.text })),
      hits: row.hits ?? [],
      text: spans.map((span) => span.text).join(""),
    };
  }),
});

const row = (key, spans, extra = {}) => ({ key, spans, ...extra });

const setup = (options = {}) => {
  const document = new Document();
  const root = document.createElement("main");
  const hits = [];
  const pastes = [];
  const view = mount(root, {
    onHit: (hit) => hits.push(hit),
    onPaste: (text) => pastes.push(text),
    ...options,
  });
  const grid = view.element.children[0];
  return { document, root, view, grid, hits, pastes };
};

const styles = ["plain", "user", "secondary", "accent", "name", "bold", "italic", "bold_italic", "link"];

test("every semantic style paints exactly one class, in source order", () => {
  const { view, grid } = setup();
  view.render(scene([row(1, styles.map((style) => ({ style, text: style })))]));
  const painted = grid.children[0].children;
  assert.deepEqual(painted.map((span) => span.className), [
    "lh-plain", "lh-user", "lh-secondary", "lh-accent", "lh-name",
    "lh-bold", "lh-italic", "lh-bold-italic", "lh-link",
  ]);
  assert.deepEqual(painted.map((span) => span.textContent), styles);
});

test("text and column order survive styles, Unicode, and wide characters", () => {
  const { view, grid } = setup();
  view.render(scene([row(1, [
    { style: "plain", text: "hello " },
    { style: "user", text: "世界" },
    { style: "accent", text: " · " },
    { style: "bold", text: "RGB 色" },
    { style: "plain", text: "!" },
  ])]));
  const painted = grid.children[0];
  assert.equal(painted.textContent, "hello 世界 · RGB 色!");
  assert.deepEqual(painted.children.map((span) => span.textContent), ["hello ", "世界", " · ", "RGB 色", "!"]);
  assert.equal(painted.getAttribute("data-key"), "1");
});

test("a row keeps its element and its unchanged spans across renders", () => {
  const { view, grid } = setup();
  view.render(scene([
    row(7, [{ style: "plain", text: "one" }, { style: "bold", text: "two" }]),
    row(8, [{ style: "secondary", text: "keep" }]),
  ]));
  const first = grid.children[0];
  const [one, two] = first.children;
  const second = grid.children[1];
  view.render(scene([
    row(8, [{ style: "secondary", text: "keep" }]),
    row(7, [{ style: "plain", text: "ONE" }, { style: "bold", text: "two" }]),
  ]));
  assert.equal(grid.children[0], second);
  assert.equal(grid.children[1], first);
  assert.equal(first.children[0], one);
  assert.equal(first.children[1], two);
  assert.equal(one.textContent, "ONE");
  assert.equal(two.textContent, "two");
});

test("stale rows leave the grid and new rows join it", () => {
  const { view, grid } = setup();
  view.render(scene([
    row(1, [{ text: "a" }]),
    row(2, [{ text: "b" }]),
    row(3, [{ text: "c" }]),
  ]));
  const stale = grid.children[1];
  view.render(scene([row(1, [{ text: "a" }])]));
  assert.equal(grid.children.length, 1);
  assert.equal(stale.parentNode, null);
  view.render(scene([row(1, [{ text: "a" }]), row(9, [{ text: "new" }])]));
  assert.deepEqual(grid.children.map((element) => element.getAttribute("data-key")), ["1", "9"]);
  assert.equal(grid.children[1].textContent, "new");
});

test("a hit is a real button that reports its kind and value", () => {
  const { view, grid, hits } = setup();
  view.render(scene([row(1, [
    { style: "plain", text: "$ " },
    { style: "bold", text: "printf ok" },
  ], { hits: [{ kind: "session", start: 0, end: 1, value: "fixture" }] })]));
  const button = grid.children[0].children[0];
  assert.equal(button.tagName, "BUTTON");
  assert.equal(button.getAttribute("type"), "button");
  assert.equal(button.getAttribute("href"), null);
  assert.equal(button.className, "lh-hit lh-plain");
  assert.equal(button.textContent, "$");
  assert.equal(button.dataset.kind, "session");
  assert.equal(button.dataset.value, "fixture");
  assert.equal(grid.children[0].textContent, "$ printf ok");

  assert.equal(button.click().defaultPrevented, false);
  assert.deepEqual(hits, [{ kind: "session", value: "fixture" }]);
  const enter = button.dispatch("keydown", { key: "Enter" });
  assert.equal(enter.defaultPrevented, true);
  const space = button.dispatch("keydown", { key: " " });
  assert.equal(space.defaultPrevented, true);
  assert.deepEqual(hits, [
    { kind: "session", value: "fixture" },
    { kind: "session", value: "fixture" },
    { kind: "session", value: "fixture" },
  ]);
  assert.equal(button.dispatch("keydown", { key: "a" }).defaultPrevented, false);
  assert.equal(hits.length, 3);

  view.render(scene([row(1, [
    { style: "plain", text: "\u00d7 " },
    { style: "bold", text: "printf ok" },
  ], { hits: [{ kind: "session", start: 0, end: 1, value: "fixture" }] })]));
  assert.equal(grid.children[0].children[0], button);
  assert.equal(button.textContent, "\u00d7");
  assert.equal(grid.children[0].textContent, "\u00d7 printf ok");
});

test("a hit spanning styles splits into buttons that keep the exact text", () => {
  const { view, grid } = setup();
  view.render(scene([row(1, [
    { style: "plain", text: "ab" },
    { style: "bold", text: "cd" },
    { style: "plain", text: "ef" },
  ], { hits: [{ kind: "jump_start", start: 0, end: 4, value: "top" }] })]));
  const painted = grid.children[0];
  assert.equal(painted.textContent, "abcdef");
  assert.deepEqual(painted.children.map((part) => part.tagName), ["BUTTON", "BUTTON", "SPAN"]);
  assert.deepEqual(painted.children.map((part) => part.textContent), ["ab", "cd", "ef"]);
  assert.deepEqual(painted.children.map((part) => part.className), [
    "lh-hit lh-plain", "lh-hit lh-bold", "lh-plain",
  ]);
});

test("the renderer parses no markup and writes no inline handlers", async () => {
  const source = await readFile(new URL("./render.mjs", import.meta.url), "utf8");
  for (const bad of ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval("]) {
    assert.ok(!source.includes(bad), `render.mjs must not use ${bad}`);
  }
  assert.ok(!/\son[a-z]+\s*=(?!=)/i.test(source), "no inline event handler attributes");
});

test("the caret follows the cursor's row key and column", () => {
  const { view, grid } = setup();
  const rows = [
    row(10, [{ text: "first" }]),
    row(11, [{ text: "second" }]),
  ];
  view.render(scene(rows, { cursor: { row: 1, column: 2 } }));
  assert.ok(grid.children[1].className.split(" ").includes("lh-cursor"));
  assert.ok(!grid.children[0].className.split(" ").includes("lh-cursor"));
  let caret = grid.children[1].children.at(-1);
  assert.equal(caret.className, "lh-caret");
  assert.equal(caret.style.left, "2ch");
  assert.equal(caret.getAttribute("aria-hidden"), "true");
  assert.equal(grid.getAttribute("data-cursor-row"), "11");
  assert.equal(grid.getAttribute("data-cursor-column"), "2");

  view.render(scene(rows, { cursor: { row: 0, column: 0 } }));
  assert.equal(grid.children[0].className.split(" ").includes("lh-cursor"), true);
  assert.equal(grid.children[1].className.split(" ").includes("lh-cursor"), false);
  caret = grid.children[0].children.at(-1);
  assert.equal(caret.style.left, "0ch");
  assert.equal(grid.getAttribute("data-cursor-row"), "10");
  assert.equal(grid.children[1].children.some((child) => child.className === "lh-caret"), false);

  view.render(scene(rows));
  assert.equal(grid.getAttribute("data-cursor-row"), null);
  assert.equal(grid.children.some((element) => element.children.some((c) => c.className === "lh-caret")), false);
});

test("fills, blocks, and labelled groups come from the row", () => {
  const { view, grid } = setup();
  view.render(scene([
    row(1, [{ style: "user", text: "me" }], { block: "user", fill: "user" }),
    row(2, [{ style: "plain", text: "tag" }], { block: "note", fill: "badge" }),
    row(3, [{ text: "› " }], { block: "input" }),
    row(4, [{ text: "idle" }], { block: "status" }),
    row(5, [{ text: "flagged input" }], { block: "reply", flags: 2 }),
    row(6, [{ text: "reply" }], { block: "reply" }),
  ]));
  const [user, badge, input, status, flagged, reply] = grid.children;
  assert.equal(user.getAttribute("data-fill"), "user");
  assert.ok(user.className.includes("lh-fill-user"));
  assert.equal(user.getAttribute("data-block"), "user");
  assert.equal(badge.getAttribute("data-fill"), "badge");
  assert.ok(badge.className.includes("lh-fill-badge"));
  for (const group of [input, status, flagged]) {
    assert.equal(group.getAttribute("role"), "group");
  }
  assert.equal(input.getAttribute("aria-label"), "input");
  assert.equal(flagged.getAttribute("aria-label"), "input");
  assert.equal(status.getAttribute("aria-label"), "status");
  assert.equal(reply.getAttribute("role"), null);
  assert.equal(reply.getAttribute("aria-label"), null);
});

test("dispose is idempotent, detaches, and removes every listener", () => {
  const { root, view, grid, hits } = setup();
  view.render(scene([row(1, [{ text: "hi" }], { hits: [{ kind: "cancel", start: 0, end: 2, value: "x" }] })]));
  const button = grid.children[0].children[0];
  assert.equal(grid.listeners.has("click"), true);
  assert.equal(grid.listeners.has("keydown"), true);
  assert.equal(view.element.listeners.has("paste"), true);
  view.dispose();
  view.dispose();
  assert.equal(root.children.length, 0);
  assert.equal(grid.listeners.size, 0);
  assert.equal(view.element.listeners.size, 0);
  button.dispatch("click");
  assert.equal(hits.length, 0);
  assert.throws(() => view.render(scene([])), /disposed/);
  assert.throws(() => view.announce("late"), /disposed/);
  assert.equal(view.atBottom(), false);
  view.focus();
  assert.equal(view.element.ownerDocument.activeElement, null);
});

test("scene size attributes and the ch grid follow a resize", () => {
  const { view, grid } = setup();
  view.render(scene([row(1, [{ text: "a" }]), row(2, [{ text: "b" }]), row(3, [{ text: "c" }])], { width: 40, height: 3 }));
  assert.equal(view.element.getAttribute("data-width"), "40");
  assert.equal(view.element.getAttribute("data-height"), "3");
  assert.equal(grid.getAttribute("data-width"), "40");
  assert.equal(grid.getAttribute("data-height"), "3");
  assert.equal(grid.style.width, "40ch");
  view.render(scene([row(1, [{ text: "a" }]), row(2, [{ text: "b" }])], { width: 12, height: 2 }));
  assert.equal(grid.getAttribute("data-width"), "12");
  assert.equal(grid.getAttribute("data-height"), "2");
  assert.equal(grid.style.width, "12ch");
  assert.equal(grid.children.length, 2);
});

test("rendering follows the bottom only when the reader is already there", () => {
  const { view } = setup();
  view.element.scrollHeight = 100;
  view.element.clientHeight = 50;
  view.element.scrollTop = 0;
  assert.equal(view.atBottom(), false);
  view.render(scene([row(1, [{ text: "a" }])]));
  assert.equal(view.element.scrollTop, 0);
  view.element.scrollTop = 50;
  assert.equal(view.atBottom(), true);
  view.render(scene([row(1, [{ text: "a" }]), row(2, [{ text: "b" }])]));
  assert.equal(view.element.scrollTop, 100);

  const short = setup().view;
  short.element.scrollHeight = 50;
  short.element.clientHeight = 50;
  assert.equal(short.atBottom(), true);
});

test("the transcript and its live region expose the agreed roles", () => {
  const { view, root } = setup();
  assert.equal(view.element.getAttribute("role"), "log");
  assert.equal(view.element.getAttribute("aria-live"), "off");
  assert.equal(view.element.getAttribute("aria-label"), "conversation");
  assert.ok(view.element.className.split(" ").includes("lh-dark"));
  const status = root.children[1];
  assert.equal(status.getAttribute("role"), "status");
  assert.equal(status.getAttribute("aria-live"), "polite");
  assert.equal(status.getAttribute("aria-atomic"), "true");
  view.announce("turn finished");
  assert.equal(status.textContent, "turn finished");
  view.announce(null);
  assert.equal(status.textContent, "");

  const custom = setup({ theme: "lh-light" });
  assert.ok(custom.view.element.className.split(" ").includes("lh-light"));
  assert.equal(custom.view.element.getAttribute("role"), "log");
});

test("a paste reaches onPaste once and keeps its exact text", () => {
  const { view, pastes } = setup();
  const event = view.element.dispatch("paste", {
    clipboardData: { getData: (kind) => (kind === "text" ? "pasted 世界" : "") },
  });
  assert.equal(event.defaultPrevented, true);
  assert.deepEqual(pastes, ["pasted 世界"]);
});
