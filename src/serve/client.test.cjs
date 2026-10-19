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
  }
  get textContent() {
    return this.content + this.children.map((child) => child.textContent).join("");
  }
  set textContent(value) {
    for (const child of [...this.children]) child.remove();
    this.content = String(value);
  }
  append(...children) {
    for (const child of children) {
      child.remove();
      child.parentNode = this;
      this.children.push(child);
    }
  }
  remove() {
    if (!this.parentNode) return;
    const siblings = this.parentNode.children;
    siblings.splice(siblings.indexOf(this), 1);
    this.parentNode = null;
  }
}

const client = () => {
  const elements = Object.fromEntries(
    [...html.matchAll(/id="([^"]+)"/g)].map((match) => [match[1], new Element("div")]),
  );
  const intervals = new Map(), timeouts = new Map(), sources = [];
  const requests = [];
  const responses = {
    "/commands": [],
    "/sessions": { current: "fixture", sessions: [{ current: true, busy: true }] },
  };
  vm.runInNewContext(script, {
    document: {
      getElementById: (id) => {
        assert.ok(elements[id], "unknown element: " + id);
        return elements[id];
      },
      createElement: (tag) => new Element(tag),
      body: { scrollHeight: 0 },
    },
    window: { scrollTo() {} },
    Date: { now: () => 1000 },
    fetch: async (path) => {
      requests.push(path);
      assert.ok(Object.hasOwn(responses, path), "unexpected fetch: " + path);
      return { ok: true, json: async () => responses[path] };
    },
    EventSource: class {
      constructor(url) { this.url = url; sources.push(this); }
      close() { this.closed = true; }
    },
    setInterval: (fn) => { const id = intervals.size + 1; intervals.set(id, fn); return id; },
    clearInterval: (id) => intervals.delete(id),
    setTimeout: (fn) => { const id = timeouts.size + 1; timeouts.set(id, fn); return id; },
    clearTimeout: (id) => timeouts.delete(id),
  }, { filename: "src/serve/client.html" });
  assert.deepEqual(requests, ["/commands", "/sessions"]);
  assert.equal(sources.length, 1);
  assert.equal(sources[0].url, "/events?from=0");
  let id = 0;
  const emit = (event) => sources[0].onmessage({
    data: JSON.stringify(event), lastEventId: String(++id),
  });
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
