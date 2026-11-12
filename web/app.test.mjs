import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { colors, start, target } from "./app.mjs";
import * as transport from "./transport.mjs";
import { Clock } from "./clock.test.mjs";
import { parse, stringify } from "./json.mjs";
import { byteLength, bytesOf, Composer, diff, indexOfBytes, keyboard } from "./composer.mjs";
import { bytes, covering, family, groups, href, Transcript } from "./document.mjs";
import { Node, page } from "./dom.test.mjs";

const { document } = page();
const cell = (text, column = 0) => ({ column, offset: 0, total: bytes(text), runs: [{ s: "plain", t: text }], links: [] });
const labels = { copy: "copy", save: "save output" };
/** Paints `rows` (if any) into a fresh transcript root. */
function paint(rows, options = { labels }) {
  const root = new Node("div");
  const transcript = new Transcript(document, { root, ...options });
  if (rows) transcript.update(rows);
  return { root, transcript };
}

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
  const { root, transcript } = paint([row(0, "paragraph", "one"), row(1, "paragraph", "two")]);
  const p = root.childNodes[0];
  assert.equal(p.tagName, "p");
  assert.equal(p.textContent, "one two");
  transcript.update([row(2, "paragraph", "three")]);
  assert.equal(root.childNodes.length, 1, "no second paragraph");
  assert.equal(p.textContent, "one two three");
});

test("a trim that cuts a paragraph rebuilds only the words still held", () => {
  const { root, transcript } = paint([row(0, "paragraph", "one"), row(1, "paragraph", "two")]);
  transcript.update([row(2, "paragraph", "three")], 1);
  assert.equal(root.childNodes.length, 1);
  assert.equal(root.childNodes[0].textContent, "two three");
});

test("one note above the window's first row says how many rows left", () => {
  const { root, transcript } = paint();
  transcript.update([row(5, "paragraph", "five"), row(6, "paragraph", ""), row(7, "paragraph", "seven")], 5);
  transcript.setEarlier("5 earlier rows left this view");
  transcript.update([], 7);
  transcript.setEarlier("7 earlier rows left this view");
  assert.deepEqual(root.childNodes.map((node) => node.textContent), ["7 earlier rows left this view", "seven"]);
  transcript.setEarlier(null);
  assert.deepEqual(root.childNodes.map((node) => node.textContent), ["seven"]);
});

test("a list keeps the core's marker in the accent", () => {
  const { root, transcript } = paint([
    row(0, "list", "one", { marker: "\u2013", ordered: false, depth: 0 }),
    row(1, "list", "two", { marker: "2.", ordered: true, depth: 1 }),
  ]);
  const lists = root.childNodes;
  assert.equal(lists[0].tagName, "ul");
  assert.equal(lists[0].textContent.includes("\u2013 one"), true);
  assert.equal(lists[1].tagName, "ol", "an ordered marker opens its own list");
  assert.equal(lists[1].childNodes[0].textContent.includes("2. two"), true);
  assert.equal(lists[1].childNodes[0].style.values.get("--lh-depth"), "1");
});

test("a link's label is the anchor, and its URL stays in sight", () => {
  const { root, transcript } = paint();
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

test("row run traversal encodes each input once, not every preceding prefix", t => {
  const encode = TextEncoder.prototype.encode;
  let calls = 0, encodedBytes = 0;
  t.mock.method(TextEncoder.prototype, "encode", function (input) {
    const result = encode.call(this, input);
    calls++;
    encodedBytes += result.length;
    return result;
  });
  for (const count of [32, 1024]) {
    calls = 0; encodedBytes = 0;
    const { root, transcript } = paint(null, {});
    const runs = Array.from({ length: count }, (_, index) => ({ s: index % 2 ? "bold" : "plain", t: "é中🙂!" }));
    transcript.update([row(0, "paragraph", "", { runs })]);
    assert.equal(root.textContent, "é中🙂!".repeat(count));
    assert.equal(root.all("span").length, count / 2);
    assert.equal(calls, count, "one UTF-8 encoding per run");
    assert.equal(encodedBytes, 10 * count, "encoded work is exactly the input bytes");
  }
  calls = 0; encodedBytes = 0;
  const { root, transcript } = paint(null, {});
  const count = 64;
  const links = Array.from({ length: count }, (_, index) => ({ start: index * 9, end: (index + 1) * 9, href: `https://example.test/${index}` }));
  transcript.update([row(0, "paragraph", "", { runs: [{ s: "code", t: "é中🙂".repeat(count) }], links })]);
  assert.equal(root.textContent, "é中🙂".repeat(count));
  assert.equal(root.all("a").length, count);
  assert.equal(root.all("a")[count - 1].href, "https://example.test/63");
  assert.equal(calls, 1, "link cuts reuse a long run's cached encoding");
  assert.equal(encodedBytes, 9 * count);
});

test("cached run cuts keep UTF-8, empty runs, styles and first-covering link semantics", () => {
  const { root, transcript } = paint(null, {});
  transcript.update([row(0, "paragraph", "", {
    runs: [{ s: "plain", t: "" }, { s: "bold", t: "é中" }, { s: "code", t: "" }, { s: "code", t: "🙂!" }, { s: "plain", t: "" }],
    links: [{ start: 2, end: 9, href: "https://first.test/" }, { start: 0, end: 10, href: "https://second.test/" }],
  })]);
  const anchors = root.all("a");
  assert.equal(root.textContent, "é中🙂!");
  assert.deepEqual(anchors.map(node => [node.textContent, node.href]), [
    ["é", "https://second.test/"], ["中", "https://first.test/"],
    ["🙂", "https://first.test/"], ["!", "https://second.test/"],
  ]);
  transcript.reset();
  transcript.update([row(1, "paragraph", "", { runs: [{ s: "plain", t: "" }, { s: "bold", t: "é中" }, { s: "code", t: "🙂!" }] })]);
  assert.equal(root.textContent, "é中🙂!");
  assert.deepEqual(root.all("span").map(node => [node.className, node.textContent]), [["lh-bold", "é中"], ["lh-code", "🙂!"]]);
});

test("a coded run is its own element and an empty row says nothing", () => {
  const { root, transcript } = paint([
    row(0, "paragraph", "", { runs: [{ s: "plain", t: "a " }, { s: "code", t: "x" }] }),
    row(1, "paragraph", ""),
  ]);
  const p = root.childNodes[0];
  assert.equal(p.childNodes[1].className, "lh-code");
  assert.equal(p.textContent, "a x");
});

test("a trimmed window drops the elements it no longer holds", () => {
  const { root, transcript } = paint();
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
  const transcript = new Transcript(document, { labels:{copy:"copy",save:"save output"}, root });
  transcript.update([row(0, "user", "hi")]);
  transcript.setLive([row(0, "paragraph", "streaming")]);
  const live = root.childNodes[1];
  assert.equal(live.id, "lh-live");
  assert.equal(live.textContent, "streaming");
  transcript.setLive([row(0, "paragraph", "streaming more")]);
  assert.equal(root.childNodes[1].textContent, "streaming more");
  assert.equal(root.childNodes.length, 2, "one live container");
  transcript.setLive([]);
  assert.equal(root.childNodes.length, 1, "clearing live rows removes the empty host");
  assert.equal(transcript.host, null);
  transcript.setLive([row(0, "paragraph", "")]);
  assert.equal(root.childNodes.length, 1, "blank-only live rows also leave no placeholder");
  transcript.setLive([row(0, "queued", "later")]);
  assert.equal(root.childNodes[1].textContent, "later", "live content can reopen after clearing");
});

test("only RGB colours reach the page's tokens", () => {
  colors(document, { accent: "#7fb3ff", foreground: "#eeeeee", secondary: "red", background: "#101010" });
  const style = document.documentElement.style;
  assert.equal(style.values.get("--lh-accent"), "#7fb3ff");
  // The names the sheet reads.
  assert.equal(style.values.get("--lh-fg"), "#eeeeee");
  assert.equal(style.values.get("--lh-bg"), "#101010");
  assert.equal(style.values.has("--lh-dim"), false);
  const sheet = readFileSync(new URL("./lh.css", import.meta.url), "utf8");
  for (const name of ["--lh-fg", "--lh-dim", "--lh-bg", "--lh-accent"]) {
    assert.ok(sheet.includes(`var(${name})`), `${name} is drawn`);
  }
  colors(document, {});
  assert.equal(style.values.has("--lh-accent"), false);
});


// ---------------------------------------------------------------------------
// What a page draws: one element per line where the log has one, and the live
// block last.
// ---------------------------------------------------------------------------

test("two lines of a user message or a quote are one block that keeps both lines", () => {
  for (const [kind, tag, className] of [["user", "article", "lh-user"], ["quote", "blockquote", "lh-quote"]]) {
    const { root } = paint([row(0, kind, "first line"), row(1, kind, "second line")]);
    assert.equal(root.childNodes.length, 1, "one message, one band");
    const band = root.childNodes[0];
    assert.deepEqual([band.tagName, band.className], [tag, className]);
    assert.equal(band.all("br").length, 1, "the second line starts a new line");
    assert.equal(band.textContent, "first linesecond line");
    assert.equal(band.all("span").length, 0, "the article's band is not drawn twice");
  }
});

test("a heading's marker is visual, and its accessible name is clean", () => {
  const { root, transcript } = paint([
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
  const { root } = paint([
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
  assert.deepEqual(root.childNodes.slice(0, 2).map((node) => node.textContent), ["one", "two"]);
});

test("two calls and two queued prompts are four elements", () => {
  const { root, transcript } = paint([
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

test("every live row is drawn, and no finished row lands after them", () => {
  const { root, transcript } = paint([row(0, "paragraph", "done")]);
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

test("a table scrolls in its own box, header a row of th; a fence is one pre with its language and a copy", () => {
  const copied = [];
  const { root } = paint([
    row(0, "table", "", { header: true, cells: [cell("stage"), cell("n", 1)] }),
    row(1, "table", "", { cells: [cell("ingest"), cell("1", 1)] }),
    row(2, "fence_open", "```rust", { lang: "rust" }),
    row(3, "fence_body", "let x = 1;"),
    row(4, "fence_close", "```"),
  ], { labels, onCopy: (text) => copied.push(text), onArtifact: () => {} });
  const wrap = root.childNodes[0];
  assert.equal(wrap.className, "lh-table-wrap");
  assert.equal(wrap.all("table").length, 1, "the table keeps its own display");
  assert.equal(wrap.all("th").length, 2);
  assert.equal(wrap.all("td").length, 2);
  assert.equal(wrap.all("th")[0].scope, "col");
  const fence = root.childNodes[1];
  assert.equal(fence.className, "lh-fence");
  const code = fence.all("pre")[0].childNodes[0];
  assert.deepEqual([code.tagName, code.className, code.textContent], ["code", "language-rust", "let x = 1;\n"]);
  const copy = fence.childNodes.find((node) => node.tagName === "button");
  assert.equal(copy.tabIndex, 0, "a copy button is keyboard reachable");
  copy.fire("click");
  assert.deepEqual(copied, ["let x = 1;\n"]);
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

test("source pieces add no soft spaces, line breaks, list markers or table rows", () => {
  const part = (id, kind, text, start, end, total, extra = {}) => row(id, kind, text, { part: { start, end, total }, origin: { index: 3, row: 7 }, joins: start > 0, ...extra });
  const { root, transcript } = paint([part(1, "user", "é", 0, 2, 5), part(2, "user", "中", 2, 5, 5)]);
  assert.equal(root.childNodes[0].textContent, "é中");
  assert.equal(root.childNodes[0].all("br").length, 0);
  transcript.reset();
  transcript.update([part(3, "paragraph", "bold", 0, 4, 8), part(4, "paragraph", "tail", 4, 8, 8)]);
  assert.equal(root.childNodes[0].textContent, "boldtail");
  transcript.reset();
  const cell = (text, offset) => ({ column: 2, offset, total: 5, runs: [{ s: "bold", t: text }], links: [] });
  transcript.update([part(5, "table", "", 0, 2, 6, { cells: [cell("é", 0)] }), part(6, "table", "", 2, 6, 6, { cells: [cell("中", 2)] })]);
  assert.equal(root.all("tr").length, 1);
  assert.equal(root.all("td").length, 1);
  assert.equal(root.all("td")[0].textContent, "é中");
  transcript.update([], 6);
  assert.equal(root.all("td")[0].textContent, "中", "trim releases evicted cell text");
});


test("a surviving later table cell has its original column and no fabricated prefix cells", () => {
  const { root, transcript } = paint();
  const cell = (column, text) => ({ column, offset: 0, total: byteLength(text), runs: [{ s: "plain", t: text }], links: [] });
  const source = { index: 4, row: 0 };
  transcript.update([row(3, "table", "", { origin: source, part: { start: 8195, end: 8199, total: 8199 }, joins: true, cells: [cell(2, "中")] })]);
  assert.equal(root.all("td").length, 1);
  assert.equal(root.all("td")[0].getAttribute("aria-colindex"), "3");
  assert.equal(root.all("td")[0].textContent, "中");
  transcript.reset();
  transcript.update([
    row(1, "table", "", { origin: source, part: { start: 0, end: 2, total: 8199 }, cells: [cell(0, "a")] }),
    row(2, "table", "", { origin: source, part: { start: 2, end: 8195, total: 8199 }, joins: true, cells: [cell(1, "b".repeat(8192))] }),
    row(3, "table", "", { origin: source, part: { start: 8195, end: 8199, total: 8199 }, joins: true, cells: [cell(2, "中")] }),
  ]);
  assert.deepEqual(root.all("td").map((td) => td.getAttribute("aria-colindex")), ["1", "2", "3"]);
  assert.deepEqual(root.all("td").map((td) => td.textContent), ["a", "b".repeat(8192), "中"]);
});

test("split call copy follows the complete retained source before one set of controls", () => {
  const root = new Node("div");
  const copied = [], saved = [];
  const transcript = new Transcript(document, { labels:{copy:"copy",save:"save output"}, root, onCopy: (text) => copied.push(text), onArtifact: (name) => saved.push(name) });
  const part = (id, text, start, end) => row(id, "call", text, {
    status: "done", artifact: "same-output", origin: { index: 5, row: 2 }, part: { start, end, total: 12 }, joins: start > 0,
  });
  const prefix = part(1, "prefix", 0, 6), suffix = part(2, "suffix", 6, 12);
  const check = (wanted) => {
    assert.equal(root.all("span")[0].textContent, wanted);
    const call = root.childNodes[0];
    assert.equal(call.childNodes[0].textContent, wanted, "all source text precedes controls");
    const buttons = root.all("button");
    assert.equal(buttons.length, 2, "one copy and one save");
    buttons[0].fire("click");
    assert.equal(copied.at(-1), wanted);
    buttons[1].fire("click");
    assert.equal(saved.at(-1), "same-output");
  };
  transcript.update([prefix]);
  check("prefix");
  transcript.update([suffix]);
  check("prefixsuffix");
  transcript.update([], 2);
  check("suffix");
  transcript.reset();
  transcript.update([prefix, suffix]);
  check("prefixsuffix");
  assert.deepEqual(copied, ["prefix", "prefixsuffix", "suffix", "prefixsuffix"]);
  assert.equal(saved.length, 4);
});

test("middle suffix replacement keeps prefix identity and blank grouping",()=>{
  const {root,transcript:t}=paint(null,{});
  t.accept({gen:1,window_first:0,first_changed:0,rows:[row(0,"paragraph","prefix"),row(1,"paragraph",""),row(2,"paragraph","old"),row(3,"paragraph","")],live:[],earlier:null});t.flush();
  const prefix=root.childNodes[0];
  t.accept({gen:1,window_first:0,first_changed:2,rows:[row(5,"paragraph","replacement"),row(6,"paragraph",""),row(7,"paragraph","tail")],live:null,earlier:null});t.flush();
  assert.equal(root.childNodes[0],prefix);assert.deepEqual(root.childNodes.map(node=>node.textContent),["prefix","replacement","tail"]);
  t.accept({gen:1,window_first:0,first_changed:5,rows:[],live:null,earlier:null});t.flush();
  assert.deepEqual(root.childNodes.map(node=>node.textContent),["prefix"]);
});
test("one composed Unicode edit and one routed key with the actual caret",()=>{
  const field=new Node("textarea");field.value="é中";field.selectionStart=1;field.selectionEnd=1;
  field.setRangeText=(text,a,b)=>{field.value=field.value.slice(0,a)+text+field.value.slice(b);};
  field.setSelectionRange=(a,b)=>{field.selectionStart=a;field.selectionEnd=b;};
  const seen=[];const composer=new Composer(field,{onChange:edit=>seen.push(edit),onKey:message=>{seen.push(message);return true;},onReconcile:message=>seen.push(message)});
  field.fire("keydown",{key:"Tab"});assert.deepEqual(seen,[{key:{code:"tab",control:false,alt:false,shift:false},cursor:2,edge:true}]);
  seen.length=0;field.fire("compositionstart");field.value="é中文";field.fire("input");field.fire("keydown",{key:"Enter",isComposing:true,keyCode:229});assert.deepEqual(seen,[]);
  composer.sync("returned",8);field.fire("compositionend");assert.deepEqual(seen,[{base:"é中",text:"é中文"}]);
  composer.sync("same",1);composer.sync("same",2);assert.equal(field.selectionStart,2,"cursor-only programmatic edit applies");
});

test("printable shortcut identities preserve case across Shift and Caps Lock", () => {
  for (const name of ["A", "É", "!", "a"]) {
    for (const shiftKey of [false, true]) {
      assert.deepEqual(keyboard({ key:name, shiftKey }), {
        code:{ char:name }, control:false, alt:false, shift:false,
      });
    }
  }
  for (const modifier of ["ctrlKey", "altKey"]) {
    assert.equal(keyboard({ key:"A", shiftKey:true, [modifier]:true }).shift, true);
  }
  assert.deepEqual(keyboard({ key:"ArrowUp", shiftKey:true }), {
    code:"up", control:false, alt:false, shift:true,
  });
  for (const context of [{ isComposing:true }, { keyCode:229 }, { metaKey:true }]) {
    assert.equal(keyboard({ key:"A", shiftKey:true, ...context }), null);
  }
});


test("unchanged transcript packets retain the model and never reconcile the body", () => {
  const {root,transcript:t}=paint(null,{});
  const quiet={gen:1,window_first:0,first_changed:null,rows:[],live:null,earlier:null};
  t.accept({...quiet,first_changed:0,rows:[row(0,"paragraph","literal body")],live:[]});t.flush();
  const model=t.model;const groups=t.groups;const node=root.childNodes[0];
  model.filter=()=>assert.fail("unchanged body was scanned/copied");
  groups.flatMap=()=>assert.fail("unchanged DOM body was scanned");
  t.capture=()=>assert.fail("unchanged document measured scroll geometry");t.follow=false;
  for(let i=0;i<100;i++){t.accept(quiet);t.flush();}
  assert.equal(t.model,model);assert.equal(t.groups,groups);assert.equal(root.childNodes[0],node);
  // Metadata/live-only changes do not need either body traversal.
  t.follow=true;t.accept({...quiet,earlier:"earlier literal",live:[row(9,"paragraph","live literal")]});t.flush();
  assert.equal(t.model,model);assert.equal(t.groups,groups);
  assert.match(root.textContent,/earlier literal/);assert.match(root.textContent,/live literal/);
  t.accept({...quiet,live:[]});t.flush();
  assert.doesNotMatch(root.textContent,/earlier literal|live literal/);
});

test("coalesced same-id replacement survives quiet packets and preserves prefix and scroll", () => {
  const {root,transcript:t}=paint(null,{});
  const quiet={gen:1,window_first:0,first_changed:null,rows:[],live:null,earlier:null};
  t.accept({...quiet,first_changed:0,rows:[row(0,"paragraph","prefix"),row(1,"paragraph",""),row(2,"paragraph","old")],live:[]});t.flush();
  const prefix=root.childNodes[0];const anchor={source:"literal",top:37};let captures=0;let restores=0;
  t.follow=false;root.scrollTop=37;
  t.capture=()=>{captures++;return anchor;};t.restore=at=>{assert.equal(at,anchor);restores++;};
  t.accept({...quiet,first_changed:2,rows:[row(2,"paragraph","replacement")]});
  t.accept(quiet);
  t.accept({...quiet,first_changed:3,rows:[row(3,"paragraph",""),row(4,"paragraph","tail")],live:[row(9,"paragraph","pending live")]});
  t.accept({...quiet,earlier:"earlier literal"});t.flush();
  assert.equal(root.childNodes[1],prefix);assert.match(root.textContent,/replacement/);assert.match(root.textContent,/tail/);
  assert.doesNotMatch(root.textContent,/old/);assert.match(root.textContent,/pending live/);assert.match(root.textContent,/earlier literal/);
  assert.equal(captures,1);assert.equal(restores,1);assert.equal(root.scrollTop,37);
  t.accept({...quiet,first_changed:2});t.accept(quiet);t.flush();
  assert.match(root.textContent,/prefix/);assert.doesNotMatch(root.textContent,/replacement|tail/);
});

test("a document reset discards pending old live rows and restores unchanged earlier metadata", () => {
  const {root,transcript:t}=paint(null,{});
  const doc={gen:1,window_first:0,first_changed:0,rows:[row(0,"paragraph","old body")],live:[row(9,"paragraph","old live")],earlier:"earlier literal"};
  t.accept(doc);t.flush();
  t.accept({...doc,first_changed:1,rows:[row(1,"paragraph","unpainted body")],live:[row(10,"paragraph","unpainted live")]});
  t.accept({...doc,gen:2,rows:[row(0,"paragraph","new body")],live:null});
  t.accept({...doc,gen:2,first_changed:null,rows:[],live:null});t.flush();
  assert.match(root.textContent,/new body/);assert.match(root.textContent,/earlier literal/);
  assert.doesNotMatch(root.textContent,/old body|old live|unpainted/);assert.equal(t.host,null);
});

const transportTurn=()=>new Promise(resolve=>setImmediate(resolve));
const transportJson=(value,status=200)=>({ok:status>=200&&status<300,status,text:async()=>JSON.stringify(value)});
// Transport fixtures use a real byte-stream interface, never ambient time.
const token="a".repeat(43);
const cursor=`${token}:1:0:0`;
function bytesResponse(chunks=[], {status=200, headers={}, held=false}={}) {
  let index=0;
  let cancelled=0;
  let release;
  const waiting=new Promise(resolve=>{release=resolve;});
  return {
    ok:status>=200&&status<300,
    status,
    headers:new Headers(headers),
    body:{getReader:()=>({
      read:async()=>index<chunks.length?{done:false,value:chunks[index++]}:held?waiting:{done:true},
      cancel:async()=>{cancelled++;release({done:true});},
    })},
    get cancelled(){return cancelled;},
  };
}
const encoded=text=>new TextEncoder().encode(text);
const jsonResponse=(value,status=200,headers={})=>bytesResponse([encoded(stringify(value))],{status,headers});
const eventResponse=(text="",held=false)=>bytesResponse([encoded(text)],{held,headers:{"content-type":"text/event-stream","x-lh-wire":"lh-wire-1"}});
function connection(fetch, clock=new Clock(), id="literal") {
  const wire=transport.session({pathname:`/s/${id}/`},{
    document:{querySelector:()=>({getAttribute:()=>"proxy"})},fetch,clock,
  });
  return {wire,clock};
}

test("two transport instances keep recipients and authority paths separate",async()=>{
  const calls=[];
  const hosts=["first","second"].map((id,index)=>connection(async(path,options)=>{
    calls.push({path,options});
    if(path.endsWith("/receive"))return jsonResponse({recipient:String(index).repeat(43)});
    return eventResponse("",true);
  },new Clock(),id));
  const streams=hosts.map(({wire})=>wire.stream());
  await transportTurn();
  assert.equal(calls.length,4);
  for(let i=0;i<hosts.length;i++){
    const call=calls.find(call=>call.path.includes(`/s/${["first","second"][i]}/view`));
    assert.equal(call.options.headers["x-lh-view"],String(i).repeat(43));
    hosts[i].wire.dispose();
  }
  await Promise.all(streams);
  for(const {wire,clock} of hosts){assert.equal(wire.pending.size,0);assert.equal(clock.timers.size,0);}
});

test("local capability is stripped on success and storage failure; credentials stay same-origin",async()=>{
  for(const broken of [false,true]){
    const calls=[];
    let saved;
    let stripped;
    const realm={clock:new Clock(),history:{replaceState:(_a,_b,url)=>{stripped=url;}},
      storage:{setItem:(_key,value)=>{if(broken)throw new Error(token);saved=value;},getItem:()=>saved},
      document:{querySelector:()=>null},fetch:async(path,options)=>{calls.push({path,options});return jsonResponse({});},
    };
    const create=()=>transport.session({pathname:"/s/literal/",hash:`#cap=${token}`},realm);
    if(broken){assert.throws(create,/^Error: StorageUnavailable$/);}
    else{
      const wire=create();
      await wire.request("/s/literal/ui");
      const options=calls[0].options;
      assert.equal(options.headers.authorization,`Bearer ${token}`);
      assert.equal(options.mode,"same-origin");
      assert.equal(options.credentials,"omit");
      assert.equal(options.redirect,"error");
      assert.equal(options.referrerPolicy,"no-referrer");
      for(const path of ["https://elsewhere.test/s/literal/ui","//elsewhere.test/s/literal/ui","/s/other/ui","/s/literal/../ui","/s/literal/%2e%2e/ui"]){
        await assert.rejects(wire.request(path),/^Error: InvalidRequest$/);
      }
      assert.equal(calls.length,1);
      wire.dispose();
    }
    assert.equal(stripped,"/s/literal/");
  }
  assert.match(transport.startupError(new Error("AuthorizationRequired")),/private startup/);
  assert.match(transport.startupError(new Error("StorageUnavailable")),/storage/);
  assert.equal(transport.startupError(new Error(token)).includes(token),false);
});

test("headers and body share one deadline; timeout cancels the reader",async()=>{
  for(const kind of ["headers","body","asset"]){
    const response=bytesResponse([],{held:true});
    let signal;
    const {wire,clock}=connection(async(_path,options)=>{
      signal=options.signal;
      return kind==="headers"?new Promise(()=>{}):response;
    });
    const work=kind==="asset"?wire.asset("/assets/hash/lh.wasm"):wire.request("/s/literal/ui");
    let finished=false;
    const checked=assert.rejects(work,error=>error.message==="RequestTimeout"&&error.uncertain).then(()=>{finished=true;});
    await transportTurn();
    clock.tick(transport.REQUEST_MS-1);
    await transportTurn();
    assert.equal(finished,false);
    clock.tick(1);
    await checked;
    assert.equal(signal.aborted,true);
    if(kind!=="headers")assert.ok(response.cancelled>0);
    assert.equal(clock.timers.size,0);
    assert.equal(wire.pending.size,0);
    wire.dispose();
  }
});

test("each finite operation is aborted on dispose and never replayed",async()=>{
  const operations=[
    wire=>wire.prompt("private text",{incarnation:token,run:1,seen:2}),
    wire=>wire.answer({incarnation:token,run:1,id:2,choice:"allow_once"}),
    wire=>wire.cancelRun({incarnation:token,run:1}),
    wire=>wire.sendNow({incarnation:token,run:1}),
    wire=>wire.acknowledge({incarnation:token,recipient:token,generation:1}),
    wire=>wire.request("/s/literal/read",{method:"POST",body:"{}"}),
    wire=>wire.asset("/assets/hash/lh.wasm"),
  ];
  for(const operation of operations){
    let calls=0;
    let signal;
    const {wire,clock}=connection(async(_path,options)=>{calls++;signal=options.signal;return new Promise(()=>{});});
    const checked=assert.rejects(operation(wire),/^Error: RequestAborted$/);
    await transportTurn();
    wire.dispose();wire.dispose();
    await checked;
    assert.equal(signal.aborted,true);
    clock.tick(transport.RETRY_MS);
    await transportTurn();
    assert.equal(calls,1);
    assert.equal(clock.timers.size,0);
    await assert.rejects(wire.request("/s/literal/ui"),/^Error: RequestAborted$/);
  }
});

test("external cancellation and cancel-all release requests without closing the instance",async()=>{
  const {wire,clock}=connection(async()=>new Promise(()=>{}));
  const control=new AbortController();
  const first=assert.rejects(wire.request("/s/literal/ui",{signal:control.signal}),/^Error: RequestAborted$/);
  await transportTurn();control.abort();await first;
  const second=assert.rejects(wire.request("/s/literal/ui"),/^Error: RequestAborted$/);
  await transportTurn();wire.cancel();await second;
  assert.equal(clock.timers.size,0);
  wire.fetch=async()=>jsonResponse({ok:true});
  assert.deepEqual(parse(await (await wire.request("/s/literal/ui")).text()),{ok:true});
  wire.dispose();
});

test("request concurrency and finite response bytes accept the limit and reject one more",async()=>{
  const {wire,clock}=connection(async()=>new Promise(()=>{}));
  const waiting=Array.from({length:transport.REQUEST_LIMIT},()=>assert.rejects(wire.request("/s/literal/ui"),/^Error: RequestAborted$/));
  await assert.rejects(wire.request("/s/literal/ui"),/^Error: ClientCapacity$/);
  assert.equal(wire.pending.size,transport.REQUEST_LIMIT);
  wire.dispose();await Promise.all(waiting);
  assert.equal(clock.timers.size,0);
  for(const extra of [0,1]){
    const response=bytesResponse([new Uint8Array(transport.FRAME_LIMIT),new Uint8Array(extra)]);
    const {wire,clock}=connection(async()=>response);
    const work=wire.asset("/assets/hash/lh.wasm");
    if(extra)await assert.rejects(work,/ResponseTooLong/);
    else assert.equal((await work).byteLength,transport.FRAME_LIMIT);
    assert.equal(clock.timers.size,0);assert.ok(response.cancelled>0);wire.dispose();
  }
});

test("encoded request bytes accept the server limit and reject one more before fetch",async()=>{
  for(const extra of [0,1]){
    let calls=0;
    const {wire,clock}=connection(async()=>{calls++;return jsonResponse({});});
    const work=wire.request("/s/literal/prompt",{method:"POST",body:"x".repeat(transport.BODY_LIMIT+extra)});
    if(extra)await assert.rejects(work,error=>error.message==="RequestTooLong"&&!error.uncertain);
    else await work;
    assert.equal(calls,extra?0:1);assert.equal(clock.timers.size,0);wire.dispose();
  }
});

test("timed-out mutations remain uncertain and never retry",async()=>{
  for(const status of [0,408,425,429,500]){
    let calls=0;
    const {wire,clock}=connection(async()=>{
      calls++;
      return status?jsonResponse({error:"RequestRefused"},status):new Promise(()=>{});
    });
    const checked=assert.rejects(wire.prompt("typed",{incarnation:token,run:1,seen:2}),error=>{
      assert.equal(error.uncertain,status===0||status>=500);
      return true;
    });
    await transportTurn();
    if(!status)clock.tick(transport.REQUEST_MS);
    await checked;
    clock.tick(transport.RETRY_MS);await transportTurn();
    assert.equal(calls,1);assert.equal(clock.timers.size,0);wire.dispose();
  }
});

test("SSE byte and line budgets accept exact limits; fragmented UTF-8 and cursor follow successful fold",()=>{
  for(const extra of [0,1]){
    const input=encoded(`:${"x".repeat(transport.FRAME_LIMIT-3+extra)}\n\n`);
    const consume=transport.sse();
    if(extra)assert.throws(()=>consume(input),/FrameTooLong/);
    else consume(input);
    const lines=encoded(`${":\n".repeat(transport.FRAME_LINES-1+extra)}\n`);
    if(extra)assert.throws(()=>transport.sse()(lines),/FrameTooLong/);
    else transport.sse()(lines);
  }
  const events=[];
  const cursors=[];
  const consume=transport.sse({onEvent:event=>events.push(event),onCursor:id=>cursors.push(id)});
  for(const byte of encoded(`id: ${cursor}\ndata: {"type":"literal","text":"é中"}\n\n`))consume(Uint8Array.of(byte));
  assert.deepEqual(events,[{type:"literal",text:"é中"}]);assert.deepEqual(cursors,[cursor]);
  const failed=transport.sse({onEvent:()=>{throw new Error("FoldFailed");},onCursor:()=>assert.fail("cursor advanced past failed fold")});
  assert.throws(()=>failed(encoded(`id: ${cursor}\ndata: {"type":"literal"}\n\n`)),/FoldFailed/);
});

test("empty reconnects back off to the cap, progress alone resets it",async()=>{
  const lost=[];
  let calls=0;
  const {wire,clock}=connection(async path=>{
    if(path.endsWith("/receive"))return jsonResponse({recipient:token});
    calls++;
    return eventResponse(calls===7?`id: ${cursor}\ndata: {"type":"literal"}\n\n`:"",calls===8);
  });
  const running=wire.stream({onLost:ms=>lost.push(ms)});
  await transportTurn();
  for(const delay of [500,1000,2000,4000,8000,10000,500]){
    assert.equal(lost.at(-1),delay);
    const before=calls;
    clock.tick(delay-1);await transportTurn();assert.equal(calls,before);
    clock.tick(1);await transportTurn();assert.equal(calls,before+1);
  }
  wire.dispose();await running;assert.equal(clock.timers.size,0);
});

test("complete heartbeat renews liveness; bytes without a complete frame time out",async()=>{
  for(const heartbeat of [false,true]){
    let publish;
    let reads=0;
    const response=eventResponse("",true);
    response.body.getReader=()=>({
      read:()=>{reads++;return new Promise(resolve=>{publish=resolve;});},
      cancel:async()=>publish?.({done:true}),
    });
    const lost=[];
    const {wire,clock}=connection(async path=>path.endsWith("/receive")?jsonResponse({recipient:token}):response);
    const running=wire.stream({onLost:ms=>lost.push(ms)});
    await transportTurn();
    clock.tick(transport.IDLE_MS-1);
    publish({done:false,value:encoded(heartbeat?": ping\n\n":": partial")});
    await transportTurn();assert.equal(reads,2);
    clock.tick(1);await transportTurn();
    assert.equal(lost.length,heartbeat?0:1);
    if(heartbeat){clock.tick(transport.IDLE_MS-1);await transportTurn();assert.equal(lost.length,1);}
    wire.dispose();await running;assert.equal(clock.timers.size,0);
  }
});

test("transient statuses retry within elapsed budget and honor Retry-After; permanent stops once",async()=>{
  for(const status of [408,425,429,500,503,401,403,404]){
    let calls=0;
    const lost=[];
    const refused=[];
    const {wire,clock}=connection(async()=>{calls++;return jsonResponse({error:"RequestRefused"},status,{"retry-after":"2"});});
    const running=wire.stream({onLost:ms=>lost.push(ms),onRefused:reason=>refused.push(reason)});
    await transportTurn();
    if([401,403,404].includes(status)){
      await running;assert.deepEqual(refused,["RequestRefused"]);assert.equal(calls,1);
    }else{
      assert.equal(lost[0],2000);
      clock.tick(1999);await transportTurn();assert.equal(calls,1);
      clock.tick(1);await transportTurn();assert.equal(calls,2);
      // The outage budget is monotonic and includes time in requests.
      clock.tick(transport.RETRY_MS);await transportTurn();await running;
      assert.deepEqual(refused,["ReconnectExpired"]);
    }
    wire.dispose();assert.equal(clock.timers.size,0);
  }
});

test("dispose cancels receipt, stream headers, active reader and backoff; late replies cannot publish",async()=>{
  for(const phase of ["receipt","headers","reader","backoff"]){
    let release;
    const held=new Promise(resolve=>{release=resolve;});
    const signals=[];
    const published=[];
    const {wire,clock}=connection(async(path,options)=>{
      signals.push(options.signal);
      if(path.endsWith("/receive"))return phase==="receipt"?held:jsonResponse({recipient:token});
      if(phase==="headers")return held;
      return eventResponse("",phase==="reader");
    });
    const running=wire.stream({onEvent:value=>published.push(value),onOpen:()=>published.push("open"),onLost:()=>published.push("lost"),onRefused:value=>published.push(value)});
    await transportTurn();
    const before=published.length;
    wire.dispose();await running;
    release(phase==="receipt"?jsonResponse({recipient:token}):eventResponse(`id: ${cursor}\ndata: {"type":"literal"}\n\n`));
    clock.tick(transport.RETRY_MS);await transportTurn();
    assert.equal(published.length,before);
    if(phase!=="backoff")assert.equal(signals.at(-1).aborted,true);
    assert.equal(clock.timers.size,0);assert.equal(wire.recipient,null);
  }
});

// Real start()/scroll/read/tell plumbing against a core that names each read,
// as the portable View does; the core, not the adapter, fences its seams.
// Keep identities above 2^53: narrowing a serial, generation or Source slot
// would miss the +1 transitions below.
async function backfillHost({forward=false,onRead,onStep}={}) {
  const wide=9007199254740992n;
  const origin={index:wide+(forward?0n:1n),row:500,part:7,source:{start:wide+10n,end:wide+100n,slot:wide}};
  const seam={revision:[wide,wide+3n],index:origin.index+(forward?0n:1n)};
  const state={gen:wide,incarnation:"owner-a",seen:wide+1000n,run:null,older:true,newer:true};
  const head={first:wide,records:wide+2n,revision:seam.revision};
  const plan=[{kind:forward?"after":"before",revision:seam.revision,index:seam.index},
    ...[0n,1n].flatMap(record=>[0,2].map(offset=>({kind:"record",revision:head.revision,index:head.first+record,offset})))];
  const requests=[];const messages=[];const streams=[];let disposed=0;let serial=wide;let asked=0;
  const reply=value=>({ok:true,text:async()=>stringify(value)});
  const response=query=>query.kind==="before"||query.kind==="after"
    ?reply({kind:"head",value:head})
    :reply({kind:"fragment",value:{revision:head.revision,index:query.index,
      source:{...origin.source,slot:origin.source.slot+query.index-origin.index},
      offset:query.offset,bytes:"qSI",next:query.offset===0?2:null}});
  const core={step(message) {
    messages.push(message);
    if(message.type==="read")assert.equal(message.serial,serial,"a reply returns under the serial it was asked");
    onStep?.(state,message);
    const commands=(message.type==="page"||message.type==="read")&&asked<plan.length
      ?[{type:"read",serial:++serial,read:plan[asked++]}]:[];
    return {commands,
      doc:{schema:2,gen:state.gen,window_first:0,first_changed:null,rows:[],live:null,earlier:null,
        older:state.older,newer:state.newer,detached:true},
      ui:{labels:{},title:"backfill fixture",session:{},prompt:{changed:false},turn:{busy:false},
        identity:{incarnation:state.incarnation,run:state.run,seen:state.seen}},
    };
  },dispose(){disposed++;}};
  const wire={base:"/s/literal",stream:async callbacks=>{streams.push(callbacks);},
    request:async(path,options)=>{
      if(path.endsWith("/ui"))return reply({});
      assert.equal(path,"/s/literal/read");
      const query=parse(options.body);requests.push(query);
      return await onRead?.(query,state)??response(query);
    },
  };
  const root=new Node("div");
  const stop=await start({document:{...document,visibilityState:"visible"},window:{},root,core,wire,clock:new Clock(),
    location:{pathname:"/s/literal/"},requestAnimationFrame:()=>1,cancelAnimationFrame:()=>{},
  });
  const transcript=root.all("div").find(node=>node.className==="lh-transcript");
  assert.ok(transcript);
  const count=type=>messages.filter(message=>message.type===type).length;
  return {state,plan,requests,messages,streams,response,count,
    get disposed(){return disposed;},stop,
    trigger(){transcript.scrollHeight=100;transcript.clientHeight=10;transcript.scrollTop=forward?90:0;transcript.fire("scroll");},
    publish(change){change(state);streams.at(-1).onEvent({type:"reset"});},
  };
}

test("a page sends each read its core names once and returns every reply under its serial", async()=>{
  for(const forward of [false,true]) {
    const host=await backfillHost({forward});
    try {
      host.trigger();await transportTurn();
      assert.deepEqual(host.messages.filter(message=>message.type==="page"),[{type:"page",newer:forward}]);
      assert.deepEqual(host.requests,host.plan);
      assert.ok(host.requests.slice(1).every(query=>typeof query.index==="bigint"));
      assert.deepEqual(host.messages.filter(message=>message.type==="read").map(message=>message.reply.kind),
        ["head","fragment","fragment","fragment","fragment"]);
      assert.equal(host.count("read_failed"),0);
      assert.equal(host.count("host_error"),0);
    } finally {host.stop();}
    assert.equal(host.disposed,1);
  }
});

test("a read held across a reset fails silently, without successor or latest; a current one reports", async()=>{
  const failures=["none","reject","refuse"].flatMap(failure=>[[failure,"generation"],[failure,"authority"]]);
  for(const forward of [false,true])for(const phase of ["head","fragment"])
    for(const [failure,kind] of [...failures,["reject",null],["refuse",null]]) {
      let finish;let held;
      const host=await backfillHost({forward,onRead:query=>{
        if(!held&&(phase==="head"?query.kind!=="record":query.kind==="record")) {
          held=query;return new Promise((resolve,reject)=>{
            finish=()=>failure==="none"?resolve(host.response(held)):failure==="reject"
              ?reject(new Error("read rejected")):resolve({ok:false,status:409});
          });
        }
      }});
      try {
        host.trigger();await transportTurn();assert.equal(typeof finish,"function");
        if(kind)host.publish(state=>{if(kind==="generation")state.gen++;else state.incarnation="owner-b";});
        finish();await transportTurn();
        assert.equal(host.requests.length,phase==="head"?1:2,"no successor request after a failed read");
        assert.equal(host.count("read"),phase==="head"?0:1,"no obsolete reply folded");
        assert.equal(host.count("read_failed"),1);
        // An obsolete read cannot mark the successor AdapterFailed; a still-current failure is not suppressed.
        assert.equal(host.count("host_error"),kind?0:1);
        if(kind)assert.equal(host.streams.length,1,"an invalidated read cannot trigger latest");
      } finally {finish?.();host.stop();}
    }
});

test("fold failures of a read reply reach the host error path", async()=>{
  for(const forward of [false,true])for(const phase of ["head","fragment"]) {
    const host=await backfillHost({forward,onStep:(state,message)=>{
      if(message.type==="read"&&message.reply.kind===(phase==="head"?"head":"fragment"))throw new Error("fold failed");
    }});
    try {
      host.trigger();await transportTurn();
      assert.equal(host.count("host_error"),1,"fold failures always retain their report path");
      assert.equal(host.requests.filter(query=>query.kind==="record").length,phase==="head"?0:1);
    } finally {host.stop();}
  }
});

test("detail and canonical/live reads forward compact fragments and yield at decoded 2MiB", async () => {
  const clock=new Clock();
  // 31 full fragments, then 65535 + 1 bytes reach exactly 2MiB. Counting
  // encoded characters or fractional decoded bytes would yield too early.
  const chunks=[
    ...Array(31).fill({text:"A".repeat(87382),length:65536}),
    {text:"A".repeat(87380),length:65535},
    {text:"AA",length:1},
    {text:"qSI",length:2},
  ];
  for(const mode of ["detail","record","live"]) {
    const root=new Node("div");const sent=[];const forwarded=[];const seen=[];
    const origin={index:0,row:0,part:0,source:{start:0,end:99,slot:7}};
    const source={revision:[5,8],at:0,run:7,start:0,through:99,records:1};
    const at=offset=>mode==="live"?{kind:"live",source,index:0,offset}:{kind:"record",revision:[5,8],index:0,offset};
    let started=false;let offset=0;let disposed=0;let serial=0;
    const ask=read=>[{type:"read",serial:++serial,read}];
    const core={step:message=>{
      seen.push(message);
      let commands=[];
      if(!started) {started=true;if(mode==="detail")commands=ask(at(0));}
      if(message.type==="page")commands=ask(mode==="live"?at(0):{kind:"before",revision:[5,8],index:1});
      if(message.type==="read"&&message.reply.kind==="head")commands=ask(at(0));
      if(message.type==="read"&&message.reply.kind==="fragment") {
        forwarded.push(message.reply.value);
        if(message.reply.value.next!=null)commands=ask(at(message.reply.value.next));
      }
      return {commands,
        doc:{schema:2,gen:1,window_first:0,first_changed:null,rows:[],live:null,earlier:null,older:mode!=="detail",newer:false,detached:false},
        ui:{labels:{},title:"literal fragment fixture",session:{},prompt:{changed:false},turn:{busy:false}},
      };
    },dispose(){disposed++;}};
    const wire={base:"/s/literal",stream:async()=>{},request:async(path,options)=>{
      if(path.endsWith("/ui"))return transportJson({});
      assert.equal(path,"/s/literal/read");const request=JSON.parse(options.body);
      if(request.kind==="before")return transportJson({kind:"head",value:{first:0,records:1,revision:[5,8]}});
      assert.equal(request.kind,mode==="live"?"live":"record");
      assert.equal(request.index,0);assert.equal(request.offset,offset);
      if(mode==="live")assert.deepEqual(request.source,source);
      else assert.deepEqual(request.revision,[5,8]);
      const chunk=chunks[sent.length];assert.ok(chunk,"no extra fragment read");
      const part={revision:[5,8],index:0,source:origin.source,offset,bytes:chunk.text,next:null};
      offset+=chunk.length;if(sent.length+1<chunks.length)part.next=offset;
      sent.push(part);return transportJson({kind:"fragment",value:part});
    }};
    const stop=await start({document:{...document,visibilityState:"visible"},window:{},root,core,wire,clock,
      location:{pathname:"/s/literal/"},requestAnimationFrame:()=>1,cancelAnimationFrame:()=>{},
    });
    try {
      if(mode!=="detail") {
        const transcript=root.all("div").find(node=>node.className==="lh-transcript");
        assert.ok(transcript);transcript.scrollHeight=100;transcript.clientHeight=10;transcript.fire("scroll");
      }
      await transportTurn();
      assert.equal(sent.length,33,`${mode}: exactly 2MiB read before yielding`);
      assert.equal(offset,2097152);assert.deepEqual(forwarded,sent);
      assert.equal(seen.filter(message=>message.type==="host_error").length,0);
      clock.tick(0);await transportTurn();
      assert.equal(sent.length,34,`${mode}: remaining bytes resume after the yield`);
      assert.equal(offset,2097154);assert.deepEqual(forwarded,sent);
      assert.equal(forwarded.at(-1).bytes,"qSI");
      assert.equal(seen.filter(message=>message.type==="host_error").length,0);
    } finally {stop();}
    assert.equal(disposed,1);
  }
});

test("stream reconnect preserves exact cursor/recipient and fences old buffered events",async()=>{
  const requests=[];
  const lost=[];
  const cursors=[];
  const events=[];
  const next=`${token}:9007199254740993:7:13`;
  let views=0;
  const {wire,clock}=connection(async(path,options)=>{
    requests.push({path,options});
    if(path.endsWith("/receive"))return jsonResponse({recipient:token});
    if(++views===1)return jsonResponse({error:"RuntimeCursor"},409);
    return eventResponse(`id: ${next}\ndata: {"type":"literal","value":1}\n\nid: ${cursor}\ndata: {"type":"literal","value":2}\n\n`);
  });
  const running=wire.stream({from:cursor,onLost:ms=>lost.push(ms),onEvent:event=>events.push(event),onCursor:id=>{cursors.push(id);wire.cancel();}});
  await transportTurn();assert.deepEqual(lost,[500]);
  clock.tick(500);await running;
  assert.deepEqual(cursors,[next]);assert.deepEqual(events,[{type:"literal",value:1}]);
  assert.equal(requests[2].options.body,stringify(token));
  for(const {path,options} of requests.filter(request=>request.path.includes("/view?"))){
    assert.ok(path.endsWith(encodeURIComponent(cursor)));
    assert.equal(options.headers["last-event-id"],cursor);
    assert.equal(options.headers["x-lh-view"],token);
  }
  wire.dispose();assert.equal(clock.timers.size,0);
});

test("jitter is injected and Retry-After outside the outage budget refuses without early retry",async()=>{
  for(const after of [null,"301"]){
    let calls=0;
    const clock=new Clock();clock.random=()=>0;
    const {wire}=connection(async()=>{calls++;return jsonResponse({error:"Overloaded"},503,after?{"retry-after":after}:{});},clock);
    const lost=[];
    const refused=[];
    const running=wire.stream({onLost:ms=>lost.push(ms),onRefused:name=>refused.push(name)});
    await transportTurn();
    if(after){await running;assert.deepEqual(refused,["ReconnectExpired"]);assert.deepEqual(lost,[]);}
    else{assert.deepEqual(lost,[250]);wire.dispose();await running;}
    assert.equal(calls,1);wire.dispose();assert.equal(clock.timers.size,0);
  }
});
