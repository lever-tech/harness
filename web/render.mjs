// The browser's paint of a decoded `Scene`: one fixed monospace grid, one
// span per semantic style, a real button per hit, and a caret. This module
// owns no colors and no layout: `render.css` names the classes it emits.
// Every write is `textContent` or an attribute; no markup is ever parsed.

const STYLE_CLASS = {
  plain: "lh-plain",
  user: "lh-user",
  secondary: "lh-secondary",
  accent: "lh-accent",
  name: "lh-name",
  bold: "lh-bold",
  italic: "lh-italic",
  bold_italic: "lh-bold-italic",
  link: "lh-link",
  code: "lh-code",
  badge: "lh-badge",
};
const BLOCK = new Set(["none", "banner", "user", "reply", "call", "output", "note", "input", "status"]);
const FILL_CLASS = { user: "lh-fill-user", badge: "lh-fill-badge" };
// A block that reads as a labelled region for a screen reader.
const GROUP_LABEL = { input: "input", status: "status" };
const INPUT_FLAG = 1 << 1;
// One cell of slack for fractional scroll heights.
const BOTTOM_SLACK = 1;

// UAX #11 East Asian Width: W and F ranges take two cells; combining marks,
// joiners, and variation selectors take none. Hit columns count cells.
const ZERO = [
  [0x0300, 0x036f], [0x0483, 0x0489], [0x0591, 0x05bd], [0x0610, 0x061a],
  [0x064b, 0x065f], [0x0670, 0x0670], [0x06d6, 0x06dc], [0x0900, 0x0903],
  [0x1ab0, 0x1aff], [0x1dc0, 0x1dff], [0x200b, 0x200f], [0x20d0, 0x20ff],
  [0xfe00, 0xfe0f], [0xfe20, 0xfe2f], [0xfeff, 0xfeff], [0xe0100, 0xe01ef],
];
const WIDE = [
  [0x1100, 0x115f], [0x2e80, 0x303e], [0x3041, 0x33ff], [0x3400, 0x4dbf],
  [0x4e00, 0x9fff], [0xa000, 0xa4cf], [0xa960, 0xa97f], [0xac00, 0xd7a3],
  [0xf900, 0xfaff], [0xfe10, 0xfe19], [0xfe30, 0xfe6f], [0xff00, 0xff60],
  [0xffe0, 0xffe6], [0x1f300, 0x1f64f], [0x1f680, 0x1f6ff], [0x1f900, 0x1f9ff],
  [0x1fa70, 0x1faff], [0x20000, 0x2fffd], [0x30000, 0x3fffd],
];

function inRanges(ranges, code) {
  for (const [first, last] of ranges) {
    if (code >= first && code <= last) return true;
  }
  return false;
}

/** The cells one code point occupies. */
function cells(code) {
  if (inRanges(ZERO, code)) return 0;
  if (inRanges(WIDE, code)) return 2;
  return 1;
}

/** The class a semantic style paints with; an unknown style is plain. */
function styleClass(style) {
  return STYLE_CLASS[style] ?? STYLE_CLASS.plain;
}

/**
 * A row's text split into paintable pieces. Without hits this is exactly the
 * scene's spans. With hits, text is cut at the hit's cell boundaries so a
 * button wraps only the text it stands for. Hits are sorted and non-overlap;
 * a wide character belongs to the hit its first cell starts in.
 */
function pieces(row) {
  const spans = Array.isArray(row.spans) ? row.spans : [];
  const all = Array.isArray(row.hits) ? row.hits : [];
  const hits = all
    .filter((hit) => hit && hit.kind && hit.kind !== "none" && hit.end > hit.start)
    .map((hit) => ({ ...hit }))
    .sort((left, right) => left.start - right.start);
  const plain = () => spans.map((span) => ({
    style: span.style,
    text: span.text ?? "",
    hit: null,
  }));
  if (hits.length === 0) return plain();
  const out = [];
  let column = 0;
  let at = 0;
  const push = (style, text, hit) => {
    const last = out[out.length - 1];
    if (last && last.style === style && last.hit === hit) last.text += text;
    else out.push({ style, text, hit });
  };
  for (const span of spans) {
    const text = span.text ?? "";
    for (const char of text) {
      const width = cells(char.codePointAt(0));
      while (at < hits.length && hits[at].end <= column) at += 1;
      const hit = at < hits.length && hits[at].start <= column && column < hits[at].end
        ? hits[at]
        : null;
      push(span.style, char, width === 0 ? out[out.length - 1]?.hit ?? hit : hit);
      column += width;
    }
  }
  return out;
}

/** The child elements one row needs, in order, with the caret last. */
function descriptors(row, cursor) {
  const list = pieces(row).map((part) => part.hit
    ? {
      tag: "button",
      kind: "hit",
      className: `lh-hit ${styleClass(part.style)}`,
      text: part.text,
      hitKind: String(part.hit.kind),
      value: part.hit.value ?? "",
    }
    : { tag: "span", kind: "text", className: styleClass(part.style), text: part.text });
  if (cursor) list.push({ tag: "span", kind: "caret", className: "lh-caret", column: cursor.column });
  return list;
}

function create(doc, part) {
  const node = doc.createElement(part.tag);
  node.className = part.className;
  if (part.kind === "hit") {
    node.setAttribute("type", "button");
    node.dataset.kind = part.hitKind;
    node.dataset.value = part.value;
  } else if (part.kind === "caret") {
    node.setAttribute("aria-hidden", "true");
    node.style.left = `${part.column}ch`;
  }
  if (part.kind !== "caret") node.textContent = part.text;
  return node;
}

function same(node, part) {
  if (!node || node.tagName !== part.tag.toUpperCase()) return false;
  if (node.className !== part.className) return false;
  if (part.kind === "hit") {
    return node.dataset.kind === part.hitKind && node.dataset.value === part.value;
  }
  if (part.kind === "caret") return node.style.left === `${part.column}ch`;
  return true;
}

/** Put `nodes` in order, moving as few siblings as possible. */
function order(parent, nodes) {
  let at = parent.firstChild;
  for (const node of nodes) {
    if (node === at) at = at.nextSibling;
    else parent.insertBefore(node, at);
  }
}

function setAttr(element, name, value) {
  if (element.getAttribute(name) !== value) element.setAttribute(name, value);
}

function dropAttr(element, name) {
  if (element.hasAttribute(name)) element.removeAttribute(name);
}

function blockOf(value) {
  return BLOCK.has(value) ? value : "none";
}

function fillOf(value) {
  return Object.hasOwn(FILL_CLASS, value) ? value : "none";
}

function cursorOf(scene) {
  const cursor = scene.cursor;
  if (!cursor || !Array.isArray(scene.rows)) return null;
  const row = scene.rows[cursor.row];
  if (!row) return null;
  const column = Number(cursor.column);
  return {
    key: row.key,
    column: Number.isInteger(column) && column >= 0 ? column : 0,
  };
}

/**
 * Mount a renderer under `root`.
 *
 * `onHit({ kind, value })` runs for a click or an Enter/Space press on a hit.
 * `onPaste(text)` runs for a paste on the transcript, whose default is
 * prevented when a handler exists. `theme` names a class `render.css` themes;
 * it defaults to `lh-dark`. Colours never appear here.
 */
export function mount(root, { onHit, onPaste, theme = "lh-dark" } = {}) {
  if (!root || typeof root.appendChild !== "function") {
    throw new TypeError("mount needs a root element");
  }
  const doc = root.ownerDocument ?? globalThis.document;
  if (!doc || typeof doc.createElement !== "function") {
    throw new TypeError("mount needs a document");
  }

  const themeClass = typeof theme === "string" ? theme.trim() : "";
  const element = doc.createElement("div");
  element.className = themeClass ? `lh-transcript ${themeClass}` : "lh-transcript";
  element.setAttribute("role", "log");
  element.setAttribute("aria-live", "off");
  element.setAttribute("aria-label", "conversation");
  element.setAttribute("tabindex", "-1");
  const grid = doc.createElement("div");
  grid.className = "lh-grid";
  element.appendChild(grid);
  const status = doc.createElement("div");
  status.className = "lh-announce";
  status.setAttribute("role", "status");
  status.setAttribute("aria-live", "polite");
  status.setAttribute("aria-atomic", "true");
  root.appendChild(element);
  root.appendChild(status);

  const views = new Map();
  const listeners = [];
  let disposed = false;

  const on = (target, type, handler) => {
    target.addEventListener(type, handler);
    listeners.push([target, type, handler]);
  };

  const activate = (button) => {
    if (typeof onHit === "function") onHit({ kind: button.dataset.kind, value: button.dataset.value });
  };
  const hitFrom = (event) => event.target?.closest?.("button.lh-hit") ?? null;

  on(grid, "click", (event) => {
    const button = hitFrom(event);
    if (button) activate(button);
  });
  on(grid, "keydown", (event) => {
    if (event.key !== "Enter" && event.key !== " " && event.key !== "Spacebar") return;
    const button = hitFrom(event);
    if (!button) return;
    event.preventDefault?.();
    activate(button);
  });
  on(element, "paste", (event) => {
    if (typeof onPaste !== "function") return;
    event.preventDefault?.();
    const text = typeof event.clipboardData?.getData === "function"
      ? event.clipboardData.getData("text")
      : "";
    onPaste(text);
  });

  const atBottom = () => {
    if (disposed) return false;
    const max = element.scrollHeight - element.clientHeight;
    return max <= 0 || element.scrollTop >= max - BOTTOM_SLACK;
  };

  const announce = (text) => {
    if (disposed) throw new Error("renderer is disposed");
    status.textContent = text == null ? "" : String(text);
  };

  const patch = (view, row, cursor) => {
    const block = blockOf(row.block);
    const fill = fillOf(row.fill);
    const flags = Number(row.flags) | 0;
    const classes = [
      "lh-row",
      `lh-block-${block}`,
      fill === "none" ? null : FILL_CLASS[fill],
      cursor ? "lh-cursor" : null,
    ].filter(Boolean).join(" ");
    if (view.classes !== classes) {
      view.element.className = classes;
      view.classes = classes;
    }
    setAttr(view.element, "data-key", String(row.key));
    setAttr(view.element, "data-block", block);
    setAttr(view.element, "data-fill", fill);
    setAttr(view.element, "data-flags", String(flags));
    const label = GROUP_LABEL[block] ?? ((flags & INPUT_FLAG) ? GROUP_LABEL.input : null);
    if (label) {
      setAttr(view.element, "role", "group");
      setAttr(view.element, "aria-label", label);
    } else {
      dropAttr(view.element, "role");
      dropAttr(view.element, "aria-label");
    }
    const list = descriptors(row, cursor);
    const signature = `${classes}\u0001${label ?? ""}\u0001${list.map((part) => [
      part.kind, part.className, part.hitKind ?? "", part.value ?? "", part.column ?? "", part.text,
    ].join("\u0002")).join("\u0001")}`;
    if (view.signature === signature) return;
    const nodes = view.nodes;
    for (let index = 0; index < list.length; index += 1) {
      const part = list[index];
      const node = nodes[index];
      if (!same(node, part)) {
        if (node) node.remove();
        nodes[index] = create(doc, part);
      } else if (part.kind !== "caret" && node.textContent !== part.text) {
        node.textContent = part.text;
      }
    }
    while (nodes.length > list.length) nodes.pop().remove();
    order(view.element, nodes);
    view.signature = signature;
  };

  const render = (scene) => {
    if (disposed) throw new Error("renderer is disposed");
    if (!scene || !Array.isArray(scene.rows)) throw new TypeError("render needs a scene with rows");
    const width = Math.max(1, Number(scene.width) || 1);
    const height = Math.max(0, Number(scene.height ?? scene.rows.length) || 0);
    const stick = atBottom();
    setAttr(element, "data-width", String(width));
    setAttr(element, "data-height", String(height));
    setAttr(grid, "data-width", String(width));
    setAttr(grid, "data-height", String(height));
    grid.style.width = `${width}ch`;
    const cursor = cursorOf(scene);
    const live = new Set();
    for (const row of scene.rows) {
      const key = String(row.key);
      let view = views.get(key);
      if (!view) {
        view = { element: doc.createElement("div"), nodes: [], classes: "", signature: "" };
        views.set(key, view);
      }
      patch(view, row, cursor && cursor.key === row.key ? cursor : null);
      live.add(key);
    }
    for (const [key, view] of views) {
      if (live.has(key)) continue;
      view.element.remove();
      views.delete(key);
    }
    order(grid, [...live].map((key) => views.get(key).element));
    if (cursor) {
      setAttr(grid, "data-cursor-row", String(cursor.key));
      setAttr(grid, "data-cursor-column", String(cursor.column));
    } else {
      dropAttr(grid, "data-cursor-row");
      dropAttr(grid, "data-cursor-column");
    }
    if (stick) element.scrollTop = element.scrollHeight;
  };

  const focus = () => {
    if (!disposed) element.focus();
  };

  const dispose = () => {
    if (disposed) return;
    disposed = true;
    for (const [target, type, handler] of listeners) target.removeEventListener(type, handler);
    listeners.length = 0;
    views.clear();
    element.remove();
    status.remove();
  };

  return { render, focus, announce, atBottom, dispose, element };
}
