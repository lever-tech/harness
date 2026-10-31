import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { colors, count, target, usage } from "./app.mjs";
import { Guest } from "./lh.mjs";
import { byteLength, bytesOf, Composer, diff, indexOfBytes } from "./composer.mjs";
import { covering, family, groups, href, Transcript } from "./document.mjs";

// ---------------------------------------------------------------------------
// A hand-rolled DOM: just enough element, text, and listener behavior for the
// transcript painter and the composer. No browser, no jsdom.
// ---------------------------------------------------------------------------

class Node {
  constructor(tagName) {
    this.tagName = tagName;
    this.childNodes = [];
    this.parentNode = null;
    this.content = "";
    this.attributes = new Map();
    this.className = "";
    this.style = { properties: new Map(), setProperty: (k, v) => this.style.properties.set(k, v) };
    this.listeners = new Map();
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
    this.hidden = false;
  }
  get children() { return this.childNodes; }
  get textContent() { return this.content + this.childNodes.map((c) => c.textContent).join(""); }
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
    if (at < 0) return this.append(node);
    node.parentNode = this;
    this.childNodes.splice(at, 0, node);
    return node;
  }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  addEventListener(name, handler) { this.listeners.set(name, handler); }
  fire(name, event = {}) {
    return this.listeners.get(name)?.({ preventDefault() {}, ...event });
  }
  querySelector(selector) {
    if (!selector.startsWith("#")) return null;
    const id = selector.slice(1);
    for (const child of this.childNodes) {
      if (child.attributes?.get?.("id") === id) return child;
      const found = child.querySelector?.(selector);
      if (found) return found;
    }
    return null;
  }
  all(tag) {
    const out = [];
    for (const child of this.childNodes) {
      if (child.tagName === tag) out.push(child);
      if (child.all) out.push(...child.all(tag));
    }
    return out;
  }
}

class Text extends Node {
  constructor(text) { super("#text"); this.content = String(text); }
}

const document = {
  createElement: (tag) => new Node(tag),
  createTextNode: (text) => new Text(text),
  documentElement: { style: { properties: new Map(), setProperty(k, v) { this.properties.set(k, v); }, removeProperty(k) { this.properties.delete(k); } } },
};

const row = (id, kind, text, extra = {}) => ({
  id,
  kind,
  space: "text",
  runs: text ? [{ s: "plain", t: text }] : [],
  links: [],
  ...extra,
});

// ---------------------------------------------------------------------------

test("rows of one kind group into one block, and a new kind opens another", () => {
  const soft = [row(0, "paragraph", "one"), row(1, "paragraph", "two"), row(2, "heading", "# head")];
  const grouped = groups(soft).map((group) => [group.family, group.rows.length]);
  assert.deepEqual(grouped, [["paragraph", 2], ["heading", 1]]);
  const fence = [row(0, "fence_open", "```"), row(1, "fence_body", "x"), row(2, "fence_close", "```")];
  assert.deepEqual(groups(fence).map((group) => group.family), ["fence"]);
  assert.equal(family(row(0, "call")), "call");
});

test("a paragraph joins its soft rows with one space and keeps its styles", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "paragraph", "one"), row(1, "paragraph", "two")]);
  const p = root.childNodes[0];
  assert.equal(p.tagName, "p");
  assert.equal(p.textContent, "one two");
  transcript.update([row(2, "paragraph", "three")]);
  assert.equal(root.childNodes.length, 1, "no second paragraph");
  assert.equal(p.textContent, "one two three");
});

test("a blank row ends the paragraph before it", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "paragraph", "one"), row(1, "paragraph", ""), row(2, "paragraph", "two")]);
  assert.equal(root.childNodes.length, 2);
  assert.deepEqual(root.childNodes.map((node) => node.textContent), ["one", "two"]);
});

test("a trim that cuts a paragraph rebuilds only the words still held", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "paragraph", "one"), row(1, "paragraph", "two")]);
  transcript.update([row(2, "paragraph", "three")], 1);
  assert.equal(root.childNodes.length, 1);
  assert.equal(root.childNodes[0].textContent, "two three");
});

test("one note above the window's first row says how many rows left", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(5, "paragraph", "five"), row(6, "paragraph", ""), row(7, "paragraph", "seven")], 5);
  transcript.setEarlier("5 earlier rows left this view");
  transcript.update([], 7);
  transcript.setEarlier("7 earlier rows left this view");
  assert.deepEqual(root.childNodes.map((node) => node.textContent), ["7 earlier rows left this view", "seven"]);
  transcript.setEarlier(null);
  assert.deepEqual(root.childNodes.map((node) => node.textContent), ["seven"]);
});

test("a fence becomes one pre with its language and its own rows", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "fence_open", "```rust", { lang: "rust" }),
    row(1, "fence_body", "let x = 1;"),
    row(2, "fence_close", "```"),
  ]);
  const wrap = root.childNodes[0];
  assert.equal(wrap.className, "lh-fence");
  const pre = wrap.all("pre")[0];
  assert.equal(pre.tagName, "pre");
  const code = pre.childNodes[0];
  assert.equal(code.tagName, "code");
  assert.equal(code.className, "language-rust");
  assert.equal(code.textContent, "let x = 1;\n");
});

test("a table is one table, its header a row of th", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  const cell = (text) => [{ s: "plain", t: text }];
  transcript.update([
    row(0, "table", "", { header: true, cells: [cell("name"), cell("n")] }),
    row(1, "table", "", { header: false, cells: [cell("a"), cell("1")] }),
  ]);
  const table = root.childNodes[0].all("table")[0];
  assert.equal(table.tagName, "table");
  assert.equal(table.all("th").length, 2);
  assert.equal(table.all("td").length, 2);
  assert.equal(table.all("th")[0].scope, "col");
});

test("a list keeps the core's marker in the accent", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "list", "one", { marker: "\u2013", ordered: false, depth: 0 }),
    row(1, "list", "two", { marker: "2.", ordered: true, depth: 1 }),
  ]);
  const lists = root.childNodes;
  assert.equal(lists[0].tagName, "ul");
  assert.equal(lists[0].textContent.includes("\u2013 one"), true);
  assert.equal(lists[1].tagName, "ol", "an ordered marker opens its own list");
  assert.equal(lists[1].childNodes[0].textContent.includes("2. two"), true);
  assert.equal(lists[1].childNodes[0].style.properties.get("--lh-depth"), "1");
});

test("a link's label is the anchor, and its URL stays in sight", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  const runs = [
    { s: "plain", t: "see the spec" },
    { s: "link", t: " (https://x.test/a)" },
  ];
  transcript.update([
    row(0, "paragraph", "", { runs, links: [{ start: 4, end: 12, href: "https://x.test/a" }] }),
    row(1, "quote", "", { runs, links: [{ start: 4, end: 12, href: "javascript:alert(1)" }] }),
  ]);
  const first = root.childNodes[0];
  assert.equal(first.textContent, "see the spec (https://x.test/a)", "a label never hides where it goes");
  const anchor = first.childNodes.find((child) => child.tagName === "a");
  assert.equal(anchor.textContent, "the spec", "the label is the anchor");
  assert.equal(anchor.href, "https://x.test/a");
  assert.equal(anchor.target, "_blank");
  assert.equal(anchor.rel, "noopener noreferrer");
  // A label whose URL is not the web is text, and makes no link.
  assert.equal(root.childNodes[1].tagName, "blockquote");
  assert.equal(root.childNodes[1].all("a").length, 0);
  assert.equal(root.childNodes[1].textContent, "see the spec (https://x.test/a)");
  assert.equal(href("javascript:alert(1)"), null);
  assert.equal(href("/relative"), null);
  assert.equal(covering([{ start: 0, end: 2 }], 1, 2).end, 2);
  assert.equal(covering([{ start: 0, end: 2 }], 2, 3), null);
});

test("a coded run is its own element and an empty row says nothing", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "paragraph", "", { runs: [{ s: "plain", t: "a " }, { s: "code", t: "x" }] }),
    row(1, "paragraph", ""),
  ]);
  const p = root.childNodes[0];
  assert.equal(p.childNodes[1].className, "lh-code");
  assert.equal(p.textContent, "a x");
});

test("a trimmed window drops the elements it no longer holds", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "user", "one"), row(1, "user", "two")], 0);
  assert.equal(root.childNodes.length, 1, "a user's two lines are one article");
  transcript.update([row(2, "paragraph", "three")], 2);
  assert.equal(root.childNodes.length, 1);
  assert.equal(root.textContent.includes("one"), false, "the dropped row left");
  assert.equal(root.textContent.includes("three"), true);
});

test("the live block is replaced wholesale", () => {
  const root = new Node("div");
  root.querySelector = Node.prototype.querySelector;
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "user", "hi")]);
  transcript.setLive([row(0, "paragraph", "streaming")]);
  const live = root.childNodes[1];
  assert.equal(live.id, "lh-live");
  assert.equal(live.textContent, "streaming");
  transcript.setLive([row(0, "paragraph", "streaming more")]);
  assert.equal(root.childNodes[1].textContent, "streaming more");
  assert.equal(root.childNodes.length, 2, "one live container");
});

test("a send is one diff, and the core's draft is one edit", () => {
  assert.deepEqual(diff("hello", "hello!"), { start: 5, end: 5, text: "!" });
  assert.deepEqual(diff("hello", "help"), { start: 3, end: 5, text: "p" });
  assert.deepEqual(diff("", "hi"), { start: 0, end: 0, text: "hi" });
  const field = new Node("textarea");
  field.value = "";
  field.setSelectionRange = (start) => { field.selection = start; };
  field.setRangeText = (text, start, end) => {
    field.value = field.value.slice(0, start) + text + field.value.slice(end);
  };
  const changes = [];
  const composer = new Composer(field, { onChange: (change) => changes.push(change) });
  field.value = "hi";
  field.fire("input");
  assert.deepEqual(changes, [{ start: 0, end: 0, text: "hi" }]);
  composer.sync("their words", 3);
  assert.equal(field.value, "their words");
  assert.equal(field.selection, 3);
  // Composition never reaches the core: one diff when it ends.
  composer.composing = true;
  field.value = "their words and more";
  field.fire("input");
  assert.equal(changes.length, 1);
  field.fire("compositionend");
  assert.equal(changes.length, 2);
  // A core change that arrives mid-composition is not dropped: it applies
  // when the composition ends, and the field and held text agree.
  composer.composing = true;
  field.value = "local composition";
  composer.sync("core words", 5);
  assert.equal(field.value, "local composition", "the reader keeps the field while composing");
  field.fire("compositionend");
  assert.equal(field.value, "core words");
  assert.equal(composer.held, "core words");
});

test("a core whose frame length cannot be allocated is given back", () => {
  const disposed = [];
  const exports = {
    memory: { buffer: new ArrayBuffer(64) },
    lh_abi_version: () => 1,
    lh_alloc: (length) => (length === 4 ? 0 : 8),
    lh_dealloc: () => {},
    lh_new: () => 7,
    lh_dispose: (id) => disposed.push(id),
  };
  assert.throws(() => Guest.create(exports, {}), /lh_alloc refused the frame length/);
  assert.deepEqual(disposed, [7], "the instance lh_new made is disposed");
});

test("only RGB colours reach the page's tokens", () => {
  colors(document, { accent: "#7fb3ff", foreground: "#eeeeee", secondary: "red", background: "#101010" });
  const style = document.documentElement.style;
  assert.equal(style.properties.get("--lh-accent"), "#7fb3ff");
  // The names the sheet reads.
  assert.equal(style.properties.get("--lh-fg"), "#eeeeee");
  assert.equal(style.properties.get("--lh-bg"), "#101010");
  assert.equal(style.properties.has("--lh-dim"), false);
  const sheet = readFileSync(new URL("./lh.css", import.meta.url), "utf8");
  for (const name of ["--lh-fg", "--lh-dim", "--lh-bg", "--lh-accent"]) {
    assert.ok(sheet.includes(`var(${name})`), `${name} is drawn`);
  }
  colors(document, {});
  assert.equal(style.properties.has("--lh-accent"), false);
});


// ---------------------------------------------------------------------------
// What a page draws: one element per line where the log has one, and the live
// block last.
// ---------------------------------------------------------------------------

test("two lines of a user message are one band that keeps both lines", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "user", "first line"),
    row(1, "user", "second line"),
  ]);
  assert.equal(root.childNodes.length, 1, "one message, one band");
  const band = root.childNodes[0];
  assert.equal(band.className, "lh-user");
  assert.equal(band.all("br").length, 1, "the second line starts a new line");
  assert.equal(band.textContent, "first linesecond line");
  assert.equal(band.all("span").length, 0, "the article's band is not drawn twice");
});

test("a heading's marker is visual, and its accessible name is clean", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "heading", "# A heading", {
      level: 1,
      runs: [{ s: "accent", t: "#" }, { s: "plain", t: " A heading" }],
    }),
  ]);
  const heading = root.all("h2")[0];
  assert.equal(heading.getAttribute("aria-label"), "A heading");
  assert.equal(heading.all("span")[0].getAttribute("aria-hidden"), "true");
});

test("a blank row ends the block it stands after", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  const cell = (text) => [{ s: "plain", t: text }];
  transcript.update([
    row(0, "paragraph", "one"),
    row(1, "paragraph", ""),
    row(2, "paragraph", "two"),
    row(3, "quote", "quoted"),
    row(4, "paragraph", ""),
    row(5, "quote", "again"),
    row(6, "list", "first", { marker: "\u2013", ordered: false }),
    row(7, "paragraph", ""),
    row(8, "list", "second", { marker: "\u2013", ordered: false }),
    row(9, "table", "", { header: true, cells: [cell("a")] }),
  ]);
  assert.deepEqual(
    root.childNodes.map((node) => node.tagName + "." + node.className),
    ["p.lh-p", "p.lh-p", "blockquote.lh-quote", "blockquote.lh-quote", "ul.lh-list", "ul.lh-list", "div.lh-table-wrap"],
    "two paragraphs, two quotes and two lists, and the blank rows drew nothing",
  );
});

test("two calls and two queued prompts are four elements", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([
    row(0, "call", "$ ls", { status: "done" }),
    row(1, "call", "$ cat", { status: "running" }),
    row(2, "queued", "first queued"),
    row(3, "queued", "second queued"),
  ]);
  assert.equal(root.childNodes.length, 4);
  assert.deepEqual(
    root.childNodes.map((node) => node.textContent),
    ["$ lscopy", "$ catcopy", "first queued", "second queued"],
    "a call carries its own copy button",
  );
});

test("a quote keeps every line it has", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "quote", "one"), row(1, "quote", "two")]);
  assert.equal(root.childNodes.length, 1, "one block");
  const block = root.childNodes[0];
  assert.equal(block.tagName, "blockquote");
  assert.equal(block.all("br").length, 1, "the second line starts a new line");
  assert.equal(block.textContent, "onetwo");
});

test("every live row is drawn, and no finished row lands after them", () => {
  const root = new Node("div");
  const transcript = new Transcript(document, { root });
  transcript.update([row(0, "paragraph", "done")]);
  transcript.setLive([
    row(0, "paragraph", "streaming"),
    row(0, "call", "$ sleep", { status: "running" }),
    row(0, "queued", "later"),
  ]);
  const live = root.childNodes[1];
  assert.equal(live.id, "lh-live");
  assert.equal(live.childNodes.length, 3, "every live row is there");
  assert.deepEqual(live.childNodes.map((node) => node.textContent), ["streaming", "$ sleepcopy", "later"]);
  // A row that arrives after the live block goes above it.
  transcript.update([row(1, "user", "and then")]);
  assert.equal(root.childNodes.length, 3);
  assert.equal(root.childNodes[1].textContent, "and then", "the new row is above the live block");
  assert.equal(root.childNodes[2].id, "lh-live");
});

test("a table scrolls inside its own box and a fence offers a copy", () => {
  const root = new Node("div");
  const copied = [];
  const transcript = new Transcript(document, {
    root,
    onCopy: (text) => copied.push(text),
    onArtifact: () => {},
  });
  transcript.update([
    row(0, "table", "", { header: true, cells: [[{ s: "plain", t: "stage" }]] }),
    row(1, "table", "", { cells: [[{ s: "plain", t: "ingest" }]] }),
    row(2, "fence_open", "", { lang: "rust" }),
    row(3, "fence_body", "let x = 1;"),
    row(4, "fence_close", ""),
  ]);
  const wrap = root.childNodes[0];
  assert.equal(wrap.className, "lh-table-wrap");
  assert.equal(wrap.all("table").length, 1, "the table keeps its own display");
  const fence = root.childNodes[1];
  assert.equal(fence.className, "lh-fence");
  const copy = fence.childNodes.find((node) => node.tagName === "button");
  assert.equal(copy.tabIndex, -1, "a copy button is out of the tab order");
  copy.fire("click");
  assert.deepEqual(copied, ["let x = 1;\n"]);
});

test("a diff of a non-ASCII draft names bytes, not code units", () => {
  const field = new Node("textarea");
  field.value = "";
  field.setSelectionRange = (start) => { field.selection = start; };
  field.setRangeText = (text, start, end) => {
    field.value = field.value.slice(0, start) + text + field.value.slice(end);
  };
  const changes = [];
  const composer = new Composer(field, { onChange: (change) => changes.push(change) });
  field.value = "é";
  field.fire("input");
  assert.deepEqual(changes, [{ start: 0, end: 0, text: "é" }], "one character is two bytes and no more");
  field.value = "é!";
  field.fire("input");
  assert.deepEqual(changes[1], { start: 2, end: 2, text: "!" }, "the insert starts after two bytes");
  // A byte offset from the core lands on the same character it left.
  assert.equal(bytesOf("é!", 2), 3);
  assert.equal(indexOfBytes("é!", 2), 1);
  assert.equal(indexOfBytes("é!", 3), 2);
  assert.equal(byteLength("aé"), 3);
  composer.sync("aé", 3);
  assert.equal(field.selection, 2, "the caret is a code unit again");
  // An astral character is one code point, two code units, four bytes: no
  // change may split it into a lone surrogate.
  field.value = "😀";
  field.fire("input");
  assert.deepEqual(changes.at(-1), { start: 0, end: 3, text: "😀" });
  field.value = "😀a";
  field.fire("input");
  assert.deepEqual(changes.at(-1), { start: 4, end: 4, text: "a" });
  field.value = "a";
  field.fire("input");
  assert.deepEqual(changes.at(-1), { start: 0, end: 4, text: "" });
});

test("a poll that says nothing new moves no caret", () => {
  const field = new Node("textarea");
  field.value = "draft";
  field.selectionStart = 1;
  field.selectionEnd = 4;
  let moved = 0;
  field.setSelectionRange = () => { moved += 1; };
  field.setRangeText = () => {};
  const composer = new Composer(field, {});
  composer.sync("draft", 5);
  assert.equal(moved, 0, "the reader's selection stays where it is");
  // A composition owns the field until it ends.
  composer.composing = true;
  composer.sync("composed", 8);
  assert.equal(field.value, "draft");
  assert.equal(composer.field.value, "draft");
});


test("a diff never splits a code point in two", () => {
  // Two astral characters: one code point, two code units, four bytes each.
  assert.deepEqual(diff("\u{1f600}", "\u{1f601}"), { start: 0, end: 2, text: "\u{1f601}" });
  assert.deepEqual(diff("a\u{1f600}b", "a\u{1f601}b"), { start: 1, end: 3, text: "\u{1f601}" });
  // The same change, as the core counts it: bytes.
  const field = new Node("textarea");
  field.setSelectionRange = (start) => { field.selection = start; };
  field.setRangeText = (text, start, end) => {
    field.value = field.value.slice(0, start) + text + field.value.slice(end);
  };
  const changes = [];
  const composer = new Composer(field, { onChange: (change) => changes.push(change) });
  field.value = "a\u{1f600}b";
  field.fire("input");
  field.value = "a\u{1f601}b";
  field.fire("input");
  assert.deepEqual(changes.at(-1), { start: 1, end: 5, text: "\u{1f601}" }, "bytes, whole ones");
  assert.equal(bytesOf("a\u{1f600}b", 3), 5);
  assert.equal(indexOfBytes("a\u{1f600}b", 5), 3);
});

test("Ctrl-W and Ctrl-U go to the core, not to the tab", () => {
  const field = new Node("textarea");
  field.value = "one two";
  field.setSelectionRange = () => {};
  field.setRangeText = () => {};
  const keys = [];
  const composer = new Composer(field, { onKey: (message) => keys.push(message) });
  let closed = false;
  field.fire("keydown", { key: "w", ctrlKey: true, preventDefault: () => { closed = true; } });
  assert.deepEqual(keys.at(-1), { key: { code: { char: "w" }, control: true } });
  assert.equal(closed, true, "the tab is not asked to close");
  field.fire("keydown", { key: "u", ctrlKey: true });
  assert.deepEqual(keys.at(-1), { key: { code: { char: "u" }, control: true } });
});

test("a reply moves the tab only to a session page", () => {
  assert.deepEqual(target({ navigate: "/s/next/" }), { navigate: "/s/next/" });
  assert.deepEqual(target({ navigate: "/s/parent/child/" }), { navigate: "/s/parent/child/" });
  assert.deepEqual(target({ reload: true }), { reload: true });
  for (const answer of [
    { navigate: "https://example.test/s/x/" },
    { navigate: "//evil.test/s/x/" },
    { navigate: "/s/../etc/" },
    { navigate: "/s/x/app.html" },
    { navigate: 7 },
    {},
    null,
  ]) {
    assert.equal(target(answer), null, JSON.stringify(answer));
  }
});

test("the status line says what the session spent", () => {
  assert.equal(count(0), "0");
  assert.equal(count(840), "840");
  assert.equal(count(1234), "1.2k");
  assert.equal(count(3_400_000), "3.4M");
  assert.equal(usage({ turn: 0, total: 0 }), "", "a session that spent nothing says nothing");
  assert.equal(usage({ turn: 1200, total: 0 }), "1.2k turn");
  assert.equal(usage({ turn: 0, total: 8400 }), "8.4k total");
  assert.equal(usage({ turn: 1200, total: 8400 }), "1.2k turn \u00b7 8.4k total");
});

test("Tab is the browser's in a `$word`, where this host completes nothing", () => {
  const field = new Node("textarea");
  field.value = "$na";
  field.setRangeText = () => {};
  field.setSelectionRange = () => {};
  const asked = [];
  const composer = new Composer(field, {
    onKey: (message) => {
      asked.push(message);
      // No list is open and the line names no `/` command: nothing to capture.
      return false;
    },
  });
  let captured = false;
  field.fire("keydown", { key: "Tab", preventDefault: () => { captured = true; } });
  assert.deepEqual(asked, [{ capture: true, key: { code: "tab" } }]);
  assert.equal(captured, false, "the browser keeps its tab");
});
