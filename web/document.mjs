import { stringify } from "./json.mjs";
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
    if (last && (merges(kind) || row.joins) && last.family === kind) last.rows.push(row);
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
  constructor(document, { root, onArtifact, onCopy, onLink, onRow, labels = {} } = {}) {
    this.model=[];this.modelLive=null;this.pendingLive=false;this.epoch=null;this.resetPending=false;this.modelFirst=0;this.modelEarlier=null;this.labels=labels;
    this.bodyDirty=false;this.earlierDirty=false;
    this.document = document;
    this.root = root;
    this.onArtifact = onArtifact;
    this.onRow = onRow;
    this.onCopy = onCopy;
    this.onLink = onLink;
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

  /** Apply every delta to one bounded logical model before the next RAF. */
  accept(doc) {
    const reset = doc.gen !== this.epoch;
    if (reset) {
      this.epoch=doc.gen;this.model=[];this.resetPending=true;
      this.modelLive=null;this.pendingLive=true;
    }
    if (reset || doc.window_first !== this.modelFirst || doc.first_changed != null || doc.rows.length !== 0) {
      this.modelFirst=doc.window_first;
      this.model=this.model.filter(row=>row.id>=doc.window_first&&(doc.first_changed==null||row.id<doc.first_changed));
      this.model.push(...doc.rows);this.bodyDirty=true;
    }
    if (doc.earlier !== this.modelEarlier) {
      this.modelEarlier=doc.earlier;this.earlierDirty=true;
    }
    if(doc.live!==null){this.modelLive=doc.live;this.pendingLive=true;}
  }
  flush() {
    if (!this.bodyDirty && !this.earlierDirty && !this.pendingLive) return;
    const anchor=this.follow?null:this.capture();
    if(this.resetPending){this.reset();this.resetPending=false;}
    if (this.bodyDirty) {
      const old=this.groups.flatMap(group=>group.rows).filter(row=>row.id>=this.modelFirst);
      // Retained prefix objects survive accept; a replacement, even at the
      // same logical id, must be reconciled rather than mistaken for no change.
      let common=0;while(common<old.length&&common<this.model.length&&old[common]===this.model[common])common++;
      const cut=old[common]?.id??this.model[common]?.id??null;
      this.update(this.model.slice(common),this.modelFirst,cut);
    }
    if (this.bodyDirty || this.earlierDirty) this.setEarlier(this.modelEarlier);
    this.bodyDirty=false;this.earlierDirty=false;
    if(this.pendingLive){this.setLive(this.modelLive??[]);this.pendingLive=false;}
    this.restore(anchor);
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
    const before = this.groups.find(group=>group.element.parentNode===this.root)?.element ?? this.host;
    if (before && this.root.insertBefore) {
      if (this.earlier.nextSibling !== before) this.root.insertBefore(this.earlier, before);
    } else if (this.earlier.parentNode !== this.root) this.root.append?.(this.earlier);
  }

  /**
   * Add the poll's rows. Rows below `windowFirst` are gone from the window:
   * the elements that hold them leave, and the scroll is compensated when the
   * document was stuck to the bottom.
   */
  update(rows, windowFirst = 0, firstChanged = null) {
    if (!Array.isArray(rows)) return;
    // A steady poll carries no rows and does not move the window: nothing to
    // walk. This keeps a large transcript's idle poll off the group list.
    if (rows.length === 0 && windowFirst <= this.first && firstChanged == null) return;
    const kept = [];
    let heightBefore = 0;
    const stuck = this.stuck();
    if (stuck) heightBefore = this.root.scrollHeight;
    for (const group of this.groups) {
      const remaining = group.rows.filter((row) => row.id >= windowFirst && (firstChanged == null || row.id < firstChanged));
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
        const element=this.document.createElement("div");element.hidden=true;
        this.groups.push({family:"blank",rows:[row],element,open:false});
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

  /** Capture/restore the visible source slice, independent of rebased hit ids. */
  capture() {
    const bounds = this.root.getBoundingClientRect?.();
    if (!bounds) return null;
    for (const node of this.root.querySelectorAll?.("[data-lh-source]") ?? []) {
      const rect = node.getBoundingClientRect?.();
      if (rect && rect.bottom > bounds.top && rect.top < bounds.bottom) {
        return { source: node.getAttribute("data-lh-source"), top: rect.top };
      }
    }
    return null;
  }
  restore(anchor) {
    if (!anchor) return false;
    for (const node of this.root.querySelectorAll?.("[data-lh-source]") ?? []) {
      if (node.getAttribute("data-lh-source") !== anchor.source) continue;
      const rect = node.getBoundingClientRect?.();
      if (!rect) return false;
      this.root.scrollTop += rect.top - anchor.top;
      return true;
    }
    return false;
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
    const nodes = [];
    for (const row of rows) {
      if (family(row) === "paragraph" && textOf(row) === "" && (row.links ?? []).length === 0) continue;
      nodes.push(this.#build({ family: family(row), rows: [row], open: true }, true));
    }
    if (nodes.length) {
      const host = this.host ?? this.#liveHost();
      host.replaceChildren(...nodes);
    } else {
      // live:[] clears the projection, including its otherwise empty block.
      this.host?.remove?.();
      this.host = null;
    }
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
    if (last && (merges(kind) || row.joins) && last.family === kind && same && last.open !== false) {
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
    const group = { family: family(rows[0]), rows: [rows[0]], element: null, open: true };
    group.element = this.#build(group, false);
    for (const row of rows.slice(1)) {
      this.#grow(group, row);
      group.rows.push(row);
    }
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
          if (row.kind === "fence_body") this.#code(code, row);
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
        const el = this.#single(make, first, group);
        return el;
      }
    }
  }

  #single(make, row, group) {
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
        const first = heading.childNodes?.[0];
        const marker = first?.getAttribute?.("data-lh-source") ? first.childNodes?.[0] : first;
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
        // A tree item's wrapped rows hang under its text, and a branch's
        // stem runs down beside them to the next item.
        const tree = /^ ([├└]) /.exec(textOf(row))?.[1];
        if (tree) line.classList?.add?.(tree === "├" ? "lh-branch" : "lh-last");
        if (row.fold) line.classList?.add?.("lh-fold");
        const content = d.createElement(row.fold ? "button" : "span");
        group.callText = content;
        if (row.fold) {
          const toggle = content;
          toggle.type = "button";
          this.#paint(toggle, row);
          toggle.addEventListener?.("click", () => this.onRow?.(row.action));
          line.append(toggle);
        } else { this.#paint(content, row); line.append(content); }
        line.append(this.#copy(() => group.rows.map(textOf).join("")));
        if (row.artifact) {
          const save = d.createElement("button");
          save.type = "button";
          save.className = "lh-save";
          save.tabIndex = 0;
          save.textContent = this.labels.save;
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
    // A storage slice continues its logical row, never a Markdown soft break.
    const continued = row.joins;
    switch (group.family) {
      case "paragraph": {
        // A paragraph's soft rows read as one line: a copy gives one line.
        if (!continued) group.element.append(this.document.createTextNode(" "));
        this.#runs(group.element, row);
        break;
      }
      case "list": {
        // One list holds one marker kind: a row that changes it opens a block
        // of its own, so no element is left behind by a switch.
        if (continued) this.#runs(group.element.childNodes[group.element.childNodes.length - 1], row);
        else group.element.append(this.#item(row, row.ordered === true));
        break;
      }
      case "user":
      case "quote": {
        // Every line is a row, and each one keeps its own line here.
        if (!continued) group.element.append(this.document.createElement("br"));
        this.#paint(group.element, row);
        break;
      }
      case "fence": {
        if (row.kind === "fence_body") {
          this.#code(group.code, row);
        }
        group.open = row.kind !== "fence_close";
        break;
      }
      case "table": {
        this.#row(group, row);
        break;
      }
      case "call": {
        if (continued) this.#runs(group.callText, row);
        break;
      }
      default: {
        // A heading/note/output can also have several source slices.
        if (continued) this.#runs(group.element, row);
        break;
      }
    }
  }

  #code(code, row) {
    this.#runs(code, row);
    if (!row.part || row.part.end === row.part.total) code.append(this.document.createTextNode("\n"));
  }

  /** A keyboard-reachable copy button: `onCopy` gets the text it names. */
  #copy(text) {
    const button = this.document.createElement("button");
    button.type = "button";
    button.className = "lh-copy";
    button.tabIndex = 0;
    button.textContent = this.labels.copy;
    button.setAttribute?.("aria-label", this.labels.copy);
    button.addEventListener?.("click", () => this.onCopy?.(String(text() ?? "")));
    return button;
  }

  #row(table, row) {
    const d = this.document;
    const continued = row.joins && table.lastRow;
    const tr = continued ? table.lastRow : d.createElement("tr");
    if (!continued) table.lastCells = new Map();
    for (const cell of row.cells ?? []) {
      let td = table.lastCells.get(cell.column);
      if (!td) {
        td = d.createElement(row.header ? "th" : "td");
        if (row.header) td.scope = "col";
        td.setAttribute?.("aria-colindex", String(cell.column + 1));
        table.lastCells.set(cell.column, td);
        tr.append(td);
      }
      this.#runs(td, { ...row, runs: cell.runs, links: cell.links, cell: cell.column });
    }
    if (!continued) (row.header ? table.head : table.body).append(tr);
    table.lastRow = tr;
  }

  #item(row, ordered) {
    const li = this.document.createElement("li");
    li.className = "lh-item";
    if (row.depth) li.style?.setProperty?.("--lh-depth", String(row.depth));
    const marker = this.document.createElement("span");
    marker.className = "lh-marker";
    marker.textContent = row.part?.start > 0 ? "" : (row.marker ?? (ordered ? "" : "\u2013"));
    if (!(row.part?.start > 0) && marker.textContent) li.append(marker, this.document.createTextNode(" "));
    this.#runs(li, row);
    return li;
  }

  /** A paragraph, a note or a call: its runs, and nothing else. */
  #paint(el, row) {
    this.#runs(el, row);
  }

  /**
   * A row's runs. The label a `Link` covers becomes an anchor, and the URL
   * after it, a `link` run no range covers, stays in sight as in the
   * terminal: a label never hides where it goes, on a phone with no hover
   * either. Every other run keeps its style.
   */
  #runs(el, row) {
    if (row.origin) {
      const slice = this.document.createElement("span");
      slice.setAttribute?.("data-lh-source", stringify([row.revision, row.origin.index, row.origin.row, row.part?.start ?? 0, row.cell ?? null]));
      el.append(slice);
      el = slice;
    }
    const runs = row.runs ?? [];
    const links = row.links ?? [];
    const bounds = new Set([0]);
    const spans = [];
    let at = 0;
    for (const run of runs) {
      const text = String(run.t ?? "");
      const encoded = encoder.encode(text);
      const end = at + encoded.length;
      spans.push({ run, text, encoded, start: at, end });
      at = end;
      bounds.add(at);
    }
    for (const link of links) {
      bounds.add(link.start);
      bounds.add(link.end);
    }
    const points = [...bounds].filter((point) => point >= 0 && point <= at).sort((a, b) => a - b);
    // Boundaries increase: cross each run once, including empty runs. Keep
    // its UTF-8 bytes for link cuts instead of re-encoding whole prefixes.
    let runIndex = 0;
    for (let index = 0; index + 1 < points.length; index += 1) {
      const from = points[index];
      const to = points[index + 1];
      while (runIndex < spans.length && from >= spans[runIndex].end) runIndex++;
      const found = spans[runIndex];
      if (!found) continue;
      const text = from === found.start && to === found.end ? found.text
        : decoder.decode(found.encoded.subarray(from - found.start, to - found.start));
      if (!text) continue;
      const link = covering(links, from, to);
      if (link) {
        if (link.target != null && row.origin && row.revision) {
          const anchor = this.document.createElement("a");
          anchor.href = "#";
          anchor.textContent = text;
          anchor.addEventListener?.("click", (event) => {
            event.preventDefault?.();
            this.onLink?.({ revision: row.revision, origin: row.origin, cell: row.cell ?? null, ordinal: link.target, live: row.live_source ?? null });
          });
          el.append(anchor);
          continue;
        }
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
