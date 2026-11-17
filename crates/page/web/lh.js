// The page as a surface of lh: it tells the module what happened and does
// and paints what the module answers. What a key, a fold or a question
// means is the module's, which is the terminal client's own code; nothing
// here knows a message of the protocol.
const screen = document.getElementById("screen");
const probe = document.getElementById("probe");
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const started = Date.now();

// How long a stream may say nothing, its keep-alive included, before it is
// taken for dead: the host says something every 15 seconds.
const SILENCE_MS = 45_000;

let wasm;
let cell = { width: 8, height: 20 };
let size = { width: 80, height: 24 };
let stream = null;
let sending = Promise.resolve();
let timer = 0;
let over = false;

// A clock that counts from the page's start and goes on through a sleep.
const now = () => Date.now() - started;

// Tells the module what happened; `more` when the next is told at once, so
// that nothing is painted in between.
function tell(what, more = false) {
  if (over) return;

  const bytes = encoder.encode(JSON.stringify({ now_ms: now(), what, more }));
  const room = wasm.lh_room(bytes.length);
  new Uint8Array(wasm.memory.buffer, room, bytes.length).set(bytes);

  const said = wasm.lh_take(room, bytes.length);
  const length = new DataView(wasm.memory.buffer).getUint32(said, true);
  const text = decoder.decode(new Uint8Array(wasm.memory.buffer, said + 4, length));

  act(JSON.parse(text), more);
}

function act(answer, more) {
  if (answer.reload) return location.reload();
  if (answer.connect) connect();
  if (answer.send.length) send(answer.send);
  if (answer.copy != null) navigator.clipboard?.writeText(answer.copy).catch(() => {});
  if (answer.discard) keys.value = "";

  for (const text of answer.notify) notify(text);

  if (answer.quit) return leave();
  if (more) return;

  if (answer.session && location.hash.slice(1) !== answer.session) {
    history.replaceState(null, "", "#" + answer.session);
  }
  document.title = answer.title || "lh";
  paint(answer.rows, answer.caret);

  clearTimeout(timer);
  if (answer.due_ms != null) {
    timer = setTimeout(() => tell("due"), Math.max(0, answer.due_ms - now()));
  }
}

// The person left the client: the session goes on, and the page is still.
function leave() {
  over = true;
  clearTimeout(timer);
  stream?.abort.abort();
  paint([[["muted", "left: the session goes on. Load the page again to come back."]]], null);
}

function notify(text) {
  if (globalThis.Notification?.permission === "granted") new Notification("lh", { body: text });
}

// --- the owner: a stream down, and what is sent up in the order it was said

function name() {
  const bytes = crypto.getRandomValues(new Uint8Array(8));
  bytes[0] |= 1;

  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

async function connect() {
  stream?.abort.abort();

  const mine = (stream = { id: name(), abort: new AbortController(), open: false });
  let quiet = 0;
  const heard = () => {
    clearTimeout(quiet);
    quiet = setTimeout(() => mine.abort.abort(), SILENCE_MS);
  };

  try {
    const response = await fetch(`down/${mine.id}`, { signal: mine.abort.signal, cache: "no-store" });
    if (!response.ok) throw new Error((await response.text()) || `the host answered ${response.status}`);

    mine.open = true;
    heard();
    tell("stream");

    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let rest = "";

    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      heard();
      rest += value;

      // An event ends with an empty line; what begins with a colon is the
      // host's keep-alive.
      const events = rest.split("\n\n");
      rest = events.pop();
      const lines = events.filter((event) => event.startsWith("data: "));

      lines.forEach((event, at) => tell({ down: event.slice(6) }, at + 1 < lines.length));
    }
    throw new Error("the stream ended");
  } catch (error) {
    clearTimeout(quiet);
    if (stream !== mine) return;

    stream = null;
    tell({ lost: mine.open ? null : String(error.message || error) });
  }
}

// One request at a time, so lines arrive in the order they were said. A
// line that cannot be sent ends the stream: the module then comes back and
// says again what must not be lost.
function send(lines) {
  const mine = stream;

  sending = sending.then(async () => {
    if (!mine || stream !== mine) return;

    try {
      const response = await fetch(`up/${mine.id}`, { method: "POST", body: lines.join("\n") + "\n" });
      if (!response.ok) throw new Error();
    } catch {
      mine.abort.abort();
    }
  });
}

// --- the screen

function paint(rows, caret) {
  const lines = rows.map(([paper, spans]) => {
    const line = document.createElement("div");

    // A row on a ground of its own: the class paints the whole width.
    if (paper) line.className = paper;

    for (const [role, text] of spans) {
      const span = document.createElement("span");
      span.className = role;
      span.textContent = text;
      line.append(span);
    }
    return line;
  });

  mark.hidden = !caret;
  if (caret) {
    const at = `left: ${caret[1] * cell.width}px; top: ${caret[0] * cell.height}px`;
    mark.style.cssText = at;
    keys.style.cssText = at;
  }
  screen.replaceChildren(probe, ...lines, mark, keys);
}

function measure() {
  const box = probe.getBoundingClientRect();
  const view = globalThis.visualViewport;

  cell = { width: box.width / 10 || 8, height: box.height || 20 };

  return {
    width: Math.max(1, Math.floor((view?.width ?? innerWidth) / cell.width)),
    height: Math.max(1, Math.floor((view?.height ?? innerHeight) / cell.height)),
  };
}

function resized() {
  const next = measure();
  if (next.width === size.width && next.height === size.height) return;

  size = next;
  tell({ resize: size });
}

const mark = Object.assign(document.createElement("div"), { id: "caret", hidden: true });
const keys = Object.assign(document.createElement("textarea"), {
  id: "keys",
  autocapitalize: "off",
  autocomplete: "off",
  spellcheck: false,
});

// --- what the person does

const NAMED = {
  Enter: "enter",
  Tab: "tab",
  Backspace: "backspace",
  Delete: "delete",
  Escape: "esc",
  ArrowLeft: "left",
  ArrowRight: "right",
  ArrowUp: "up",
  ArrowDown: "down",
  Home: "home",
  End: "end",
  PageUp: "page_up",
  PageDown: "page_down",
};

const key = (code, held = {}) => tell({ key: { code, shift: false, alt: false, control: false, ...held } });

addEventListener("keydown", (event) => {
  // The browser's own keys, a text still being composed, and a paste,
  // which comes as one.
  if (event.metaKey || event.isComposing) return;
  if (event.ctrlKey && event.key === "v") return;

  let code = NAMED[event.key];

  // With Alt some keyboards give another character: the key is the letter.
  if (event.altKey && /^Key[A-Z]$/.test(event.code)) code = { char: event.code[3].toLowerCase() };
  else if (!code && [...event.key].length === 1) code = { char: event.key };

  if (!code) return;
  event.preventDefault();

  // A character already is what Shift made of it.
  const shift = event.shiftKey && typeof code === "string";
  key(code, { shift, alt: event.altKey, control: event.ctrlKey });
});

// A keyboard on glass names no keys: it edits the text field.
const EDITS = {
  insertLineBreak: "enter",
  insertParagraph: "enter",
  deleteContentBackward: "backspace",
  deleteContentForward: "delete",
};

keys.addEventListener("beforeinput", (event) => {
  if (event.isComposing) return;

  const edit = EDITS[event.inputType];
  if (edit) key(edit);
  else if (event.inputType === "insertText" && event.data) for (const char of event.data) key({ char });
  else return;

  event.preventDefault();
});

keys.addEventListener("compositionend", (event) => {
  for (const char of event.data) key({ char });
  keys.value = "";
});

addEventListener("paste", (event) => {
  event.preventDefault();
  tell({ paste: event.clipboardData.getData("text") });
});

const at = (event) => ({
  column: Math.max(0, Math.floor(event.clientX / cell.width)),
  row: Math.max(0, Math.floor(event.clientY / cell.height)),
});

screen.addEventListener("pointerdown", (event) => {
  keys.focus({ preventScroll: true });
  if (event.button === 0) tell({ mouse: { kind: "press", ...at(event) } });
  event.preventDefault();
});

// A wheel or a finger moves the history a row for each row's height.
let rolled = 0;

function roll(by, event) {
  rolled += by;

  for (; Math.abs(rolled) >= cell.height; rolled -= Math.sign(rolled) * cell.height) {
    tell({ mouse: { kind: rolled < 0 ? "wheel_up" : "wheel_down", ...at(event) } });
  }
}

screen.addEventListener("wheel", (event) => roll(event.deltaY, event), { passive: true });

let finger = null;

screen.addEventListener("touchstart", (event) => (finger = event.touches[0].clientY), { passive: true });
screen.addEventListener(
  "touchmove",
  (event) => {
    const y = event.touches[0].clientY;

    roll(finger - y, event.touches[0]);
    finger = y;
  },
  { passive: true },
);

const looked = () => tell({ focused: !document.hidden && document.hasFocus() });

addEventListener("focus", looked);
addEventListener("blur", looked);
document.addEventListener("visibilitychange", looked);
addEventListener("hashchange", () => location.reload());
addEventListener("resize", resized);
globalThis.visualViewport?.addEventListener("resize", resized);

// --- the start

try {
  const module = await WebAssembly.instantiateStreaming(fetch("lh.wasm"), {});
  wasm = module.instance.exports;
  size = measure();

  tell({
    begin: {
      client: name(),
      session: location.hash.slice(1) || null,
      border: document.documentElement.dataset.border.split(" ").filter(Boolean),
      width: size.width,
      height: size.height,
      started_unix_ms: started,
      utc_offset_seconds: -new Date().getTimezoneOffset() * 60,
    },
  });
  keys.focus({ preventScroll: true });
} catch (error) {
  paint([[["fault", `the page could not start: ${error.message || error}`]]], null);
}
