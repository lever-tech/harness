// Null-delimited CDP pipe: no automation service, port discovery or npm tree.
import { spawn } from "node:child_process";

export const MESSAGE_LIMIT = 1024 * 1024;
export const PENDING_LIMIT = 16;

export class Decoder {
  held = Buffer.alloc(0);
  accept(chunk, consume) {
    let at = 0;
    while (at < chunk.length) {
      const end = chunk.indexOf(0, at);
      const next = end < 0 ? chunk.length : end;
      if (this.held.length + next - at > MESSAGE_LIMIT) throw new Error("CdpMessageLimit");
      this.held = Buffer.concat([this.held, chunk.subarray(at, next)]);
      if (end < 0) return;
      const message = JSON.parse(this.held.toString("utf8"));
      this.held = Buffer.alloc(0);
      consume(message);
      at = end + 1;
    }
  }
}

export function browser(executable, profile, launch = spawn) {
  const child = launch(executable, [
    "--headless", "--remote-debugging-pipe", `--user-data-dir=${profile}`,
    "--disable-background-networking", "--disable-component-update",
    "--disable-sync", "--proxy-server=http://127.0.0.1:9", "--proxy-bypass-list=127.0.0.1", "--no-first-run", "--no-default-browser-check", "about:blank",
  ], { stdio: ["ignore", "ignore", "pipe", "pipe", "pipe"] });
  const pending = new Map();
  const decoder = new Decoder();
  let serial = 0;
  let diagnostic = "";
  let failure = null;
  const fail = error => {
    failure ??= error;
    for (const { reject } of pending.values()) reject(failure);
    pending.clear();
  };
  child.stderr.on("data", chunk => {
    diagnostic = (diagnostic + chunk.toString("utf8")).slice(-8192);
  });
  const exited = new Promise(resolve => {
    child.once("error", error => {
      fail(error);
      resolve();
    });
    child.once("exit", (code, signal) => {
      fail(new Error(`BrowserExit ${code ?? signal}: ${diagnostic}`));
      resolve();
    });
  });
  child.stdio[4].on("data", chunk => {
    try {
      decoder.accept(chunk, message => {
        const entry = pending.get(message.id);
        if (!entry) {
          if (message.method === "Runtime.exceptionThrown") console.error(JSON.stringify(message.params));
          return;
        }
        pending.delete(message.id);
        if (message.error) entry.reject(new Error(JSON.stringify(message.error)));
        else entry.resolve(message.result);
      });
    } catch (error) {
      fail(error);
      child.kill("SIGKILL");
    }
  });
  child.stdio[3].on("error", fail);
  return {
    async call(method, params = {}, sessionId) {
      if (failure) throw failure;
      if (pending.size === PENDING_LIMIT) throw new Error("CdpPendingLimit");
      const id = ++serial;
      const body = JSON.stringify({ id, method, params, sessionId });
      if (Buffer.byteLength(body) > MESSAGE_LIMIT) throw new Error("CdpMessageLimit");
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject });
        child.stdio[3].write(body + "\0");
      });
    },
    async close() {
      child.kill("SIGKILL");
      await exited;
    },
  };
}
