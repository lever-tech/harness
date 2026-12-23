// The conversation: prompts on the right, replies as prose, work as a tree
// of folds, a turn's own line under it, and a spine of the prompts beside it.
// Only the work in progress moves, and only at one place of it.

import { icon } from '../icons.mjs';
import { renderMarkdown, MARKUP_MOST } from '../markdown.mjs';
import { Front } from '../reveal.mjs';
import { DRAWN, DRAWN_MOST } from '../objects.mjs';
import { clampDepth, NARROW, neighbor, order, setText, WAITING_ATTENTION } from './sidebar.mjs';

export const BLOCK_PREVIEW = 12_000;

/** A file's size as a person reads it: `812 KiB`, `1.4 MiB`. */
function fileSize(bytes) {
  if (bytes < 1024) return `${bytes} bytes`;
  if (bytes < 0xa0_0000) return `${Math.ceil(bytes / 1024)} KiB`;

  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}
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

/** The width of one cell in `node`'s font, or 0 where it is not on the page. */
function cellWidth(node) {
  if (node === null || !node.isConnected) return 0;

  const probe = document.createElement('span');
  probe.style.cssText = 'position:absolute;visibility:hidden;width:1ch;height:0;';
  node.append(probe);
  const width = probe.getBoundingClientRect().width;
  probe.remove();

  return width;
}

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

/**
 * The kinds whose lines fold: a call, an agent, a thought, a failed request
 * (what it was, then the cause it gave), a work list, a list of them.
 */
const FOLDING = new Set(['call', 'agent', 'thought', 'failed', 'work', 'group']);

/** How long a word a control says after it acted (`copied`) stands. */
const SAID_MS = 1100;

/** The kinds a tap on a phone shows the actions of. */
const ACTING = new Set(['you', 'queued', 'answer', 'footer']);

/** The kinds whose head is a request a person reads: what the page's one row
 *  cuts from one is read whole where the fold opens. */
const REQUESTING = new Set(['call', 'agent']);

/**
 * Where the light of a block stands: at the front of words still being written
 * inside a row that holds them, and sweeping the row once they are whole or
 * fill it.
 *
 * Only a thought's head is drawn up to a front a character at a time — the
 * first line of what the session is thinking — and only it is held there. The
 * light never goes back to a front it has let go of: `at` is where it stood
 * last, and `sweep` is for good.
 */
export function lightAt({ kind, writing, cut, at }) {
  if (at === 'sweep') return 'sweep';
  if (kind === 'thought' && writing === true && cut !== true) return 'front';

  return 'sweep';
}

/**
 * The clock of the one light a row holds, from the width the head was drawn in
 * and the width of a cell: a period is the row's cells and 24 more, a cell a
 * frame of 50 ms. A light that let go of a front starts with its crown on the
 * last of the words, which is a delay back into the period; one that never
 * held a front comes in from the left. A row not measured yet takes 48 cells.
 */
export function shineClock(width, ch, held) {
  const cells = typeof width === 'number' && width > 0 && ch > 0 ? width / ch : 24;
  const time = Math.round((cells + 24) * 50);
  const delay = held ? Math.round((Math.max(cells, 1) + 23) * 50) : 0;

  return { time: `${time}ms`, delay: `${-delay}ms` };
}

/**
 * The head of a fold in its two parts: what the row calls the thing, join and
 * all, and the words it shows of it. The terminal draws the same head the same
 * way — the label whole, the words written up to the front of them — so only
 * the words are ever held back here. A head with no join in it says the label
 * alone and has no words to write.
 */
export function headParts(head) {
  const join = head.indexOf(' · ');

  return join < 0
    ? { label: head, words: '' }
    : { label: head.slice(0, join + 3), words: head.slice(join + 3) };
}

/**
 * What a fold says under the head it draws: the owner's detail, and above it
 * the head whole where the row the page gave it cut that head and the detail
 * does not carry the request already — `carried`, which the owner says of the
 * text it sent. A head a row holds says nothing here: what the person can
 * already read is read once.
 */
export function foldText(head, text, cut, carried) {
  if (!cut || carried) return text;

  return text === '' ? head : `${head}\n${text}`;
}

/**
 * What a row says of the head it draws: the width it holds and whether it cuts
 * that head, or nothing where no page measures it — a row inside a fold that
 * is closed, or one out of the page — and its fold keeps what it last said.
 * A row here is `{ isConnected, clientWidth, scrollWidth }`, which is all of
 * one this rule touches.
 */
export function rowCut(row) {
  const width = row.clientWidth;

  if (!row.isConnected || width === 0) return null;

  return { width, cut: row.scrollWidth > width };
}

/**
 * Whether a fold's row is due to be measured in this batch. A row no page
 * measures — one inside a fold that is closed, or one out of the page — is no
 * claim on the fold: it says nothing, and stops asking. A row whose head, text
 * and width are what they were last measured at says nothing new either.
 */
export function rowDue(state, row) {
  if (row === null) return false;

  return state.foldDue || state.cutWidth !== row.width;
}

/**
 * Whether a block shows as a `<details>`: every group the log folds, and the
 * leaf kinds that hold detail of their own. `saying` is a plain block and
 * never folds, so a growing answer is never inside a closed one.
 */
function folds(block) {
  return block.group === true || FOLDING.has(block.kind);
}

/** Puts `entries` in `container` in this order, moving only what is out of place. */
function previewPrompt(text) {
  const flat = text.replace(/\s+/g, ' ').trim();

  return flat.length > 42 ? `${flat.slice(0, 42)}…` : flat;
}

/**
 * Whether the session shown has said nothing: the state says its log holds no
 * turn and that the window begins where that log does, and nothing of it is
 * drawn here. What is drawn is this page's to know — a queued prompt is a
 * block before any turn has begun — so the two are taken together.
 */
export function saysNothing(state, blocks) {
  return Boolean(state?.blank) && blocks.length === 0;
}

const REDUCED_MOTION = matchMedia('(prefers-reduced-motion: reduce)');

function reducedMotion() {
  return REDUCED_MOTION.matches;
}

/** What the renderer puts in a body for itself is not the reply arriving: the
 *  words of a control are the control's own, and the name of a code block is
 *  marked hidden from a reader. Neither is shown out nor counted as text.
 */
const chrome = 'button, [aria-hidden="true"]';

/** The text under `root`, in reading order, with the renderer's own words left
 *  out of it. */
function textUnder(root) {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const nodes = [];

  for (let node = walker.nextNode(); node !== null; node = walker.nextNode()) {
    if (node.parentElement?.closest(chrome) === null) nodes.push(node);
  }

  return nodes;
}

/**
 * The text a block's body draws, gathered into the boxes it is drawn in, in
 * reading order: every child of the body is a box — a paragraph, a fenced
 * block, a rule with no text of its own at all — with the text nodes under it.
 * Text drawn straight into the body is a box with `el: null`, since there is no
 * element of its own to put out of the page.
 *
 * Every box counts, textless ones included: what the front has not reached has
 * to leave the page whether or not it has words, or a reply shows the shape of
 * the answer it has not written yet.
 */
function textBoxes(body) {
  const boxes = [];
  let loose = null;

  for (const child of body.childNodes) {
    if (child.nodeType === Node.TEXT_NODE) {
      if (loose === null) {
        loose = { el: null, nodes: [] };
        boxes.push(loose);
      }

      loose.nodes.push(child);
      continue;
    }

    if (child.nodeType !== Node.ELEMENT_NODE || child.matches(chrome)) continue;

    boxes.push({ el: child, nodes: textUnder(child) });
  }

  return boxes;
}

/** A word-labelled control: an item's own action, named for what it does. */
function actButton(act, label) {
  const button = document.createElement('button');

  button.type = 'button';
  button.dataset.act = act;
  button.textContent = act;
  button.setAttribute('aria-label', label);

  return button;
}

/** Says `word` on `button` for a moment, then its own word again. */
function say(button, word) {
  const own = button.dataset.act;

  button.textContent = word;
  setTimeout(() => {
    button.textContent = own;
  }, SAID_MS);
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
    // The entry each drawn `<li>` is, for what is found by walking the page.
    this.byLi = new WeakMap();
    // The one block that moves, or null, and where its light stands on it.
    this.moving = null;
    this.light = null;
    // The block a tap on a phone showed the actions of, or null.
    this.touched = null;
    this.followTail = true;
    /** The column, and the height it is held at while a click may not scroll. */
    this.column = this.dom.blocks.parentElement;
    this.heldHeight = null;
    this.pendingScrollTop = null;
    this.restoringScroll = false;
    this.renderedFirst = null;
    this.markupCount = 0;
    this.spineKey = '';
    this.questionActive = false;
    this.spineFrame = 0;
    // The answers and thoughts being shown a little at a time, and the one
    // frame that brings their fronts forward.
    this.revealing = new Set();
    this.revealFrame = 0;
    this.zoom = null;
    // What the owner listed and the page shows: a swipe's neighbours come from
    // here, never from a copy of its own.
    this.sessions = [];
    this.selected = null;
    // The one gesture in flight, or null: `{ x0, y0, t0, phase, target, node }`.
    this.swipe = null;
    // The frame a batch of fold measurements waits on, and the width the
    // transcript last had: a page no narrower and no wider asks nothing.
    this.foldFrame = 0;
    this.transcriptWidth = this.dom.transcript.clientWidth;
    // Whether there is a turn before the first one drawn, and whether the owner
    // will take the ask for it now: the sentinel at the top of the column is
    // what reports the reach, and one ask stands until the owner answers.
    this.earlier = { wanted: false, ready: false };
    this.earlierSeen = false;
    this.earlierAsked = false;
    // The prompts the state says can go back, by block name: the only rows
    // that draw the way back.
    this.rewindable = new Set();

    // The way back through the history is the scroll position's own: a sentinel
    // above the first block, and one observer on the scroller. It is not a
    // control, it is never in the page's tab order, and reaching it asks for
    // the turn before this one; what arrives lands above the scroll position,
    // which `render` keeps exactly where it was.
    this.earlierObserver = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) this.earlierSeen = entry.isIntersecting;
        this.maybeEarlier();
      },
      { root: this.dom.transcript, rootMargin: '400px 0px 0px 0px' },
    );
    this.earlierObserver.observe(this.dom.earlier);

    this.dom.latest.addEventListener('click', () => {
      // Asking for the tail is the person taking the position: nothing pending wins over it.
      this.pendingScrollTop = null;
      this.followTail = true;
      this.dropHeldView();
      this.scrollToTail();
      this.syncLatestButton();
      this.handlers.onLatest?.();
    });
    // The frame changes height under the page when the composer grows (a
    // longer draft, an approval, the palette): a page that was following the
    // tail keeps it, so the newest line never sits behind the composer.
    new ResizeObserver(() => {
      const width = this.dom.transcript.clientWidth;

      // A narrower page cuts heads that stood whole, and a wider one holds
      // ones it cut; a frame changing height under a longer draft changes no
      // row, and asks no fold to read its head again.
      if (width !== this.transcriptWidth) {
        this.transcriptWidth = width;
        this.scheduleFolds();
      }
      if (this.followTail && this.pendingScrollTop === null && this.dom.transcript.clientHeight > 0) {
        this.scrollToTail();
      }
    }).observe(this.dom.transcript);
    this.dom.transcript.addEventListener('scroll', () => {
      // A position being restored is not the person leaving the tail.
      if (!this.restoringScroll) this.followTail = this.atTail();
      this.releaseView();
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

    // A tap on a phone shows what an item can do; a hover does on a desktop.
    this.dom.transcript.addEventListener('pointerup', (event) => this.touch(event));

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
   * doing — reading a choice, a scroller still holding content, the open palette,
   * the OS's own edge — leaves the gesture to whoever has it.
   */
  startSwipe(event) {
    if (this.swipe !== null) return;
    if (event.pointerType !== 'touch' || !event.isPrimary) return;
    if (!NARROW.matches) return;
    if (this.dom.app.dataset.view !== 'conversation') return;
    if (this.dom.app.dataset.palette === 'open') return;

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

  /** Shows the actions of the item a touch lifted on, and hides the last one's. */
  touch(event) {
    // A drag that became a swipe is the swipe's; a touch that did not move is a tap.
    if (event.pointerType !== 'touch' || (this.swipe !== null && this.swipe.phase !== 'tracked')) return;
    if (!(event.target instanceof Element)) return;
    // A turn's own line is a control, but a tap on it is still a tap on the
    // turn: it is where the copy word it holds is revealed from.
    if (event.target.closest('button, a') && event.target.closest('.tele-line') === null) return;

    const block = event.target.closest('.block');
    const next = block !== null && ACTING.has(block.dataset.kind) ? block : null;

    if (next === this.touched) return;

    this.touched?.removeAttribute('data-touched');
    next?.setAttribute('data-touched', '');
    this.touched = next;

    // A tap on the strip the words hang from only lifts them: the words are
    // live by the time the same tap's click arrives, so that click is carried
    // to whichever word appeared under the finger. Only a second tap presses.
    if (event.target.closest('.acts') !== null) this.swallowNextClick();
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

  /**
   * Where a conversation is read again when the page shows it once more: the
   * tail it was following, or the place it was left at, from the draft's own
   * record of the session.
   */
  restoreReading(entry) {
    this.dropHeldView();
    this.followTail = entry ? entry.followTail : true;
    this.pendingScrollTop = entry && !entry.followTail && typeof entry.scrollTop === 'number' ? entry.scrollTop : null;
  }

  /**
   * Before the person opens or closes an item: nothing they click scrolls the
   * view. The page keeps the height it needs to stand where it stands, since
   * one that closes at the tail would end above it and be pulled down.
   */
  holdView() {
    const el = this.dom.transcript;

    this.heldHeight = el.scrollTop + el.clientHeight;
    this.column.style.minHeight = `${this.heldHeight}px`;
    this.followTail = false;
  }

  /** After it: the tail is followed only where it is still in sight. */
  settleView() {
    this.followTail = this.atTail();
    this.syncLatestButton();
  }

  /** Gives back the height held under the history as the person scrolls up off it. */
  releaseView() {
    const el = this.dom.transcript;
    const needed = el.scrollTop + el.clientHeight;

    if (this.heldHeight === null || needed >= this.heldHeight) return;

    this.heldHeight = needed;
    this.column.style.minHeight = `${needed}px`;
  }

  dropHeldView() {
    this.heldHeight = null;
    this.column.style.minHeight = '';
  }

  /**
   * After the page itself opened, closed or grew something: one who was at the
   * tail keeps it, and the way back to it follows what now shows.
   */
  keepTail() {
    if (this.followTail) this.scrollToTail();
    this.syncLatestButton();
  }

  syncLatestButton() {
    const label = this.questionActive ? 'review approval' : 'go to bottom';

    if (this.dom.latest.getAttribute('aria-label') !== label) {
      this.dom.latest.setAttribute('aria-label', label);
      this.dom.latest.title = label;
    }
    this.dom.latest.hidden = this.followTail || this.dom.viewportWrap.hidden;
  }

  /** Drops every drawn block and spine tick, keeping where the view must land. */
  clearBlocks() {
    if (this.revealFrame !== 0) cancelAnimationFrame(this.revealFrame);
    this.revealFrame = 0;
    this.revealing.clear();
    this.entries.clear();
    this.moving = null;
    this.light = null;
    this.touched = null;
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
    this.earlier = { wanted: false, ready: false };
    this.earlierAsked = false;
    // A session coming in is read from its own top: the sentinel is looked at
    // again rather than left holding the last session's reach.
    this.earlierSeen = false;
    this.earlierObserver.unobserve(this.dom.earlier);
    this.earlierObserver.observe(this.dom.earlier);
    // A session coming in is drawn where its history will be, not as an empty
    // one: the mark is for a session known to have nothing said.
    this.dom.app.dataset.empty = 'false';
    this.dom.viewportWrap.hidden = false;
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
      this.finishReveal(this.entries.get(id));
      this.entries.get(id)?.li.remove();
      this.entries.delete(id);
    }
  }

  render(state, readMarkdown) {
    const hasSession = Boolean(state?.selected);
    const blocks = state?.blocks ?? null;

    // The prompts that can go back: the state names them, because whether a
    // jump changes anything is the log's to say and no part of a block's own.
    this.rewindable = new Set(state?.rewindable ?? []);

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
      // A session not made yet has nothing said: the mark, and the composer.
      this.dom.app.dataset.empty = 'true';
      this.dom.viewportWrap.hidden = true;
      this.dom.latest.hidden = true;
      return;
    }

    const partialVisible = Boolean(state.partial);

    // The top of the column is the way back through the history: it stands
    // while there is a turn before the first one drawn, and the owner's
    // `earlier_ready` says whether it will take the ask for it now.
    this.earlier = { wanted: Boolean(state.older), ready: Boolean(state.earlier_ready) };
    if (!this.earlier.ready) this.earlierAsked = false;
    this.dom.earlier.hidden = !this.earlier.wanted;
    this.dom.partial.hidden = !partialVisible;
    if (partialVisible) {
      setText(this.dom.partial, 'showing recent window');
    }
    this.dom.windowHead.hidden = !partialVisible;
    // A page short enough to hold the sentinel on screen loads the next turn
    // without a gesture: out of this frame, so the exchange it starts is not
    // one the page is in the middle of drawing.
    if (this.earlierSeen) queueMicrotask(() => this.maybeEarlier());

    if (blocks === null) {
      this.syncLatestButton();
      return;
    }

    // A session that has said nothing shows the mark and gives the pane up
    // for it; one whose records have not arrived, and one gone back before
    // its first turn, are neither. The state says whether the log has said
    // anything, and what is drawn here says whether anything is showing: a
    // window with nothing drawn yet draws nothing and hides nothing.
    const isEmpty = saysNothing(state, blocks);

    this.dom.app.dataset.empty = String(isEmpty);
    this.dom.viewportWrap.hidden = isEmpty;

    if (blocks.length === 0) {
      this.clearBlocks();
      this.dom.latest.hidden = true;
      return;
    }

    const visible = this.dom.transcript.clientHeight > 0;
    const firstBefore = this.renderedFirst;
    const wasAtTail = visible && this.pendingScrollTop === null && (this.followTail || this.atTail());
    // What is kept in place is the block that was first, and it is measured
    // only when the page is not following the tail: a stream redraw at the tail
    // emits no layout read of the transcript at all.
    const firstNode = !wasAtTail && visible && firstBefore ? this.entries.get(firstBefore)?.li : null;
    const firstTop = firstNode ? firstNode.getBoundingClientRect().top : null;

    this.reconcileBlocks(blocks, readMarkdown, state.zoom);
    this.paintMotion();
    this.paintCopies();
    this.renderTurnSpine(blocks);

    if (!visible) {
      this.syncLatestButton();
      return;
    }

    if (wasAtTail) {
      this.scrollToTail();
      this.followTail = true;
    } else if (firstBefore && firstTop !== null) {
      // The block that was first, wherever the draw put it: a turn read in
      // above it moves it down by exactly the height it added, and the scroll
      // position takes that height back, so nothing of what is being read
      // moves. This is the same number `scrollHeight` grew by, measured on the
      // one node that shows it.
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
        this.finishReveal(entry);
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
      this.finishReveal(this.entries.get(id));
      this.entries.get(id)?.li.remove();
      this.entries.delete(id);
    }

    if (this.touched !== null && !this.touched.isConnected) this.touched = null;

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

    for (const [container, entries] of containers) order(container, entries, (e) => e.li);

    for (const entry of this.entries.values()) {
      if (entry.children) entry.children.hidden = entry.children.childElementCount === 0;
    }

    // The rows a redraw built have no width until they stand in the page, so
    // what they cut is measured a frame from now: one batch of frames reads
    // every row of this redraw at once.
    this.scheduleFolds();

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
      shown: null,
      cut: false,
      cutWidth: null,
      carried: false,
      foldDue: false,
      renderedMarkdown: false,
      // The files drawn under it, and which they are.
      files: null,
      filesShown: '',
      // How far of an arriving answer this shows, or null while it is whole.
      reveal: null,
      // The same for the head of a fold whose words are still being written.
      headReveal: null,
      // Whether the state says this block's head words are still being
      // written, and where its light stood last: `front`, `sweep`, or nowhere.
      writing: false,
      light: null,
      // Fold state: what the state last applied, and whether the person has
      // since moved it (`{ open, manual }` per block id).
      details: null,
      children: null,
      summaryText: null,
      // A fold's head as it is drawn: the label, which is never written, and
      // the words, which are — the two nodes `headParts` splits it into.
      headLabel: null,
      headWords: null,
      headText: null,
      seen: false,
      applied: false,
      fold: { open: false, manual: false },
    };

    this.byLi.set(li, entry);

    if (block.kind === 'you' || block.kind === 'queued') {
      this.buildPrompt(entry, block);
    } else if (block.kind === 'answer') {
      this.buildAnswer(entry);
    } else if (folds(block)) {
      this.buildFold(entry);
    } else if (block.kind === 'footer') {
      this.buildFooter(entry);
    } else {
      const line = document.createElement('div');

      line.className = 'block-line';
      li.append(line);
      entry.body = line;
    }

    return entry;
  }

  /** A prompt: the person's words on the right, rewind and copy under them. */
  buildPrompt(entry, block) {
    const prompt = document.createElement('div');
    const bubble = document.createElement('div');
    const acts = document.createElement('div');
    const copy = actButton('copy', 'copy prompt');

    prompt.className = 'prompt';
    bubble.className = 'bubble';
    acts.className = 'acts';

    if (block.kind === 'you') {
      const rewind = actButton('rewind', 'rewind to before this prompt');

      rewind.addEventListener('click', () => this.handlers.onRewindBlock(entry.id));
      acts.append(rewind);
      entry.rewind = rewind;
      // One drawn before the state said it could go back stays, and is shown
      // only while the state still says so.
      rewind.hidden = !this.rewindable.has(entry.id);
    }

    copy.addEventListener('click', () => this.copy(entry.lastText ?? '', bubble, copy));
    acts.append(copy);
    prompt.append(bubble, acts);
    entry.li.append(prompt);
    entry.body = bubble;
  }

  /** A reply: prose, as long as the page may hold, and copy under it. */
  buildAnswer(entry) {
    const body = document.createElement('div');
    const acts = document.createElement('div');
    const copy = actButton('copy', 'copy reply');

    body.className = 'md';
    acts.className = 'acts';
    copy.addEventListener('click', () => this.copy(entry.lastText ?? '', body, copy));
    acts.append(copy);
    entry.li.append(body, this.moreButton(entry), acts);
    entry.body = body;
  }

  /**
   * Work: a summary that is the block's head and nothing else, what it holds
   * under it, and the blocks it holds in a list of their own.
   */
  buildFold(entry) {
    const details = document.createElement('details');
    const summary = document.createElement('summary');
    const head = document.createElement('span');
    const label = document.createElement('span');
    const words = document.createElement('span');
    const pre = document.createElement('pre');

    details.className = 'block-details';
    head.className = 'head';
    // The head is two nodes: what the row calls the thing, which is never
    // written, and the words, which the reveal writes as far as it has read.
    head.append(label, words);
    pre.className = 'block-body-pre';

    // The chevron has no text: `summary.textContent` is the block's own head.
    summary.append(icon('twist'), head);
    details.append(summary, pre, this.moreButton(entry));
    details.addEventListener('toggle', () => {
      // What moves follows what shows, whoever opened it.
      this.paintMotion();
      // What this fold holds stands in the page now, or no longer does: the
      // rows under it read their width again.
      this.scheduleFolds();
      // A fold this page set is not the person's: only a change away from
      // what was applied is one, and it is theirs from then on.
      if (details.open === entry.applied) {
        this.keepTail();
        return;
      }
      this.settleView();
      entry.applied = details.open;
      entry.fold = { open: details.open, manual: true };
    });

    summary.addEventListener('click', () => this.holdView());

    entry.li.append(details);
    entry.details = details;
    entry.summaryText = head;
    entry.headLabel = label;
    entry.headWords = words;
    entry.body = pre;
  }

  /**
   * A turn's own line: what it took and cost, on one line that never wraps,
   * the reply's copy beside it, and the whole ledger under it on a click.
   */
  buildFooter(entry) {
    const tele = document.createElement('div');
    const line = document.createElement('button');
    const copy = actButton('copy', 'copy reply');
    const detail = document.createElement('pre');

    tele.className = 'tele';
    line.type = 'button';
    line.className = 'tele-line';
    line.setAttribute('aria-expanded', 'false');
    detail.className = 'tele-detail';
    detail.hidden = true;

    line.addEventListener('click', () => {
      this.holdView();
      detail.hidden = !detail.hidden;
      line.setAttribute('aria-expanded', String(!detail.hidden));
      this.settleView();
    });
    copy.addEventListener('click', () => {
      const reply = this.replyOf(entry.li);

      if (reply !== null) this.copy(reply.lastText ?? '', reply.body, copy);
    });

    tele.append(line, copy);
    entry.li.append(tele, detail);
    entry.body = line;
    entry.detail = detail;
    entry.copy = copy;
  }

  /** `show all`, for a block longer than the page draws at first. */
  moreButton(entry) {
    const more = document.createElement('button');

    more.type = 'button';
    more.className = 'more-btn';
    more.hidden = true;
    more.addEventListener('click', () => {
      entry.expanded = true;
      entry.lastText = null;
      this.handlers.onNeedRedraw();
    });
    entry.more = more;

    return more;
  }

  copy(text, node, button) {
    void Promise.resolve(this.handlers.onCopyText(text, node)).then((result) => {
      if (result === 'copied' || result === 'selected') say(button, result);
    });
  }

  /** The reply a turn's line is under: the last one since its prompt. */
  replyOf(footer) {
    for (let li = footer.previousElementSibling; li !== null; li = li.previousElementSibling) {
      const kind = li.dataset.kind;

      if (kind === 'answer') return this.byLi.get(li) ?? null;
      if (kind === 'you' || kind === 'footer') return null;
    }

    return null;
  }

  /** A turn's line offers copy where its turn has a reply to copy. */
  paintCopies() {
    for (const entry of this.entries.values()) {
      if (entry.kind === 'footer') entry.copy.hidden = this.replyOf(entry.li) === null;
    }
  }

  /**
   * Puts motion on the one block whose work is in progress where it shows:
   * the last running block of the page, or, where it is open, the last
   * running block inside it, down to the one whose work is out of sight.
   * Whatever the block is — a call, an agent, a folded list — its words
   * carry the light, and the light is somewhere of two:
   *
   * - `front`, while the words are still arriving and the row holds all of
   *   them: the crown stands at their end, where the reveal's front is, and
   *   the words are what moves;
   * - `sweep`, once they fill the row or stop arriving: one light every
   *   tile's width, moving a fixed distance in a fixed time.
   */
  paintMotion() {
    let li = null;

    for (const node of this.dom.blocks.children) {
      if (node.dataset.active === 'true') li = node;
    }

    let entry = li === null ? null : this.byLi.get(li) ?? null;

    while (entry?.details?.open && entry.children !== null) {
      let inner = null;

      for (const node of entry.children.children) {
        if (node.dataset.active === 'true') inner = node;
      }

      if (inner === null) break;
      entry = this.byLi.get(inner) ?? null;
    }

    const next = entry !== null && entry.details !== null ? entry : null;
    const light = next === null ? null : this.lightOf(next);

    if (this.moving !== null && (this.moving !== next || this.light !== light)) {
      delete this.moving.li.dataset.motion;
    }

    if (next !== null) next.li.dataset.motion = light;

    this.moving = next;
    this.light = light;
  }

  /**
   * Where the light of the block `entry` stands: at the front of words that
   * are still arriving inside the row they are drawn in, and sweeping the row
   * otherwise.
   *
   * The words are still being written while the state says so — the head of a
   * thought is the first line of what it is thinking, and that line is whole
   * when the stream ends it — and the row holds them while it does not cut
   * them, which is what `measureFolds` reads of the head.
   */
  lightOf(entry) {
    const light = lightAt({
      kind: entry.kind,
      writing: entry.writing,
      cut: entry.cut,
      at: entry.light,
    });

    // The row's light comes round in its own width. One that lets go of the
    // front it was held at goes on from the cell the crown stood on, which is
    // the width the head was drawn in.
    if (light === 'sweep' && entry.light !== 'sweep') {
      const clock = shineClock(entry.cutWidth, cellWidth(entry.summaryText), entry.light === 'front');

      entry.li.style.setProperty('--shine-time', clock.time);
      entry.li.style.setProperty('--shine-delay', clock.delay);
    }

    entry.light = light;

    return light;
  }

  /**
   * Begin, keep, or end showing an arriving answer a little more of itself as
   * the stream takes its time: `grown` says its text came further, `arriving`
   * whether it is still coming and the person wants it to move.
   *
   * The page holds the whole of what arrived, and what is past the front is
   * taken out of the page rather than painted over it: the box it would stand
   * in goes and the text of it comes out of its nodes, so nothing a person
   * cannot see can be selected or read out to them, no empty code frame or
   * list of bullets stands in for a reply not yet written, and the answer
   * grows into its place instead of keeping room for itself. The pace is the
   * stream's own, measured from when each part of it arrived — see
   * `reveal.mjs`. What the copy commands hand out is what has arrived, as it
   * was before any of this.
   */
  revealAnswer(entry, grown, arriving) {
    if (!arriving) {
      this.finishReveal(entry);
      return;
    }

    const front = entry.reveal ?? new Front();

    entry.reveal = front;
    // A rewrite means new nodes, and the whole of what they say is read off
    // them the moment they are drawn; a front is never read out of text this
    // page already holds back.
    if (grown) front.collect(textBoxes(entry.body), performance.now());

    this.revealing.add(entry);
    this.stepReveals(performance.now());
  }

  /**
   * Shows the head of a fold a character at a time while its words are still
   * being written, on the same pace as the answer it belongs to: one place
   * reads the stream's own speed, and the light of work still going is held at
   * the front of exactly what a person reads. What is read is the words alone:
   * the label before them is drawn whole, as the terminal draws it.
   *
   * The words are put in the node whole before they are read, on every pass.
   * A frame that wrote a prefix of them left that prefix there, and a pass
   * that read it would take the prefix for all there is of the words and put
   * it back whole for good — so nothing is read that was not just written.
   *
   * A head whose words are whole stands as the owner wrote it, and the row it
   * is drawn in reads its width again: the ellipsis a fold's head ends in is
   * the row's, and the light lets go of a front when the row cuts it.
   */
  revealHead(entry, writing) {
    if (!writing) {
      this.finishHead(entry);
      return;
    }

    const front = entry.headReveal ?? new Front();

    entry.headReveal = front;
    setText(entry.headWords, entry.headText?.words ?? '');

    if (entry.headWords.firstChild !== null) {
      front.collect([{ el: null, nodes: [entry.headWords.firstChild] }], performance.now());
    }

    this.revealing.add(entry);
    this.stepReveals(performance.now());
  }

  /** Puts a head back whole and stops its frames: its words are whole, its
   *  fold is open, or the page wants no motion. */
  finishHead(entry) {
    const front = entry?.headReveal ?? null;

    if (front === null) return;

    front.restore();
    entry.headReveal = null;
    // The row holds more words now, or fewer: it reads its width again.
    this.scheduleFolds();
  }

  /**
   * One frame of every answer being shown: each takes what is due on the
   * clock, and the frames stop when none of them has anything left to catch.
   * `requestAnimationFrame` is the page's only cadence and the display's own,
   * so a screen at 240Hz shows a unit at a time and one at 30Hz shows as much
   * of the front as its frames allow.
   */
  stepReveals(now) {
    let going = false;

    for (const entry of [...this.revealing]) {
      // An answer and the head of the fold it is under are two runs of words
      // with one pace: each is stepped on the same frame.
      const body = entry.reveal === null ? false : entry.reveal.step(now);
      const head = entry.headReveal === null ? false : entry.headReveal.step(now);

      if (body || head) {
        going = true;
        continue;
      }

      // Caught up: what a person reads stands whole until the stream brings
      // more, and nothing of the page is left to step.
      this.revealing.delete(entry);
    }

    if (!going) return;

    // The page grew where it ends: one who was at the tail keeps it.
    this.keepTail();
    if (this.revealFrame === 0) {
      this.revealFrame = requestAnimationFrame(() => {
        this.revealFrame = 0;
        this.stepReveals(performance.now());
      });
    }
  }

  /** Puts an answer back whole and stops its frames: settled, opened in full,
   *  left with the block it was drawn in, or no motion on this page. */
  finishReveal(entry) {
    if (entry === null || entry === undefined) return;

    const front = entry.reveal;

    if (front !== null) {
      front.restore();
      entry.reveal = null;
    }

    this.finishHead(entry);

    if (entry.reveal === null && entry.headReveal === null) {
      this.revealing.delete(entry);
    }
  }

  /**
   * The whole of an arriving answer as the Markdown says it, rewritten only
   * when the answer grew. How much of it shows is another question: the front
   * at `entry.reveal` holds the part past it out of the page for as long as
   * the stream says it should.
   */
  paintAnswer(entry, block, readMarkdown) {
    const full = block.text || block.head;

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
  }

  paintBlock(entry, block, readMarkdown, zoomChanged) {
    entry.li.dataset.active = String(block.active === true);
    entry.writing = block.writing === true;
    this.paintFiles(entry, block);

    // How the block stands, where the log says it: a fault of a call or a
    // turn, an ask of a call waiting. No words of it are read to know this.
    if (block.tone) entry.li.dataset.tone = block.tone;
    else delete entry.li.dataset.tone;

    if (block.kind === 'you' || block.kind === 'queued') {
      const content = block.text || block.head;

      if (entry.lastText !== content) {
        entry.lastText = content;
        setText(entry.body, content);
      }
      // The way back is drawn where going back changes something, and shown
      // for as long as that is so: the state is asked each time.
      if (entry.rewind !== undefined) entry.rewind.hidden = !this.rewindable.has(entry.id);
      return;
    }

    if (block.kind === 'answer') {
      const full = block.text || block.head;
      const grown = entry.lastText !== full || !entry.renderedMarkdown;

      if (grown) this.paintAnswer(entry, block, readMarkdown);

      // The answer no record holds yet is the one still arriving, which is all
      // the page knows of it; a settled one, one opened in full, and a page
      // that wants no motion all stand whole.
      const arriving = block.id === 'saying' && !entry.expanded && !reducedMotion();

      this.revealAnswer(entry, grown, arriving);
      return;
    }

    if (entry.folding) {
      const head = block.head || block.kind;

      if (entry.lastHead !== head) {
        entry.headText = headParts(head);
        entry.lastHead = head;
        entry.foldDue = true;
        setText(entry.headLabel, entry.headText.label);
        setText(entry.headWords, entry.headText.words);
      }

      this.applyFold(entry, block, zoomChanged);

      entry.carried = block.carried === true;

      const full = block.text || '';
      const grown = entry.lastText !== full;

      if (grown) {
        entry.lastText = full;
        entry.foldDue = true;
      }

      // What the fold says now, from the row it was last measured in; the
      // batch reads the row again once it stands at the page's width.
      this.paintFold(entry);
      if (entry.foldDue) this.scheduleFolds();

      // A thought has no record yet either, and a person watching one arrive
      // watches the session think: it shows out at the same pace the answer
      // does, and its head — the first line of it — with the same words. Every
      // other folding block says what a call is, which is whole the moment the
      // log knows it.
      const arriving = block.id === 'thinking' && !entry.expanded && !reducedMotion();

      this.revealAnswer(entry, grown, arriving);
      this.revealHead(entry, arriving && entry.writing);
      return;
    }

    if (block.kind === 'footer') {
      setText(entry.body, block.head);
      setText(entry.detail, block.text);
      entry.body.disabled = block.text === '';
      if (block.text === '') entry.detail.hidden = true;
      return;
    }

    const line = [block.head, block.text].filter(Boolean).join(' · ');

    if (entry.lastText !== line) {
      entry.lastText = line;
      setText(entry.body, line);
    }
  }

  /**
   * What a fold holds under the head it draws, written only where it changed:
   * the owner's detail, and above it the head whole when the row the page gave
   * that head cut it. Whether the row cuts it is measured apart, in one batch
   * of frames, so no read of a row ever stands between the page's writes.
   * Answers whether the fold took or gave any room on the page.
   */
  paintFold(entry) {
    const cut = REQUESTING.has(entry.kind) && entry.cut;
    const held = foldText(entry.lastHead ?? '', entry.lastText ?? '', cut, entry.carried);
    const truncated = !entry.expanded && held.length > BLOCK_PREVIEW;
    const shown = truncated ? held.slice(0, BLOCK_PREVIEW) : held;
    const empty = shown === '';
    const changed = entry.body.hidden !== empty || entry.shown !== shown;

    entry.body.hidden = empty;
    entry.more.hidden = !truncated;
    // Said before the early return: a detail that grows past the preview keeps
    // the same first chars and another count.
    if (truncated) {
      setText(entry.more, `show all (${held.length.toLocaleString()} chars)`);
    }

    if (entry.shown === shown) return changed;

    entry.shown = shown;
    setText(entry.body, shown);

    return changed;
  }

  /** Asks for one batch of row measurements, a frame from now: a redraw of the
   *  page asks however many folds it touches, and one frame answers them all. */
  scheduleFolds() {
    if (this.foldFrame !== 0) return;

    this.foldFrame = requestAnimationFrame(() => {
      this.foldFrame = 0;
      this.measureFolds();
    });
  }

  /**
   * Whether each fold's row cuts the head it draws. Every width is read
   * before any body is written, so one layout answers all of them. A row no
   * page can measure — one inside a fold that is closed, or out of the page —
   * is unknown, and its fold keeps what it last said.
   */
  measureFolds() {
    const due = [];

    for (const entry of this.entries.values()) {
      if (!entry.folding || entry.summaryText === null) continue;

      const row = rowCut(entry.summaryText);

      // Nothing to read of it now: the fold stops asking, and the row's own
      // width — or a fold opening over it — asks again.
      if (!rowDue(entry, row)) {
        entry.foldDue = false;
        continue;
      }

      due.push({ entry, width: row.width, cut: row.cut });
    }

    let changed = false;
    let recut = false;

    for (const { entry, width, cut } of due) {
      entry.foldDue = false;
      entry.cutWidth = width;

      if (entry.cut === cut) continue;

      entry.cut = cut;
      recut = true;
      changed = this.paintFold(entry) || changed;
    }

    // A row that was holding all of its words now cuts them, or one that cut
    // them holds them again: the light of work still going is at the front of
    // the one and sweeps the other.
    if (recut) this.paintMotion();

    // The bodies grew or shrank under where the person was reading.
    if (changed) this.keepTail();
  }

  /**
   * The files a block holds, under it whatever its fold: an image drawn where
   * it stands, anything else its name and size. A press saves either. The
   * list is made again only when the files are other files.
   */
  paintFiles(entry, block) {
    const files = Array.isArray(block.files) ? block.files : [];
    const names = files.map((file) => file.sha256).join(' ');

    if (entry.filesShown === names) return;
    entry.filesShown = names;

    if (files.length === 0) {
      entry.files?.remove();
      entry.files = null;
      return;
    }

    if (!entry.files) {
      entry.files = document.createElement('div');
      entry.files.className = 'files';

      // A prompt's files go above its words: its actions hang under them.
      const prompt = entry.li.querySelector(':scope > .prompt');

      if (prompt) prompt.before(entry.files);
      else entry.li.append(entry.files);
    }

    entry.files.replaceChildren(...files.map((file) => this.fileView(file)));
  }

  /** One file: a button that saves it, showing the image where it is one. */
  fileView(file) {
    const button = document.createElement('button');
    const size = fileSize(file.bytes);
    const drawn = DRAWN.has(file.type) && file.bytes <= DRAWN_MOST;

    button.type = 'button';
    button.className = drawn ? 'file drawn' : 'file';
    button.title = `save ${file.name} · ${size}`;
    button.setAttribute('aria-label', `save ${file.name}, ${size}`);
    button.addEventListener('click', () => this.handlers.onSaveFile(file));

    if (!drawn) {
      const name = document.createElement('span');
      const amount = document.createElement('span');

      name.className = 'file-name';
      amount.className = 'file-size';
      name.textContent = file.name;
      amount.textContent = size;
      button.append(name, amount);
      return button;
    }

    const image = document.createElement('img');

    image.alt = file.name;
    image.decoding = 'async';
    // The space it takes is known before its bytes are: the column does not
    // jump when they land.
    if (file.width > 0 && file.height > 0) {
      image.width = file.width;
      image.height = file.height;
    }
    button.append(image);

    void Promise.resolve(this.handlers.fileAddress(file.sha256)).then((address) => {
      if (address) image.src = address;
      else button.classList.add('lost');
    });

    return button;
  }

  /**
   * The turn before the first one drawn, where the person has reached the top
   * of the column. One ask per reach: the owner says it is reading (`ready`
   * false) until the turn is in, and that is what opens the next one.
   */
  maybeEarlier() {
    if (!this.earlier.wanted || !this.earlier.ready || !this.earlierSeen) return;
    if (this.earlierAsked) return;

    this.earlierAsked = true;
    this.handlers.onEarlier();
  }

  /** Whether a prompt of the session shown waits in the queue. */
  hasQueued() {
    return this.dom.blocks.querySelector('.block[data-kind="queued"]') !== null;
  }

  /** How many prompts the page holds: the two jumps need more than one. */
  promptCount() {
    return this.dom.blocks.querySelectorAll('.block[data-kind="you"]').length;
  }

  /**
   * The folds on the page, open and closed: `fold all` changes nothing where
   * none is open, and `unfold all` nothing where none is closed.
   */
  foldCounts() {
    let open = 0;
    let closed = 0;

    for (const details of this.dom.blocks.querySelectorAll('details')) {
      if (details.open) open += 1;
      else closed += 1;
    }

    return { open, closed };
  }

  /**
   * The prompt before or after the one at the top of the reading frame: the
   * page's own way back through a long turn.
   */
  jumpPrompt(way) {
    const prompts = [...this.dom.blocks.querySelectorAll('.block[data-kind="you"]')];

    if (prompts.length === 0) return null;

    // What counts as read: a prompt with its first line at the top of the frame,
    // or above it. The margins keep the prompt already at the top from matching,
    // and a jump leaves the column's air above the prompt, so the line carries
    // that air too — else the prompt just landed on still counts as ahead.
    const margin = Number.parseFloat(getComputedStyle(prompts[0]).scrollMarginTop) || 0;
    const line = this.dom.transcript.getBoundingClientRect().top + margin;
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

    if (changed > 0) this.keepTail();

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

    for (const prompt of prompts) {
      const btn = document.createElement('button');
      const tip = document.createElement('span');
      const bar = document.createElement('span');
      const preview = previewPrompt(String(prompt.text || prompt.head || ''));

      btn.type = 'button';
      btn.className = 'spine-tick';
      btn.dataset.blockId = prompt.id;
      btn.setAttribute('aria-label', preview);
      tip.className = 'spine-tip';
      tip.textContent = preview;
      bar.className = 'spine-bar';

      btn.append(tip, bar);
      btn.addEventListener('click', () => {
        const node = this.entries.get(prompt.id)?.li;

        node?.scrollIntoView({ behavior: reducedMotion() ? 'auto' : 'smooth', block: 'start' });
      });
      frag.append(btn);
    }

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
      const active = tick.dataset.blockId === chosen;

      tick.dataset.active = String(active);
      if (active) this.keepTickInView(tick);
    }
  }

  /**
   * More prompts than the spine has room for scroll inside it: the tick of the
   * prompt on screen stays in its view. The spine's own scroll moves, never
   * the transcript's, which is what scrollIntoView would also move.
   */
  keepTickInView(tick) {
    const spine = this.dom.turnSpine;

    if (spine.scrollHeight <= spine.clientHeight) return;

    const top = tick.offsetTop;
    const bottom = top + tick.offsetHeight;

    if (top < spine.scrollTop) spine.scrollTop = top;
    else if (bottom > spine.scrollTop + spine.clientHeight) spine.scrollTop = bottom - spine.clientHeight;
  }
}
