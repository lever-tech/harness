// The sidebar: a new-session row, the sessions as a tree, and the text held
// for sessions that left it. Nothing in it moves: a session's state is a word.

import { icon } from '../icons.mjs';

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

function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function clampDepth(depth) {
  return Math.max(0, Math.min(Number(depth) || 0, 6));
}

function heldKey(item) {
  return `${item.kind}\u0000${item.session}\u0000${item.name}\u0000${item.text}\u0000${item.open ? '1' : '0'}`;
}

/** Puts `items` in `container` in this order, moving only what is out of place. */
function order(container, items) {
  let next = null;

  for (let at = items.length - 1; at >= 0; at -= 1) {
    const li = items[at];

    if (li.parentElement !== container || li.nextElementSibling !== next) {
      container.insertBefore(li, next);
    }
    next = li;
  }
}

export class SidebarView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.rows = new Map();
    // Parents the person opened or closed, by id: what they chose wins over
    // the opening a waiting child asks for.
    this.unfolded = new Map();
    // The list the owner last sent: an exchange that leaves it out keeps it.
    this.sessions = null;
    this.recoveryKey = null;

    this.dom.sidebarFold.addEventListener('click', () => this.toggleSidebar());
    this.dom.unfold.addEventListener('click', () => this.toggleSidebar());
    this.dom.newSessionOpen.addEventListener('click', () => this.handlers.onNewSession());
    this.dom.back.addEventListener('click', () => this.handlers.onBack());
  }

  folded() {
    return this.dom.app.dataset.fold === 'folded';
  }

  toggleSidebar() {
    const fold = this.folded() ? 'open' : 'folded';

    this.dom.app.dataset.fold = fold;
    // The control that was pressed is gone with the pane it sat in: the caret
    // goes to the one that undoes it.
    if (fold === 'folded') this.dom.unfold.focus({ preventScroll: true });
    else this.dom.sidebarFold.focus({ preventScroll: true });
  }

  showRoster(focus = false) {
    this.dom.app.dataset.view = 'roster';
    if (!focus) return;

    const row = this.dom.roster.querySelector('[aria-current="true"]');
    const target = row ?? this.dom.newSessionOpen;

    target.focus({ preventScroll: true });
    // A pane that was display:none a moment ago may only take focus after
    // the next style flush in older engines.
    if (document.activeElement !== target) {
      requestAnimationFrame(() => target.focus({ preventScroll: true }));
    }
  }

  showConversation() {
    this.dom.app.dataset.view = 'conversation';
  }

  render(state, refusals, drafts) {
    if (Array.isArray(state?.sessions)) this.sessions = state.sessions;

    const sessions = this.sessions;
    const selected = state?.selected ?? null;

    if (sessions !== null) this.renderSessions(sessions, selected, drafts);

    this.renderCurrent(selected);
    this.renderCounts(sessions, selected);
    this.renderRecovery(state, refusals, drafts, sessions);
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

      this.paintRow(entry, session, drafts);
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

    for (const [container, items] of containers) order(container, items);

    for (const entry of this.rows.values()) {
      const kids = entry.kids !== null && entry.kids.childElementCount > 0;

      entry.twist.hidden = !kids;
      if (entry.kids) entry.kids.hidden = !kids || !this.isOpen(entry);
      entry.twist.setAttribute('aria-expanded', String(kids && this.isOpen(entry)));
      entry.wanted = false;
    }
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
    row.append(title, word);
    row.addEventListener('click', () => this.handlers.onSelect(id));

    twist.type = 'button';
    twist.className = 'twist';
    twist.hidden = true;
    twist.setAttribute('aria-label', 'agents');
    twist.append(icon('twist'));

    const entry = { id, li, row, title, word, twist, kids: null, wanted: false };

    twist.addEventListener('click', () => {
      this.unfolded.set(id, !this.isOpen(entry));
      if (entry.kids) entry.kids.hidden = !this.isOpen(entry);
      twist.setAttribute('aria-expanded', String(this.isOpen(entry)));
    });

    li.append(twist, row);

    return entry;
  }

  /** A row: its title, and the one word of what it wants, or of a draft. */
  paintRow(entry, session, drafts) {
    const drafting = (drafts?.get(session.id)?.draft ?? '') !== '';
    const said = STATE_WORDS[session.attention] ?? '';
    const word = said || (drafting ? 'draft' : '');

    setText(entry.title, session.name);
    setText(entry.word, word);
    entry.word.hidden = word === '';
    entry.row.dataset.state = session.attention || 'idle';
    entry.row.title = session.summary ? `${session.name} · ${session.summary}` : session.name;
  }

  /** The row of what is on screen; the new-session row when nothing is. */
  renderCurrent(selected) {
    for (const [id, entry] of this.rows) {
      if (id === selected) entry.row.setAttribute('aria-current', 'true');
      else entry.row.removeAttribute('aria-current');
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

    const current = selected === null ? null : this.rows.get(selected);
    const title = current?.title.textContent ?? '';
    const label = title ? `${title} · lever harness` : 'lever harness';

    document.title = (waiting > 0 ? `(${waiting}) ` : '') + label;
  }

  renderRecovery(state, refusals, drafts, sessions) {
    // On the narrow pane the roster is the visible page: the session still
    // selected behind it holds its draft "here", where the person can see it.
    const narrow = matchMedia('(max-width: 720px)').matches;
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

    if (items.length === 0) {
      this.dom.recovery.hidden = true;
      if (this.recoveryKey !== '') {
        this.dom.recoveryItems.replaceChildren();
        this.recoveryKey = '';
      }
      return;
    }

    for (const item of items) {
      item.open = item.kind === 'draft' && known.has(item.session);
      item.name = this.rows.get(item.session)?.title.textContent ?? item.session;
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
