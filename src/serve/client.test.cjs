"use strict";
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const html = readFileSync(join(__dirname, "client.html"), "utf8");
const script = html.match(/<script>([\s\S]*?)<\/script>/)[1];

class Element {
  constructor(tagName) {
    this.tagName = tagName.toUpperCase();
    this.children = [];
    this.parentNode = null;
    this.content = "";
    this.value = "";
    this.classList = { add() {}, toggle() {} };
  }
  get textContent() {
    return this.content + this.children.map((child) => child.textContent).join("");
  }
  set textContent(value) {
    for (const child of [...this.children]) child.remove();
    this.content = String(value);
  }
  append(...children) {
    for (let child of children) {
      if (typeof child === "string") { const node = new Element("span"); node.textContent = child; child = node; }
      child.remove();
      child.parentNode = this;
      this.children.push(child);
    }
  }
  replaceChildren(...children) {
    this.textContent = "";
    this.append(...children);
  }
  focus() {}
  click() { this.clicked = true; }
  remove() {
    if (!this.parentNode) return;
    const siblings = this.parentNode.children;
    siblings.splice(siblings.indexOf(this), 1);
    this.parentNode = null;
  }
}

// Renderer fixtures call show directly; transport fixtures feed the actual
// fetch reader below, so asynchronous streaming never changes render timing.
const client = (session = "fixture", storage = new Map(), options = {}) => {
  const base = options.root ? "/" : "/s/" + session + "/";
  const token = "c".repeat(43), mode = options.mode ?? "capability";
  const paths = [], actions = [], traffic = [], blobs = [], revoked = [];
  const elements = Object.fromEntries(
    [...html.matchAll(/id="([^"]+)"/g)].map((match) => [match[1], new Element("div")]),
  );
  const intervals = new Map(), timeouts = new Map(), sources = [];
  const requests = [], posts = [], listeners = {};
  const failures = new Set();
  const responses = {
    "/": { navigate: "/s/fixture/" },
    "/commands": [],
    "/s/fixture/sessions": { current: "fixture", incarnation: "runtime-one", run: 1, seen: 100, sessions: [{ current: true, busy: true }] },
    "/s/fixture/answer": { ok: true },
    "/s/fixture/cancel": { ok: true },
    "/s/fixture/prompt": { ok: true, incarnation: "runtime-one", run: 2, seen: 100, receipt: { run: 2, queued: false } },
  };
  if (session !== "fixture") {
    for (const path of Object.keys(responses)) {
      if (path.startsWith("/s/fixture/")) {
        responses[path.replace("/s/fixture/", base)] = responses[path];
        delete responses[path];
      }
    }
  }
  const stream = (url) => {
    const queue = [];
    let waiting;
    const supply = (value) => {
      if (waiting) { const resolve = waiting; waiting = null; resolve(value); }
      else queue.push(value);
    };
    const source = {
      url,
      send: (value) => supply({ value, done: false }),
      end: () => supply({ done: true }),
      read: () => queue.length ? Promise.resolve(queue.shift()) : new Promise((resolve) => { waiting = resolve; }),
      cancel: async () => { source.closed = true; supply({ done: true }); },
    };
    sources.push(source);
    return source;
  };
  const location = {
    pathname: base, search: "", hash: options.fragment ?? "#cap=" + token,
    assign: (path) => { actions.push("navigate"); paths.push(path); }, reload: () => paths.push(base),
  };
  const context = vm.createContext({
    location,
    history: { replaceState: (_state, _title, path) => { actions.push("strip"); location.hash = ""; assert.equal(path, base); } },
    document: {
      querySelector: (selector) => { assert.equal(selector, 'meta[name="lh-access"]'); return { content: mode }; },
      getElementById: (id) => {
        assert.ok(elements[id], "unknown element: " + id);
        return elements[id];
      },
      createElement: (tag) => new Element(tag),
      body: { scrollHeight: 0 },
    },
    window: { scrollTo() {}, addEventListener: (event, fn) => { listeners[event] = fn; } },
    Date: { now: () => 1000 },
    TextDecoder, AbortController, Blob,
    URL: {
      createObjectURL: (blob) => { blobs.push(blob); return "blob:fixture-" + blobs.length; },
      revokeObjectURL: (url) => revoked.push(url),
    },
    sessionStorage: {
      getItem: (key) => { if (options.storageFailure) throw new Error("private fixture"); return storage.get(key) ?? null; },
      setItem: (key, value) => { actions.push("store"); if (options.storageFailure) throw new Error("private fixture"); storage.set(key, value); },
    },
    fetch: async (path, init) => {
      actions.push("fetch");
      traffic.push({ path, options: init });
      if (path.startsWith(base + "events?from=")) {
        const source = stream(path);
        return {
          ok: options.streamStatus !== 401, status: options.streamStatus ?? 200,
          headers: { get: () => "text/event-stream" }, body: { getReader: () => source },
        };
      }
      requests.push(path);
      if (init?.body) posts.push({ path, body: JSON.parse(init.body) });
      if (path.includes("/artifact/")) {
        const chunks = [...(options.artifactChunks ?? [new Uint8Array([65, 66])])];
        return { ok: true, body: { getReader: () => ({
          read: async () => chunks.length ? { value: chunks.shift(), done: false } : { done: true },
          cancel: async () => {},
        }) } };
      }
      assert.ok(Object.hasOwn(responses, path), "unexpected fetch: " + path);
      return { ok: !failures.has(path), json: async () => responses[path] };
    },
    setInterval: (fn) => { const id = intervals.size + 1; intervals.set(id, fn); return id; },
    clearInterval: (id) => intervals.delete(id),
    setTimeout: (fn) => { const id = timeouts.size + 1; timeouts.set(id, fn); return id; },
    clearTimeout: (id) => timeouts.delete(id),
  });
  vm.runInContext(script, context, { filename: "src/serve/client.html" });
  const emit = vm.runInContext("(event) => show(event)", context);
  if (traffic.length && !options.root) {
    assert.deepEqual(requests, ["/commands", base + "sessions"]);
    assert.equal(sources.length, 1);
    assert.equal(sources[0].url, base + "events?from=0");
  }
  return {
    emit,
    text: (content) => emit({ type: "text", content }),
    message: (message) => emit({ type: "message", message }),
    start: () => emit({ type: "started", at_ms: 1000 }),
    done: () => {
      emit({ type: "done" });
      assert.equal(intervals.size, 0);
      assert.equal(timeouts.size, 0);
    },
    rows: () => elements.log.children.map((row) => row.textContent),
    log: elements.log,
    tick: (seconds) => {
      for (let second = 0; second < seconds; second++) {
        for (const tick of [...intervals.values()]) tick();
      }
    },
    elements, posts, requests, responses, failures, sources, timeouts, paths, storage,
    actions, traffic, token, location, listeners, blobs, revoked,
  };
};
const toolCall = (id) => ({ id, type: "function", function: { name: "shell", arguments: "{}" } });
const assistant = (content, tool_calls = []) => ({ role: "assistant", content, tool_calls });
const result = (content) => ({ role: "tool", content, result: { status: "ok" } });

test("incremental text is finalized once, in place, using recorded content", () => {
  const c = client();
  c.start();
  c.text("Hel");
  const reply = c.log.children[1];
  assert.deepEqual(c.rows(), ["running 0s", "Hel"]);
  c.text("lo");
  assert.deepEqual(c.rows(), ["running 0s", "Hello"]);
  assert.equal(c.log.children[1], reply);
  c.message(assistant("Hello!"));
  assert.deepEqual(c.rows(), ["running 0s", "Hello!"]);
  assert.equal(c.log.children[1], reply);
  c.done();
  assert.deepEqual(c.rows(), ["Hello!"]);
});

test("each assistant message ends its stream even before the turn ends", () => {
  const c = client();
  c.start();
  c.text("First");
  c.message(assistant("First"));
  c.text("Second");
  assert.deepEqual(c.rows(), ["running 0s", "First", "Second"]);
  c.message(assistant("Second"));
  c.done();
  assert.deepEqual(c.rows(), ["First", "Second"]);
});

test("assistant text with tool calls is finalized before the next reply", () => {
  const c = client();
  c.start();
  c.text("Checking");
  c.message(assistant("Checking.", [toolCall("one")]));
  c.emit({ type: "policy", command: "pwd", decision: "allow" });
  c.message(result("/fixture"));
  c.text("Found it.");
  assert.deepEqual(c.rows(), ["running 0s", "Checking.", "$ pwd · allow", "/fixture\nok", "Found it."]);
  c.message(assistant("Found it."));
  c.done();
  assert.deepEqual(c.rows(), ["Checking.", "$ pwd · allow", "/fixture\nok", "Found it."]);
});

test("tool-only finalization with empty or absent content removes the streamed row", () => {
  for (const content of ["", null, undefined]) {
    const c = client();
    c.start();
    c.text("Discarded text.");
    const discarded = c.log.children.at(-1);
    c.message(assistant(content, [toolCall("one")]));
    assert.equal(discarded.parentNode, null);
    assert.deepEqual(c.rows(), ["running 0s"]);
    c.message(result("one"));
    c.text("After the tool.");
    assert.notEqual(c.log.children.at(-1), discarded);
    c.message(assistant("After the tool."));
    c.done();
    assert.deepEqual(c.rows(), ["one\nok", "After the tool."]);
  }
});

test("multiple tool-loop messages never append into earlier reply rows", () => {
  const c = client();
  c.start();
  for (const [id, content] of [["one", "First call."], ["two", "Second call."]]) {
    c.text(content.slice(0, 4));
    c.text(content.slice(4));
    c.message(assistant(content, [toolCall(id)]));
    c.message(result(id));
  }
  c.message(assistant(null, [toolCall("three")]));
  c.message(result("three"));
  c.text("Finished.");
  c.message(assistant("Finished."));
  c.done();
  assert.deepEqual(c.rows(), ["First call.", "one\nok", "Second call.", "two\nok", "three\nok", "Finished."]);
});

test("a dropped retry removes only discarded text and uses a fresh row", () => {
  const c = client();
  c.start();
  c.text("Kept.");
  c.message(assistant("Kept.", [toolCall("one")]));
  c.message(result("one"));
  c.text("Discard this");
  const discarded = c.log.children.at(-1);
  c.emit({ type: "warning", content: "retrying" });
  c.emit({ type: "dropped" });
  assert.equal(discarded.parentNode, null);
  assert.deepEqual(c.rows(), ["running 0s", "Kept.", "one\nok", "retrying"]);
  c.emit({ type: "dropped" });
  c.text("New ");
  c.text("reply.");
  assert.notEqual(c.log.children.at(-1), discarded);
  c.message(assistant("New reply."));
  c.done();
  assert.deepEqual(c.rows(), ["Kept.", "one\nok", "retrying", "New reply."]);
});

test("a dropped retry with no replacement leaves no empty reply row", () => {
  const c = client();
  c.start();
  c.text("Discard this");
  c.emit({ type: "dropped" });
  c.done();
  assert.deepEqual(c.rows(), []);
  c.start();
  c.message(assistant("Recorded without deltas."));
  c.done();
  assert.deepEqual(c.rows(), ["Recorded without deltas."]);
});

test("recorded history renders messages without any text events", () => {
  const c = client();
  c.start();
  c.message({ role: "system", content: "Hidden instructions" });
  c.message({ role: "user", content: "Question" });
  c.message(assistant("Checking.", [toolCall("one")]));
  c.emit({ type: "policy", command: "pwd", decision: "allow" });
  c.message(result("/fixture"));
  c.message(assistant(null, [toolCall("two")]));
  c.message(result("two"));
  c.message(assistant("Answer"));
  c.done();
  c.start();
  c.message({ role: "user", content: "Again" });
  c.message(assistant("Another answer"));
  c.done();
  assert.deepEqual(c.rows(), [
    "Question", "Checking.", "$ pwd · allow", "/fixture\nok", "two\nok", "Answer", "Again", "Another answer",
  ]);
});

test("failed unrecorded streamed text is removed when the turn ends", () => {
  const c = client();
  c.start();
  c.text("unrecorded draft");
  c.emit({ type: "done", error: "IncompleteResponse" });
  assert.deepEqual(c.rows(), ["the turn failed: IncompleteResponse"]);
});


test("local tracing metadata stays out of the transcript", () => {
  const view = client();
  view.start();
  const before = view.rows();
  view.emit({ type: "trace", build: { version: "fixture" }, cost: null });
  assert.deepEqual(view.rows(), before);
  view.done();
});

const approval = (id = 1, run = 7, incarnation = "runtime-one") => ({
  type: "approval", incarnation, run, id, tool_call_id: "call-" + id,
  call: "echo approval-" + id, why: "the rule asks",
});
const flush = async () => { for (let i = 0; i < 10; i++) await Promise.resolve(); };

test("resolved removes only the approval answered by another view", () => {
  const c = client();
  c.emit(approval(1));
  c.emit(approval(2));
  const second = c.elements.asks.children[1];
  c.emit({ type: "resolved", id: 1 });
  assert.deepEqual(c.elements.asks.children, [second]);
  c.emit({ type: "resolved", id: 1 });
  assert.deepEqual(c.elements.asks.children, [second]);
});

test("reset discards transcript, streamed draft, timer and obsolete questions before a snapshot", () => {
  const c = client();
  c.start();
  c.message({ role: "user", content: "old prompt" });
  c.text("old draft");
  c.emit(approval());
  c.emit({ type: "reset" });
  assert.deepEqual(c.rows(), []);
  assert.equal(c.elements.asks.children.length, 0);
  c.message(assistant("authoritative final reply"));
  c.emit(approval(2, 8));
  c.emit({ type: "control", incarnation: "runtime-one", run: 8, seen: 100 });
  assert.deepEqual(c.rows(), ["authoritative final reply"]);
  assert.equal(c.elements.asks.children.length, 1);
  c.done();
});

test("approval replies preserve the event's incarnation, run and id even after control changes", async () => {
  const c = client();
  c.emit(approval(3, 7, "previous-runtime"));
  const div = c.elements.asks.children[0];
  c.emit({ type: "control", incarnation: "new-runtime", run: 99, seen: 100 });
  await div.children[2].onclick();
  assert.deepEqual(c.posts, [{ path: "/s/fixture/answer", body: {
    incarnation: "previous-runtime", run: 7, id: 3, choice: "allow",
  } }]);
  assert.equal(c.elements.asks.children.length, 0);
});

test("approval replay is idempotent and a failed answer keeps the question visible", async () => {
  const c = client();
  c.emit(approval());
  c.emit(approval());
  assert.equal(c.elements.asks.children.length, 1);
  c.failures.add("/s/fixture/answer");
  c.responses["/s/fixture/answer"] = { error: "RuntimeDisconnected" };
  await c.elements.asks.children[0].children[3].onclick();
  assert.equal(c.elements.asks.children.length, 1);
  assert.deepEqual(c.rows(), ["RuntimeDisconnected"]);
});

test("cancel uses typed control and never falls back to a current-target lookup", async () => {
  const c = client();
  await flush();
  await c.elements.cancel.onclick();
  assert.equal(c.posts.length, 0, "inventory must not bootstrap cancellation");
  c.emit({ type: "control", incarnation: "runtime-one", run: 1, seen: 100 });
  await c.elements.cancel.onclick();
  c.emit({ type: "control", incarnation: "runtime-two", run: 42, seen: 100 });
  await c.elements.cancel.onclick();
  c.emit({ type: "control", incarnation: "runtime-two", run: null, seen: 100 });
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts, [
    { path: "/s/fixture/cancel", body: { incarnation: "runtime-one", run: 1 } },
    { path: "/s/fixture/cancel", body: { incarnation: "runtime-two", run: 42 } },
  ]);
});

test("initial HTTP state cannot overwrite newer streamed control", async () => {
  const c = client();
  c.emit({ type: "control", incarnation: "runtime-two", run: 77, seen: 100 });
  await flush();
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts, [{ path: "/s/fixture/cancel", body: { incarnation: "runtime-two", run: 77 } }]);
});

test("an accepted idle receipt supplies a cancellable run but never imports response history", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 100 });
  c.responses["/s/fixture/prompt"].seen = 900;
  c.elements.text.value = "next prompt";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts, [
    { path: "/s/fixture/prompt", body: { text: "next prompt", target: { incarnation: "runtime-one", run: null, seen: 100 } } },
    { path: "/s/fixture/cancel", body: { incarnation: "runtime-one", run: 2 } },
  ]);
  c.elements.text.value = "follow up before stream delivery";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(c.posts[2].body.target, { incarnation: "runtime-one", run: 2, seen: 100 });
});

test("inventory and busy refresh never bootstrap control before SSE or after reset", async () => {
  for (const reset of [false, true]) {
    const c = client();
    await flush();
    if (reset) {
      c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
      c.emit({ type: "reset" });
    }
    c.responses["/s/fixture/sessions"] = {
      current: "fixture", incarnation: "another-runtime", run: 88, seen: 900,
      sessions: [{ current: true, busy: true }],
    };
    await c.elements.sessions.onclick();
    // A partial snapshot may have Started, but not its final Control yet.
    c.start();
    c.tick(30);
    await flush();
    await c.elements.cancel.onclick();
    for (const text of ["unknown history", "/compact", "/rewind"]) {
      c.elements.text.value = text;
      await c.elements.compose.onsubmit({ preventDefault() {} });
      assert.equal(c.elements.text.value, text);
    }
    assert.equal(c.posts.length, 0, "shared metadata must not authorize an unobserved page");
    assert.equal(c.requests.filter((path) => path.endsWith("/sessions")).length, 3);
  }
});

test("another page's inventory, busy refresh and command replies cannot retarget stalled SSE", async () => {
  const first = client(), second = client();
  await flush();
  first.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  second.emit({ type: "control", incarnation: "runtime-one", run: 8, seen: 900 });
  first.start();
  first.responses["/s/fixture/sessions"] = {
    current: "fixture", incarnation: "runtime-one", run: 8, seen: 900,
    sessions: [{ current: true, busy: true }],
  };
  await first.elements.sessions.onclick();
  first.tick(30);
  await flush();
  await first.elements.cancel.onclick();
  assert.deepEqual(first.posts[0].body, { incarnation: "runtime-one", run: 7 });
  // Even a reply carrying a run/receipt cannot confer a target when the
  // request was a metadata/help command, rather than inference admission.
  first.responses["/s/fixture/prompt"] = {
    ok: true, incarnation: "runtime-one", run: 8, seen: 900,
    receipt: { run: 8, queued: false },
  };
  for (const text of ["/name changed elsewhere", "/effort low", "/help"]) {
    first.elements.text.value = text;
    await first.elements.compose.onsubmit({ preventDefault() {} });
    assert.deepEqual(first.posts.at(-1).body, { text });
    await first.elements.cancel.onclick();
    assert.deepEqual(first.posts.at(-1).body, { incarnation: "runtime-one", run: 7 });
  }
  first.failures.add("/s/fixture/prompt");
  first.responses["/s/fixture/prompt"] = { error: "SessionChanged" };
  first.elements.text.value = "still based on this page's history";
  await first.elements.compose.onsubmit({ preventDefault() {} });
  await flush();
  assert.deepEqual(first.posts.at(-1).body.target, { incarnation: "runtime-one", run: 7, seen: 100 });
  assert.equal(first.elements.text.value, "still based on this page's history");
  assert.equal(first.posts.filter((post) => post.path.endsWith("/prompt")).length, 4, "refusal must not retry");
  await second.elements.cancel.onclick();
  assert.deepEqual(second.posts[0].body, { incarnation: "runtime-one", run: 8 });
});

test("an idle page keeps its own history through another page's metadata and its own accepted receipt", async () => {
  const first = client(), second = client();
  await flush();
  first.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 100 });
  second.emit({ type: "control", incarnation: "runtime-one", run: 8, seen: 900 });
  first.responses["/s/fixture/sessions"] = {
    current: "fixture", incarnation: "runtime-one", run: 8, seen: 900,
    sessions: [{ current: true, busy: true }],
  };
  await first.elements.sessions.onclick();
  await first.elements.cancel.onclick();
  assert.equal(first.posts.length, 0, "inventory must not retarget observed idle to a busy successor");
  first.responses["/s/fixture/prompt"] = {
    ok: true, incarnation: "runtime-one", run: 9, seen: 900,
    receipt: { run: 9, queued: false },
  };
  first.elements.text.value = "own accepted inference";
  await first.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(first.posts[0].body.target, { incarnation: "runtime-one", run: null, seen: 100 });
  await first.elements.cancel.onclick();
  assert.deepEqual(first.posts[1].body, { incarnation: "runtime-one", run: 9 });
  // Metadata arriving after the accepted receipt cannot replace run 9 or
  // its original cutoff, even while the live Control stream is stalled.
  first.start();
  first.tick(30);
  await flush();
  await first.elements.sessions.onclick();
  await first.elements.cancel.onclick();
  assert.deepEqual(first.posts[2].body, { incarnation: "runtime-one", run: 9 });
  first.elements.text.value = "follow-up without unseen history";
  await first.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(first.posts[3].body.target, { incarnation: "runtime-one", run: 9, seen: 100 });
});

test("only a valid newly admitted inference receipt can supply a cancellable run", async () => {
  for (const answer of [
    { receipt: null, run: 9 },
    { receipt: { run: 9 } },
    { receipt: { run: 9, queued: true } },
    { receipt: { run: null, queued: false } },
    { receipt: { run: 0, queued: false } },
    { receipt: { run: -1, queued: false } },
    { receipt: { run: "9", queued: false } },
    { receipt: { run: 1.5, queued: false } },
    { receipt: { run: Number.MAX_SAFE_INTEGER + 1, queued: false } },
    { incarnation: "another-runtime", receipt: { run: 9, queued: false } },
    { ok: false, receipt: { run: 9, queued: false } },
  ]) {
    const c = client();
    await flush();
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 100 });
    c.responses["/s/fixture/prompt"] = { ok: true, incarnation: "runtime-one", seen: 900, ...answer };
    c.elements.text.value = "not an actionable receipt";
    await c.elements.compose.onsubmit({ preventDefault() {} });
    await c.elements.cancel.onclick();
    assert.equal(c.posts.length, 1, "invalid or queued receipts must not grant cancellation");
    c.elements.text.value = "still explicitly idle";
    await c.elements.compose.onsubmit({ preventDefault() {} });
    assert.deepEqual(c.posts[1].body.target, { incarnation: "runtime-one", run: null, seen: 100 });
  }
});

test("malformed streamed run identities cannot authorize cancellation", async () => {
  const c = client();
  await flush();
  for (const run of [undefined, 0, -1, "7", 1.5, Number.MAX_SAFE_INTEGER + 1]) {
    c.emit({ type: "control", incarnation: "runtime-one", run, seen: 100 });
    await c.elements.cancel.onclick();
    assert.equal(c.posts.length, 0);
  }
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts[0].body, { incarnation: "runtime-one", run: 7 });
});

test("queued receipts retain the observed run and cannot import another page's seen", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  c.responses["/s/fixture/prompt"] = {
    ok: true, incarnation: "runtime-one", run: 7, seen: 900,
    receipt: { run: 7, queued: true },
  };
  c.elements.text.value = "queued for the observed run";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts[1].body, { incarnation: "runtime-one", run: 7 });
  c.elements.text.value = "another explicit follow-up";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(c.posts[2].body.target, { incarnation: "runtime-one", run: 7, seen: 100 });
});

test("an explicitly observed idle runtime is preserved in a new prompt target", async () => {
  const c = client();
  c.emit({ type: "control", incarnation: "runtime-idle", run: null, seen: 100 });
  await flush();
  await c.elements.cancel.onclick();
  c.elements.text.value = "start from idle";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(c.posts, [{ path: "/s/fixture/prompt", body: {
    text: "start from idle", target: { incarnation: "runtime-idle", run: null, seen: 100 },
  } }]);
  assert.deepEqual(c.requests, ["/commands", "/s/fixture/sessions", "/s/fixture/prompt"]);
});

test("unobserved and reset identity never default to idle or trigger a target lookup", async () => {
  const c = client();
  c.elements.text.value = "wait for identity";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.equal(c.posts.length, 0);
  assert.equal(c.elements.text.value, "wait for identity");
  await flush();
  c.emit({ type: "reset" });
  c.elements.text.value = "still waiting";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.equal(c.posts.length, 0);
  assert.equal(c.elements.text.value, "still waiting");
  assert.deepEqual(c.requests, ["/commands", "/s/fixture/sessions"]);
});

test("a newer control event cannot retarget an in-flight prompt or be overwritten by its receipt", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  c.elements.text.value = "for run seven";
  const submitted = c.elements.compose.onsubmit({ preventDefault() {} });
  c.emit({ type: "control", incarnation: "runtime-one", run: 8, seen: 100 });
  await submitted;
  await c.elements.cancel.onclick();
  assert.deepEqual(c.posts, [
    { path: "/s/fixture/prompt", body: { text: "for run seven", target: { incarnation: "runtime-one", run: 7, seen: 100 } } },
    { path: "/s/fixture/cancel", body: { incarnation: "runtime-one", run: 8 } },
  ]);
});

test("a rejected stale prompt stays editable and is never retried against the successor", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  c.failures.add("/s/fixture/prompt");
  c.responses["/s/fixture/prompt"] = { error: "RuntimeChanged" };
  c.elements.text.value = "not for the successor";
  const submitted = c.elements.compose.onsubmit({ preventDefault() {} });
  c.emit({ type: "control", incarnation: "runtime-one", run: 8, seen: 100 });
  await submitted;
  await flush();
  assert.deepEqual(c.posts, [{ path: "/s/fixture/prompt", body: {
    text: "not for the successor", target: { incarnation: "runtime-one", run: 7, seen: 100 },
  } }]);
  assert.equal(c.elements.text.value, "not for the successor");
  assert.ok(c.rows().includes("RuntimeChanged"));
  assert.deepEqual(c.requests, ["/commands", "/s/fixture/sessions", "/s/fixture/prompt"]);
});

test("compact and rewind use the same exact observed idle target and shared whitespace grammar", async () => {
  for (const text of ["/compact keep the decisions", "/ compact keep the decisions", "/rewind 1", "/ rewind 1"]) {
    const c = client();
    await flush();
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 100 });
    c.elements.text.value = text;
    await c.elements.compose.onsubmit({ preventDefault() {} });
    assert.deepEqual(c.posts, [{ path: "/s/fixture/prompt", body: {
      text, target: { incarnation: "runtime-one", run: null, seen: 100 },
    } }]);
  }
});

test("a delayed idle request keeps its revision after a whole other run returns to idle", async () => {
  for (const text of ["delayed input", "/compact keep decisions", "/rewind"]) {
    const c = client();
    await flush();
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 100 });
    c.elements.text.value = text;
    const submitted = c.elements.compose.onsubmit({ preventDefault() {} });
    c.start();
    c.message({ role: "user", content: "another view's prompt" });
    c.message(assistant("another view's answer"));
    c.done();
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 300 });
    await submitted;
    assert.deepEqual(c.posts, [{ path: "/s/fixture/prompt", body: {
      text, target: { incarnation: "runtime-one", run: null, seen: 100 },
    } }]);
    // Neither the old request's receipt nor a target lookup can replace
    // the newer revision already delivered by the stream.
    c.elements.text.value = "based on delivered history";
    await c.elements.compose.onsubmit({ preventDefault() {} });
    assert.deepEqual(c.posts[1].body.target, { incarnation: "runtime-one", run: null, seen: 300 });
    assert.deepEqual(c.requests, ["/commands", "/s/fixture/sessions", "/s/fixture/prompt", "/s/fixture/prompt"]);
  }
});

test("control advances the log revision even when the run does not change", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  c.message(assistant("newly delivered reply"));
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 250 });
  c.elements.text.value = "follow up";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(c.posts[0].body.target, { incarnation: "runtime-one", run: 7, seen: 250 });
});

test("missing or invalid log revisions never default to current, including for compact and rewind", async () => {
  for (const seen of [undefined, null, -1, "0", 1.5, Number.MAX_SAFE_INTEGER + 1]) {
    const c = client();
    delete c.responses["/s/fixture/sessions"].seen;
    await flush();
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen });
    await c.elements.cancel.onclick();
    assert.equal(c.posts.length, 0);
    for (const text of ["without a revision", "/compact", "/rewind"]) {
      c.elements.text.value = text;
      await c.elements.compose.onsubmit({ preventDefault() {} });
      assert.equal(c.posts.length, 0);
      assert.equal(c.elements.text.value, text);
    }
    assert.deepEqual(c.requests, ["/commands", "/s/fixture/sessions"]);
    c.emit({ type: "control", incarnation: "runtime-one", run: null, seen: 0 });
    c.elements.text.value = "explicitly fresh";
    await c.elements.compose.onsubmit({ preventDefault() {} });
    assert.deepEqual(c.posts[0].body.target, { incarnation: "runtime-one", run: null, seen: 0 });
  }
});

test("returned full text stays editable through reset, replay and page reload without retry", () => {
  const c = client();
  const event = { type: "returned", incarnation: "runtime-one", sequence: 1, text: "first line\nsecond line\nlast line" };
  c.emit(event);
  assert.equal(c.elements.text.value, event.text);
  assert.equal(c.elements.returns.children.length, 1);
  assert.ok(c.elements.returns.textContent.includes(event.text));
  c.emit({ type: "reset" });
  c.emit(event);
  assert.equal(c.elements.text.value, event.text);
  assert.equal(c.elements.returns.children.length, 1);
  assert.equal(c.posts.length, 0);
  const reloaded = client("fixture", c.storage);
  assert.equal(reloaded.elements.text.value, event.text);
  assert.ok(reloaded.elements.returns.textContent.includes(event.text));
  assert.equal(reloaded.posts.length, 0);
  assert.equal(client("other-session", c.storage).elements.returns.children.length, 0);
});

test("returned history never overwrites a different draft and retains complete bounded copies", () => {
  const c = client();
  c.elements.text.value = "unsent draft";
  const event = { type: "returned", incarnation: "runtime-one", sequence: 1, text: "returned\nfull text" };
  c.emit(event);
  assert.equal(c.elements.text.value, "unsent draft");
  c.elements.returns.children[0].children[1].onclick();
  assert.equal(c.elements.text.value, "unsent draft");
  c.elements.text.value = "";
  c.elements.returns.children[0].children[1].onclick();
  assert.equal(c.elements.text.value, event.text);
  for (let sequence = 2; sequence <= 130; sequence++) c.emit({ ...event, sequence });
  assert.equal(c.elements.returns.children.length, 128);
  const saved = JSON.parse(c.storage.get("lh:returned:/s/fixture/"));
  assert.equal(saved.length, 128);
  assert.equal(saved[0].sequence, 3);
  assert.ok(saved.every((item) => item.text === event.text));
  assert.equal(c.posts.length, 0);
});

test("recoverable history also bounds complete text bytes, not only its row count", () => {
  const c = client();
  const full = "x".repeat(256 * 1024 - 1) + "\n";
  for (let sequence = 1; sequence <= 3; sequence++) {
    c.emit({ type: "returned", incarnation: "runtime-one", sequence, text: full });
  }
  assert.equal(c.elements.returns.children.length, 2);
  const saved = JSON.parse(c.storage.get("lh:returned:/s/fixture/"));
  assert.equal(saved.length, 2);
  assert.ok(saved.every((event) => event.text === full));
  assert.ok(c.elements.returns.children.every((row) => row.children[0].textContent === "not sent:\n" + full));
});

test("model activity events do not add transcript rows", () => {
  const c = client();
  c.emit({ type: "requested" });
  c.emit({ type: "generating" });
  assert.deepEqual(c.rows(), []);
});

test("unknown events retain generic rendering", () => {
  const c = client();
  const event = { type: "future_event", value: "unchanged" };
  c.emit(event);
  assert.deepEqual(c.rows(), [JSON.stringify(event)]);
});

test("reconnection preserves the server's opaque generation cursor without numeric conversion", async () => {
  const c = client();
  const cursor = "g".repeat(43) + ":9007199254740993:1:2";
  c.sources[0].send(new TextEncoder().encode("id: " + cursor + "\ndata: " + JSON.stringify({ type: "note", content: "seen" }) + "\n\n"));
  await flush();
  assert.deepEqual(c.rows(), ["seen"]);
  c.sources[0].end();
  await flush();
  assert.equal(c.sources[0].closed, true);
  assert.equal(c.timeouts.size, 1);
  [...c.timeouts.values()][0]();
  assert.equal(c.sources[1].url, "/s/fixture/events?from=" + cursor);
  assert.equal(c.traffic.at(-1).options.headers.authorization, "Bearer " + c.token);
});

test("two pages keep their own selected session and exact action endpoints", async () => {
  const first = client("first");
  const second = client("second");
  await flush();
  first.emit({ type: "control", incarnation: "shared-runtime", run: 11, seen: 100 });
  second.emit({ type: "control", incarnation: "shared-runtime", run: 22, seen: 100 });
  await first.elements.cancel.onclick();
  await second.elements.cancel.onclick();
  assert.deepEqual(first.posts, [{ path: "/s/first/cancel", body: { incarnation: "shared-runtime", run: 11 } }]);
  assert.deepEqual(second.posts, [{ path: "/s/second/cancel", body: { incarnation: "shared-runtime", run: 22 } }]);
  assert.equal(first.sources[0].url, "/s/first/events?from=0");
  assert.equal(second.sources[0].url, "/s/second/events?from=0");
});

test("new/session command results navigate only the submitting page", async () => {
  const first = client();
  const second = client("second");
  await flush();
  first.responses["/s/fixture/prompt"] = {
    ok: true, navigate: "/s/reserved/", reload: false,
    incarnation: "unseen-runtime", run: 99, seen: 900, receipt: { run: 99, queued: false },
  };
  first.elements.text.value = "/new named";
  await first.elements.compose.onsubmit({ preventDefault() {} });
  assert.deepEqual(first.paths, ["/s/reserved/"]);
  assert.deepEqual(second.paths, []);
  await first.elements.cancel.onclick();
  assert.deepEqual(first.posts, [{ path: "/s/fixture/prompt", body: { text: "/new named" } }]);
});

test("artifact downloads stay selected and use an authorized blob, never a naked URL", async () => {
  const c = client("selected");
  c.message({ role: "tool", content: "output", result: { status: "ok", artifact: "tool-3.bin" } });
  const save = c.log.children[0].children.at(-1);
  assert.equal(save.href, undefined);
  await save.onclick();
  const request = c.traffic.find((request) => request.path.includes("/artifact/"));
  assert.equal(request.path, "/s/selected/artifact/tool-3.bin");
  assert.equal(request.options.headers.authorization, "Bearer " + c.token);
  assert.equal(c.blobs.length, 1);
  assert.equal(await c.blobs[0].text(), "AB");
  [...c.timeouts.values()][0]();
  assert.deepEqual(c.revoked, ["blob:fixture-1"]);
});

const wireFrame = (event, offset = "1") => new TextEncoder().encode(
  "id: " + "g".repeat(43) + ":" + offset + ":0:0\ndata: " + JSON.stringify(event) + "\n\n",
);

test("bootstrap stores a fragment then strips it before any fetch and root navigation", async () => {
  const c = client("fixture", new Map(), { root: true });
  await flush();
  assert.equal(c.location.hash, "");
  assert.equal(c.storage.get("lh:capability"), c.token);
  assert.deepEqual(c.actions, ["store", "strip", "fetch", "navigate"]);
  assert.deepEqual(c.paths, ["/s/fixture/"]);
  assert.equal(c.traffic.length, 1);
  assert.equal(c.traffic[0].path, "/");
  assert.equal(c.traffic[0].options.headers.authorization, "Bearer " + c.token);
});

test("reload uses per-origin storage; missing, malformed and unavailable capability never fetch", () => {
  const storage = new Map([["lh:capability", "s".repeat(43)]]);
  const loaded = client("fixture", storage, { fragment: "" });
  assert.equal(loaded.traffic[0].options.headers.authorization, "Bearer " + "s".repeat(43));
  for (const options of [{ fragment: "" }, { fragment: "#cap=wrong" }, { storageFailure: true }]) {
    const c = client("fixture", new Map(), options);
    assert.equal(c.traffic.length, 0);
    assert.equal(c.sources.length, 0);
    assert.ok(c.rows().length > 0);
    assert.ok(c.rows().every((row) => !row.includes(c.token) && !row.includes("private fixture")));
  }
  assert.equal(client("fixture", new Map(), { fragment: "" }).traffic.length, 0, "another origin has independent storage");
});

test("all local fetches carry the header without cookies, query secrets or referrers", async () => {
  const c = client();
  await flush();
  c.emit({ type: "control", incarnation: "runtime-one", run: 7, seen: 100 });
  c.emit(approval());
  await c.elements.asks.children[0].children[2].onclick();
  await c.elements.cancel.onclick();
  c.elements.text.value = "for seven";
  await c.elements.compose.onsubmit({ preventDefault() {} });
  await c.elements.sessions.onclick();
  c.start();
  c.tick(30);
  await flush();
  c.message({ role: "tool", content: "output", result: { status: "ok", artifact: "tool-3.bin" } });
  await c.log.children.at(-1).children.at(-1).onclick();
  assert.ok(c.traffic.some((request) => request.path.endsWith("/answer")));
  assert.ok(c.traffic.some((request) => request.path.endsWith("/cancel")));
  assert.ok(c.traffic.some((request) => request.path.endsWith("/prompt")));
  assert.ok(c.traffic.some((request) => request.path.includes("/events?")));
  for (const { path, options } of c.traffic) {
    assert.equal(options.headers.authorization, "Bearer " + c.token);
    assert.equal(options.credentials, "omit");
    assert.equal(options.redirect, "error");
    assert.equal(options.referrerPolicy, "no-referrer");
    assert.ok(!path.includes(c.token));
    assert.ok(!(options.body ?? "").includes(c.token));
  }
  c.listeners.pagehide();
  assert.equal(c.traffic.find((request) => request.path.includes("/events?")).options.signal.aborted, true);
});

test("proxy pages do not require capabilities or interfere with external same-origin login", () => {
  const c = client("fixture", new Map(), { mode: "proxy", fragment: "" });
  assert.equal(c.storage.size, 0);
  for (const request of c.traffic) {
    assert.equal(request.options.headers.authorization, undefined);
    assert.equal(request.options.credentials, "same-origin");
  }
});

test("UTF-8 and SSE framing survive every byte boundary, comments, CRLF and coalescing", async () => {
  const c = client();
  const bytes = new TextEncoder().encode(": ping\r\n\r\nid: " + "g".repeat(43) + ":23:0:0\r\ndata: {\"type\":\"note\",\r\ndata: \"content\":\"a€🙂z\"}\r\n\r\n");
  for (const byte of bytes) {
    c.sources[0].send(Uint8Array.of(byte));
    await flush();
  }
  assert.deepEqual(c.rows(), ["a€🙂z"]);
  const joined = new Uint8Array([...wireFrame({ type: "note", content: "two" }, "24"), ...wireFrame({ type: "note", content: "three" }, "25")]);
  c.sources[0].send(joined);
  await flush();
  assert.deepEqual(c.rows(), ["a€🙂z", "two", "three"]);
});

test("a complete record beyond replay's 4 MiB budget is still one valid bounded frame", async () => {
  const c = client();
  const content = "x".repeat(4 * 1024 * 1024 + 1);
  const bytes = wireFrame({ type: "message", message: assistant(content) });
  for (let start = 0; start < bytes.length; start += 64 * 1024) {
    c.sources[0].send(bytes.subarray(start, start + 64 * 1024));
    await flush();
  }
  assert.deepEqual(c.rows(), [content]);
});

test("oversized unterminated frames and invalid UTF-8 cancel the reader without advancing its cursor", async () => {
  for (const invalid of [false, true]) {
    const c = client();
    c.sources[0].send(wireFrame({ type: "note", content: "kept" }, "7"));
    await flush();
    if (invalid) c.sources[0].send(Uint8Array.of(0xff, 10));
    else {
      // session.rs::RECORD_LIMIT plus the envelope, then one byte over.
      for (let size = 0; size <= 16 * 1024 * 1024 + 4 * 1024; size += 64 * 1024) {
        c.sources[0].send(new Uint8Array(64 * 1024).fill(120));
        await flush();
      }
    }
    await flush();
    assert.equal(c.sources[0].closed, true);
    assert.equal(c.timeouts.size, 1);
    [...c.timeouts.values()][0]();
    assert.equal(c.sources[1].url, "/s/fixture/events?from=" + "g".repeat(43) + ":7:0:0");
  }
});

test("an unauthorized stream stops instead of retrying credentials or actions", async () => {
  const c = client("fixture", new Map(), { streamStatus: 401 });
  await flush();
  assert.equal(c.timeouts.size, 0);
  assert.equal(c.sources.length, 1);
  assert.ok(c.rows().includes("authorization expired; reopen the private startup link"));
  assert.equal(c.posts.length, 0);
});

test("artifact downloads reject bytes beyond the server artifact limit without creating a blob", async () => {
  const c = client("fixture", new Map(), { artifactChunks: [new Uint8Array(16 * 1024 * 1024), Uint8Array.of(1)] });
  c.message({ role: "tool", content: "output", result: { status: "ok", artifact: "tool-3.bin" } });
  await c.log.children.at(-1).children.at(-1).onclick();
  assert.equal(c.blobs.length, 0);
  assert.ok(c.rows().includes("output could not be downloaded"));
});


test("BFCache restoration keeps one exact-cursor stream and fences late aborted readers and timers", async () => {
  const c = client();
  c.sources[0].send(wireFrame({ type: "note", content: "before" }, "41"));
  await flush();
  const old = c.sources[0];
  c.listeners.pagehide({ persisted: true });
  c.listeners.pageshow({ persisted: true });
  c.listeners.pageshow({ persisted: true });
  assert.equal(c.sources.length, 2);
  assert.equal(c.sources[1].url, "/s/fixture/events?from=" + "g".repeat(43) + ":41:0:0");
  old.send(wireFrame({ type: "note", content: "stale reader" }, "99"));
  c.sources[1].send(wireFrame({ type: "note", content: "after" }, "42"));
  await flush();
  assert.equal(old.closed, true);
  assert.deepEqual(c.rows(), ["before", "after"]);
  assert.equal(c.timeouts.size, 0);
  c.sources[1].end();
  await flush();
  const expired = [...c.timeouts.values()][0];
  assert.equal(c.timeouts.size, 1);
  c.listeners.pagehide({ persisted: true });
  assert.equal(c.timeouts.size, 0);
  c.listeners.pageshow({ persisted: true });
  expired();
  assert.equal(c.sources.length, 3, "an old scheduled callback cannot open a duplicate");
  assert.equal(c.sources[2].url, "/s/fixture/events?from=" + "g".repeat(43) + ":42:0:0");
  assert.equal(c.posts.length, 0);
});

test("BFCache cannot start a stream on an unauthorized shell or root bootstrap page", async () => {
  for (const options of [{ fragment: "" }, { root: true }]) {
    const c = client("fixture", new Map(), options);
    await flush();
    c.listeners.pagehide({ persisted: true });
    c.listeners.pageshow({ persisted: true });
    assert.equal(c.sources.length, 0);
    assert.equal(c.timeouts.size, 0);
  }
});

const startup = readFileSync(join(__dirname, "startup.html"), "utf8");
const startupGate = (ua, brands) => {
  const entry = "http://lh-" + "1".repeat(40) + ".localhost:8790/#cap=" + "c".repeat(43);
  const elements = { entry: new Element("div"), status: new Element("p") };
  vm.runInNewContext(startup.match(/<script>([\s\S]*?)<\/script>/)[1].replace("{{ENTRY}}", JSON.stringify(entry)), {
    navigator: { userAgent: ua, userAgentData: brands && { brands: brands.map((brand) => ({ brand })) } },
    document: { getElementById: (id) => elements[id], createElement: (tag) => new Element(tag) },
    location: { assign() { assert.fail("private file must not automatically navigate"); } },
    fetch() { assert.fail("unsupported browser must never contact a destination"); },
  });
  return { elements, entry };
};
const desktopChrome = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

test("private file creates a link only for qualified desktop Chrome/Brave and never auto-navigates", () => {
  assert.ok(!/<a\b[^>]*href\s*=/.test(startup), "no raw fallback href before the browser gate");
  for (const brands of [["Chromium", "Google Chrome"], ["Chromium", "Brave"]]) {
    const { elements, entry } = startupGate(desktopChrome, brands);
    assert.equal(elements.entry.children.length, 1);
    const link = elements.entry.children[0];
    assert.equal(link.tagName, "A");
    assert.equal(link.href, entry);
    assert.equal(link.rel, "noreferrer");
    assert.equal(link.referrerPolicy, "no-referrer");
    assert.ok(!elements.status.textContent.includes(entry));
  }
  for (const [ua, brands] of [
    ["Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Version/18.0 Safari/605.1.15", undefined],
    ["Mozilla/5.0 (iPhone) AppleWebKit/605.1.15 CriOS/140.0.0.0 Mobile Safari/604.1", ["Google Chrome"]],
    ["Mozilla/5.0 (iPad) AppleWebKit/605.1.15 CriOS/140.0.0.0 Mobile Safari/604.1", ["Google Chrome"]],
    [desktopChrome + " Edg/140.0.0.0", ["Google Chrome"]],
    [desktopChrome.replace("Macintosh", "Android"), ["Google Chrome"]],
    [desktopChrome, ["Chromium"]], [desktopChrome, undefined], ["Firefox/140.0", undefined],
  ]) {
    assert.equal(startupGate(ua, brands).elements.entry.children.length, 0, "unsupported resolver must have no actionable link");
  }
});
