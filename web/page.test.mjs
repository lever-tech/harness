// The page itself: one core, one stream, and the messages it sends. The core
// here is a model small enough to read, so what the page says to it is what a
// test asserts — the ABI's own tests live in `web/lh.test.mjs`.
import assert from "node:assert/strict";
import test from "node:test";
import { HITS, pathId, start } from "./app.mjs";
import { baseOf } from "./transport.mjs";
import { hop, target } from "./boot.mjs";

// ---------------------------------------------------------------------------
// A hand-rolled DOM: the elements the shell builds, and nothing it does not.
// ---------------------------------------------------------------------------

class Node {
  constructor(tagName) {
    this.tagName = tagName;
    this.childNodes = [];
    this.parentNode = null;
    this.content = "";
    this.attributes = new Map();
    this.className = "";
    this.classList = { add: (name) => { this.className = `${this.className} ${name}`.trim(); } };
    this.style = { values: new Map(), setProperty: (k, v) => this.style.values.set(k, v) };
    this.listeners = new Map();
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this.clientHeight = 0;
    this.hidden = false;
    this.disabled = false;
    this.tabIndex = 0;
    this.value = "";
    this.selectionStart = 0;
    this.selectionEnd = 0;
  }
  get children() { return this.childNodes; }
  get textContent() { return this.content + this.childNodes.map((child) => child.textContent).join(""); }
  set textContent(value) {
    for (const child of [...this.childNodes]) child.remove();
    for (const child of this.childNodes.splice(0)) child.parentNode = null;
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
  insertBefore(node, before) {
    const at = this.childNodes.indexOf(before);
    node.remove?.();
    node.parentNode = this;
    if (at < 0) this.childNodes.push(node);
    else this.childNodes.splice(at, 0, node);
    return node;
  }
  replaceChildren(...nodes) {
    for (const child of [...this.childNodes]) child.remove();
    this.append(...nodes);
  }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  addEventListener(name, handler) { this.listeners.set(name, handler); }
  fire(name, event = {}) { return this.listeners.get(name)?.({ preventDefault() {}, ...event }); }
  focus() {
    this.focused = true;
    globalThis.__active = this;
  }
  contains(node) {
    if (node === this) return true;
    return this.childNodes.some((child) => child.contains?.(node) === true);
  }
  querySelector(selector) {
    if (selector.startsWith("#")) {
      return this.all().find((child) => child.getAttribute("id") === selector.slice(1)) ?? null;
    }
    const tag = selector.toUpperCase();
    return this.all().find((child) => child.tagName === tag) ?? null;
  }
  querySelectorAll(selector) {
    const tag = selector.toUpperCase();
    return this.all().filter((child) => child.tagName === tag);
  }
  all(tag) {
    const out = [];
    for (const child of this.childNodes) {
      if (!tag || child.tagName === tag) out.push(child);
      out.push(...(child.all?.(tag) ?? []));
    }
    return out;
  }
  setRangeText(text, start, end) {
    this.value = `${this.value.slice(0, start)}${text}${this.value.slice(end)}`;
  }
  setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; }
}

function page() {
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
    createTextNode: (text) => {
      const node = new Node("#text");
      node.textContent = text;
      return node;
    },
    querySelector: (selector) => (selector === "#lh" ? root : null),
    addEventListener: (name, handler) => listeners.set(name, handler),
    removeEventListener: (name) => listeners.delete(name),
    listeners,
  };
  return { root, document };
}

const find = (node, test) => {
  for (const child of node.all()) if (test(child)) return child;
  return null;
};

/** The core, small enough to read: a prompt, a pick, an approval, and what the
 * page asked it to do. */
function core(overrides = {}) {
  const model = {
    prompt: "",
    cursor: 0,
    seen: [],
    rows: [],
    live: [],
    connection: true,
    busy: false,
    run: 1,
    approval: null,
    pick: null,
    ...overrides,
  };
  const guest = {
    model,
    dispatched: [],
    dispatch(message) {
      this.dispatched.push(message);
      if (message.type === "edit") {
        model.prompt = `${model.prompt.slice(0, message.start)}${message.text}${model.prompt.slice(message.end)}`;
        model.cursor = message.start + message.text.length;
      }
      if (message.type === "input" && message.input?.key?.code === "enter") {
        const text = model.prompt;
        if (text.trim()) {
          this.commands_ = [{ type: "submit", text, incarnation: "inc", run: null, seen: 0 }];
          model.prompt = "";
          model.cursor = 0;
        }
      }
      return 0;
    },
    commands() {
      const out = this.commands_ ?? [];
      this.commands_ = [];
      return out;
    },
    doc() {
      const out = { schema: 1, gen: 0, window_first: 0, live_gen: 0, rows: model.rows, live: model.live };
      model.rows = [];
      model.live = null;
      return out;
    },
    state() {
      return {
        schema: 1,
        gen: 0,
        title: "lh",
        identity: { incarnation: "inc", run: model.run, seen: 0 },
        session: { program: "lh", title: "lh", version: "test", id: "demo" },
        turn: { busy: model.busy, elapsed_ms: 0 },
        status: [],
        message: "",
        connection: model.connection,
        usage: { turn: 0, total: 0 },
        prompt: { text: model.prompt, cursor: model.cursor, limit: 1000 },
        queued: { count: 0 },
        approval: model.approval,
        pick: model.pick,
      };
    },
    dispose() {},
  };
  return guest;
}

function window_(assigned, reloaded) {
  const listeners = new Map();
  return {
    listeners,
    location: {
      assign: (url) => assigned.push(url),
      reload: () => {
        reloaded.push(1);
      },
    },
    addEventListener: (name, handler) => listeners.set(name, handler),
    removeEventListener: (name) => listeners.delete(name),
  };
}

function wire(options = {}) {
  const sent = [];
  return {
    sent,
    session: () => ({ base: "/s/demo", capability: null, local: false }),
    request: async () => ({ ok: false }),
    stream: async ({ onOpen }) => {
      onOpen?.();
      return { close() {} };
    },
    prompt: async (base, text) => {
      if (options.refuse) throw new Error("the authority refused");
      sent.push({ prompt: text });
      return options.reply ?? {};
    },
    answer: async (base, answer) => sent.push({ answer }),
    cancel: async (base, cancel) => sent.push({ cancel }),
  };
}

const quiet = () => new Promise((resolve) => setTimeout(resolve, 20));

/** One page, mounted and stopped by the caller's `stop`. */
async function mount({ core: guest = core(), wire: bus = wire(), clipboard, coarse = false, fine = true } = {}) {
  const { root, document } = page();
  const copied = [];
  const assigned = [];
  const reloaded = [];
  const win = window_(assigned, reloaded);
  const stop = await start({
    document,
    window: win,
    root,
    core: guest,
    wire: bus,
    fetch: async () => ({ ok: false }),
    storage: { getItem: () => "A".repeat(43), setItem: () => {} },
    location: { pathname: "/s/demo/", hash: "", search: "" },
    history: { replaceState: () => {} },
    matchMedia: (query) => ({ matches: query.includes("coarse") ? coarse : fine }),
    clipboard: clipboard ?? { writeText: async (text) => copied.push(text) },
  });
  await quiet();
  return { root, document, window: win, core: guest, wire: bus, copied, assigned, reloaded, stop };
}

// ---------------------------------------------------------------------------

test("a landing link opens the session it names", () => {
  assert.equal(baseOf("/s/demo/"), "/s/demo");
  assert.equal(baseOf("/s/demo"), "/s/demo");
  assert.equal(baseOf("/s/demo/app.html"), "/s/demo");
  assert.equal(baseOf("/s/demo/other"), "/s/demo/other", "a parent/child id is one session");
  assert.equal(baseOf("/s/demo/other/app.html"), "/s/demo/other");
  assert.equal(baseOf("/s/demo/../other"), null);
  assert.equal(baseOf("/"), null);
});

test("the words an approval sends are the ones the core's scene names", () => {
  // `Msg::Hit` carries a `HitKind`, and serde spells its variants as they are:
  // a hit in any other spelling reaches no question at all.
  assert.deepEqual(HITS, { allow: "AnswerYes", deny: "AnswerNo", cancel: "Cancel" });
});

test("each approval button sends its own hit", async () => {
  const guest = core({
    approval: { id: 9, run: 1, further: 0, lines: [[{ s: "plain", t: "rm -rf build" }]] },
  });
  const page_ = await mount({ core: guest });
  try {
    const buttons = page_.root.all("button").filter((node) => ["allow", "skip this call", "cancel turn"].includes(node.textContent));
    assert.equal(buttons.length, 3, "three answers");
    for (const [index, word] of [[0, HITS.allow], [1, HITS.deny], [2, HITS.cancel]]) {
      guest.dispatched.length = 0;
      buttons[index].fire("click");
      await quiet();
      assert.deepEqual(guest.dispatched[0], { type: "hit", kind: word, value: "9" }, "the question it was drawn for");
    }
  } finally {
    page_.stop();
  }
});

test("a held Enter on Allow cannot answer the question drawn after it", async () => {
  const guest = core({
    run: 2,
    approval: { id: 9, run: 2, further: 1, lines: [[{ s: "plain", t: "true" }]] },
  });
  const page_ = await mount({ core: guest });
  try {
    const allow = page_.root.all("button").find((node) => node.textContent === "allow");
    assert.notEqual(allow.focused, true, "no answer has the focus");
    allow.fire("click");
    await quiet();
    // The core answered 9 and draws 10; the key repeats on the old button.
    guest.model.approval = { id: 10, run: 2, further: 0, lines: [[{ s: "plain", t: "rm -rf /" }]] };
    await new Promise((resolve) => setTimeout(resolve, 250));
    allow.fire("click");
    await quiet();
    const answers = guest.dispatched.filter((message) => message.type === "hit" && message.kind === HITS.allow);
    assert.deepEqual(answers.map((message) => message.value), ["9", "9"], "both name 9, which the core refuses the second time");
    const next = page_.root.all("button").find((node) => node.textContent === "allow");
    assert.notEqual(next, allow, "the new question has its own button");
    assert.notEqual(next.focused, true, "and the focus never lands on it");
    const heading = find(page_.root, (node) => node.className === "lh-approval-q");
    assert.equal(heading.focused, true, "the new question's heading has it");
  } finally {
    page_.stop();
  }
});

test("a pointer click in the picker takes the row it lands on", async () => {
  const guest = core({
    pick: { head: "/", items: [{ label: "/new", detail: "" }, { label: "/name", detail: "" }], first: 0, selected: 0, matches: 2 },
  });
  const page_ = await mount({ core: guest });
  try {
    const rows = page_.root.all().filter((node) => node.className.includes("lh-pick-button"));
    assert.equal(rows.length, 2);
    guest.dispatched.length = 0;
    rows[1].fire("click");
    await quiet();
    assert.deepEqual(guest.dispatched[0], { type: "choose", index: 1, take: true });
  } finally {
    page_.stop();
  }
});

test("a send the authority refuses puts the draft back in the core", async () => {
  const guest = core();
  const bus = wire({ refuse: true });
  const page_ = await mount({ core: guest, wire: bus });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "hello";
    field.fire("input");
    await quiet();
    assert.equal(guest.model.prompt, "hello", "the core holds what was typed");
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.equal(bus.sent.length, 0, "the send never reached the authority");
    assert.equal(field.value, "hello", "the draft stays in the field");
    assert.equal(guest.model.prompt, "hello", "and the core holds it again");
    assert.equal(
      find(page_.root, (node) => node.className === "lh-announce")?.textContent,
      "not sent",
    );
    // The next Enter sends that draft instead of cancelling an empty turn.
    guest.dispatched.length = 0;
    field.fire("keydown", { key: "Enter" });
    await quiet();
    const enters = guest.dispatched.filter((message) => message.type === "input" && message.input?.key?.code === "enter");
    assert.equal(enters.length, 1, "the restored draft is sent, not cancelled");
    assert.equal(guest.model.prompt, "hello", "and the refused draft is back again");
  } finally {
    page_.stop();
  }
});

test("the status cancel button cancels, and says nothing of its own", async () => {
  const guest = core();
  guest.state = ((base) => () => {
    const state = base();
    state.status = [{ text: "generating 3s", style: "secondary", action: "cancel", rank: 0 }];
    return state;
  })(guest.state.bind(guest));
  const page_ = await mount({ core: guest });
  try {
    const button = find(page_.root, (node) => node.className.includes("lh-cancel-token"));
    assert.ok(button, "the token is a button");
    guest.dispatched.length = 0;
    button.fire("click");
    await quiet();
    assert.deepEqual(guest.dispatched[0], { type: "hit", kind: HITS.cancel }, "the core's own cancel");
    const announce = find(page_.root, (node) => node.className === "lh-announce");
    assert.equal(announce.textContent, "", "the core's own words are the only ones");
  } finally {
    page_.stop();
  }
});

test("a page with no stream does not send", async () => {
  const guest = core({ connection: false });
  const page_ = await mount({ core: guest });
  try {
    const send = page_.root.all("button").find((node) => node.className.includes("lh-send"));
    assert.equal(send.disabled, true, "send is off while the stream is gone");
    assert.equal(send.getAttribute("aria-disabled"), "true");
  } finally {
    page_.stop();
  }
});

test("a /new reply moves the tab to the session page it names", async () => {
  const guest = core();
  const page_ = await mount({ core: guest, wire: wire({ reply: { navigate: "/s/next/" } }) });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "/new";
    field.fire("input");
    await quiet();
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.deepEqual(page_.assigned, ["/s/next/"], "the tab follows the session");
  } finally {
    page_.stop();
  }
});

test("a reply that names another origin moves no tab", async () => {
  const guest = core();
  const page_ = await mount({ core: guest, wire: wire({ reply: { navigate: "https://evil.test/s/x/" } }) });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "/session 7";
    field.fire("input");
    await quiet();
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.deepEqual(page_.assigned, [], "a page this tab was handed blind is not opened");
  } finally {
    page_.stop();
  }
});

test("a reply that asks for a reload reloads the page", async () => {
  const guest = core();
  const page_ = await mount({ core: guest, wire: wire({ reply: { reload: true } }) });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "/new";
    field.fire("input");
    await quiet();
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.deepEqual(page_.reloaded, [1]);
  } finally {
    page_.stop();
  }
});

test("the composer takes the focus, and a finger does not", async () => {
  const typed = await mount();
  try {
    const field = typed.root.all("textarea")[0];
    assert.equal(field.focused, true, "a reader on a keyboard types at once");
  } finally {
    typed.stop();
  }
  const touched = await mount({ coarse: true });
  try {
    const field = touched.root.all("textarea")[0];
    assert.notEqual(field.focused, true, "a phone keeps its keyboard down");
  } finally {
    touched.stop();
  }
});

test("an approval for another run is shown and marked out of reach", async () => {
  // The view holds run 2; the question belongs to run 1, which it cannot stop.
  const guest = core({
    run: 2,
    approval: { id: 9, run: 1, further: 0, lines: [[{ s: "plain", t: "rm -rf build" }]] },
  });
  const page_ = await mount({ core: guest });
  try {
    const buttons = page_.root
      .all("button")
      .filter((node) => ["allow", "skip this call", "cancel turn"].includes(node.textContent));
    assert.equal(buttons.length, 3);
    assert.equal(buttons[0].getAttribute("aria-disabled"), "true", "another run's question");
    guest.dispatched.length = 0;
    buttons[0].fire("click");
    await quiet();
    assert.deepEqual(guest.dispatched, [], "and it answers nothing");
  } finally {
    page_.stop();
  }
});

test("the picker is one listbox with an option per row", async () => {
  const guest = core({
    pick: {
      head: "/",
      items: [{ label: "/new", detail: "" }, { label: "/name", detail: "" }],
      first: 0,
      selected: 1,
      matches: 2,
    },
  });
  const page_ = await mount({ core: guest });
  try {
    const list = find(page_.root, (node) => node.getAttribute("role") === "listbox");
    assert.ok(list, "a listbox");
    const field = page_.root.all("textarea")[0];
    assert.equal(list.getAttribute("aria-label"), "/");
    assert.equal(field.getAttribute("aria-expanded"), "true", "the field names the open list");
    assert.equal(field.getAttribute("aria-activedescendant"), "lh-pick-1", "the row it is on");
    const options = page_.root.all().filter((node) => node.getAttribute("role") === "option");
    assert.equal(options.length, 2);
    assert.equal(options.every((node) => node.tagName === "div"), true, "an option is not a button");
    assert.deepEqual(options.map((node) => node.getAttribute("aria-selected")), ["false", "true"]);
    assert.equal(find(page_.root, (node) => node.className.includes("lh-pick-count")).textContent, "2/2");
  } finally {
    page_.stop();
  }
});

test("a question takes the focus, and gives it back when it closes", async () => {
  const guest = core({
    run: 2,
    approval: { id: 9, run: 2, further: 0, lines: [[{ s: "plain", t: "rm -rf build" }]] },
  });
  const page_ = await mount({ core: guest });
  try {
    const heading = find(page_.root, (node) => node.className === "lh-approval-q");
    assert.equal(heading.focused, true, "the question is read first");
    assert.equal(heading.tabIndex, -1, "and a heading takes the focus only so");
    // The core answers: the question closes, and the draft has the focus.
    guest.model.approval = null;
    // The next tick paints: one poll of each, on the page's own clock.
    await new Promise((resolve) => setTimeout(resolve, 250));
    const field = page_.root.all("textarea")[0];
    assert.equal(field.focused, true, "the composer takes it back");
  } finally {
    page_.stop();
  }
});

test("a steady poll leaves the draft and its caret alone", async () => {
  const guest = core();
  const page_ = await mount({ core: guest });
  try {
    const field = page_.root.all("textarea")[0];
    field.selectionStart = 0;
    field.selectionEnd = 0;
    let moved = 0;
    field.setSelectionRange = () => {
      moved += 1;
    };
    field.value = "draft";
    field.fire("input");
    await quiet();
    // Every poll after the first says the draft did not change, and carries
    // none: the field keeps what the reader typed.
    for (let poll = 0; poll < 3; poll += 1) await quiet();
    assert.equal(field.value, "draft");
    assert.equal(moved, 0, "the caret never moved");
    assert.equal(guest.model.prompt, "draft", "and the core holds it");
  } finally {
    page_.stop();
  }
});

test("a hidden page stops reading, and comes back on a restored one", async () => {
  const guest = core();
  const page_ = await mount({ core: guest });
  try {
    page_.window.listeners.get("pagehide")?.();
    guest.dispatched.length = 0;
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.deepEqual(guest.dispatched, [], "no tick runs while the page is away");
    page_.window.listeners.get("pageshow")?.({ persisted: true });
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.ok(
      guest.dispatched.some((message) => message.type === "tick"),
      "a restored page ticks again",
    );
  } finally {
    page_.stop();
  }
});

test("a session page's id may hold a parent", () => {
  assert.equal(baseOf("/s/parent/child/"), "/s/parent/child");
  assert.equal(baseOf("/s/parent/child/app.html"), "/s/parent/child");
  for (const bad of ["/s/", "/s//x", "/s/a//b", "/s/./a", "/s/a/../b", "/s/a b/"]) {
    assert.equal(baseOf(bad), null, bad);
  }
});

test("the page names the whole session id, parent and all", () => {
  const id = (pathname) => pathId({ pathname });
  assert.equal(id("/s/demo/"), "demo");
  assert.equal(id("/s/demo/app.html"), "demo");
  assert.equal(id("/s/parent/child/"), "parent/child");
  assert.equal(id("/s/parent/child/app.html"), "parent/child");
  assert.equal(id("/"), "");
  assert.equal(id("/s/"), "");
  assert.equal(id("/s/app.html"), "");
});

test("a sent draft leaves the field, even when no poll saw it change", async () => {
  const guest = core();
  const page_ = await mount({ core: guest });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "hello";
    field.fire("input");
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.equal(field.value, "", "the core took it, and the page shows that");
    assert.equal(guest.model.prompt, "", "the core's prompt is empty");
    assert.equal(page_.wire.sent.length, 1, "one prompt reached the authority");
  } finally {
    page_.stop();
  }
});


test("a hidden document pauses, and a visible one reads again", async () => {
  const guest = core();
  const page_ = await mount({ core: guest });
  try {
    page_.document.visibilityState = "hidden";
    page_.document.listeners.get("visibilitychange")?.();
    guest.dispatched.length = 0;
    await new Promise((resolve) => setTimeout(resolve, 180));
    assert.deepEqual(guest.dispatched, [], "a hidden tab runs no tick");
    page_.document.visibilityState = "visible";
    page_.document.listeners.get("visibilitychange")?.();
    await new Promise((resolve) => setTimeout(resolve, 180));
    assert.ok(
      guest.dispatched.some((message) => message.type === "tick"),
      "a visible tab reads again",
    );
  } finally {
    page_.stop();
  }
});


test("a touch device is not sent a focus jump when a question arrives", async () => {
  const guest = core({
    run: 2,
    approval: { id: 9, run: 2, further: 0, lines: [[{ s: "plain", t: "rm -rf build" }]] },
  });
  const page_ = await mount({ core: guest, coarse: true, fine: false });
  try {
    const heading = find(page_.root, (node) => node.className === "lh-approval-q");
    assert.notEqual(heading.focused, true, "the keyboard stays where the reader put it");
  } finally {
    page_.stop();
  }
});

test("a malformed slash line stays in the field", async () => {
  const guest = core();
  // The core refuses an unknown command without emitting a submit.
  guest.dispatch = function dispatch(message) {
    this.dispatched.push(message);
    if (message.type === "input" && message.input?.key?.code === "enter") return 0;
    return 0;
  };
  const page_ = await mount({ core: guest });
  try {
    const field = page_.root.all("textarea")[0];
    field.value = "/bogus";
    field.fire("input");
    page_.root.all("button").find((node) => node.className.includes("lh-send")).fire("click");
    await quiet();
    assert.equal(field.value, "/bogus", "the core kept it, so the page keeps it");
  } finally {
    page_.stop();
  }
});

test("Esc does not answer a waiting call", async () => {
  const guest = core({
    approval: { id: 9, run: 1, further: 0, lines: [[{ s: "plain", t: "rm -rf build" }]] },
  });
  const page_ = await mount({ core: guest });
  try {
    guest.dispatched.length = 0;
    page_.root.all("textarea")[0].fire("keydown", { key: "Escape" });
    await quiet();
    assert.deepEqual(guest.dispatched, [], "the buttons are the only answer");
  } finally {
    page_.stop();
  }
});


test("the root hop moves the fragment to the session page", () => {
  const capability = "A".repeat(43);
  const document = {
    querySelector: () => ({ getAttribute: () => "parent/child" }),
  };
  const location = { hash: `#cap=${capability}` };
  assert.equal(target(location, document), `/s/parent/child/app.html#cap=${capability}`);
  const moved = [];
  const hopLocation = {
    hash: `#cap=${capability}`,
    replace: (to) => moved.push(to),
  };
  assert.equal(hop(hopLocation, document), true);
  assert.deepEqual(moved, [`/s/parent/child/app.html#cap=${capability}`]);
  assert.equal(target({ hash: "" }, { querySelector: () => null }), null);
});
