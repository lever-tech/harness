// The transcript as a document: logical rows in, elements out. A row carries
// its kind, its runs and its links; this module groups the rows a page reads
// as one block and paints them. No width, no grid, no `innerHTML`.

/** The element a heading's level takes. */
const HEADING = { 1: "h2", 2: "h2", 3: "h3", 4: "h4", 5: "h5", 6: "h6" };

/** The block a row joins, or its own kind when it stands alone. */
export function family(row) {
  switch (row?.kind) {
    case "paragraph":
      return "paragraph";
    case "list":
      return "list";
    case "quote":
      return "quote";
    case "table":
      return "table";
    case "fence_open":
    case "fence_body":
    case "fence_close":
      return "fence";
    default:
      return row?.kind ?? "unknown";
  }
}

/** The kinds that take more than one row. A user's message, a call, a note, a
 * heading, a rule, an output and a queued prompt are one element each: two
 * lines are two elements, and a row is never folded into another. */
const MERGE = new Set(["paragraph", "list", "quote", "fence", "table", "user"]);

/** Whether a row of `kind` joins the block before it. */
export function merges(kind) {
  return MERGE.has(kind);
}

/** The rows `rows` group into, oldest first. One group is one element. */
export function groups(rows) {
  const out = [];
  for (const row of rows ?? []) {
    const kind = family(row);
    const last = out[out.length - 1];
    if (last && merges(kind) && last.family === kind) last.rows.push(row);
    else out.push({ family: kind, rows: [row] });
  }
  return out;
}

/** Only what a page follows: a link goes to the web or nowhere. */
export function href(href) {
  try {
    const url = new URL(String(href ?? ""));
    return url.protocol === "http:" || url.protocol === "https:" ? url.href : null;
  } catch (error) {
    return null;
  }
}

/** A row's text, as its runs spell it. */
export function textOf(row) {
  return (row?.runs ?? []).map((run) => String(run?.t ?? "")).join("");
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/** The bytes `text` takes, as the core counts a link's offsets. */
export function bytes(text) {
  return encoder.encode(String(text ?? "")).length;
}

/** The text between two byte offsets of `text`: a link range cuts a run. */
export function slice(text, from, to) {
  if (from <= 0 && to >= bytes(text)) return String(text ?? "");
  return decoder.decode(encoder.encode(String(text ?? "")).subarray(from, to));
}

/** The link covering the byte range `start..end`, when one does. */
export function covering(links, start, end) {
  for (const link of links ?? []) {
    if (link && link.start <= start && end <= link.end && link.end > link.start) return link;
  }
  return null;
}

/**
 * The transcript element: it keeps one element per group, appends what
 * follows, and drops what the window no longer holds. `update` is given the
 * poll's rows and the window's first id.
 */
export class Transcript {
  constructor(document, { root, onArtifact, onCopy } = {}) {
    this.document = document;
    this.root = root;
    this.onArtifact = onArtifact;
    this.onCopy = onCopy;
    this.groups = [];
    this.first = 0;
    this.live = null;
    // The live block's own element, when the page holds one.
    this.host = null;
    // The one note that says how many rows the window dropped.
    this.earlier = null;
    // A reader who has not scrolled away is at the newest row, and the page
    // keeps them there: a document grows where the session does.
    this.follow = true;
  }

  /** Drop every transcript element: the window was rebuilt. The banner is
   * the page's own first block, and it stays where it is. */
  reset() {
    for (const group of this.groups) group.element.remove?.();
    this.groups = [];
    this.first = 0;
    this.live = null;
    this.host?.remove?.();
    this.host = null;
    this.setEarlier(null);
  }

  /**
   * The one note above the window's first row that says how many rows left
   * it, or none: `text` is the core's own, and it moves with the first row.
   */
  setEarlier(text) {
    if (!text) {
      this.earlier?.remove?.();
      this.earlier = null;
      return;
    }
    if (!this.earlier) {
      this.earlier = this.document.createElement("p");
      this.earlier.className = "lh-note";
    }
    if (this.earlier.textContent !== text) this.earlier.textContent = text;
    const before = this.groups[0]?.element ?? this.host;
    if (before && this.root.insertBefore) {
      if (this.earlier.nextSibling !== before) this.root.insertBefore(this.earlier, before);
    } else if (this.earlier.parentNode !== this.root) this.root.append?.(this.earlier);
  }

  /**
   * Add the poll's rows. Rows below `windowFirst` are gone from the window:
   * the elements that hold them leave, and the scroll is compensated when the
   * document was stuck to the bottom.
   */
  update(rows, windowFirst = 0) {
    if (!Array.isArray(rows)) return;
    // A steady poll carries no rows and does not move the window: nothing to
    // walk. This keeps a large transcript's idle poll off the group list.
    if (rows.length === 0 && windowFirst <= this.first) return;
    const kept = [];
    let heightBefore = 0;
    const stuck = this.stuck();
    if (stuck) heightBefore = this.root.scrollHeight;
    for (const group of this.groups) {
      const remaining = group.rows.filter((row) => row.id >= windowFirst);
      if (remaining.length === 0) {
        group.element.remove?.();
        continue;
      }
      if (remaining.length !== group.rows.length) {
        // A trim can cut through a soft paragraph: rebuild the part still in
        // the window rather than keep words the core no longer holds.
        const rebuilt = this.#make(remaining);
        group.element.parentNode?.insertBefore?.(rebuilt.element, group.element);
        group.element.remove?.();
        kept.push(rebuilt);
        continue;
      }
      kept.push(group);
    }
    this.groups = kept;
    for (const row of rows) {
      if (row.id < windowFirst) continue;
      // A blank row is the core's blank-line rule: it ends the block above it.
      if (family(row) === "paragraph" && textOf(row) === "" && (row.links ?? []).length === 0) {
        const last = this.groups[this.groups.length - 1];
        if (last) last.open = false;
        continue;
      }
      this.#append(row);
    }
    this.first = this.groups[0]?.rows[0]?.id ?? windowFirst;
    if (this.follow) this.root.scrollTop = this.root.scrollHeight;
    else if (stuck) {
      const delta = this.root.scrollHeight - heightBefore;
      if (delta) this.root.scrollTop += delta;
    }
  }

  /** Whether the reader is at the newest row, where new rows may follow. */
  stuck() {
    return this.root.scrollHeight - this.root.scrollTop - this.root.clientHeight < 48;
  }

  /**
   * The live block: the streaming row, the running calls, the queue. Every
   * row is drawn, each as its own element, and the block stays the last thing
   * the transcript holds.
   */
  setLive(rows) {
    if (!Array.isArray(rows)) return;
    const stuck = this.stuck();
    const before = this.root.scrollHeight;
    const host = this.host ?? this.#liveHost();
    const nodes = [];
    for (const row of rows) {
      if (family(row) === "paragraph" && textOf(row) === "" && (row.links ?? []).length === 0) continue;
      nodes.push(this.#build({ family: family(row), rows: [row], open: true }, true));
    }
    host.replaceChildren(...nodes);
    if (this.follow) this.root.scrollTop = this.root.scrollHeight;
    else if (stuck) {
      const delta = this.root.scrollHeight - before;
      if (delta) this.root.scrollTop += delta;
    }
  }

  #liveHost() {
    const host = this.document.createElement("div");
    host.id = "lh-live";
    host.setAttribute?.("id", "lh-live");
    host.className = "lh-live";
    this.root.append?.(host);
    this.host = host;
    return host;
  }

  /** Put a finished group in the document, above the live block. */
  #place(element) {
    if (this.host && this.root.insertBefore) this.root.insertBefore(element, this.host);
    else this.root.append?.(element);
  }

  /** The newest group's element, when it is the block this row joins. */
  #append(row) {
    const kind = family(row);
    const last = this.groups[this.groups.length - 1];
    // One list holds one marker kind: a row that changes it opens a block of
    // its own, and every group keeps the single element it was built with.
    const same = kind !== "list" || (last && last.rows[last.rows.length - 1]?.ordered === row.ordered);
    if (last && merges(kind) && last.family === kind && same && last.open !== false) {
      this.#grow(last, row);
      last.rows.push(row);
      return;
    }
    const group = this.#make([row]);
    this.#place(group.element);
    this.groups.push(group);
  }

  /** A group with its element built from every row it holds. */
  #make(rows) {
    const group = { family: family(rows[0]), rows, element: null, open: true };
    group.element = this.#build(group, false);
    return group;
  }

  #build(group, live) {
    const d = this.document;
    const first = group.rows[0];
    const make = (tag) => {
      const el = d.createElement(tag);
      if (live) el.classList?.add?.("live");
      return el;
    };
    switch (group.family) {
      case "paragraph": {
        const p = make("p");
        p.className = "lh-p";
        group.rows.forEach((row, index) => {
          if (index > 0) p.append(this.document.createTextNode(" "));
          this.#runs(p, row);
        });
        return p;
      }
      case "list": {
        const list = make(first.ordered ? "ol" : "ul");
        list.className = "lh-list";
        group.open = false;
        for (const row of group.rows) list.append(this.#item(row, list.tagName === "OL"));
        // A list that is still growing keeps its last item's element, so the
        // next row appends to it.
        group.open = true;
        return list;
      }
      case "user":
      case "quote": {
        // A message the reader wrote is one band whatever its lines, and a
        // quote keeps every line it has: a block rebuilt from what a trim
        // left draws the lines it still holds.
        const block = make(group.family === "user" ? "article" : "blockquote");
        block.className = group.family === "user" ? "lh-user" : "lh-quote";
        group.rows.forEach((row, index) => {
          if (index > 0) block.append(this.document.createElement("br"));
          this.#runs(block, row);
        });
        return block;
      }
      case "fence": {
        const wrap = make("div");
        wrap.className = "lh-fence";
        const pre = d.createElement("pre");
        pre.className = "lh-fence-code";
        const code = d.createElement("code");
        const lang = first.lang ?? "";
        if (lang) code.className = `language-${lang}`;
        pre.append(code);
        wrap.append(pre, this.#copy(() => String(code.textContent ?? "")));
        group.code = code;
        group.open = first.kind !== "fence_close";
        for (const row of group.rows) {
          if (row.kind === "fence_body") code.textContent = `${code.textContent ?? ""}${textOf(row)}\n`;
        }
        group.open = group.rows[group.rows.length - 1]?.kind !== "fence_close";
        return wrap;
      }
      case "table": {
        const wrap = make("div");
        wrap.className = "lh-table-wrap";
        const table = d.createElement("table");
        table.className = "lh-table";
        const head = d.createElement("thead");
        const body = d.createElement("tbody");
        table.append(head, body);
        wrap.append(table);
        group.table = table;
        group.head = head;
        group.body = body;
        for (const row of group.rows) this.#row(group, row);
        return wrap;
      }
      default: {
        const el = this.#single(make, first);
        return el;
      }
    }
  }

  #single(make, row) {
    const d = this.document;
    switch (row.kind) {
      case "heading": {
        const heading = make(HEADING[row.level ?? 1] ?? "h2");
        heading.className = "lh-heading";
        this.#paint(heading, row);
        // The visual marker carries no words of its own, and the space after
        // it is not part of the heading a reader hears.
        const name = textOf(row).replace(/^#{1,6}[ \t]+/, "");
        if (name) heading.setAttribute?.("aria-label", name);
        // The marker is the terminal's cue and the level is the element's: a
        // page keeps the marker, muted, so the row still reads as the log.
        const marker = heading.childNodes?.[0];
        if (marker && /^#{1,6}$/.test(String(marker.textContent ?? ""))) {
          marker.className = "lh-heading-marker";
          // A reader hears the heading, not the marker the terminal needs.
          marker.setAttribute?.("aria-hidden", "true");
        }
        return heading;
      }
      case "call": {
        const line = make("div");
        line.className = `lh-call lh-${row.status ?? "done"}`;
        this.#paint(line, row);
        line.append(this.#copy(() => textOf(row)));
        if (row.artifact) {
          const save = d.createElement("button");
          save.type = "button";
          save.className = "lh-save";
          save.tabIndex = -1;
          save.textContent = "save output";
          save.addEventListener?.("click", () => this.onArtifact?.(row.artifact));
          line.append(save);
        }
        return line;
      }
      case "note":
      case "output":
      case "queued": {
        const p = make("p");
        p.className = `lh-${row.kind}`;
        if (row.level === "warning") p.classList?.add?.("lh-warn");
        this.#paint(p, row);
        return p;
      }
      case "rule": {
        return make("hr");
      }
      default: {
        const p = make("p");
        p.className = "lh-p";
        this.#paint(p, row);
        return p;
      }
    }
  }

  /** Add one more row to a group already on the page. */
  #grow(group, row) {
    switch (group.family) {
      case "paragraph": {
        // A paragraph's soft rows read as one line: a copy gives one line.
        group.element.append(this.document.createTextNode(" "));
        this.#runs(group.element, row);
        break;
      }
      case "list": {
        // One list holds one marker kind: a row that changes it opens a block
        // of its own, so no element is left behind by a switch.
        group.element.append(this.#item(row, row.ordered === true));
        break;
      }
      case "user":
      case "quote": {
        // Every line is a row, and each one keeps its own line here.
        group.element.append(this.document.createElement("br"));
        this.#paint(group.element, row);
        break;
      }
      case "fence": {
        if (row.kind === "fence_body") {
          group.code.textContent = `${group.code.textContent ?? ""}${textOf(row)}\n`;
        }
        group.open = row.kind !== "fence_close";
        break;
      }
      case "table": {
        this.#row(group, row);
        break;
      }
      default: {
        // A row of another kind never joins this group: `#append` opens one.
        break;
      }
    }
  }

  /** A copy button, out of the tab order: `onCopy` gets the text it names. */
  #copy(text) {
    const button = this.document.createElement("button");
    button.type = "button";
    button.className = "lh-copy";
    button.tabIndex = -1;
    button.textContent = "copy";
    button.setAttribute?.("aria-label", "copy this block");
    button.addEventListener?.("click", () => this.onCopy?.(String(text() ?? "")));
    return button;
  }

  #row(table, row) {
    const d = this.document;
    const tr = d.createElement("tr");
    for (const cell of row.cells ?? []) {
      const td = d.createElement(row.header ? "th" : "td");
      if (row.header) td.scope = "col";
      for (const run of cell ?? []) inner(td, this.document, run);
      tr.append(td);
    }
    (row.header ? table.head : table.body).append(tr);
  }

  #item(row, ordered) {
    const li = this.document.createElement("li");
    li.className = "lh-item";
    if (row.depth) li.style?.setProperty?.("--lh-depth", String(row.depth));
    const marker = this.document.createElement("span");
    marker.className = "lh-marker";
    marker.textContent = row.marker ?? (ordered ? "" : "\u2013");
    li.append(marker, this.document.createTextNode(" "));
    this.#runs(li, row);
    return li;
  }

  /** A paragraph, a note or a call: its runs, and nothing else. */
  #paint(el, row) {
    this.#runs(el, row);
  }

  /**
   * A row's runs. The label a `Link` covers becomes an anchor; the URL a
   * terminal needs after it is a `link` run no range covers, and a page drops
   * it, so the text reads as the label alone. Every other run keeps its style.
   */
  #runs(el, row) {
    const runs = row.runs ?? [];
    const links = row.links ?? [];
    const bounds = new Set([0]);
    let at = 0;
    for (const run of runs) {
      at += bytes(run.t);
      bounds.add(at);
    }
    for (const link of links) {
      bounds.add(link.start);
      bounds.add(link.end);
    }
    const points = [...bounds].filter((point) => point >= 0 && point <= at).sort((a, b) => a - b);
    const runAt = (offset) => {
      let start = 0;
      for (const run of runs) {
        const end = start + bytes(run.t);
        if (offset >= start && offset < end) return { run, start };
        start = end;
      }
      return null;
    };
    for (let index = 0; index + 1 < points.length; index += 1) {
      const from = points[index];
      const to = points[index + 1];
      const found = runAt(from);
      if (!found) continue;
      const text = slice(found.run.t, from - found.start, to - found.start);
      if (!text) continue;
      const link = covering(links, from, to);
      if (link) {
        const safe = href(link.href);
        if (!safe) {
          el.append(this.document.createTextNode(text));
          continue;
        }
        const anchor = this.document.createElement("a");
        anchor.href = safe;
        anchor.target = "_blank";
        anchor.rel = "noopener noreferrer";
        anchor.textContent = text;
        el.append(anchor);
        continue;
      }
      if (found.run.s === "link") continue;
      // The user's own band is the article's: a span inside it with the same
      // class would draw a second border.
      if (found.run.s === "plain" || found.run.s == null || found.run.s === "user") {
        el.append(this.document.createTextNode(text));
        continue;
      }
      inner(el, this.document, { s: found.run.s, t: text });
    }
  }
}

/** One styled run as an element of its own. */
function inner(el, document, run) {
  const text = String(run.t ?? "");
  if (!text) return;
  const span = document.createElement("span");
  span.className = `lh-${run.s ?? "plain"}`;
  span.textContent = text;
  el.append(span);
}
