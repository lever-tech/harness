import assert from "node:assert/strict";
import test from "node:test";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { browser, Decoder, MESSAGE_LIMIT, PENDING_LIMIT } from "./cdp.mjs";

test("CDP frames permit the boundary, reject one over and release between frames", () => {
  const decoder = new Decoder();
  const exact = JSON.stringify("x".repeat(MESSAGE_LIMIT - 2));
  const seen = [];
  decoder.accept(Buffer.from(exact), value => seen.push(value));
  assert.equal(seen.length, 0);
  decoder.accept(Buffer.from('\0{"id":1}\0'), value => seen.push(value));
  assert.equal(seen[0].length, MESSAGE_LIMIT - 2);
  assert.deepEqual(seen[1], { id: 1 });
  assert.equal(decoder.held.length, 0);
  decoder.accept(Buffer.alloc(MESSAGE_LIMIT, 32), () => {});
  assert.throws(() => decoder.accept(Buffer.from(" "), () => {}), /CdpMessageLimit/);
});


test("CDP pending and outbound bounds refuse before writing, and exit rejects all waiters", async () => {
  const child = new EventEmitter();
  child.stderr = new PassThrough();
  child.stdio = [null, null, child.stderr, new PassThrough(), new PassThrough()];
  child.kill = () => child.emit("exit", 0, null);
  const engine = browser("fixture", "profile", () => child);
  await assert.rejects(engine.call("x".repeat(MESSAGE_LIMIT)), /CdpMessageLimit/);
  const replies = Array.from({ length: PENDING_LIMIT }, () => engine.call("Page.enable"));
  const settled = Promise.allSettled(replies);
  await assert.rejects(engine.call("Page.enable"), /CdpPendingLimit/);
  await engine.close();
  assert.ok((await settled).every(reply => reply.status === "rejected"));
  await assert.rejects(engine.call("Page.enable"), /BrowserExit/);
});


test("a failed browser spawn settles shutdown even without an exit event", async () => {
  const child = new EventEmitter();
  child.stderr = new PassThrough();
  child.stdio = [null, null, child.stderr, new PassThrough(), new PassThrough()];
  child.kill = () => false;
  const engine = browser("fixture", "profile", () => child);
  const reply = engine.call("Page.enable");
  child.emit("error", new Error("FixtureSpawnFailed"));
  await assert.rejects(reply, /FixtureSpawnFailed/);
  await engine.close();
});
