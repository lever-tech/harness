// Borderless foldable session rail + held-prompt recovery panel.

/** The attention words that mean the session wants the person. */
export const WAITING_ATTENTION = new Set(['asking', 'failed', 'unseen']);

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
  return `${item.kind}\u0000${item.session}\u0000${item.text}\u0000${item.open ? '1' : '0'}`;
}

export class RosterView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.rows = new Map();
    this.waiting = 0;
    this.recoveryKey = null;

    this.dom.railFold.addEventListener('click', () => this.toggleSidebar());
    this.dom.brandToggle.addEventListener('click', () => {
      if (this.dom.app.dataset.sidebar === 'closed') this.toggleSidebar();
    });
    this.dom.newSessionOpen.addEventListener('click', () => this.handlers.onNewSession());
    this.dom.back.addEventListener('click', () => {
      if (this.handlers.onBack) this.handlers.onBack();
      else this.showRoster();
    });

    this.syncBrandToggle();
  }

  syncBrandToggle() {
    const open = this.dom.app.dataset.sidebar === 'open';

    this.dom.brandToggle.setAttribute('aria-expanded', String(open));
    this.dom.brandToggle.disabled = open;
  }

  toggleSidebar() {
    const next = this.dom.app.dataset.sidebar === 'open' ? 'closed' : 'open';

    this.dom.app.dataset.sidebar = next;
    this.syncBrandToggle();
  }

  showRoster(focus = false) {
    this.dom.app.dataset.view = 'roster';
    if (!focus) return;

    const row = this.dom.roster.querySelector('button[aria-current="true"]');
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
    const sessions = state?.sessions ?? null;
    const selected = state?.selected ?? null;

    if (sessions !== null) {
      this.renderSessions(sessions, selected, drafts);
    } else {
      for (const [id, entry] of this.rows) {
        if (id === selected) entry.button.setAttribute('aria-current', 'true');
        else entry.button.removeAttribute('aria-current');
      }
    }

    this.renderFoldedMeta(state, sessions);
    this.renderRecovery(state, refusals, drafts, sessions);
  }

  /** Reconciles the roster in place: an unchanged row keeps focus and its node. */
  renderSessions(sessions, selected, drafts) {
    const activeIds = new Set();
    const list = this.dom.roster;

    sessions.forEach((session, index) => {
      activeIds.add(session.id);
      let entry = this.rows.get(session.id);

      if (!entry) {
        entry = this.buildRow(session.id);
        this.rows.set(session.id, entry);
      }

      const depth = clampDepth(session.depth);

      entry.button.dataset.depth = String(depth);
      entry.button.dataset.session = session.id;
      entry.button.style.setProperty('--depth', String(depth));

      // A draft of the person's is a mark of its own, static and monochrome: it
      // is not the session asking for anything.
      const drafting = (drafts?.get(session.id)?.draft ?? '') !== '';
      const attention = session.attention && session.attention !== 'idle' ? session.attention : '';
      const marks = [drafting ? 'draft' : '', attention].filter(Boolean);

      entry.draft.hidden = !drafting;
      entry.button.title =
        `${drafting ? 'draft · ' : ''}${session.name}${session.summary ? ` — ${session.summary}` : ''}`;
      if (marks.length > 0) {
        entry.button.setAttribute('aria-label', [session.name, ...marks].join(' · '));
      } else {
        entry.button.removeAttribute('aria-label');
      }

      if (session.id === selected) entry.button.setAttribute('aria-current', 'true');
      else entry.button.removeAttribute('aria-current');

      setText(entry.name, session.name);
      entry.status.dataset.attention = session.attention || 'idle';
      entry.status.title = session.attention && session.attention !== 'idle' ? session.attention : '';

      const here = list.children[index] ?? null;

      if (here !== entry.li) list.insertBefore(entry.li, here);
    });

    for (const [id, entry] of [...this.rows]) {
      if (activeIds.has(id)) continue;
      entry.li.remove();
      this.rows.delete(id);
    }

    this.dom.rosterEmpty.hidden = sessions.length > 0;
  }

  buildRow(id) {
    const li = document.createElement('li');
    const button = document.createElement('button');
    const name = document.createElement('span');
    const status = document.createElement('span');
    const draft = document.createElement('span');

    button.type = 'button';
    button.className = 'session-row';
    button.dataset.session = id;
    name.className = 'session-name';
    status.className = 'st-sq';
    status.dataset.attention = 'idle';
    draft.className = 'st-sq';
    draft.dataset.draft = 'true';
    draft.hidden = true;

    button.append(name, status, draft);
    button.addEventListener('click', () => this.handlers.onSelect(id));
    li.append(button);

    return { li, button, name, status, draft };
  }

  renderFoldedMeta(state, sessions) {
    const selected = state?.selected ?? null;
    const current = sessions?.find((row) => row.id === selected);
    const title = current?.name ?? this.rows.get(selected)?.name.textContent ?? selected ?? '';

    if (sessions) {
      let waiting = 0;
      let asking = 0;

      for (const row of sessions) {
        if (WAITING_ATTENTION.has(row.attention)) waiting += 1;
        if (row.attention === 'asking') asking += 1;
      }

      this.waiting = waiting;
      if (asking > 0) {
        setText(this.dom.foldedAsk, `· ${asking} ask`);
        this.dom.foldedAsk.hidden = false;
      } else {
        this.dom.foldedAsk.hidden = true;
      }
    }

    const label = title ? `${title} · lever harness` : 'lever harness';

    document.title = (this.waiting > 0 ? `(${this.waiting}) ` : '') + label;

    setText(this.dom.foldedTitle, title);
    setText(this.dom.conversationSwitch, title || 'lever harness');
  }

  renderRecovery(state, refusals, drafts, sessions) {
    // On the narrow pane the roster is the visible page: the session still
    // selected behind it holds its draft "here", where the person can see it.
    const selected =
      !matchMedia('(max-width: 760px)').matches || this.dom.app.dataset.view === 'conversation'
        ? state?.selected ?? null
        : null;
    const known = new Set(Array.isArray(state?.known) ? state.known : []);
    const listed = new Set(
      Array.isArray(sessions) ? sessions.map((session) => session.id) : [...this.rows.keys()],
    );
    const items = [];

    if (state?.recovered) {
      items.push({ kind: 'recovered', session: state.recovered.session, text: state.recovered.text ?? '' });
    }

    for (const [session, text] of refusals) {
      if (session === selected) continue;
      items.push({ kind: 'refused', session, text });
    }

    if (drafts && Array.isArray(sessions)) {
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

    for (const item of items) item.open = item.kind === 'draft' && known.has(item.session);

    const key = items.map(heldKey).join('\u0001');

    this.dom.recovery.hidden = false;
    // Streaming and 1 Hz ticks redraw constantly: an unchanged held set keeps
    // its nodes, so focus and pressed state survive.
    if (key === this.recoveryKey) return;

    this.recoveryKey = key;

    const frag = document.createDocumentFragment();

    for (const item of items) {
      const li = document.createElement('li');
      const session = document.createElement('div');
      const text = document.createElement('div');
      const actions = document.createElement('div');

      li.className = 'held-item';
      li.dataset.kind = item.kind;
      session.className = 'held-session';
      session.textContent = item.session;
      text.className = 'held-text';
      text.textContent = item.text;
      actions.className = 'held-actions';

      if (item.kind === 'draft') {
        const open = document.createElement('button');

        open.type = 'button';
        open.dataset.act = 'open';
        open.textContent = 'open';
        open.setAttribute('aria-label', 'open this session');
        open.hidden = !item.open;
        open.addEventListener('click', () => this.handlers.onOpenHeld(item));
        actions.append(open);
      }

      const copy = document.createElement('button');

      copy.type = 'button';
      copy.dataset.act = 'copy';
      copy.textContent = 'copy';
      copy.setAttribute('aria-label', 'copy this text');
      copy.addEventListener('click', () => this.handlers.onCopyText(item.text, text, copy));

      const discard = document.createElement('button');

      discard.type = 'button';
      discard.dataset.act = 'discard';
      discard.textContent = item.kind === 'draft' ? 'discard' : 'dismiss';
      discard.setAttribute('aria-label', item.kind === 'draft' ? 'discard this draft' : 'dismiss this text');
      discard.addEventListener('click', () => this.handlers.onDiscardHeld(item));

      actions.append(copy, discard);
      li.append(session, text, actions);
      frag.append(li);
    }

    this.dom.recoveryItems.replaceChildren(frag);
  }
}
