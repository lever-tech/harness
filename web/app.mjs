// The page's controller: one core in WebAssembly, one authorized stream, one
// dispatch and one poll per frame. The core owns every word, the transcript,
// the prompt, the picker and the approval; this file owns the page's own
// elements and nothing else. No framework, no build step, no host I/O.
import { Transcript } from "./document.mjs";
import { Composer } from "./composer.mjs";
import { byteLength } from "./composer.mjs";
import { load } from "./lh.mjs";
import * as transport from "./transport.mjs";

/** How often the page ticks while a turn runs, and while it is idle. */
const BUSY_MS = 16;
const IDLE_MS = 120;
/** The window this page keeps: a page holds less than a terminal. */
const WINDOW = 1024 * 1024;
/** Keys and their core names, as a page spells them. */
const SPECIAL = {
  Enter: "enter",
  Escape: "esc",
  Tab: "tab",
  ArrowUp: "up",
  ArrowDown: "down",
  ArrowLeft: "left",
  ArrowRight: "right",
  Home: "home",
  End: "end",
  Backspace: "backspace",
  Delete: "delete",
  PageUp: "page_up",
  PageDown: "page_down",
};

/**
 * The three answers an approval's buttons send. The core names a hit the way
 * its scene does, in one word per kind: an approval answered in any other
 * spelling reaches no question at all.
 */
export const HITS = { allow: "AnswerYes", deny: "AnswerNo", cancel: "Cancel" };

/** A session page the authority may send this tab to: one or more segments,
 * a trailing slash, and nothing else. */
export const SESSION_PAGE = /^\/s\/(?:[A-Za-z0-9_-][A-Za-z0-9_.-]*\/)*[A-Za-z0-9_-][A-Za-z0-9_.-]*\/?$/;

/**
 * Where a `/prompt` reply sends the tab: another session's page, or the same
 * page again, and nothing else. A reply that names anything else moves no tab.
 */
export function target(answer) {
  if (answer?.reload === true) return { reload: true };
  const navigate = typeof answer?.navigate === "string" ? answer.navigate : "";
  // A page file is no session: the tab goes to the session's own page.
  if (!SESSION_PAGE.test(navigate) || /\/app\.html\/?$/.test(navigate)) return null;
  return { navigate };
}

/** The styles a status token or a run can take, as a class name. */
const classOf = (name) => `lh-${String(name ?? "plain").replace(/[^a-z_]/g, "")}`;

/** A plain sentence from anything a page may throw. */
function plain(error) {
  const text = error && typeof error.message === "string" ? error.message : String(error ?? "");
  return text.split("\n")[0].slice(0, 200) || "the page failed";
}

/**
 * Mount the page at `options.root` (or `#lh`) and drive one core. Returns a
 * `stop` function; a stopped page holds no timer, no stream and no core.
 */
export async function start(options = {}) {
  const document = options.document ?? globalThis.document;
  const wire = options.wire ?? transport;
  const media = (query) =>
    (options.matchMedia ?? win?.matchMedia?.bind(win) ?? globalThis.matchMedia?.bind(globalThis))?.(query);
  const win = options.window ?? globalThis.window;
  const storage = options.storage ?? safeStorage(win);
  const root = options.root ?? document.querySelector?.("#lh") ?? document.body;
  const fetch = options.fetch ?? globalThis.fetch;
  const meta = (name) => document.querySelector?.(`meta[name="${name}"]`)?.getAttribute?.("content") ?? "";

  const page = shell(document, root, {
    program: meta("lh-program"),
    title: meta("lh-title"),
    version: meta("lh-version"),
  });

  let base = "";
  let guest = null;
  let transcript = null;
  let composer = null;
  let controller = null;
  let stopped = false;
  let timer = 0;
  let paused = false;
  let lastGen = -1;
  let lastLive = -1;
  let approvalId = null;
  // The cursor lives with this document: a fresh page reads the session from
  // the start, where the authority answers with a snapshot, and only a
  // reconnect inside this page resumes where it left off.
  let cursor = "0";
  let wasBusy = null;
  let wasConnection = null;
  let wasMessage = null;

  const announce = (text) => {
    if (!text) return;
    page.announce.textContent = "";
    page.announce.textContent = text;
  };

  /** One command the core asked for, as the authority speaks it. */
  const run = async (cmd) => {
    const identity = { incarnation: cmd.incarnation, run: cmd.run ?? null, seen: cmd.seen };
    // A `/new` or `/session` reply names the page the tab goes to; the page
    // follows only a session's own, and never a URL it was handed blind.
    const moved = (answer) => {
      const where = target(answer);
      if (!where) return;
      if (where.reload) win?.location?.reload?.();
      else win?.location?.assign?.(where.navigate);
    };
    switch (cmd.type) {
      case "submit":
        moved(await wire.prompt(base, cmd.text, identity));
        return true;
      case "command":
        moved(await wire.prompt(base, `/${cmd.command.name}${cmd.command.arg ? ` ${cmd.command.arg}` : ""}`, identity));
        return true;
      case "answer":
        await wire.answer(base, {
          incarnation: cmd.incarnation,
          run: cmd.run,
          id: cmd.question,
          choice: cmd.choice,
        });
        return true;
      case "cancel":
        await wire.cancel(base, { incarnation: cmd.incarnation, run: cmd.run });
        return true;
      default:
        // A page runs no editor, no pager, no timer and no clipboard command.
        return false;
    }
  };

  /** Dispatch one message and run what it asked for: whether a command
   * failed, and whether the core took the prompt. */
  const tell = async (message) => {
    if (!guest) return { failed: false, submitted: false };
    let failed = false;
    let submitted = false;
    try {
      guest.dispatch(message);
    } catch (error) {
      announce(plain(error));
      return { failed: true, submitted: false };
    }
    for (const cmd of guest.commands()) {
      if (cmd.type === "submit" || cmd.type === "command") submitted = true;
      try {
        await run(cmd);
      } catch (error) {
        failed = true;
        announce(`not sent: ${plain(error)}`);
      }
    }
    return { failed, submitted };
  };

  const follow = () => {
    if (transcript) transcript.follow = true;
    page.latest();
  };

  /** One poll of each: the rows that follow, then the chrome. */
  const paint = () => {
    if (!guest || stopped) return;
    const doc = guest.doc();
    if (doc.gen !== lastGen) {
      lastGen = doc.gen;
      transcript.reset();
      lastLive = -1;
    }
    transcript.update(doc.rows, doc.window_first);
    transcript.setEarlier(doc.earlier);
    if (doc.live && doc.live_gen !== lastLive) {
      lastLive = doc.live_gen;
      transcript.setLive(doc.live);
    }
    const state = guest.state();
    chrome(state);
  };

  /** The page's chrome, from the core's state packet. */
  const chrome = (state) => {
    page.banner(state);
    page.tokens(state, { cancel });
    page.picker(state, (index, take) => {
      tell({ type: "choose", index, take }).then(paint);
    });
    page.approval(state, {
      allow: () => tell({ type: "hit", kind: HITS.allow }).then(paint),
      deny: () => tell({ type: "hit", kind: HITS.deny }).then(paint),
      cancel: () => tell({ type: "hit", kind: HITS.cancel }).then(paint),
    });
    const approval = state.approval?.id ?? null;
    if (approval !== approvalId) {
      const before = approvalId;
      approvalId = approval;
      // A question that appears takes the focus when the draft is empty, and
      // gives it back to the composer when it closes.
      const draft = String(composer.field.value ?? "");
      if (approval !== null) {
        announce("a call waits for your answer");
        if (!draft.trim() && fine) page.focusApproval();
      } else if (before !== null && !draft.trim()) {
        page.focusComposer();
      }
    }
    const busy = state.turn?.busy === true;
    const connection = state.connection !== false;
    const message = String(state.message ?? "");
    // Only news reaches a reader: the core's own sentence when it says
    // something new, the end of a turn, and the stream coming or going.
    if (wasMessage !== null && message && message !== wasMessage) announce(message);
    else if (wasBusy === true && !busy) announce("turn finished");
    if (wasConnection !== null && connection !== wasConnection) {
      announce(connection ? "connected" : "reconnecting\u2026");
    }
    wasBusy = busy;
    wasConnection = connection;
    wasMessage = message;
    if (state.title && document.title !== state.title) document.title = state.title;
    if (state.session?.colors) colors(document, state.session.colors);
    // The draft crosses one way: the core says it, the field shows it. A
    // steady packet carries no draft, and `sync` leaves the field alone.
    // The core sends the draft when it changed, and only then: a steady poll
    // carries none, and touches neither text nor caret.
    if (state.prompt?.changed && typeof state.prompt.text === "string") {
      composer.sync(state.prompt.text, state.prompt.cursor);
    }
    // A page with no stream to post to cannot send, and says so.
    const armed = Boolean(state.identity?.incarnation) && connection;
    page.send.disabled = !armed;
    page.send.setAttribute?.("aria-disabled", String(!armed));
  };

  // The one loop: a tick, then the dispatch it asked for, then one poll of
  // each, so the state describes the frame that was just drawn.
  const step = () => {
    if (stopped || paused) return;
    timer = 0;
    tell({ type: "tick", now_ms: Date.now() })
      .then(paint)
      .finally(() => {
        if (stopped || paused) return;
        const wait = page.busy() ? BUSY_MS : IDLE_MS;
        timer = setTimeout(step, wait);
      });
  };

  const edited = (change) => tell({ type: "edit", start: change.start, end: change.end, text: change.text });
  const keyed = (key) => tell({ type: "input", at_ms: Date.now(), input: { key } }).then(paint);

  const key = (event) => {
    const code = SPECIAL[event.key] ?? (/^[a-zA-Z0-9]$/.test(event.key) ? { char: event.key } : null);
    if (!code) return false;
    const payload = { key: { code } };
    if (event.ctrlKey && !event.metaKey && !event.altKey) payload.key.control = true;
    if (event.shiftKey && !event.ctrlKey && !event.altKey) payload.key.shift = true;
    if (event.altKey && !event.ctrlKey && !event.metaKey) payload.key.alt = true;
    // Tab is the browser's unless a list is open or a completion applies.
    if (event.key === "Tab" && !page.completes()) return false;
    keyed(payload.key);
    return true;
  };

  const send = async () => {
    const text = composer.field.value ?? "";
    if (!text.trim()) {
      // An empty send is the core's own: it cancels a running turn.
      await keyed({ code: "enter" });
      return;
    }
    const before = text;
    const { failed, submitted } = await tell({ type: "input", at_ms: Date.now(), input: { key: { code: "enter" } } });
    follow();
    if (!failed && submitted && composer.field.value === before) {
      // The core took the draft and cleared its own prompt. The page must
      // empty the field here too: a send and its edit can both happen between
      // two polls, so the state packet may see no net change to report. A
      // malformed `/` line emits no command, keeps its text, and stays put.
      composer.sync("", 0);
    }
    if (failed) {
      // The core cleared its prompt to send it, and the send failed: one edit
      // puts the draft back where the field already has it, so the next Enter
      // sends it again instead of cancelling an empty turn.
      await tell({ type: "edit", start: 0, end: 0, text: before });
      composer.sync(before, byteLength(before));
      announce("not sent");
    }
    paint();
  };

  const escape = () => {
    const state = guest?.state();
    if (state?.pick) {
      keyed({ code: "esc" });
      return;
    }
    // A waiting call has its own buttons. Esc is not a third, unlabelled
    // answer: it moves the reader to the newest row and nothing else.
    if (state?.approval) {
      follow();
      return;
    }
    follow();
    keyed({ code: "esc" });
  };

  const cancel = () => keyed({ code: { char: "c" }, control: true });

  // The core asks the host which snippet a `$word` names, and this host
  // answers no such request: the page claims no `$` completion, and Tab in
  // `$word` stays the browser's.
  composer = new Composer(page.field, {
    onChange: edited,
    onSend: send,
    onKey: (message) => {
      if (message.paste) {
        tell({ type: "input", at_ms: Date.now(), input: { paste: message.paste } }).then(paint);
        return true;
      }
      if (message.capture) return page.completes();
      return keyed(message.key);
    },
    onEscape: escape,
    onCancel: cancel,
  });

  /** The stream, from the cursor this tab kept. */
  const open = (signal) => {
    wire
      .stream({
        from: cursor,
        signal,
        onEvent: (event) => {
          tell({ type: "authority", event }).then(paint);
        },
        onOpen: () => tell({ type: "transport", connected: true }).then(paint),
        onLost: () => tell({ type: "transport", connected: false }),
        onCursor: (id) => {
          cursor = id;
        },
      })
      .catch(() => {});
  };

  const startStream = () => {
    controller?.abort?.();
    controller = new AbortController();
    open(controller.signal);
  };

  try {
    base = wire.session(options.location ?? globalThis.location, {
      document,
      history: options.history ?? globalThis.history,
      storage,
      fetch,
    }).base;
  } catch (error) {
    page.fail(plain(error));
    return () => {};
  }
  try {
    const source = options.core ? null : (options.wasm ?? (await wasmSource(fetch)));
    guest =
      options.core ??
      (await load(source, {
        width: 80,
        height: 24,
        window: WINDOW,
        // The id is the URL's: the rest arrives with the first state packet,
        // authenticated, so a public shell names no session.
        meta: { id: pathId(options.location ?? globalThis.location) },
        program: { name: meta("lh-program"), title: meta("lh-title"), version: meta("lh-version") },
      }));
  } catch (error) {
    page.fail(`this build serves no working core: ${plain(error)}`);
    return () => {};
  }

  transcript = new Transcript(document, {
    root: page.transcript,
    onArtifact: async (name) => {
      try {
        const response = await wire.request(`${base}/artifact/${encodeURIComponent(name)}`);
        if (!response.ok) throw new Error("the artifact was refused");
        const blob = await response.blob();
        const url = URL.createObjectURL(blob);
        const link = document.createElement("a");
        link.href = url;
        link.download = String(name);
        link.click?.();
        // The reader's own download may still be starting: free the copy
        // after it, never in the same tick that started it.
        setTimeout(() => URL.revokeObjectURL?.(url), 30_000);
      } catch (error) {
        announce(plain(error));
      }
    },
    onCopy: async (text) => {
      try {
        await (options.clipboard ?? globalThis.navigator?.clipboard)?.writeText?.(text);
        announce(`${text.length} characters copied`);
      } catch (error) {
        announce(`not copied: ${plain(error)}`);
      }
    },
  });

  // One subscription keeps the transcript from being replaced wholesale: the
  // page follows the newest row until the reader scrolls away.
  page.onScroll(() => {
    transcript.follow = transcript.stuck();
    page.chip(transcript.follow);
  });

  page.send.addEventListener?.("click", () => send());
  page.chipButton.addEventListener?.("click", () => follow());
  page.skip.addEventListener?.("click", (event) => {
    event.preventDefault?.();
    page.field.focus?.();
  });

  // A tab in the back/forward cache keeps its core and its document: the
  // stream and the tick pause, and a restored page starts them again.
  const onHide = () => pause();
  const onShow = (event) => {
    if (event?.persisted) resume();
  };
  // A tab that is hidden is not a reader: stop its tick and its stream, and
  // start them again when it is on screen. `pagehide` covers the same ground
  // for a page that is about to leave.
  const onVisibility = () => {
    if (document.visibilityState === "hidden") pause();
    else if (paused) resume();
  };
  win?.addEventListener?.("pagehide", onHide);
  win?.addEventListener?.("pageshow", onShow);
  document.addEventListener?.("visibilitychange", onVisibility);
  const onKeydown = (event) => {
    if (event.key !== "Escape" || document.activeElement === page.field) return;
    if (page.completes()) {
      event.preventDefault?.();
      key(event);
      return;
    }
    // A selection in the document is the browser's: Esc puts it away, and
    // the reader is back at the newest row, where the page follows again.
    document.getSelection?.()?.removeAllRanges?.();
    event.preventDefault?.();
    follow();
  };
  document.addEventListener?.("keydown", onKeydown);

  /** Stop reading: no stream, no tick, and nothing forgotten. */
  function pause() {
    if (stopped) return;
    paused = true;
    if (timer) clearTimeout(timer);
    timer = 0;
    controller?.abort?.();
    controller = null;
  }

  /** Start the stream, the tick and one paint. */
  function resume() {
    if (!guest || stopped) return;
    paused = false;
    startStream();
    if (!timer) step();
    paint();
  }

  function stop() {
    if (stopped) return;
    stopped = true;
    paused = true;
    if (timer) clearTimeout(timer);
    timer = 0;
    controller?.abort?.();
    controller = null;
    guest?.dispose?.();
    guest = null;
    win?.removeEventListener?.("pagehide", onHide);
    win?.removeEventListener?.("pageshow", onShow);
    document.removeEventListener?.("keydown", onKeydown);
    document.removeEventListener?.("visibilitychange", onVisibility);
  }

  // Loading shows the facts a page already has and one line that says so,
  // and the first paint of the core's own state replaces them.
  // A finger is not asked for a keyboard it did not call for, and a pointer
  // that cannot hover is not sent a focus jump either.
  const coarse = media("(pointer: coarse)")?.matches === true;
  const fine = media("(pointer: fine)")?.matches === true;
  const visible = document.visibilityState !== "hidden";
  page.connecting();
  resume();
  paint();
  // A reader joins the session where it is now, not where it began.
  follow();
  // A reader who has not touched anything is at the draft: the composer takes
  // the focus. A tab that is not on screen takes nothing.
  const untouched = !document.activeElement || document.activeElement === document.body;
  if (!coarse && visible && untouched && !page.hasApproval && (composer.field.value ?? "") === "") {
    composer.field.focus?.({ preventScroll: true });
  }
  return stop;
}

/** The session id the page is served under, from `/s/ID/`. An id may hold
 * a parent: `/s/parent/child/` and `/s/parent/child/app.html` both name
 * `parent/child`, which is what the authority's snapshot confirms. */
export function pathId(location) {
  const parts = String(location?.pathname ?? "").split("/").filter(Boolean);
  if (parts[0] !== "s" || parts.length < 2) return "";
  const end = parts.at(-1) === "app.html" ? -1 : parts.length;
  const id = parts.slice(1, end);
  return id.length ? id.join("/") : "";
}

/** The module bytes, from the origin, once. */
async function wasmSource(fetch) {
  const response = await fetch("/lh.wasm", { cache: "no-store", credentials: "same-origin" });
  if (!response.ok) throw new Error("the core is missing from this build");
  return response.arrayBuffer();
}

function safeStorage(win) {
  try {
    return win?.sessionStorage ?? null;
  } catch (error) {
    return null;
  }
}

/** A `#rrggbb` value, or nothing: a session's colour is never a guess. */
export function hex(value) {
  const text = String(value ?? "").trim();
  return /^#[0-9a-fA-F]{6}$/.test(text) ? text.toLowerCase() : null;
}

/** Relative luminance per WCAG 2.1, and the ratio between two colours. */
export function luminance(hex) {
  const value = String(hex).replace("#", "");
  const parts = [0, 2, 4].map((at) => parseInt(value.slice(at, at + 2), 16) / 255);
  const [r, g, b] = parts.map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}
export function contrast(a, b) {
  const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (light + 0.05) / (dark + 0.05);
}

/** `from` mixed toward `to` by `part` of the way, as `#rrggbb`. */
export function mix(from, to, part) {
  const read = (value) => [0, 2, 4].map((at) => parseInt(String(value).slice(at + 1, at + 3), 16));
  const [a, b] = [read(from), read(to)];
  const channels = a.map((channel, index) => Math.round(channel + (b[index] - channel) * part));
  return `#${channels.map((channel) => Math.max(0, Math.min(255, channel)).toString(16).padStart(2, "0")).join("")}`;
}

/**
 * The session's accent, made readable on the page's background: the token is
 * mixed toward white or black, a tenth at a time, until text drawn in it
 * passes 4.5:1. A colour that already passes is handed back unchanged.
 */
export function readable(accent, background = "#14161a") {
  const start = hex(accent);
  if (!start) return null;
  const bg = hex(background) ?? "#14161a";
  const toward = luminance(bg) > 0.5 ? "#000000" : "#ffffff";
  for (let step = 0; step <= 10; step += 1) {
    const mixed = mix(start, toward, step / 10);
    if (contrast(mixed, bg) >= 4.5) return mixed;
  }
  return mix(start, toward, 1);
}

/**
 * The page's own colours. The session's accent paints lines and bands as it
 * is, and the words it paints take a readable version of it; the theme keeps
 * every other colour it promises.
 */
export function colors(document, session) {
  const style = document.documentElement?.style;
  if (!style?.setProperty) return;
  const set = (name, value) => {
    if (value) style.setProperty(`--lh-${name}`, value);
    else style.removeProperty?.(`--lh-${name}`);
  };
  const computed = () => {
    try {
      return getComputedStyle(document.documentElement).getPropertyValue("--lh-bg");
    } catch (error) {
      return "";
    }
  };
  const accent = hex(session?.accent);
  const background = hex(session?.background) ?? hex(computed()) ?? "#14161a";
  set("accent", accent);
  set("accent-text", readable(accent, background));
  set("foreground", hex(session?.foreground));
  set("secondary", hex(session?.secondary));
  set("background", hex(session?.background));
}

/** The page's elements, once, and the chrome that reads the state packet. */
function shell(document, root, facts) {
  const el = (tag, className, text) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  };
  root.replaceChildren?.();

  const skip = el("a", "lh-skip", "skip to composer");
  skip.href = "#lh-composer";
  const main = el("main", "lh-main");
  main.id = "lh-main";
  const banner = el("header", "lh-banner");
  const transcript = el("div", "lh-transcript");
  transcript.id = "lh-transcript";
  transcript.setAttribute?.("role", "log");
  transcript.setAttribute?.("aria-live", "off");
  transcript.setAttribute?.("aria-relevant", "additions");
  transcript.setAttribute?.("aria-label", "transcript");
  // The transcript scrolls itself: a reader on a keyboard needs it to be a
  // stop, or the arrow keys belong to the page. The banner is its first
  // block, so it scrolls away with the session it names.
  transcript.tabIndex = 0;
  transcript.append(banner);
  main.append(transcript);

  const foot = el("footer", "lh-foot");
  const approval = el("section", "lh-approval");
  approval.id = "lh-approval";
  approval.setAttribute?.("aria-labelledby", "lh-approval-q");
  approval.hidden = true;
  const picker = el("div", "lh-picker");
  picker.id = "lh-picker";
  picker.hidden = true;
  const promptRow = el("div", "lh-prompt");
  const label = el("label", "lh-hint", "message");
  label.setAttribute?.("for", "lh-composer");
  label.hidden = true;
  const field = el("textarea", "lh-field");
  field.id = "lh-composer";
  field.rows = 1;
  field.setAttribute?.("autocomplete", "off");
  field.setAttribute?.("autocapitalize", "off");
  field.setAttribute?.("spellcheck", "false");
  // The hint is there for the sighted reader and for the skip link; the field
  // names itself for a reader that never sees it.
  field.setAttribute?.("aria-label", "message");
  field.setAttribute?.("aria-haspopup", "listbox");
  field.setAttribute?.("aria-expanded", "false");
  const send = el("button", "lh-send", "send");
  send.type = "button";
  promptRow.append(label, field, send);
  const status = el("div", "lh-status");
  status.id = "lh-status";
  const chip = el("button", "lh-chip", "\u2193 latest");
  chip.type = "button";
  chip.hidden = true;
  foot.append(approval, picker, promptRow, status, chip);
  const announce = el("p", "lh-announce", "");
  announce.setAttribute?.("role", "status");
  announce.setAttribute?.("aria-live", "polite");
  announce.setAttribute?.("aria-atomic", "true");
  // The composer's row is the page's footer, beside the document rather than
  // a part of it: `contentinfo` belongs to the page.
  root.append(skip, main, foot, announce);

  let was = "";
  // What each part of the chrome last drew: a poll that says the same thing
  // builds nothing, so a reader's focus, caret and selection stay put.
  let shown = { tokens: null, picker: null, approval: null };
  // Whether a question waits: the composer takes the focus only when none is.
  const page = {
    skip,
    main,
    banner,
    transcript,
    approval,
    picker,
    field,
    send,
    status,
    chipButton: chip,
    announce,
    busy: () => page.working === true,
    working: false,
    hasApproval: false,
    allow: null,
    completes: () => page.hasPick === true,
    latest,
    onScroll(handler) {
      transcript.addEventListener?.("scroll", handler, { passive: true });
    },
    /** The facts a page already has, before the core says anything. */
    connecting() {
      banner.replaceChildren(
        el("p", "lh-program", `${facts.title || facts.program || "lh"} ${facts.version || ""}`.trim()),
        el("p", "lh-note", "connecting\u2026"),
      );
      page.status.replaceChildren(el("span", "lh-secondary", "connecting\u2026"));
    },
    fail(text) {
      banner.replaceChildren(el("p", "lh-program", `${facts.title || "lh"}`));
      page.status.replaceChildren(el("span", "lh-accent", String(text)));
      field.disabled = true;
      send.disabled = true;
    },
    banner(state) {
      const session = state.session ?? {};
      const name = session.name || session.id || "";
      const head = session.head ? [session.head] : [];
      const auto = session.auto ? ["auto"] : [];
      const rows = [
        el("h1", "lh-name", name || session.program || "lh"),
        el("p", "lh-program", `${session.title || session.program || "lh"} ${session.version || ""}`.trim()),
        el("p", "lh-facts", [head.concat(auto).join(" \u00b7 "), session.environment].filter(Boolean).join(" \u00b7 ")),
      ];
      const key = rows.map((row) => row.textContent).join("\u0000");
      if (key !== was) {
        was = key;
        banner.replaceChildren(...rows);
      }
    },
    tokens(state, act) {
      page.working = state.turn?.busy === true;
      page.hasPick = Boolean(state.pick);
      const width = document.documentElement?.clientWidth ?? 1024;
      const busy = state.turn?.busy === true;
      const phase = busy ? `${state.turn.phase ?? "working"} ${clock(state.turn.elapsed_ms)}` : "";
      const live = state.connection === false ? "reconnecting" : "";
      // The core's own order, and its own words: the phase first, then what
      // the session is, and one word for a stream that is not there.
      const tokens = [];
      if (phase) tokens.push({ text: phase, style: "secondary", action: null, rank: 0 });
      for (const token of state.status ?? []) {
        // The terminal can interrupt a run and send the queue; a page has no
        // such command, so it does not advertise one.
        if (token.action === "send_now") continue;
        if (String(token.text ?? "").trim()) tokens.push(token);
      }
      const used = usage(state.usage);
      if (used) tokens.push({ text: used, style: "secondary", action: null, rank: 5 });
      // The core names a stream it lost itself; one word for it is enough.
      const said = tokens.some((token) => /reconnect|connect/i.test(String(token.text ?? "")));
      if (live && !said) tokens.push({ text: live, style: "warn", action: null, rank: 9 });
      // A narrow line gives up its lowest-ranked words first, as a terminal
      // does: the phase and a failure stay, a key hint goes.
      const shownTokens = tokens.slice();
      while (shownTokens.length > 1) {
        const used = shownTokens.reduce((sum, token) => sum + String(token.text ?? "").length + 3, 0) - 3;
        if (used <= Math.max(8, Math.floor(width / 8))) break;
        let drop = 0;
        for (let at = 1; at < shownTokens.length; at += 1) {
          if ((shownTokens[at].rank ?? 0) > (shownTokens[drop].rank ?? 0)) drop = at;
        }
        if ((shownTokens[drop].rank ?? 0) === 0) break;
        shownTokens.splice(drop, 1);
      }
      const key = JSON.stringify(shownTokens.map((token) => [token.text, token.style, token.action, token.rank]));
      if (key === shown.tokens) return;
      shown.tokens = key;
      const nodes = [];
      shownTokens.forEach((token, index) => {
        if (index > 0) nodes.push(el("span", "lh-sep", "\u00b7"));
        if (token.action === "cancel") {
          const button = el("button", `lh-token lh-cancel-token ${classOf(token.style)}`, String(token.text));
          button.type = "button";
          button.addEventListener?.("click", () => act?.cancel?.());
          nodes.push(button);
        } else {
          nodes.push(el("span", `lh-token ${classOf(token.style)}`, String(token.text)));
        }
      });
      status.replaceChildren(...nodes);
    },
    picker(state, choose) {
      const pick = state.pick;
      if (!pick) {
        const had = picker.contains?.(document.activeElement) === true;
        field.setAttribute?.("aria-expanded", "false");
        field.removeAttribute?.("aria-activedescendant");
        if (shown.picker === "") return;
        shown.picker = "";
        picker.hidden = true;
        picker.replaceChildren();
        // A list that closes while it holds the focus gives it back to the
        // draft, rather than leaving a keyboard reader on the body.
        if (had) field.focus?.({ preventScroll: true });
        return;
      }
      // The list is redrawn only when it says something else, and the row the
      // reader was on keeps the focus when it is.
      const key = JSON.stringify([
        pick.head,
        pick.first,
        pick.selected,
        pick.matches,
        (pick.items ?? []).map((item) => [item.label, item.detail]),
      ]);
      if (key === shown.picker) return;
      const had = picker.contains?.(document.activeElement) === true;
      shown.picker = key;
      picker.hidden = false;
      const head = el("p", "lh-pick-head", String(pick.head ?? ""));
      // A list the keyboard walks: the list itself holds the focus, and
      // `aria-activedescendant` says which row it is on.
      const list = el("div", "lh-pick-list");
      list.id = "lh-pick";
      list.tabIndex = -1;
      list.setAttribute?.("role", "listbox");
      list.setAttribute?.("aria-label", String(pick.head ?? "choices"));
      const options = [];
      (pick.items ?? []).forEach((item, index) => {
        const at = (pick.first ?? 0) + index;
        const row = el("div", "lh-pick-item lh-pick-button");
        row.setAttribute?.("role", "option");
        row.id = `lh-pick-${at}`;
        row.tabIndex = -1;
        row.setAttribute?.("aria-selected", String(at === pick.selected));
        if (at === pick.selected) row.classList?.add?.("lh-current");
        row.append(
          el("span", "lh-pick-label", String(item.label ?? "")),
          el("span", "lh-pick-detail", String(item.detail ?? "")),
        );
        // A pointer chooses the row it lands on and takes it: a click is an
        // answer, not a selection to confirm.
        row.addEventListener?.("click", () => choose(at, true));
        options.push(row);
        list.append(row);
      });
      const current = options[(pick.selected ?? 0) - (pick.first ?? 0)];
      field.setAttribute?.("aria-expanded", "true");
      if (current) field.setAttribute?.("aria-activedescendant", current.id);
      else field.removeAttribute?.("aria-activedescendant");
      const count = el("p", "lh-pick-count", pick.matches ? `${(pick.selected ?? 0) + 1}/${pick.matches}` : "0/0");
      picker.replaceChildren(head, list, count);
      if (had) list.focus?.();
    },
    approval(state, act) {
      const approvalState = state.approval;
      if (!approvalState) {
        if (shown.approval === "") return;
        shown.approval = "";
        shown.approvalId = null;
        page.hasApproval = false;
        approval.hidden = true;
        approval.replaceChildren();
        return;
      }
      // An approval for another run is one this view may no longer answer:
      // it stays on screen, marked as out of reach.
      const stale = state.identity?.run !== approvalState.run;
      const key = JSON.stringify([approvalState.id, approvalState.run, approvalState.further, approvalState.lines, stale]);
      const fresh = approvalState.id !== shown.approvalId;
      shown.approvalId = approvalState.id;
      if (key === shown.approval) return;
      shown.approval = key;
      approval.hidden = false;
      const lines = (approvalState.lines ?? []).map((line) => {
        const pre = el("pre");
        pre.append(...line.map((run) => {
          const span = el("span", classOf(run.s), String(run.t ?? ""));
          return span;
        }));
        return pre;
      });
      const title = el("p", "lh-approval-q", "a call waits for your answer");
      title.id = "lh-approval-q";
      const further = approvalState.further ? el("p", "lh-note", `and ${approvalState.further} more waiting`) : null;
      const buttons = el("div", "lh-approval-buttons");
      for (const [label, action, className] of [
        ["allow", act.allow, "lh-allow"],
        ["skip this call", act.deny, "lh-deny"],
        ["cancel turn", act.cancel, "lh-cancel"],
      ]) {
        const button = el("button", `lh-button ${className}`, label);
        button.type = "button";
        if (stale) button.setAttribute?.("aria-disabled", "true");
        button.addEventListener?.("click", () => {
          if (!stale) action();
        });
        buttons.append(button);
      }
      approval.replaceChildren(title, ...lines, buttons);
      if (further) approval.append(further);
      page.allow = buttons.childNodes?.[0] ?? null;
      page.hasApproval = true;
    },
    /** The answer a reader acts on: the first button of the question. */
    focusApproval() {
      (page.allow ?? approval).focus?.();
    },
    /** The draft, once the question it stood beside is gone. */
    focusComposer() {
      field.focus?.({ preventScroll: true });
    },
  };
  /** Show or hide the way back to the newest row. */
  page.chip = (stuck) => {
    chip.hidden = stuck === true;
  };
  function latest() {
    transcript.scrollTop = transcript.scrollHeight;
    chip.hidden = true;
  }
  return page;
}

/** A token count in the words a status line uses: `840`, `1.2k`, `3.4M`. */
export function count(n) {
  const value = Math.max(0, Math.round(Number(n ?? 0)));
  if (value < 1000) return String(value);
  if (value < 1_000_000) return `${(value / 1000).toFixed(1)}k`;
  return `${(value / 1_000_000).toFixed(1)}M`;
}

/** What the session has spent: the turn's tokens and the whole session's,
 * when either is known. Nothing is said about a session that spent nothing. */
export function usage(totals) {
  const turn = Number(totals?.turn ?? 0);
  const total = Number(totals?.total ?? 0);
  if (turn <= 0 && total <= 0) return "";
  const parts = [];
  if (turn > 0) parts.push(`${count(turn)} turn`);
  if (total > 0) parts.push(`${count(total)} total`);
  return parts.join(" \u00b7 ");
}

/** A duration as the core's own words would say it. */
export function clock(ms) {
  const seconds = Math.max(0, Math.floor(Number(ms ?? 0) / 1000));
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m${String(seconds % 60).padStart(2, "0")}s`;
  return `${Math.floor(seconds / 3600)}h${String(Math.floor(seconds / 60) % 60).padStart(2, "0")}m`;
}

// The shell has no inline script to call `start`, so the page starts itself.
// A host that mounts its own root calls `start` and never reaches this: a
// document with no `#lh` is not a page.
const booted = globalThis.document?.querySelector?.("#lh") ?? null;
if (booted) {
  start({ root: booted }).catch((error) => {
    const line = globalThis.document?.createElement?.("p");
    if (line) {
      line.textContent = plain(error);
      booted.append(line);
    }
  });
}
