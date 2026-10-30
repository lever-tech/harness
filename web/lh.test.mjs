import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { ABI_VERSION, Guest, SCHEMA, decodeFrame, load } from "./lh.mjs";

const artifact = process.env.LH_WASM;
if (!artifact) throw new Error("LH_WASM must name the built lh_wasm.wasm");

async function guest(env = { width: 40, height: 12 }) {
  const module = await WebAssembly.compile(await readFile(artifact));
  const instance = await WebAssembly.instantiate(module, {});
  return Guest.create(instance.exports, env);
}

/** One authority event, as the page's stream carries it. */
function authority(core, event) {
  return core.dispatch({ type: "authority", event });
}

function snapshot(overrides = {}) {
  return {
    type: "snapshot",
    incarnation: "inc-7",
    run: null,
    seen: 0,
    busy: false,
    cursor: { log: 0, live: 0 },
    ...overrides,
  };
}

function message(role, content) {
  return { type: "message", message: { role, content } };
}

function recorded(at, record) {
  return { type: "recorded", at, record };
}

const text = (scene) => scene.rows.map((row) => row.text).join("\n");

/** One key press, as a page sends it: no modifier means none is set. */
function press(code, extras = {}) {
  return { type: "input", at_ms: 5000, input: { key: { code, ...extras } } };
}

/** Type into the prompt the way a page does: one text change, no keys. */
function typeInto(core, value, at = 0) {
  core.dispatch({ type: "edit", start: at, end: at, text: value });
}

test("the module exposes the ABI the loader speaks", async () => {
  const exports = (await guest()).exports;
  assert.equal(exports.lh_abi_version(), ABI_VERSION);
  assert.ok(exports.memory instanceof WebAssembly.Memory);
});

test("a turn folds to its prompt, its reply, and its end", async () => {
  const core = await guest();
  try {
    authority(core, snapshot());
    authority(core, recorded(1, message("user", "hello")));
    authority(core, recorded(2, message("assistant", "hi there")));
    authority(core, recorded(3, { type: "done", outcome: "completed", ms: 1500 }));
    const scene = core.frame();
    assert.equal(scene.schema, SCHEMA);
    assert.equal(scene.width, 40);
    assert.equal(scene.height, 12);
    const shown = text(scene);
    assert.match(shown, /hello/);
    assert.match(shown, /hi there/);
    const rows = scene.rows.map((row) => row.text);
    assert.ok(rows.findIndex((row) => row.includes("hello")) < rows.findIndex((row) => row.includes("hi there")));
    assert.ok(rows.some((row) => row.includes("1.5s")), "the turn ends under its reply");
    assert.ok(scene.rows.some((row) => row.block === "user"), "the prompt carries the user fill");
    assert.equal(core.state().identity.seen, 3, "the last record's offset is the boundary");
  } finally {
    core.dispose();
  }
});

test("a document poll carries the window, then only what follows it", async () => {
  const core = await guest();
  try {
    authority(core, snapshot());
    const first = core.doc();
    assert.equal(first.schema, 1);
    assert.deepEqual(first.rows, [], "nothing is shown yet");
    const gen = first.gen;
    assert.equal(typeof first.window_first, "number");
    authority(core, recorded(1, message("user", "hello")));
    authority(core, recorded(2, message("assistant", "**hi**")));
    const grown = core.doc();
    // A blank row is the core's spacing rule, and a page draws nothing for
    // it: the kinds come as the transcript wrote them.
    const kinds = grown.rows.map((row) => row.kind);
    assert.deepEqual(kinds, ["user", "paragraph", "paragraph"], JSON.stringify(grown));
    assert.equal(grown.rows[1].runs.length, 0, "the blank row carries no text");
    assert.equal(grown.rows[0].runs[0].s, "user");
    assert.equal(grown.rows[0].id, 0);
    assert.equal(grown.gen, gen, "no rebuild: the page keeps its elements");
    assert.deepEqual(core.doc().rows, [], "a poll carries only what follows");
    // The live block is re-sent only when it changes.
    const quiet = core.doc();
    assert.equal(quiet.live, null);
    authority(core, { type: "live", at: 3, live: { type: "delta", kind: "text", content: "stream" } });
    const streaming = core.doc();
    const liveGen = streaming.live_gen;
    assert.ok(Array.isArray(streaming.live), "the streaming row is sent");
    assert.match(JSON.stringify(streaming.live), /stream/);
    assert.equal(core.doc().live, null, "unchanged live text is not re-sent");
    authority(core, { type: "live", at: 4, live: { type: "delta", kind: "text", content: "ing" } });
    const more = core.doc();
    assert.notEqual(more.live_gen, liveGen, "a change is a new live block");
    // A rebuild moves the generation, and the window comes again.
    authority(core, { type: "reset", snapshot: snapshot({ incarnation: "inc-9" }) });
    const rebuilt = core.doc();
    assert.ok(rebuilt.gen > gen, "a reset is a rebuild");
  } finally {
    core.dispose();
  }
});

test("the state packet names the session, the turn, the status and the prompt", async () => {
  const core = await guest({ width: 40, height: 10, meta: { name: "parser", id: "abcd1234" } });
  try {
    authority(core, snapshot({ run: 4, seen: 12 }));
    const state = core.state();
    assert.equal(state.schema, 1);
    assert.equal(state.session.program, "lh");
    assert.equal(state.session.name, "parser");
    assert.equal(state.status.length >= 1, true, JSON.stringify(state.status));
    for (const token of state.status) {
      assert.equal(typeof token.text, "string");
      assert.equal(typeof token.rank, "number");
    }
    assert.equal(state.prompt.limit, 262144);
    assert.equal(state.prompt.changed, true, "the first packet carries the draft");
    assert.equal(state.approval, null);
    assert.equal(state.pick, null);
    assert.equal(state.queued.count, 0);
  } finally {
    core.dispose();
  }
});

test("resize changes the width the next frame is built at", async () => {
  const core = await guest();
  try {
    authority(core, snapshot());
    const before = core.frame();
    core.dispatch({ type: "resize", width: 12, height: 4 });
    const after = core.frame();
    assert.ok(after.epoch > before.epoch);
    assert.equal(after.width, 12);
    assert.equal(after.height, 4);
    assert.equal(after.rows.length, 4);
    assert.deepEqual(core.commands(), []);
  } finally {
    core.dispose();
  }
});

test("typing a prompt sends one command that carries the identity it saw", async () => {
  const core = await guest();
  try {
    authority(core, snapshot({ run: 4, seen: 12 }));
    typeInto(core, "hello");
    assert.deepEqual(core.commands(), [], "an edit asks for nothing");
    const typed = core.state();
    assert.equal(typed.prompt.text, "hello");
    assert.equal(typed.prompt.cursor, 5);
    assert.match(text(core.frame()), /hello/, "the frame shows the prompt");
    core.dispatch(press("enter"));
    assert.deepEqual(core.commands(), [
      { type: "submit", id: 1, text: "hello", incarnation: "inc-7", run: 4, seen: 12 },
    ]);
    assert.equal(core.state().prompt.text, "", "the prompt is spent");
  } finally {
    core.dispose();
  }
});

test("the command buffer holds until the next dispatch", async () => {
  const core = await guest();
  try {
    authority(core, snapshot({ run: 4, seen: 12 }));
    typeInto(core, "hello");
    core.dispatch(press("enter"));
    const sent = [
      { type: "submit", id: 1, text: "hello", incarnation: "inc-7", run: 4, seen: 12 },
    ];
    assert.deepEqual(core.commands(), sent);
    assert.deepEqual(core.commands(), sent, "a second read is the same read");
    core.dispatch({ type: "tick", now_ms: 2000 });
    assert.deepEqual(core.commands(), [], "the next message clears it");
  } finally {
    core.dispose();
  }
});

test("an answer names the run and the question the page was shown", async () => {
  const core = await guest();
  try {
    authority(core, snapshot({ run: 4, seen: 12 }));
    core.dispatch({ type: "tick", now_ms: 1000 });
    authority(core, {
      type: "approval",
      incarnation: "inc-7",
      run: 4,
      id: 9,
      tool_call_id: "call-1",
      call: "rm -rf build",
      why: "no shell rule matches: ask",
      child: null,
    });
    assert.match(text(core.frame()), /rm -rf build/);
    // A key inside the guard is typed for the prompt, never an answer.
    core.dispatch({
      type: "input",
      at_ms: 1100,
      input: { key: { code: { char: "y" } } },
    });
    assert.deepEqual(core.commands(), []);
    core.dispatch({
      type: "input",
      at_ms: 1700,
      input: { key: { code: { char: "y" } } },
    });
    assert.deepEqual(core.commands(), [
      {
        type: "answer",
        id: 1,
        incarnation: "inc-7",
        run: 4,
        question: 9,
        choice: "allow_once",
      },
    ]);
    assert.equal(core.state().prompt.text, "y", "the refused key was typed");
  } finally {
    core.dispose();
  }
});

test("an edit replaces a range and moves the cursor with it", async () => {
  const core = await guest();
  try {
    typeInto(core, "hello");
    core.dispatch({ type: "edit", start: 0, end: 5, text: "bye" });
    assert.equal(core.state().prompt.text, "bye");
    assert.equal(core.state().prompt.cursor, 3);
    assert.match(text(core.frame()), /bye/);
    assert.doesNotMatch(text(core.frame()), /hello/);
    // A range the prompt does not hold is refused, and the instance lives.
    core.dispatch({ type: "edit", start: 0, end: 9, text: "x" });
    const refusedState = core.state();
    assert.equal(refusedState.prompt.changed, false, "the draft did not change");
    assert.equal(refusedState.prompt.text, null, "a steady packet carries no draft");
    const refused = text(core.frame());
    assert.match(refused, /bye/, "the refused edit changed nothing");
    assert.match(refused, /InvalidEdit/, "the status line says why");
  } finally {
    core.dispose();
  }
});

test("a lost transport waits and a reconnection asks for the status", async () => {
  const core = await guest();
  try {
    core.dispatch({ type: "transport", connected: false, retry_ms: 4000 });
    assert.deepEqual(core.commands(), [{ type: "wait", ms: 4000 }]);
    assert.equal(core.state().connection, false);
    core.dispatch({ type: "transport", connected: true });
    assert.deepEqual(core.commands(), [{ type: "status", id: 1, claim: false }]);
    assert.equal(core.state().connection, true);
  } finally {
    core.dispose();
  }
});

test("a reset clears the transcript and follows the snapshot it carries", async () => {
  const core = await guest();
  try {
    authority(core, snapshot());
    authority(core, recorded(1, message("user", "hello")));
    assert.match(text(core.frame()), /hello/);
    authority(core, {
      type: "reset",
      snapshot: snapshot({ incarnation: "inc-9", seen: 40, busy: true }),
    });
    const scene = core.frame();
    assert.doesNotMatch(text(scene), /hello/, "the rows the reset replaced are gone");
    assert.match(text(scene), /reset/, "the view says why it started again");
    const state = core.state();
    assert.equal(state.identity.incarnation, "inc-9");
    assert.equal(state.identity.seen, 40);
    assert.equal(state.turn.busy, true);
  } finally {
    core.dispose();
  }
});

test("the state names the identity a control would carry", async () => {
  const core = await guest({ width: 40, height: 10, meta: { name: "parser", id: "abcd1234" } });
  try {
    authority(core, snapshot({ run: 4, seen: 12 }));
    const state = core.state();
    assert.equal(state.identity.incarnation, "inc-7");
    assert.equal(state.identity.run, 4);
    assert.equal(state.identity.seen, 12);
    assert.equal(state.connection, true);
    assert.equal(state.title, "lh · parser");
    assert.equal(state.queued.count, 0);
    assert.equal(state.prompt.text, "");
    assert.equal(state.prompt.cursor, 0);
    assert.equal(core.dispatch({ type: "tick", now_ms: 75000 }), 0);
  } finally {
    core.dispose();
  }
});

test("a message this build does not know is refused, and the view survives", async () => {
  const core = await guest();
  try {
    assert.throws(
      () => core.dispatch({ type: "from_a_newer_loader" }),
      /rejected the message/,
    );
    const bad = authority(core, { type: "from_a_newer_authority" });
    assert.equal(bad, 0, "an unknown authority event is ignored, not refused");
    assert.equal(core.frame().width, 40);
  } finally {
    core.dispose();
  }
});

test("a malformed message is refused and the instance survives", async () => {
  const core = await guest();
  try {
    // An authority event this build cannot read is its `unknown` variant, so
    // the schema never fails the stream; a message missing its own fields is
    // a decode failure, which the loader reports.
    assert.throws(() => core.dispatch({ type: "authority" }), /rejected/);
    assert.throws(() => core.dispatch({ type: "tick", now_ms: "later" }), /rejected/);
    assert.equal(core.frame().width, 40);
    assert.equal(core.state().identity.incarnation, "");
  } finally {
    core.dispose();
  }
});

test("dispose is idempotent and a disposed guest refuses work", async () => {
  const core = await guest();
  core.dispose();
  core.dispose();
  assert.throws(() => core.frame(), /disposed/);
});

test("a bad frame is rejected before it can be drawn", () => {
  assert.throws(() => decodeFrame(new Uint8Array(4)), /shorter/);
  const bytes = new Uint8Array(28);
  bytes.set([0x4c, 0x48, 0x53, 0x31]);
  new DataView(bytes.buffer).setUint32(4, 99, true);
  assert.throws(() => decodeFrame(bytes), /schema 99/);
});

test("load accepts raw bytes and a compiled module", async () => {
  const bytes = await readFile(artifact);
  for (const source of [bytes, await WebAssembly.compile(bytes)]) {
    const core = await load(source);
    try {
      assert.equal(core.frame().width, 80);
    } finally {
      core.dispose();
    }
  }
});
