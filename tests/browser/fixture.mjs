// Browser adapter contract, not a second semantic reducer. Rust/WASM parity
// remains in web/lh.test.mjs; this core only records native input and echoes it.
import { start } from "/web/app.mjs";
import { Clock } from "/web/clock.test.mjs";

const clock = new Clock();
const messages = [];
const listeners = new Set();
let first = true;
let draft = "";
let disposed = false;
const labels = {
  send: "send", skip: "skip", latest: "latest", prompt: "message",
  transcript: "conversation", status: "status", approval: "approval", picker: "choices",
};
const row = id => ({
  id, kind: "user", revision: 1, origin: { index: id, row: 0 },
  runs: [{ s: "plain", t: `source ${id}: selectable browser text` }], links: [],
});
const core = {
  step(message) {
    if (messages.length === 256) throw new Error("FixtureMessageLimit");
    messages.push(message);
    for (const notify of listeners) notify();
    let changed = false;
    if (message.type === "edit") {
      const bytes = new TextEncoder().encode(draft);
      const decode = range => new TextDecoder().decode(range);
      draft = decode(bytes.subarray(0, message.start)) + message.text + decode(bytes.subarray(message.end));
      changed = true;
    }
    if (message.type === "reconcile") {
      draft = message.text;
      changed = true;
    }
    const rows = first ? Array.from({ length: 80 }, (_, id) => row(id)) : [];
    first = false;
    return {
      commands: [],
      doc: {
        schema: 2, gen: 1, window_first: 0, first_changed: rows.length ? 0 : null,
        rows, live: null, earlier: null,
      },
      ui: {
        schema: 2, gen: 1, title: "browser fixture", banner: [],
        identity: { incarnation: "fixture", run: null, seen: 0 },
        turn: { busy: false }, status: [], session: {},
        prompt: { changed, text: draft, cursor: new TextEncoder().encode(draft).length, conflict: false },
        can_send: true, send: { type: "send" }, queued: { count: 0 },
        pick: null, approval: null, bound: [{ code: "esc" }], labels,
      },
    };
  },
  dispose() { disposed = true; },
};
const root = document.querySelector("#fixture");
root.id = "lh";
const stop = await start({ core, clock, root });
globalThis.fixture = {
  clock, messages, stop,
  get disposed() { return disposed; },
  frame: () => new Promise(resolve => requestAnimationFrame(resolve)),
  until(predicate) {
    if (predicate(messages)) return Promise.resolve();
    if (listeners.size === 8) throw new Error("FixtureWaitLimit");
    return new Promise(resolve => {
      const notify = () => {
        if (!predicate(messages)) return;
        listeners.delete(notify);
        resolve();
      };
      listeners.add(notify);
    });
  },
};

globalThis.fixtureReady();
