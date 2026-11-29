// Conversation transcript: right-aligned prompts, folded work, editorial markdown, turn spine.

import { icon, flashCheck } from '../icons.mjs';
import { renderMarkdown, MARKUP_MOST } from '../markdown.mjs';
import { neighbor, WAITING_ATTENTION } from './roster.mjs';

export const BLOCK_PREVIEW = 12_000;
export const TAIL_SLACK = 24;

/** How many text nodes a selection restore may walk before giving up. */
const SELECTION_STEPS = 4096;

/** Blocks drawn for work still running, which no state ever lists. */
const PROVISIONAL = ['thinking', 'saying', 'calling'];

/**
 * A horizontal swipe on a narrow page, in pixels: the OS owns the sides, the
 * axis is decided once, the peek shows past `arm`, and a drag or a flick past
 * `commit` takes the neighbouring session.
 */
const SWIPE = {
  edge: 24,
  slop: 10,
  arm: 18,
  commit: 96,
  flick: 40,
  flickRate: 0.5,
};

/** What a horizontal drag may not take: a scroller that can still move that way. */
const SCROLLERS = 'pre, .table-scroll, .block-body-pre';

let insetProbe = null;

/**
 * How far inside the viewport a touch starts before it is the page's rather
 * than the OS's own back-swipe: `max(24, env(safe-area-inset-left))`.
 */
function swipeInset() {
  if (insetProbe === null) {
    insetProbe = document.createElement('div');
    insetProbe.setAttribute('aria-hidden', 'true');
    insetProbe.style.cssText =
      'position:fixed;top:0;left:0;height:0;width:env(safe-area-inset-left,0px);overflow:hidden;pointer-events:none;';
    document.body.append(insetProbe);
  }

  return Math.max(SWIPE.edge, insetProbe.getBoundingClientRect().width);
}

/** Whether the drag runs the other way round: right to left reads backwards in RTL. */
function readsBackwards() {
  return document.dir === 'rtl';
}

/** The kinds whose lines fold: a call, a thought, a work list, a list of them. */
const FOLDING = new Set(['call', 'thought', 'work', 'group']);

/**
 * Whether a block shows as a `<details>`: every group the log folds, and the
 * three leaf kinds that hold detail of their own. `saying` is a plain block and
 * never folds, so a growing answer is never inside a closed one.
 */
function folds(block) {
  return block.group === true || FOLDING.has(block.kind);
}

/** Puts `entries` in `container` in this order, moving only what is out of place. */
function order(container, entries) {
  let next = null;

  for (let at = entries.length - 1; at >= 0; at -= 1) {
    const li = entries[at].li;

    if (li.parentElement !== container || li.nextElementSibling !== next) {
      container.insertBefore(li, next);
    }
    next = li;
  }
}

function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function clampDepth(depth) {
  return Math.max(0, Math.min(Number(depth) || 0, 6));
}

function previewPrompt(text) {
  const flat = text.replace(/\s+/g, ' ').trim();

  return flat.length > 42 ? `${flat.slice(0, 42)}…` : flat;
}

function reducedMotion() {
  return matchMedia('(prefers-reduced-motion: reduce)').matches;
}

/** The one range selected in `root`, as the text before each of its ends. */
function readChoice(root) {
  const selection = document.getSelection();

  if (!selection || selection.rangeCount !== 1 || selection.isCollapsed) return null;
  if (!root.contains(selection.anchorNode) || !root.contains(selection.focusNode)) return null;

  const anchor = textBefore(root, selection.anchorNode, selection.anchorOffset);
  const focus = textBefore(root, selection.focusNode, selection.focusOffset);

  if (anchor === null || focus === null) return null;

  return { anchor, focus, chosen: selection.getRangeAt(0).toString() };
}

/** The text `root` holds before `node` at `offset`, or null for no text node. */
function textBefore(root, node, offset) {
  if (node.nodeType !== Node.TEXT_NODE) return null;

  const range = document.createRange();

  range.setStart(root, 0);
  range.setEnd(node, Math.min(offset, node.length));

  return range.toString();
}

/** Where `root` holds the text offset `at`, or null past the walk's bound. */
function pointAt(root, at, after) {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  let steps = 0;
  let text = 0;

  for (let node = walker.nextNode(); node !== null; node = walker.nextNode()) {
    steps += 1;

    if (steps > SELECTION_STEPS) return null;

    const end = text + node.length;

    if (at < end || (at === end && !after)) return { node, offset: at - text };

    text += node.length;
  }

  return null;
}

/** Puts the choice back, natively and in its own direction, where it still is. */
function restoreChoice(root, kept) {
  if (kept === null) return;

  const backward = kept.anchor.length >= kept.focus.length;
  const near = backward ? kept.focus.length : kept.anchor.length;
  const far = backward ? kept.anchor.length : kept.focus.length;
  const start = pointAt(root, near, true);
  const end = pointAt(root, far, false);

  if (start === null || end === null) return;
  // The old text through the farther end still leads there, and the same words
  // are still chosen between the two ends.
  if (textBefore(root, end.node, end.offset) !== (backward ? kept.anchor : kept.focus)) return;

  const span = document.createRange();

  span.setStart(start.node, start.offset);
  span.setEnd(end.node, end.offset);

  if (span.toString() !== kept.chosen) return;

  const selection = document.getSelection();

  if (!selection) return;

  const [anchor, focus] = backward ? [end, start] : [start, end];

  selection.setBaseAndExtent(anchor.node, anchor.offset, focus.node, focus.offset);
}

export class TranscriptView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.entries = new Map();
    this.followTail = true;
    this.pendingScrollTop = null;
    this.restoringScroll = false;
    this.renderedFirst = null;
    this.markupCount = 0;
    this.spineKey = '';
    this.questionActive = false;
    this.spineFrame = 0;
    this.zoom = null;
    // What the owner listed and the page shows: a swipe's neighbours come from
    // here, never from a copy of its own.
    this.sessions = [];
    this.selected = null;
    // The one gesture in flight, or null: `{ x0, y0, t0, phase, target, node }`.
    this.swipe = null;

    this.dom.older.addEventListener('click', () => this.handlers.onEarlier());
    this.dom.latest.addEventListener('click', () => {
      // Asking for the tail is the person taking the position: nothing pending wins over it.
      this.pendingScrollTop = null;
      this.followTail = true;
      this.scrollToTail();
      this.syncLatestButton();
      this.handlers.onLatest?.();
    });
    this.dom.transcript.addEventListener('scroll', () => {
      // A position being restored is not the person leaving the tail.
      if (!this.restoringScroll) this.followTail = this.atTail();
      this.syncLatestButton();
      this.syncActiveSpineTick();
      this.handlers.onScroll();
    });

    for (const type of ['wheel', 'pointerdown', 'touchstart']) {
      this.dom.transcript.addEventListener(
        type,
        () => {
          // The person takes the position: a restore still pending no longer applies.
          this.pendingScrollTop = null;
          this.restoringScroll = false;
        },
        { passive: true },
      );
    }

    // A horizontal swipe is the page's; everything else stays the browser's.
    this.dom.transcript.addEventListener('pointerdown', (event) => this.startSwipe(event));
    this.dom.transcript.addEventListener('pointermove', (event) => this.moveSwipe(event));
    this.dom.transcript.addEventListener('pointerup', (event) => this.endSwipeAt(event));
    this.dom.transcript.addEventListener('pointercancel', () => this.abandonSwipe());
    document.addEventListener('selectionchange', () => {
      // A caret or a choice means the person is reading, not turning the page.
      if (this.swipe !== null && this.swipe.phase !== 'tracked') this.abandonSwipe();
    });
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) this.abandonSwipe();
    });
  }

  /** The session a drag of `dx` leads to, or null where the gesture is the page's. */
  swipeTarget(dx) {
    const way = dx < 0 !== readsBackwards() ? 'next' : 'prev';

    return neighbor(this.sessions, this.selected, way);
  }

  /**
   * Takes the touch that may become a swipe. Anything the person was already
   * doing — reading a choice, a scroller still holding content, an open dialog,
   * the OS's own edge — leaves the gesture to whoever has it.
   */
  startSwipe(event) {
    if (this.swipe !== null) return;
    if (event.pointerType !== 'touch' || !event.isPrimary) return;
    if (!matchMedia('(max-width: 760px)').matches) return;
    if (this.dom.app.dataset.view !== 'conversation') return;
    if (document.querySelector('dialog[open]') !== null) return;

    const selection = document.getSelection();

    if (selection !== null && selection.isCollapsed === false) return;

    const inset = swipeInset();

    if (event.clientX < inset || event.clientX > window.innerWidth - inset) return;

    this.swipe = {
      x0: event.clientX,
      y0: event.clientY,
      t0: event.timeStamp,
      phase: 'tracked',
      target: null,
      node: event.target instanceof Element ? event.target : null,
    };
  }

  moveSwipe(event) {
    const swipe = this.swipe;

    if (swipe === null || !event.isPrimary) return;

    const dx = event.clientX - swipe.x0;
    const dy = event.clientY - swipe.y0;

    if (swipe.phase === 'tracked') {
      if (Math.max(Math.abs(dx), Math.abs(dy)) < SWIPE.slop) return;

      // The axis is decided once: a mostly-vertical drag is the page scrolling.
      if (!(Math.abs(dx) > 1.5 * Math.abs(dy))) {
        this.abandonSwipe();
        return;
      }
      if (this.scrollsUnder(swipe.node, dx)) {
        this.abandonSwipe();
        return;
      }
      swipe.phase = 'locked';
    }

    const target = this.swipeTarget(dx);

    if (target === null) {
      this.abandonSwipe();
      return;
    }

    swipe.target = target;

    const armed = Math.abs(dx) >= SWIPE.arm;

    swipe.phase = armed ? 'armed' : 'locked';
    this.showPeek(armed ? target : null, dx);
  }

  /** Whether a scroller between the touch and the transcript can still take the drag. */
  scrollsUnder(node, dx) {
    for (let el = node; el instanceof Element; el = el.parentElement) {
      if (el === this.dom.transcript) break;
      if (!el.matches(SCROLLERS)) continue;

      const over = el.scrollWidth - el.clientWidth;

      if (over <= 1) continue;

      // Physical direction: a drag to the left moves the content toward its end.
      const at = Math.abs(el.scrollLeft);
      const room = dx < 0 ? at + el.clientWidth < el.scrollWidth - 1 : at > 1;

      if (room) return true;
    }

    return false;
  }

  endSwipeAt(event) {
    const swipe = this.swipe;

    if (swipe === null || !event.isPrimary) return;

    const dx = event.clientX - swipe.x0;
    const dy = event.clientY - swipe.y0;
    const dt = Math.max(1, event.timeStamp - swipe.t0);
    const target = swipe.target;
    const armed = swipe.phase === 'armed' || swipe.phase === 'locked';

    this.abandonSwipe();

    if (!armed || target === null) return;

    const far = Math.abs(dx) >= Math.min(SWIPE.commit, this.dom.transcript.clientWidth * 0.25);
    const flick =
      Math.abs(dx) >= SWIPE.flick && Math.abs(dx) / dt >= SWIPE.flickRate && Math.abs(dx) > 2 * Math.abs(dy);

    if (!far && !flick) return;

    // The tap that follows a gesture is the gesture's, not a control's.
    this.swallowNextClick();
    this.handlers.onSwipeSelect?.(target.id);
  }

  abandonSwipe() {
    if (this.swipe === null) return;

    this.swipe = null;
    this.showPeek(null, 0);
  }

  /** Names the session a drag is heading for, at the edge the drag comes from. */
  showPeek(session, dx) {
    const peek = this.dom.swipePeek;

    if (!session) {
      peek.hidden = true;
      return;
    }

    const attention = WAITING_ATTENTION.has(session.attention) ? session.attention : '';

    setText(this.dom.swipeName, session.name ?? '');
    setText(this.dom.swipeAbout, attention);
    this.dom.swipeAbout.hidden = attention === '';
    peek.dataset.side = (dx < 0) !== readsBackwards() ? 'right' : 'left';
    peek.hidden = false;
  }

  /** Eats the ghost tap that a committed swipe would otherwise hand a control. */
  swallowNextClick() {
    const swallow = (event) => {
      event.preventDefault();
      event.stopPropagation();
    };

    document.addEventListener('click', swallow, { capture: true, once: true });
    requestAnimationFrame(() => document.removeEventListener('click', swallow, { capture: true }));
  }

  atTail() {
    const el = this.dom.transcript;

    // A hidden pane (`display: none`) has zero geometry; keep the last known tail choice.
    if (el.clientHeight === 0) return this.followTail;

    return el.scrollHeight - el.scrollTop - el.clientHeight <= TAIL_SLACK;
  }

  scrollToTail() {
    this.dom.transcript.scrollTop = this.dom.transcript.scrollHeight;
  }

  syncLatestButton() {
    const label = this.questionActive ? 'review approval' : 'jump to latest';

    if (this.dom.latest.getAttribute('aria-label') !== label) {
      this.dom.latest.setAttribute('aria-label', label);
      this.dom.latest.title = label;
    }
    this.dom.latest.hidden = this.followTail || this.dom.viewportWrap.hidden;
  }

  /** Drops every drawn block and spine tick, keeping where the view must land. */
  clearBlocks() {
    this.entries.clear();
    this.dom.blocks.replaceChildren();
    this.dom.turnSpine.replaceChildren();
    this.dom.turnSpine.hidden = true;
    this.renderedFirst = null;
    this.markupCount = 0;
    this.spineKey = '';
  }

  /** Drops the blocks of a session that is gone, and its reading position with it. */
  reset() {
    this.clearBlocks();
    this.pendingScrollTop = null;
  }

  /**
   * Takes the ids the coordinator settled for blocks already drawn, and puts
   * away the provisional lines it did not settle: a drop mid-exchange leaves
   * `thinking`/`saying` behind until this exchange says what is really there.
   */
  adoptRecorded(recorded, blocks) {
    const settled = Array.isArray(blocks) ? new Set(blocks.map((block) => block.id)) : null;

    for (const [oldId, newId] of Array.isArray(recorded) ? recorded : []) {
      const entry = this.entries.get(oldId);

      if (!entry || !settled || !settled.has(newId) || this.entries.has(newId)) continue;
      this.entries.delete(oldId);
      entry.id = newId;
      entry.li.dataset.blockId = newId;
      this.entries.set(newId, entry);
    }

    if (!settled) return;

    for (const id of PROVISIONAL) {
      if (!this.entries.has(id) || settled.has(id)) continue;
      this.entries.get(id)?.li.remove();
      this.entries.delete(id);
    }
  }

  render(state, readMarkdown) {
    const hasSession = Boolean(state?.selected);
    const blocks = state?.blocks ?? null;

    this.questionActive = Boolean(state?.question);

    // The list the owner sent is the list a swipe reads: kept verbatim, and
    // kept when an exchange leaves it out.
    if (Array.isArray(state?.sessions)) this.sessions = state.sessions;
    this.selected = state?.selected ?? null;

    // A gesture aimed at a session that left the list has nowhere to land.
    if (this.swipe?.target && !this.sessions.some((session) => session.id === this.swipe.target.id)) {
      this.abandonSwipe();
    }

    if (!hasSession) {
      // No session: the page itself is the empty state, and the dock is gone.
      this.dom.app.dataset.empty = 'false';
      this.dom.empty.hidden = false;
      this.dom.viewportWrap.hidden = true;
      this.dom.latest.hidden = true;
      return;
    }

    const olderVisible = Boolean(state.older);
    const partialVisible = Boolean(state.partial);

    this.dom.older.hidden = !olderVisible;
    this.dom.older.disabled = !state.earlier_ready;
    this.dom.partial.hidden = !partialVisible;
    if (partialVisible) {
      setText(this.dom.partial, 'showing recent window');
    }
    this.dom.windowHead.hidden = !olderVisible && !partialVisible;

    if (blocks === null) {
      this.syncLatestButton();
      return;
    }

    const isEmpty = blocks.length === 0;

    // A session with nothing said yet is the dock's own state (see `web.css`):
    // `#empty` belongs to no session at all.
    this.dom.app.dataset.empty = String(isEmpty);
    this.dom.empty.hidden = true;
    this.dom.viewportWrap.hidden = isEmpty;

    if (isEmpty) {
      this.clearBlocks();
      this.dom.latest.hidden = true;
      return;
    }

    const visible = this.dom.transcript.clientHeight > 0;
    const firstBefore = this.renderedFirst;
    const firstNode = visible && firstBefore ? this.entries.get(firstBefore)?.li : null;
    const firstTop = firstNode ? firstNode.getBoundingClientRect().top : null;
    const wasAtTail = visible && this.pendingScrollTop === null && (this.followTail || this.atTail());

    this.reconcileBlocks(blocks, readMarkdown, state.zoom);
    this.renderTurnSpine(blocks);

    if (!visible) {
      this.syncLatestButton();
      return;
    }

    if (wasAtTail) {
      this.scrollToTail();
      this.followTail = true;
    } else if (firstBefore && firstTop !== null) {
      const anchored = this.entries.get(firstBefore)?.li;

      if (anchored) {
        const delta = anchored.getBoundingClientRect().top - firstTop;

        if (Math.abs(delta) > 1) {
          this.dom.transcript.scrollTop += delta;
        }
      }
    }

    if (this.pendingScrollTop !== null) {
      const top = this.pendingScrollTop;
      const el = this.dom.transcript;
      // A list with no height cannot hold a position: keep the position for the
      // draw that has one, rather than spending it on a zero.
      const lands =
        Number.isFinite(top) &&
        this.entries.size > 0 &&
        (el.scrollHeight > el.clientHeight || top === 0);

      if (lands) {
        this.pendingScrollTop = null;
        // The scroll this sets is not the person leaving the tail.
        this.restoringScroll = true;
        el.scrollTop = top;
        this.followTail = this.atTail();
        requestAnimationFrame(() => {
          this.restoringScroll = false;
        });
        this.syncLatestButton();
      } else if (!Number.isFinite(top)) {
        this.pendingScrollTop = null;
      }
    }

    this.syncLatestButton();
    this.syncActiveSpineTick();
  }

  /**
   * Brings the transcript to the state's order without detaching a block that
   * is still live: an open fold, a focused summary, a growing answer's text
   * nodes and the person's selection in them all stay in place.
   *
   * A block deeper than the group above it is drawn inside that group's
   * `<details>`, in its own `<ol class="group-children">`, so closing a list is
   * closing everything it holds.
   */
  reconcileBlocks(blocks, readMarkdown, zoom) {
    const keep = new Set();
    const open = [];
    const plan = [];
    const zoomChanged = this.zoom !== zoom;

    this.markupCount = 0;
    // A new zoom is the coordinator's fold, not the person's: every block takes
    // what the state says, so cycling zoom visibly opens and closes the page.
    if (zoomChanged) {
      for (const entry of this.entries.values()) entry.seen = false;
    }

    for (const block of blocks) {
      keep.add(block.id);
      const depth = clampDepth(block.depth);

      while (open.length > 0 && open.at(-1).depth >= depth) open.pop();
      const parent = open.at(-1)?.entry ?? null;
      const folding = folds(block);

      let entry = this.entries.get(block.id);

      if (!entry || entry.kind !== block.kind || entry.folding !== folding) {
        entry?.li.remove();
        entry = this.buildBlock(block);
        this.entries.set(block.id, entry);
      }

      this.paintBlock(entry, block, readMarkdown, zoomChanged);

      plan.push({ block, entry, parent });
      if (block.group === true) open.push({ depth, entry });
    }

    for (const id of [...this.entries.keys()]) {
      if (keep.has(id)) continue;
      this.entries.get(id)?.li.remove();
      this.entries.delete(id);
    }

    const containers = new Map();

    for (const item of plan) {
      let container = item.parent ? this.childList(item.parent) : this.dom.blocks;
      const placed = item.entry.li.parentElement;

      // A growing answer keeps the place it grew in: moving it would take the
      // person's backwards selection with it, mid-stream.
      if (item.entry.kind === 'answer' && placed !== null && placed !== container) {
        container = placed;
      }

      const kept = containers.get(container);

      if (kept) kept.push(item.entry);
      else containers.set(container, [item.entry]);
    }

    for (const [container, entries] of containers) order(container, entries);

    for (const entry of this.entries.values()) {
      if (entry.children) entry.children.hidden = entry.children.childElementCount === 0;
    }

    this.zoom = zoom;
    this.renderedFirst = blocks[0]?.id ?? null;
  }

  /** The `<ol>` a group's children are drawn in, made when the first one comes. */
  childList(entry) {
    if (!entry.children) {
      const list = document.createElement('ol');

      list.className = 'group-children';
      entry.children = list;
      entry.details.append(list);
    }

    return entry.children;
  }

  /**
   * What a fold shows now. The coordinator's `open` is taken on first sight of
   * a block and again whenever the zoom changes; every other exchange leaves
   * the fold where the person put it.
   */
  applyFold(entry, block, zoomChanged) {
    const open = block.open === true;

    if (entry.seen && !zoomChanged) return;

    entry.seen = true;
    entry.applied = open;
    entry.fold = { open, manual: false };
    if (entry.details.open !== open) entry.details.open = open;
  }

  buildBlock(block) {
    const li = document.createElement('li');

    li.className = 'block';
    li.dataset.blockId = block.id;
    li.dataset.kind = block.kind;

    const entry = {
      id: block.id,
      kind: block.kind,
      li,
      folding: folds(block),
      expanded: false,
      lastHead: null,
      lastText: null,
      renderedMarkdown: false,
      // Fold state: what the state last applied, and whether the person has
      // since moved it (`{ open, manual }` per block id).
      details: null,
      children: null,
      summaryText: null,
      seen: false,
      applied: false,
      fold: { open: false, manual: false },
    };

    if (block.kind === 'you' || block.kind === 'queued') {
      const surface = document.createElement('div');
      const actions = document.createElement('div');
      const rewind = document.createElement('button');
      const copy = document.createElement('button');

      surface.className = 'prompt-surface';
      actions.className = 'msg-actions';

      rewind.type = 'button';
      rewind.className = 'act-icon';
      rewind.title = 'rewind';
      rewind.setAttribute('aria-label', 'rewind');
      rewind.append(icon('rewind'));
      rewind.addEventListener('click', () => this.handlers.onRewindBlock(entry.id));

      copy.type = 'button';
      copy.className = 'act-icon';
      copy.title = 'copy';
      copy.setAttribute('aria-label', 'copy prompt');
      copy.append(icon('copy'));
      copy.addEventListener('click', () => {
        void Promise.resolve(this.handlers.onCopyText(entry.lastText ?? '', entry.body)).then((result) => {
          if (result === 'copied') flashCheck(copy, 'copy');
        });
      });

      if (block.kind === 'you') actions.append(rewind);
      actions.append(copy);
      li.append(surface, actions);
      entry.body = surface;
    } else if (block.kind === 'answer') {
      const body = document.createElement('div');
      const more = document.createElement('button');
      const actions = document.createElement('div');
      const copy = document.createElement('button');

      body.className = 'md';
      more.type = 'button';
      more.className = 'more-btn';
      more.hidden = true;
      more.addEventListener('click', () => {
        entry.expanded = true;
        entry.lastText = null;
        this.handlers.onNeedRedraw();
      });

      actions.className = 'msg-actions';
      copy.type = 'button';
      copy.className = 'act-icon';
      copy.title = 'copy response';
      copy.setAttribute('aria-label', 'copy response');
      copy.append(icon('copy'));
      copy.addEventListener('click', () => {
        void Promise.resolve(this.handlers.onCopyText(entry.lastText ?? '', entry.body)).then((result) => {
          if (result === 'copied') flashCheck(copy, 'copy');
        });
      });

      actions.append(copy);
      li.append(body, more, actions);
      entry.body = body;
      entry.more = more;
    } else if (folds(block)) {
      const details = document.createElement('details');
      const summary = document.createElement('summary');
      const closed = icon('fold');
      const unfolded = icon('unfold');
      const head = document.createTextNode('');
      const pre = document.createElement('pre');
      const more = document.createElement('button');

      details.className = 'block-details';
      closed.classList.add('fold-mark', 'fold-closed');
      unfolded.classList.add('fold-mark', 'fold-open');
      pre.className = 'block-body-pre';
      more.type = 'button';
      more.className = 'more-btn';
      more.hidden = true;
      more.addEventListener('click', () => {
        entry.expanded = true;
        entry.lastText = null;
        this.handlers.onNeedRedraw();
      });

      // The summary holds a mark and one text node, and the text node is the
      // only text it has: `summary.textContent` is the block's own head.
      summary.append(closed, unfolded, head);
      details.append(summary, pre, more);
      details.addEventListener('toggle', () => {
        // A fold this page set is not the person's: only a change away from
        // what was applied is one, and it is theirs from then on.
        if (details.open === entry.applied) return;
        entry.applied = details.open;
        entry.fold = { open: details.open, manual: true };
      });

      li.append(details);
      entry.details = details;
      entry.summaryText = head;
      entry.body = pre;
      entry.more = more;
    } else if (block.kind === 'footer') {
      const stats = document.createElement('div');

      stats.className = 'turn-stats';
      li.append(stats);
      entry.body = stats;
    } else {
      const line = document.createElement('div');

      line.className = 'block-line';
      li.append(line);
      entry.body = line;
    }

    return entry;
  }

  paintBlock(entry, block, readMarkdown, zoomChanged) {
    const depth = clampDepth(block.depth);

    entry.li.dataset.depth = String(depth);
    entry.li.dataset.active = String(block.active === true);
    entry.li.style.setProperty('--depth', String(depth));

    if (block.kind === 'you' || block.kind === 'queued') {
      const content = block.text || block.head;

      if (entry.lastText !== content) {
        entry.lastText = content;
        setText(entry.body, content);
      }
      return;
    }

    if (block.kind === 'answer') {
      const full = block.text || block.head;

      if (entry.lastText === full && entry.renderedMarkdown) return;
      entry.lastText = full;

      const truncated = !entry.expanded && full.length > BLOCK_PREVIEW;
      const shown = truncated ? full.slice(0, BLOCK_PREVIEW) : full;

      entry.more.hidden = !truncated;
      if (truncated) {
        setText(entry.more, `show all (${full.length.toLocaleString()} chars)`);
      }

      const tokens = this.markupCount < MARKUP_MOST ? readMarkdown(shown) : null;

      if (Array.isArray(tokens) && this.markupCount + tokens.length <= MARKUP_MOST) {
        this.markupCount += tokens.length;
        // A choice of the growing answer survives the rewrite that grows it.
        const chosen = readChoice(entry.body);

        entry.body.replaceChildren(
          renderMarkdown(tokens, (code, btn) => {
            const fallback = btn.parentElement?.querySelector('pre') ?? null;

            void Promise.resolve(this.handlers.onCopyText(code, fallback)).then((result) => {
              if (result !== 'copied' && result !== 'selected') return;
              btn.textContent = result;
              setTimeout(() => {
                btn.textContent = 'copy';
              }, 1200);
            });
          }),
        );
        restoreChoice(entry.body, chosen);
        entry.renderedMarkdown = true;
      } else {
        setText(entry.body, shown);
        entry.renderedMarkdown = false;
      }
      return;
    }

    if (entry.folding) {
      const head = block.head || block.kind;

      if (entry.lastHead !== head) {
        entry.lastHead = head;
        if (entry.summaryText.data !== head) entry.summaryText.data = head;
      }

      this.applyFold(entry, block, zoomChanged);

      const full = block.text || '';

      entry.body.hidden = full === '';
      if (entry.lastText !== full) {
        entry.lastText = full;
        const truncated = !entry.expanded && full.length > BLOCK_PREVIEW;
        const shown = truncated ? full.slice(0, BLOCK_PREVIEW) : full;

        setText(entry.body, shown);
        entry.more.hidden = !truncated;
        if (truncated) {
          setText(entry.more, `show all (${full.length.toLocaleString()} chars)`);
        }
      }
      return;
    }

    const line = [block.head, block.text].filter(Boolean).join(' · ');

    if (entry.lastText !== line) {
      entry.lastText = line;
      setText(entry.body, line);
    }
  }

  /**
   * The prompt before or after the one at the top of the reading frame: the
   * page's own way back through a long turn.
   */
  jumpPrompt(way) {
    const prompts = [...this.dom.blocks.querySelectorAll('.block[data-kind="you"]')];

    if (prompts.length === 0) return null;

    // What counts as read: a prompt with its first line at the top of the frame,
    // or above it. The margins keep the prompt already at the top from matching.
    const line = this.dom.transcript.getBoundingClientRect().top;
    const tops = prompts.map((node) => node.getBoundingClientRect().top);
    let at = -1;

    if (way === 'prev') {
      for (let index = 0; index < tops.length; index += 1) {
        if (tops[index] < line - 8) at = index;
      }
      if (at < 0) at = 0;
    } else {
      for (let index = 0; index < tops.length; index += 1) {
        if (tops[index] > line + 8) {
          at = index;
          break;
        }
      }
      if (at < 0) at = tops.length - 1;
    }

    const node = prompts[at];

    node.scrollIntoView({ behavior: reducedMotion() ? 'auto' : 'smooth', block: 'start' });

    return node;
  }

  /**
   * `fold all` / `unfold all`: every fold drawn takes the choice, and keeps it
   * across the repaints that follow. A focused summary stays focused.
   */
  setAllFolds(open) {
    let changed = 0;

    for (const entry of this.entries.values()) {
      if (!entry.details) continue;

      entry.applied = open;
      entry.fold = { open, manual: true };
      if (entry.details.open !== open) entry.details.open = open;
      changed += 1;
    }

    return changed;
  }

  renderTurnSpine(blocks) {
    const prompts = blocks.filter((b) => b.kind === 'you');

    if (prompts.length < 2) {
      this.spineKey = '';
      this.dom.turnSpine.hidden = true;
      this.dom.turnSpine.replaceChildren();
      return;
    }

    const key = prompts
      .map((prompt) => `${prompt.id}:${previewPrompt(String(prompt.text || prompt.head || ''))}`)
      .join('\n');

    // Every tick is a focusable button: rebuilding them on each 1 Hz tick would
    // drop the focus and the keyboard place the person had on the spine.
    if (key === this.spineKey) return;

    this.spineKey = key;

    const frag = document.createDocumentFragment();

    prompts.forEach((prompt, idx) => {
      const btn = document.createElement('button');
      const tip = document.createElement('span');
      const bar = document.createElement('span');

      btn.type = 'button';
      btn.className = 'spine-tick';
      btn.dataset.blockId = prompt.id;
      tip.className = 'spine-tip';
      tip.textContent = `${idx + 1} · ${previewPrompt(String(prompt.text || prompt.head || ''))}`;
      bar.className = 'spine-bar';

      btn.append(tip, bar);
      btn.addEventListener('click', () => {
        const node = this.entries.get(prompt.id)?.li;

        node?.scrollIntoView({ behavior: reducedMotion() ? 'auto' : 'smooth', block: 'start' });
      });
      frag.append(btn);
    });

    this.dom.turnSpine.replaceChildren(frag);
    this.dom.turnSpine.hidden = false;
  }

  /** Coalesces spine reads into one frame: streaming repaints many blocks. */
  syncActiveSpineTick() {
    if (this.spineFrame) return;
    this.spineFrame = requestAnimationFrame(() => {
      this.spineFrame = 0;
      this.paintActiveSpineTick();
    });
  }

  paintActiveSpineTick() {
    if (this.dom.turnSpine.hidden) return;

    const top = this.dom.transcript.getBoundingClientRect().top + 80;
    let activeId = null;

    for (const tick of this.dom.turnSpine.children) {
      const node = this.entries.get(tick.dataset.blockId)?.li;

      if (!node) continue;
      if (node.getBoundingClientRect().top <= top) {
        activeId = tick.dataset.blockId;
      }
    }

    const fallback = this.dom.turnSpine.firstElementChild?.dataset.blockId ?? null;
    const chosen = activeId ?? fallback;

    for (const tick of this.dom.turnSpine.children) {
      tick.dataset.active = String(tick.dataset.blockId === chosen);
    }
  }
}
