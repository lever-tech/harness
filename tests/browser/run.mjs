import assert from "node:assert/strict";
import { createServer } from "node:http";
import { readFile, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";
import { browser } from "./cdp.mjs";

const executable = process.env.LH_BROWSER;
assert.ok(executable, "Run mk test-browser in nix develop .#browser");
const capability = "a".repeat(43);
const cursor = rank => `${capability}:1:1:${rank}`;
const assets = new Map();
for (const name of ["app", "composer", "document", "json", "lh", "transport", "clock.test"]) {
  assets.set(`/web/${name}.mjs`, ["text/javascript", await readFile(`web/${name}.mjs`)]);
}
assets.set("/web/lh.css", ["text/css", await readFile("web/lh.css")]);
assets.set("/fixture.mjs", ["text/javascript", await readFile("tests/browser/fixture.mjs")]);
assets.set("/s/browser/app.html", ["text/html", Buffer.from(`<!doctype html>
<meta charset="utf-8"><meta name="lh-access" content="local">
<link rel="stylesheet" href="/web/lh.css">
<div id="fixture"></div><script type="module" src="/fixture.mjs"></script>`)]);
const views = [];
let requests = 0;
let fault = null;
const server = createServer((request, response) => {
  try {
    assert.ok(++requests <= 128, "FixtureRequestLimit");
    response.setHeader("Content-Security-Policy", "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'");
    const asset = assets.get(request.url);
    if (asset && request.method === "GET") {
      response.writeHead(200, { "content-type": asset[0] });
      response.end(asset[1]);
      return;
    }
    assert.equal(request.headers.authorization, `Bearer ${capability}`);
    const url = new URL(request.url, "http://fixture");
    if (url.pathname === "/s/browser/receive" && request.method === "POST") {
      let size = 0;
      request.on("data", chunk => {
        size += chunk.length;
        if (size > 1024) request.destroy(new Error("FixtureBodyLimit"));
      });
      request.on("end", () => {
        response.writeHead(200, { "content-type": "application/json" });
        response.end(JSON.stringify({ recipient: capability }));
      });
      return;
    }
    if (url.pathname === "/s/browser/ui" && request.method === "GET") {
      response.writeHead(200, { "content-type": "application/json" });
      response.end("{}");
      return;
    }
    assert.equal(url.pathname, "/s/browser/view");
    assert.equal(request.method, "GET");
    assert.ok(views.length < 2, "FixtureStreamLimit");
    views.push({ from: url.searchParams.get("from"), last: request.headers["last-event-id"] });
    response.writeHead(200, { "content-type": "text/event-stream", "x-lh-wire": "lh-wire-1" });
    response.write(`id: ${cursor(views.length)}\ndata: {"type":"fixture","rank":${views.length}}\n\n`);
    if (views.length === 1) response.end();
  } catch (error) {
    fault ??= error;
    response.writeHead(500);
    response.end();
  }
});
server.maxConnections = 8;
server.maxRequestsPerSocket = 128;
server.requestTimeout = 10_000;
server.headersTimeout = 10_000;
server.listen(0, "127.0.0.1");
await once(server, "listening");
const profile = await mkdtemp(join(tmpdir(), "lh-browser-"));
const engine = browser(executable, profile);
// Safety watchdog only; no assertion or simulated behavior depends on elapsed time.
let stage = "attach";
const watchdog = setTimeout(() => {
  console.error(`Browser acceptance exceeded its 45s safety deadline: ${stage}; requests=${requests}; fault=${fault}`);
  void engine.close();
}, 45_000);
try {
  const { targetId } = await engine.call("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await engine.call("Target.attachToTarget", { targetId, flatten: true });
  const call = (method, params) => {
    stage = method + ": " + JSON.stringify(params ?? {}).slice(0, 160);
    return engine.call(method, params, sessionId);
  };
  const evaluate = async expression => {
    const reply = await call("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    assert.equal(reply.exceptionDetails, undefined, JSON.stringify(reply.exceptionDetails));
    return reply.result.value;
  };
  await engine.call("Target.activateTarget", { targetId });
  await call("Page.enable");
  await call("Runtime.enable");
  await call("Emulation.setDeviceMetricsOverride", { width: 1000, height: 700, deviceScaleFactor: 1, mobile: false });
  const origin = `http://127.0.0.1:${server.address().port}`;
  await call("Page.addScriptToEvaluateOnNewDocument", {
    source: "globalThis.fixtureStarted = new Promise(resolve => { globalThis.fixtureReady = resolve; });",
  });
  await call("Page.navigate", { url: `${origin}/s/browser/app.html#cap=${capability}` });
  await evaluate("fixtureStarted");
  assert.equal(await evaluate("document.title"), "browser fixture", await evaluate("document.body.textContent"));
  await evaluate("fixture.frame()");
  assert.equal(await evaluate("location.hash"), "", "capability stripped before I/O");
  await evaluate("document.querySelector('textarea').focus()");
  assert.equal(await evaluate("document.activeElement.tagName"), "TEXTAREA");
  await call("Input.insertText", { text: "draft é" });
  assert.equal(await evaluate("document.querySelector('textarea').value"), "draft é");
  await call("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  await call("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  assert.equal(await evaluate("fixture.messages.filter(m => m.type === 'key' && m.key.code === 'esc').length"), 1);

  const edits = await evaluate("fixture.messages.filter(m => m.type === 'edit').length");
  await call("Input.imeSetComposition", { text: "中", selectionStart: 1, selectionEnd: 1 });
  assert.equal(await evaluate("fixture.messages.filter(m => m.type === 'edit').length"), edits, "composition does not emit an edit mid-flight");
  await call("Input.insertText", { text: "中" });
  assert.deepEqual(await evaluate("fixture.messages.filter(m => m.type === 'reconcile').map(m => ({base:m.base,text:m.text}))"), [
    { base: "draft é", text: "draft é中" },
  ]);
  assert.equal(await evaluate("document.querySelector('textarea').value"), "draft é中");
  await evaluate("document.querySelector('textarea').setSelectionRange(0, 5)");
  await call("Input.dispatchKeyEvent", { type: "keyDown", key: "c", code: "KeyC", modifiers: 2 });
  await call("Input.dispatchKeyEvent", { type: "keyUp", key: "c", code: "KeyC", modifiers: 2 });
  assert.deepEqual(await evaluate("[document.querySelector('textarea').selectionStart,document.querySelector('textarea').selectionEnd]"), [0, 5]);
  await evaluate(`(() => {
    const slice = document.querySelector('[data-lh-source]');
    const range = document.createRange();
    range.selectNodeContents(slice);
    getSelection().removeAllRanges();
    getSelection().addRange(range);
  })()`);
  assert.match(await evaluate("getSelection().toString()"), /source 0: selectable browser text/);

  const geometry = await evaluate(`(() => {
    const root = document.querySelector('.lh-transcript');
    const field = document.querySelector('textarea');
    return { height:root.clientHeight, extent:root.scrollHeight, top:root.scrollTop,
      bottom:root.getBoundingClientRect().bottom, composer:field.getBoundingClientRect().top };
  })()`);
  assert.ok(geometry.height > 0 && geometry.extent > geometry.height, JSON.stringify(geometry));
  assert.ok(geometry.extent - geometry.top - geometry.height < 48, "initially follows tail");
  assert.ok(geometry.bottom <= geometry.composer, "composer outside transcript scroller");
  await evaluate("document.querySelector('.lh-transcript').scrollTop = 100");
  await evaluate("fixture.frame()");
  await evaluate("fixture.until(ms => ms.some(m => m.type === 'transport' && m.connected === false))");
  assert.equal(views.length, 1, "no wall-clock reconnect");
  await evaluate("fixture.clock.tick(499)");
  assert.equal(views.length, 1);
  await evaluate("fixture.clock.tick(1)");
  await evaluate("fixture.until(ms => ms.some(m => m.type === 'authority' && m.event.rank === 2))");
  await evaluate("fixture.frame()");
  assert.deepEqual(views, [{ from: "0", last: undefined }, { from: cursor(1), last: cursor(1) }]);
  assert.equal(await evaluate("document.querySelector('.lh-transcript').scrollTop"), 100, "reconnect paint preserves reading position");
  assert.equal(await evaluate("document.querySelector('textarea').value"), "draft é中", "reconnect preserves draft");
  await evaluate("fixture.stop()");
  assert.equal(await evaluate("fixture.disposed && fixture.clock.timers.size === 0"), true);
  assert.equal(fault, null);
  console.log("browser acceptance: PASS (focus, keys, IME-shaped input, selection, geometry, reconnect, disposal)");
} finally {
  clearTimeout(watchdog);
  await engine.close();
  server.closeAllConnections();
  await new Promise(resolve => server.close(resolve));
  await rm(profile, { recursive: true, force: true });
}
