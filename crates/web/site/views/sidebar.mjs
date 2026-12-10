// The sidebar: a new-session row, the sessions as a tree, the text held for
// sessions that left it, and the rail the person drags to a width of their own.
// Nothing in it moves: a session's state is a word.

import { NEW_SESSION } from '../drafts.mjs';
import { icon } from '../icons.mjs';

/**
 * The two panes' one floor, in pixels. The rail and the chat are held to the
 * same width, because both have to stay usable at once: a roster row is a title
 * and a state word, and the chat is a column of prose with a composer under it.
 * The frame's own sheet declares the same floor under `--lv-pane-min`, so the
 * first paint is already the frame the drag would allow, and the rail's ceiling
 * is whatever leaves the pane beside it this much.
 */
export const PANE_MIN = 240;
export const RAIL_MAX = 4096;
export const RAIL_DEFAULT = 264;

/** One arrow on the separator: a step you can see, not a hair you cannot. */
const RAIL_STEP = 16;

/**
 * The widest the rail may be in this frame: what the frame draws on is its own
 * content box, less whatever stands between the panes — the bento gutter —
 * less the floor the chat keeps. A window too narrow for both floors takes the
 * floor itself, and the frame's sheet answers the same question the same way.
 */
function railLimit(app) {
  const style = getComputedStyle(app);
  const room = app.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
  const gutter = parseFloat(style.columnGap) || 0;

  return Math.max(PANE_MIN, Math.min(RAIL_MAX, Math.round(room - gutter - PANE_MIN)));
}

/** The attention words that mean the session wants the person. */
export const WAITING_ATTENTION = new Set(['asking', 'failed', 'unseen']);

/** The word a row ends with, for each attention the owner states. */
export const STATE_WORDS = {
  asking: 'asks',
  failed: 'failed',
  unseen: 'new',
  running: 'working',
};

/**
 * The session beside `id` in the order the owner lists them, wrapping at both
 * ends. `null` where there is no other session to go to, and the first or last
 * one where `id` is in no list at all: a swipe or a shortcut still lands.
 */
export function neighbor(sessions, id, way) {
  if (!Array.isArray(sessions) || sessions.length < 2) return null;

  const at = sessions.findIndex((session) => session.id === id);

  if (at < 0) return way === 'prev' ? sessions[sessions.length - 1] : sessions[0];

  const step = way === 'prev' ? -1 : 1;

  return sessions[(at + step + sessions.length) % sessions.length];
}

export function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

export function clampDepth(depth) {
  return Math.max(0, Math.min(Number(depth) || 0, 6));
}

/** A fresh id for a row's word span, which the row names as its description. */
let rowWords = 0;

/** One column is the page, and the roster is where the pane's draft is held. */
export const NARROW = matchMedia('(max-width: 720px)');

function heldKey(item) {
  return `${item.kind}\u0000${item.session}\u0000${item.name}\u0000${item.text}\u0000${item.open ? '1' : '0'}`;
}

/** Puts `items` in `container` in this order, moving only what is out of place. */
export function order(container, items, node = (item) => item) {
  let moved = false;
  let next = null;

  for (let at = items.length - 1; at >= 0; at -= 1) {
    const li = node(items[at]);

    if (li.parentElement !== container || li.nextElementSibling !== next) {
      container.insertBefore(li, next);
      moved = true;
    }
    next = li;
  }

  return moved;
}

export class SidebarView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.rows = new Map();
    // The name each session was last listed under, kept while it is away: the
    // text held for a session that left still says which session it is.
    this.names = new Map();
    // What a row is called by: `name`, `id`, or `opening`.
    this.titleMode = 'name';
    // Parents the person opened or closed, by id: what they chose wins over
    // the opening a waiting child asks for.
    this.unfolded = new Map();
    // The list the owner last sent: an exchange that leaves it out keeps it.
    this.sessions = null;
    // The selection this view last mirrored, so a fold can mirror it again.
    this.current = null;
    this.recoveryKey = null;
    // Where the roster was left: the phone hides it, and `display:none`
    // collapses its scroll.
    this.rosterScroll = 0;

    // The rail's width as drawn, the width the person chose, and the pointer
    // holding it, if one is. The choice is theirs — in `lh.rail.v1`, or in the
    // step they just took — and the draw is as much of it as this window leaves
    // the pane: a window that narrows takes the rail in without rewriting the
    // choice, and a wider one draws it again.
    this.preferredRail = RAIL_DEFAULT;
    this.railDrag = null;
    this.applyRail(RAIL_DEFAULT);

    this.dom.sidebarFold.addEventListener('click', () => this.toggleSidebar());
    this.dom.unfold.addEventListener('click', () => this.toggleSidebar());
    this.dom.newSessionOpen.addEventListener('click', () => this.handlers.onNewSession());
    this.dom.newSessionCorner.addEventListener('click', () => this.handlers.onNewSession());
    this.dom.back.addEventListener('click', () => this.handlers.onBack());
    this.dom.sidebarHome.addEventListener('click', () => {
      if (NARROW.matches) this.handlers.onHome();
    });

    // The head's mark and wordmark are a control where the pane is the page and
    // the pane's own identity where both panes show: inert takes the pair out
    // of the tab order and the pointer's reach there, and it is drawn the same
    // either way.
    const syncHome = () => {
      this.dom.sidebarHome.inert = !NARROW.matches;
    };

    NARROW.addEventListener('change', syncHome);
    syncHome();
    this.dom.roster.addEventListener('keydown', (event) => this.moveFocus(event));
    this.dom.newSessionOpen.addEventListener('keydown', (event) => this.moveFocus(event));

    // The strip holds the pointer from the moment it is taken, so a drag that
    // runs off the edge, across the pane, or out of the window still ends here
    // and still saves the width it landed on.
    const strip = this.dom.railStrip;

    strip.addEventListener('pointerdown', (event) => this.grabRail(event));
    strip.addEventListener('pointermove', (event) => this.dragRail(event));
    strip.addEventListener('pointerup', (event) => this.dropRail(event));
    strip.addEventListener('pointercancel', (event) => this.dropRail(event));
    // The capture can go without the pointer being lifted — a fold takes the
    // strip off the page under the drag — and the drag ends here all the same:
    // one exit, so the page never keeps the drag's cursor or the pointer.
    strip.addEventListener('lostpointercapture', (event) => this.dropRail(event));
    strip.addEventListener('dblclick', () => this.resetRail());
    strip.addEventListener('keydown', (event) => this.nudgeRail(event));

    // A narrower window takes the rail in with it, and a wider one draws the
    // width the person chose again: the choice stands under both. On the phone,
    // where the pane is the whole screen and the strip is off it, the width is
    // left alone. A window being dragged reports itself every frame, and each
    // report asks the page to lay out: the answer is one frame's, so the reports
    // are gathered into the frame that draws it.
    let railFrame = 0;

    window.addEventListener('resize', () => {
      if (railFrame !== 0) return;

      railFrame = requestAnimationFrame(() => {
        railFrame = 0;
        if (strip.checkVisibility()) this.drawRail();
      });
    });
  }

  /**
   * The rail `px` wide, as the person asks for it: their choice, whole, inside
   * the rail's own bounds, and as much of it drawn as the window leaves the
   * pane. What they chose outlives the window that could not show all of it.
   */
  applyRail(px) {
    this.preferredRail = Math.max(PANE_MIN, Math.min(px, RAIL_MAX));

    return this.drawRail();
  }

  /**
   * The rail drawn again at the width the person chose: the width is written on
   * `#app` for the grid to read, over the default the sheet declares rather
   * than instead of it, and the separator says the same number it stands at and
   * the same bounds the window allows. A window and a fold change how much of
   * the choice fits, and never the choice: widening the window draws the width
   * the person set, without a reload.
   */
  drawRail() {
    const limit = railLimit(this.dom.app);
    const rail = Math.min(this.preferredRail, limit);

    // A window being dragged reports itself every frame and a drag of the edge
    // reports itself at the pointer's own pace: what is written is the width
    // the frame draws, and a frame that draws the same width writes nothing.
    if (rail !== this.rail || limit !== this.railLimit) {
      this.rail = rail;
      this.railLimit = limit;
      this.dom.app.style.setProperty('--rail', `${rail}px`);
      this.dom.railStrip.setAttribute('aria-valuenow', String(rail));
      this.dom.railStrip.setAttribute('aria-valuemin', String(PANE_MIN));
      this.dom.railStrip.setAttribute('aria-valuemax', String(limit));
    }

    return rail;
  }

  grabRail(event) {
    // The left button of one pointer, and nothing else: a right-press would put
    // the page into the drag's cursor and take the caret away from whatever the
    // person meant to select, and the menu over it swallows the release.
    if (!event.isPrimary || event.button !== 0) return;

    // Not `preventDefault`: a click on the edge still puts the caret on it, and
    // the drag takes the pointer for itself either way.
    this.dom.railStrip.setPointerCapture(event.pointerId);
    // Where in the strip the pointer landed, not just the width: grabbing it 4px
    // inside the edge must not jump the rail by 4px.
    this.railDrag = { pointerId: event.pointerId, from: event.clientX, width: this.rail };
    this.dom.app.dataset.resizing = 'true';
  }

  dragRail(event) {
    if (event.pointerId !== this.railDrag?.pointerId) return;

    this.applyRail(this.railDrag.width + (event.clientX - this.railDrag.from));
  }

  dropRail(event) {
    if (event.pointerId !== this.railDrag?.pointerId) return;

    const grabbed = this.railDrag.width;

    // Dropped before the capture is let go, so the `lostpointercapture` that
    // release raises finds nothing left to drop: every way in ends here once.
    this.railDrag = null;
    delete this.dom.app.dataset.resizing;

    if (this.dom.railStrip.hasPointerCapture(event.pointerId)) {
      this.dom.railStrip.releasePointerCapture(event.pointerId);
    }

    // Letting go is the choice; the moves on the way there were only looking.
    // And a click that moved nothing saves nothing: a narrow window has already
    // taken the saved width in, and writing the clamped one back would throw
    // away the wider choice the person actually made.
    if (this.rail !== grabbed) this.handlers.onRailWidth(this.preferredRail);
  }

  /** The arrows walk the edge, so the width is a thing the keyboard can set. */
  nudgeRail(event) {
    if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;

    event.preventDefault();

    const step = event.key === 'ArrowLeft' ? -RAIL_STEP : RAIL_STEP;
    // The rail's own bounds are taken first: a step from 472 is the 480 width
    // the rail can be, and not the 488 it cannot, so the end is a width the
    // person can save and not a step that saved nothing.
    const wanted = Math.max(PANE_MIN, Math.min(RAIL_MAX, this.rail + step));
    const prev = this.rail;

    // The window's own limit, as a drag takes it: a nudge in a window too
    // narrow for the step draws the clamped width and saves nothing, because
    // the width saved is the person's wider one.
    if (this.applyRail(wanted) === wanted && wanted !== prev) this.handlers.onRailWidth(wanted);
  }

  /** Two clicks: back to the width the page opens on, and saved as such. */
  resetRail() {
    this.applyRail(RAIL_DEFAULT);
    this.handlers.onRailWidth(this.preferredRail);
  }

  folded() {
    return this.dom.app.dataset.fold === 'folded';
  }

  toggleSidebar() {
    const fold = this.folded() ? 'open' : 'folded';

    this.dom.app.dataset.fold = fold;
    // Drawn again, the pane is drawn at the width this window allows: a resize
    // that happened while it was folded found no strip to answer it, and the
    // separator must not go on advertising bounds the edge no longer stands at.
    // On a phone the strip is off the pane at every fold, so nothing is written
    // there: one column is the screen whatever the rail says.
    if (this.dom.railStrip.checkVisibility()) this.drawRail();
    // The control that was pressed is gone with the pane it sat in: the caret
    // goes to the one that undoes it.
    if (fold === 'folded') this.dom.unfold.focus({ preventScroll: true });
    else this.dom.sidebarFold.focus({ preventScroll: true });
    // The fold is what decides whether the corner is on screen, and a fold
    // asks nothing of the owner: the mirror runs again here, or a pane folded
    // at the new session would unfold its corner unmarked.
    this.renderCurrent(this.current);
  }

  showRoster(focus = false) {
    // A pane that was `display:none` collapsed its scroll with it: put the
    // place back before anything looks at the list.
    const hidden = this.dom.roster.clientHeight === 0;

    this.dom.app.dataset.view = 'roster';
    if (hidden) this.dom.roster.scrollTop = this.rosterScroll;

    if (!focus) return;

    const row = this.dom.roster.querySelector('[aria-current="true"]');
    const target = row ?? this.dom.newSessionOpen;

    target.focus({ preventScroll: true });
    this.reveal(target);
    // A pane that was display:none a moment ago may only take focus after
    // the next style flush in older engines.
    if (document.activeElement !== target) {
      requestAnimationFrame(() => {
        target.focus({ preventScroll: true });
        this.reveal(target);
      });
    }
  }

  /**
   * Scrolls the roster the least it can to show `row`. `scrollIntoView` reads
   * the reversed phone list wrong, and a rect delta holds either way: a pixel
   * of scrollTop always moves the content one pixel up.
   */
  reveal(row) {
    if (!this.dom.roster.contains(row)) return;

    const box = this.dom.roster.getBoundingClientRect();
    const place = row.getBoundingClientRect();

    if (place.top < box.top) this.dom.roster.scrollTop += place.top - box.top;
    else if (place.bottom > box.bottom) this.dom.roster.scrollTop += place.bottom - box.bottom;
  }

  showConversation() {
    // Only a roster that is on screen has a scroll position to keep: the
    // phone hides it, and the hidden one reads zero.
    if (this.dom.roster.clientHeight > 0) this.rosterScroll = this.dom.roster.scrollTop;

    this.dom.app.dataset.view = 'conversation';
  }

  /**
   * The rows in the order they are drawn, the new-session row among them.
   * The phone lists the top level bottom-up, so their boxes decide, not the
   * DOM.
   */
  visibleRows() {
    const box = this.dom.roster.getBoundingClientRect();
    const rows = [...this.dom.roster.querySelectorAll('.row')]
      .filter((row) => row.checkVisibility())
      .map((row) => ({ row, box: row.getBoundingClientRect() }))
      .sort((left, right) => left.box.top - right.box.top || left.box.left - right.box.left)
      .map((place) => place.row);

    // The new-session row lives outside the roster's scroller: above it on
    // the desktop, below it on the phone. Its place is the pane's, not a
    // row's — a row scrolled past the pane's edge is still a row of the list.
    if (!this.dom.newSessionOpen.checkVisibility()) return rows;

    return this.dom.newSessionOpen.getBoundingClientRect().top >= box.top
      ? [...rows, this.dom.newSessionOpen]
      : [this.dom.newSessionOpen, ...rows];
  }

  /**
   * Arrow keys walk the rows in that order and Home/End take the ends; Tab
   * still reaches every control, so a twist stays one Tab from its row.
   */
  moveFocus(event) {
    const step = event.key === 'ArrowDown' ? 1 : event.key === 'ArrowUp' ? -1 : 0;
    const edge = event.key === 'Home' ? 'start' : event.key === 'End' ? 'end' : '';

    if (step === 0 && edge === '') return;

    const rows = this.visibleRows();
    const at = rows.indexOf(document.activeElement);

    if (at < 0) return;

    const to =
      edge === 'start'
        ? 0
        : edge === 'end'
          ? rows.length - 1
          : Math.min(Math.max(at + step, 0), rows.length - 1);

    event.preventDefault();
    rows[to].focus({ preventScroll: true });
    this.reveal(rows[to]);
  }

  render(state, refusals, drafts) {
    if (Array.isArray(state?.sessions)) this.sessions = state.sessions;

    const sessions = this.sessions;
    const selected = state?.selected ?? null;

    this.renderNewDraft(drafts);

    if (sessions !== null) this.renderSessions(sessions, selected, drafts);

    this.renderCurrent(selected);
    this.renderCounts(sessions, selected);
    this.renderRecovery(state, refusals, drafts, sessions);
  }

  /** The new-session row reads `draft` while a draft waits for a session. */
  renderNewDraft(drafts) {
    const drafting = (drafts?.get(NEW_SESSION)?.draft ?? '') !== '';

    setText(this.dom.newWord, drafting ? 'draft' : '');
    this.dom.newWord.hidden = !drafting;
  }

  /**
   * Reconciles the tree in place: an unchanged row keeps its node and its
   * focus. A row deeper than the one above it is that row's child, drawn in
   * its parent's own list; a parent is closed unless the person opened it, or
   * a child of it waits for them or is the one on screen.
   */
  renderSessions(sessions, selected, drafts) {
    const keep = new Set();
    const open = [];
    const plan = [];

    for (const session of sessions) {
      keep.add(session.id);

      const depth = clampDepth(session.depth);

      while (open.length > 0 && open.at(-1).depth >= depth) open.pop();

      const parent = open.at(-1)?.entry ?? null;
      let entry = this.rows.get(session.id);

      if (!entry) {
        entry = this.buildRow(session.id);
        this.rows.set(session.id, entry);
      }

      this.paintRow(entry, session, drafts, depth);
      plan.push({ entry, parent });
      open.push({ depth, entry });

      // A child that waits, or is the one on screen, opens every row above it.
      if (WAITING_ATTENTION.has(session.attention) || session.id === selected) {
        for (const above of open.slice(0, -1)) above.entry.wanted = true;
      }
    }

    for (const [id, entry] of [...this.rows]) {
      if (keep.has(id)) continue;
      entry.li.remove();
      this.rows.delete(id);
      this.unfolded.delete(id);
    }

    const containers = new Map([[this.dom.roster, []]]);

    for (const { entry, parent } of plan) {
      const container = parent ? this.kidsOf(parent) : this.dom.roster;

      if (!containers.has(container)) containers.set(container, []);
      containers.get(container).push(entry.li);
    }

    // A row that keeps the caret does not slide out from under it: the list
    // reorders as a session is read, and the one just opened moves with it.
    const held = document.activeElement;
    let moved = false;

    for (const [container, items] of containers) {
      if (order(container, items)) moved = true;
    }

    if (moved) this.keepFocus(held);

    for (const entry of this.rows.values()) {
      const kids = entry.kids !== null && entry.kids.childElementCount > 0;

      const count = entry.kids?.childElementCount ?? 0;

      entry.twist.hidden = !kids;
      entry.twist.setAttribute('aria-label', `${count} ${count === 1 ? 'agent' : 'agents'} of ${entry.title.textContent}`);
      if (entry.kids) entry.kids.hidden = !kids || !this.isOpen(entry);
      entry.twist.setAttribute('aria-expanded', String(kids && this.isOpen(entry)));
      entry.wanted = false;
    }
  }

  /** Brings the focused row back into the roster, where a reorder moved it. */
  keepFocus(row) {
    if (!(row instanceof Element) || !row.classList.contains('row')) return;
    if (!this.dom.roster.contains(row)) return;

    // Moving a row in the DOM drops the focus it held: put it back, then
    // show the row the caret is on.
    if (document.activeElement !== row) row.focus({ preventScroll: true });
    this.reveal(row);
  }

  isOpen(entry) {
    return this.unfolded.get(entry.id) ?? entry.wanted;
  }

  /** The `<ul>` a parent's children are drawn in, made when the first one comes. */
  kidsOf(entry) {
    if (!entry.kids) {
      const list = document.createElement('ul');

      list.className = 'kids';
      list.setAttribute('role', 'list');
      entry.kids = list;
      entry.li.append(list);
    }

    return entry.kids;
  }

  buildRow(id) {
    const li = document.createElement('li');
    const row = document.createElement('button');
    const title = document.createElement('span');
    const word = document.createElement('span');
    const twist = document.createElement('button');

    row.type = 'button';
    row.className = 'row';
    row.dataset.session = id;
    title.className = 'title';
    word.className = 'word-state';
    word.id = `row-word-${(rowWords += 1)}`;
    word.setAttribute('aria-hidden', 'true');
    row.setAttribute('aria-describedby', word.id);
    row.append(title, word);
    row.addEventListener('click', () => this.handlers.onSelect(id));

    twist.type = 'button';
    twist.className = 'twist';
    twist.hidden = true;
    twist.append(icon('twist'));

    const entry = { id, li, row, title, word, twist, kids: null, wanted: false, painted: '' };

    twist.addEventListener('click', () => {
      this.unfolded.set(id, !this.isOpen(entry));
      if (entry.kids) entry.kids.hidden = !this.isOpen(entry);
      twist.setAttribute('aria-expanded', String(this.isOpen(entry)));
    });

    li.append(twist, row);

    return entry;
  }

  /**
   * What a row is called by, from the page's settings: the name the session
   * was given, its id, or how its first prompt begins. A name is what the
   * terminal shows, so it is what a page shows unless a person says
   * otherwise.
   */
  setTitleMode(mode) {
    if (mode === 'name' || mode === 'id' || mode === 'opening') this.titleMode = mode;
  }

  /** A session as the setting names it, and never as an empty row. */
  titleOf(session) {
    if (this.titleMode === 'id') return session.id;
    if (this.titleMode === 'opening') return session.opening || session.name || session.id;

    return session.name;
  }

  /** A row: its title, and the one word of what it wants, or of a draft. */
  paintRow(entry, session, drafts, depth) {
    const drafting = (drafts?.get(session.id)?.draft ?? '') !== '';
    const said = STATE_WORDS[session.attention] ?? '';
    const word = said || (drafting ? 'draft' : '');
    const title = this.titleOf(session);
    const state = session.attention || 'idle';
    const summary = session.summary ? `${title} · ${session.summary}` : title;
    // An exchange redraws the whole list, and a turn streams one a second: a
    // row that is not saying anything new is not written to at all, so a frame
    // that changes one session's word touches one node and no other.
    const key = `${title}\u0000${word}\u0000${state}\u0000${summary}\u0000${depth}`;

    this.names.set(session.id, title);
    if (key === entry.painted) return;

    entry.painted = key;
    setText(entry.title, title);
    setText(entry.word, word);
    entry.word.hidden = word === '';
    entry.row.dataset.state = state;
    entry.row.title = summary;
    // The title is the session's; the word is what it wants, and reads after
    // it as its description rather than as part of its name.
    entry.row.setAttribute('aria-label', title);
    entry.li.style.setProperty('--d', String(depth));
  }

  /** The row of what is on screen; the new-session row when nothing is. */
  renderCurrent(selected) {
    this.current = selected;

    for (const [id, entry] of this.rows) {
      if (id === selected) entry.row.setAttribute('aria-current', 'true');
      else entry.row.removeAttribute('aria-current');
    }

    // The row and the folded pane's corner start the same thing: whichever of
    // them is on screen carries the mark, and only one of them ever is. The
    // corner is on screen only while the pane is folded (and never on a phone),
    // so it is marked only then; the row keeps the mark through a fold and
    // through the phone's pane being off the screen, since it is where the
    // selection lands when the pane comes back.
    if (selected === null && this.dom.newSessionCorner.checkVisibility()) {
      this.dom.newSessionCorner.setAttribute('aria-current', 'true');
    } else {
      this.dom.newSessionCorner.removeAttribute('aria-current');
    }

    if (selected === null) this.dom.newSessionOpen.setAttribute('aria-current', 'true');
    else this.dom.newSessionOpen.removeAttribute('aria-current');
  }

  /**
   * How many other sessions ask, where the list is out of sight (the folded
   * sidebar's corner, the phone's nav), and in the tab's title.
   */
  renderCounts(sessions, selected) {
    let waiting = 0;
    let asking = 0;

    for (const row of sessions ?? []) {
      if (WAITING_ATTENTION.has(row.attention)) waiting += 1;
      if (row.attention === 'asking' && row.id !== selected) asking += 1;
    }

    const asks = asking > 0 ? `${asking} asks` : '';

    for (const node of [this.dom.unfoldAsks, this.dom.navAsks]) {
      setText(node, asks);
      node.hidden = asks === '';
    }

    // The button's label hides its subtree from assistive tech, so the count
    // it exists for is said here.
    this.dom.unfold.setAttribute(
      'aria-label',
      asks === '' ? 'unfold the sidebar' : `unfold the sidebar, ${asking} asking`,
    );

    // The tab is the session it shows, and the word of what that session wants
    // of the person where it wants anything: a strip of tabs is then a list of
    // what needs one. Written only where it changed, since a draw runs many
    // times a second.
    const current = selected === null ? null : this.rows.get(selected);
    const title = current?.title.textContent ?? '';
    const attention = current?.row.dataset.state ?? '';
    const word = WAITING_ATTENTION.has(attention) ? STATE_WORDS[attention] ?? '' : '';
    const named = title === '' ? 'lever harness' : `${title}${word === '' ? '' : ` · ${word}`} · lever harness`;
    const next = (waiting > 0 ? `(${waiting}) ` : '') + named;

    if (document.title !== next) document.title = next;
  }

  renderRecovery(state, refusals, drafts, sessions) {
    // On the narrow pane the roster is the visible page: the session still
    // selected behind it holds its draft "here", where the person can see it.
    const narrow = NARROW.matches;
    const selected = !narrow || this.dom.app.dataset.view === 'conversation' ? state?.selected ?? null : null;
    const known = new Set(Array.isArray(state?.known) ? state.known : []);
    const listed = new Set(sessions ? sessions.map((session) => session.id) : this.rows.keys());
    const items = [];

    if (state?.recovered) {
      items.push({ kind: 'recovered', session: state.recovered.session, text: state.recovered.text ?? '' });
    }

    for (const [session, text] of refusals) {
      if (session === selected) continue;
      items.push({ kind: 'refused', session, text });
    }

    if (drafts && sessions) {
      for (const held of drafts.heldDrafts(selected, listed)) {
        items.push({ kind: 'draft', session: held.session, text: held.text });
      }
    }

    for (const item of items) {
      item.open = item.kind === 'draft' && known.has(item.session);
      item.name = this.names.get(item.session) ?? item.session;
    }

    // Pruned on every pass, the empty one included: a name outlives its
    // session only while a held text still speaks for it.
    this.pruneNames(listed, items);

    if (items.length === 0) {
      this.dom.recovery.hidden = true;
      if (this.recoveryKey !== '') {
        this.dom.recoveryItems.replaceChildren();
        this.recoveryKey = '';
      }
      return;
    }

    const key = items.map(heldKey).join('\u0001');

    this.dom.recovery.hidden = false;
    // Streaming and 1 Hz ticks redraw constantly: an unchanged held set keeps
    // its nodes, so focus and pressed state survive.
    if (key === this.recoveryKey) return;

    this.recoveryKey = key;

    const frag = document.createDocumentFragment();

    for (const item of items) {
      frag.append(this.heldItem(item));
    }

    this.dom.recoveryItems.replaceChildren(frag);
  }

  /**
   * The names of sessions the list no longer shows, and nothing holds: the
   * map stays as small as the list plus the held texts, both bounded.
   */
  pruneNames(listed, items) {
    const held = new Set(items.map((item) => item.session));

    for (const id of [...this.names.keys()]) {
      if (!listed.has(id) && !held.has(id)) this.names.delete(id);
    }
  }

  heldItem(item) {
    const li = document.createElement('li');
    const session = document.createElement('div');
    const text = document.createElement('div');
    const actions = document.createElement('div');

    li.className = 'held-item';
    li.dataset.kind = item.kind;
    session.className = 'held-session';
    session.textContent = item.name;
    text.className = 'held-text';
    text.textContent = item.text;
    actions.className = 'held-actions';

    if (item.kind === 'draft' && item.open) {
      actions.append(this.heldButton('open', 'open this session', () => this.handlers.onOpenHeld(item)));
    }

    const copy = this.heldButton('copy', 'copy this text', () => this.handlers.onCopyText(item.text, text, copy));
    const discard = this.heldButton(
      item.kind === 'draft' ? 'discard' : 'dismiss',
      item.kind === 'draft' ? 'discard this draft' : 'dismiss this text',
      () => this.handlers.onDiscardHeld(item),
    );

    discard.dataset.act = 'discard';
    actions.append(copy, discard);
    li.append(session, text, actions);

    return li;
  }

  heldButton(word, label, onClick) {
    const button = document.createElement('button');

    button.type = 'button';
    button.dataset.act = word;
    button.textContent = word;
    button.setAttribute('aria-label', label);
    button.addEventListener('click', onClick);

    return button;
  }
}
