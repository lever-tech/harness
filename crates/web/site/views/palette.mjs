// The palette, in the composer's place: the commands in columns over the
// filter that narrows them, the best match nearest the filter. The draft is
// hidden while it is open and is there again, as it was, when it closes.

import { answers, holds, painted, words } from './marks.mjs';
import { NARROW, STATE_WORDS, setText } from './sidebar.mjs';

/**
 * The commands that do something with no session on screen: a profile, an
 * effort and where its shells run are what the session the next send makes
 * is to be.
 */
const GLOBAL = new Set(['before', 'profile', 'effort', 'shell']);

/** The commands reached for most, in the order the palette lists them first. */
const FIRST = ['zoom', 'effort', 'profile', 'model', 'appearance', 'timeline', 'compact', 'name', 'notifications', 'new session', 'fold sidebar'];

/**
 * The two words one row can carry: the sidebar's fold is named by what pressing
 * it does now, and both words are the same row in this order.
 */
const RANK_NAME = { 'unfold sidebar': 'fold sidebar' };

/**
 * What the palette does not offer, whatever the server keeps: the clear ground
 * is a desktop host's, whose window draws the page over its own wallpaper. A
 * browser tab has nothing behind the page, so a clear ground there is a hole
 * with nothing to show through it — the sheet keeps the mode, and a host says
 * so in its own configuration rather than in a menu. A value the server
 * already holds is still listed, so the row that is `now` is never lost.
 */
const NOT_OFFERED = { ground: new Set(['clear']) };

/**
 * The palette commands the coordinator says cannot act now, by name. A state
 * without the field — a page and an owner that do not know each other's fields
 * — hides nothing: a row is never lost to a fact not yet stated.
 */
function inertNames(state) {
  return new Set(Array.isArray(state?.inert) ? state.inert : []);
}

/**
 * The values one setting offers: what the server says there is, less the ones
 * this page is never given to choose. A value the server already holds is still
 * listed, so the row that is `now` is never lost.
 */
function offered(setting, values) {
  const held = values[setting.key] ?? '';
  const off = NOT_OFFERED[setting.key] ?? null;

  if (off === null) return setting.values ?? [];

  return (setting.values ?? []).filter((value) => value === held || !off.has(value));
}

/**
 * A choice's label as its columns: the coordinator marks the one the session
 * has (`high · now`) or has staged (`· next`) after its name.
 */
function choiceWords(label) {
  const at = label.lastIndexOf(' · ');
  const mark = at < 0 ? '' : label.slice(at + 3);

  if (mark === 'now' || mark === 'next') return [label.slice(0, at), mark];

  return [label, ''];
}

/** One row: what it is called, what it is now, what it does, its key, what the
 *  page draws while the row is under the pointer or the caret, and — for a word
 *  the status slot once said — how it read then. */
function item(name, act, { now = '', about = '', key = '', state = '', severity = '', preview = null } = {}) {
  return { name, now, about, key, state, severity, preview, act };
}

/** The texts of a row the filter reads, in the order it reads them: the four
 *  columns, as the terminal's menus read a row's name, about and aside. */
const FIELDS = ['name', 'now', 'about', 'key'];

/** The texts of `row` the filter reads. */
function texts(row) {
  return FIELDS.map((field) => row[field] ?? '');
}

export class PaletteView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.commands = [];
    this.state = null;
    // What the open palette lists: `commands`, `ask`, `sessions`, `settings`
    // or `appearance`; null while it is closed.
    this.mode = null;
    // Which setting's values `appearance` is listing, and null while it lists
    // the settings themselves.
    this.setting = null;
    this.ask = null;
    this.items = [];
    this.listKey = null;
    this.selected = 0;
    // The selection the list was last scrolled to: an exchange that leaves the
    // rows as they were keeps the reading position the person put it at.
    this.scrolledTo = null;
    // Where Escape goes back to, for a list reached from another, and the list
    // a chosen row opens, read by that open.
    this.backTo = null;
    this.pendingBack = null;
    // Where the caret was when the palette opened, to put it back.
    this.returnFocus = null;
    // The value the page is showing as the person walks a setting's choices:
    // never written anywhere, and taken back the moment the walk ends.
    this.previewing = '';
    // The row the list was last drawn selected on: a stream's frame repaints
    // the palette many times a second and the selection moves far less.
    this.painted = null;

    // The way back to the commands a list was reached from, set before the
    // heading that names the list itself.
    this.back = document.createElement('button');
    this.back.type = 'button';
    this.back.id = 'palette-back';
    this.back.className = 'path-back';
    this.back.textContent = 'commands ›';
    this.back.hidden = true;
    this.back.addEventListener('click', () => this.backOut());
    this.dom.paletteHeading.before(this.back);

    // The three ways to the same list: the pane's head where a pointer is, the
    // sidebar's own head on the phone where the sidebar is the page, and the
    // phone's nav row beside the thumb.
    for (const button of [this.dom.chatCommands, this.dom.sidebarCommands, this.dom.navCommands]) {
      button.addEventListener('click', () => this.open());
    }
    this.dom.paletteClose.addEventListener('click', () => this.close());
    this.dom.paletteQuery.addEventListener('input', () => {
      // A new filter's best match is the one chosen, whatever was before.
      this.selected = 0;
      this.items = [];
      this.renderList();
    });

    // Escape and Tab are the palette's wherever the caret is: element-scoped
    // handlers left both dead as soon as a Tab had walked out of it. Escape
    // goes back one level where there is one, and closes it at the top.
    document.addEventListener('keydown', (event) => {
      if (!this.isOpen()) return;

      if (event.key === 'Escape') {
        event.preventDefault();
        this.backOut();
        return;
      }

      if (event.key === 'Tab') {
        event.preventDefault();
        this.stepFocus(event.shiftKey ? -1 : 1);
      }
    });

    // The filter holds the caret, and the list answers to the arrows. The
    // list reads upward from the filter, so up is the next match.
    this.dom.palette.addEventListener('keydown', (event) => {
      const count = this.items.length;

      if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
        event.preventDefault();
        if (count === 0) return;

        const step = event.key === 'ArrowUp' ? 1 : count - 1;

        this.selected = (this.selected + step) % count;
        this.paintSelection();
        return;
      }

      if (event.key === 'Enter' && event.target === this.dom.paletteQuery) {
        event.preventDefault();
        this.choose(this.items[this.selected] ?? null);
      }
    });

    this.dom.paletteList.addEventListener('click', (event) => {
      const li = event.target.closest?.('[data-index]');

      if (li) this.choose(this.items[Number(li.dataset.index)] ?? null);
    });

    // A setting's choices are drawn as they are walked, by the caret or by the
    // pointer: the page shows the one under it as if it were the one chosen,
    // and nothing of it is written down until a row is taken.
    this.dom.paletteList.addEventListener('pointerover', (event) => {
      const li = event.target.closest?.('[data-index]');

      if (li !== null && li !== undefined && this.dom.paletteList.contains(li)) this.previewRow(li);
    });
    this.dom.paletteList.addEventListener('pointerleave', () => this.previewRow(this.selectedRow()));
  }

  setCommands(commands) {
    this.commands = commands;
  }

  isOpen() {
    return this.mode !== null;
  }

  toggle() {
    if (this.isOpen()) this.close();
    else this.open();
  }

  /**
   * Draws `row`'s value on the page, or takes the page back to what it had
   * where the row has nothing to show. The walk is not the choice: nothing is
   * written, and `previewEnd` is the one way back.
   */
  previewRow(row) {
    const wanted = row === null ? null : this.items[Number(row.dataset.index)]?.preview ?? null;
    const key = wanted === null ? '' : `${wanted.key}\u0000${wanted.value}`;

    if (key === this.previewing) return;

    this.previewing = key;
    if (this.previewing === '') this.handlers.onPreviewEnd();
    else this.handlers.onPreview(wanted.key, wanted.value);
  }

  /** The row of the selection, or null where the list draws none. */
  selectedRow() {
    return this.dom.paletteList.querySelector(`[data-index="${this.selected}"]`);
  }

  /** Back to the value the server has, whatever the walk showed. */
  previewEnd() {
    this.previewRow(null);
  }

  /**
   * Opens at `mode`; an `ask` of the coordinator's opens at what it asks.
   * `back` is where Escape goes, where the caller knows: a list a chosen row
   * opens is reached from the list it was chosen in, and one the page opened on
   * its own (the chip, a rewind's word) has nothing behind it and closes.
   */
  open(ask = null, mode = ask ? 'ask' : 'commands', back = undefined) {
    // A list reached from another is not the walk that was showing a value.
    this.previewEnd();

    const opened = this.isOpen();

    if (!opened) {
      this.returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    }

    if (back !== undefined) this.backTo = back;
    else if (mode === 'commands') this.backTo = null;
    else if (opened && mode !== this.mode) this.backTo = this.mode;
    else if (!opened) this.backTo = this.pendingBack;

    this.pendingBack = null;

    this.mode = mode;
    this.ask = ask;
    this.setting = null;
    this.items = [];
    this.listKey = null;
    this.selected = 0;
    this.scrolledTo = null;
    this.dom.paletteQuery.value = ask?.text ?? '';
    // An ask that offers nothing to choose says what its field takes, until
    // anything is typed.
    this.dom.paletteQuery.placeholder = mode === 'commands' ? 'commands' : (ask?.hint ?? '');
    this.paintHeading();

    this.dom.draftView.hidden = true;
    this.dom.palette.hidden = false;
    this.dom.app.dataset.palette = 'open';
    this.dom.paletteKept.hidden = this.dom.draft.value.trim() === '';

    this.renderList();

    // A choice opens on what the session has now, so a look changes nothing.
    const current = this.items.findIndex((row) => row.now === 'now');

    if (mode !== 'commands' && current >= 0) {
      this.selected = current;
      this.paintSelection();
    }

    this.dom.paletteQuery.focus();
  }

  /**
   * One step out: a setting's values to its settings, a list to the one it was
   * reached from, and the top of that path closes the palette.
   */
  backOut() {
    if (this.setting !== null) this.openSetting(null);
    else if (this.backTo !== null) this.open(null, this.backTo, null);
    else this.close();
  }

  /** Whether the open ask takes a text, typed in the filter. */
  takesText() {
    return this.mode === 'ask' && this.ask?.text != null;
  }

  close() {
    if (!this.isOpen()) return;

    this.previewEnd();
    this.mode = null;
    this.ask = null;
    this.setting = null;
    this.items = [];
    this.listKey = null;
    this.scrolledTo = null;
    this.backTo = null;
    this.pendingBack = null;
    this.dom.palette.hidden = true;
    this.dom.draftView.hidden = false;
    delete this.dom.app.dataset.palette;
    this.dom.paletteQuery.removeAttribute('aria-activedescendant');
    this.dom.paletteList.replaceChildren();

    const back = this.returnFocus;

    this.returnFocus = null;
    if (back?.isConnected && back.offsetParent !== null) back.focus({ preventScroll: true });
    else this.dom.draft.focus({ preventScroll: true });
  }

  /** The path the filter row names: where in the palette this list is. */
  heading() {
    if (this.mode === 'ask') return this.ask?.name ?? '';
    if (this.mode === 'commands') return '';
    // A setting's values are named by the setting, where its name is what the
    // filter row says.
    if (this.setting !== null) return this.setting;

    return this.mode;
  }

  /**
   * The chip's list: the settings themselves, or — where exactly one of them
   * can change — that setting's values, since a list of one row is not a list
   * and the one setting there is is one press nearer.
   */
  openSettings() {
    const rows = this.settingRows();

    if (rows.length === 1) {
      rows[0].act();
      return;
    }

    this.open(null, 'settings');
  }

  /**
   * Lists one setting's values, or the settings themselves where `key` is
   * null. Nothing new is opened: the palette is where a setting is changed,
   * and this is where it says which of its values it has.
   */
  openSetting(key) {
    // Walking out of one setting's values puts the page back: what the list
    // showed was never chosen.
    this.previewEnd();
    this.setting = key;
    this.items = [];
    this.listKey = null;
    this.selected = 0;
    this.scrolledTo = null;
    this.dom.paletteQuery.value = '';
    this.paintHeading();
    this.renderList();

    const current = this.items.findIndex((row) => row.now === 'now');

    if (current >= 0) {
      this.selected = current;
      this.paintSelection();
    }

    this.dom.paletteQuery.focus();
  }

  /**
   * Names the list, and keeps the way back to the list it was reached from
   * beside that name: `settings › effort`, the first part a control.
   */
  paintHeading() {
    const name = this.heading();
    const back = this.setting !== null ? 'appearance' : this.backTo;

    setText(this.dom.paletteHeading, name);
    setText(this.back, back === null ? '' : `${back} ›`);
    this.back.hidden = back === null || name === '';
  }

  /** Keeps Tab inside the palette: the page behind it is not what is open. */
  stepFocus(step) {
    const stops = [...this.dom.palette.querySelectorAll('button, input')].filter(
      (node) => !node.disabled && node.offsetParent !== null,
    );

    if (stops.length === 0) return;

    const at = stops.indexOf(document.activeElement);
    const next = at < 0
      ? (step > 0 ? 0 : stops.length - 1)
      : (at + step + stops.length) % stops.length;

    stops[next].focus();
  }

  /** Keeps what the rows say current while the palette is open. */
  render(state) {
    this.state = state;

    if (!this.isOpen()) return;

    // A session list or a setting changed under the open palette: its rows
    // say what is so now, and the row chosen stays chosen where it can.
    if (this.mode !== 'ask') this.renderList();
  }

  /** Every row the mode lists, before the filter. */
  rows() {
    const state = this.state;

    if (this.mode === 'ask') {
      // The row runs after the palette closes, and the ask with it.
      const command = this.ask?.name ?? '';

      return (this.ask?.choices ?? []).map(([label, value]) => {
        const [name, now] = choiceWords(label);

        return item(name, () => this.run(command, value), { now });
      });
    }

    if (this.mode === 'servers') {
      const saved = this.handlers.servers();
      const rows = saved.map((entry) =>
        item(entry.host, () => this.handlers.onSwitchServer(entry.base), {
          now: entry.active ? 'now' : '',
          about: entry.path === '/' ? entry.origin : entry.base,
        }),
      );

      for (const entry of saved) {
        if (entry.active) continue;
        rows.push(
          item(`forget ${entry.host}`, () => this.handlers.onForgetServer(entry.origin), {
            about: 'drop stored bearer for this server',
          }),
        );
      }

      return rows;
    }

    if (this.mode === 'sessions') {
      // The words are the sidebar's: one session's state is one vocabulary on
      // the page. `detail` is what the state is about, without it.
      return (Array.isArray(state?.sessions) ? state.sessions : []).map((session) =>
        item(session.name, () => this.handlers.onSelectSession(session.id), {
          now: STATE_WORDS[session.attention] ?? '',
          about: session.detail ?? '',
          state: session.attention,
        }),
      );
    }

    // The words the status slot said, the latest first, as the terminal's help
    // lists them under one branch: a row of them is read, and nothing is
    // chosen — what a row was is said by its words, when it was said, and how
    // they read.
    if (this.mode === 'notices') {
      const kept = Array.isArray(state?.notices) ? state.notices : [];

      return [...kept].reverse().map((notice) =>
        item(notice.text, null, { now: notice.at ?? '', severity: notice.severity ?? '' }),
      );
    }

    if (this.mode === 'settings') return this.settingRows();

    if (this.mode === 'appearance') {
      // One row a setting, from what the server says there is: the menu cannot
      // drift from the settings the server keeps, since it is made of them.
      const preferences = this.handlers.preferences();

      if (!preferences) return [];

      if (this.setting === null) return this.appearanceRows();

      const schema = preferences.schema ?? [];
      const values = preferences.values ?? {};
      const setting = schema.find((row) => row.key === this.setting);

      if (!setting) return [];

      const held = values[setting.key] ?? '';

      return offered(setting, values).map((value) =>
        item(value, () => this.handlers.onPreference(setting.key, value), {
          now: held === value ? 'now' : '',
          about: setting.default === value ? 'the default' : '',
          preview: { key: setting.key, value },
        }),
      );
    }

    return this.commandRows();
  }

  /**
   * The settings list: the profile, the effort, and one row per shell, saying
   * what its commands run through — where a change staged it will run them
   * from the next request, with `next` for that. A row the coordinator says
   * cannot act is not listed, and neither is a shell whose `where` would run it
   * in the place it already runs: naming it changes nothing.
   */
  settingRows() {
    const state = this.state;
    const inert = inertNames(state);
    const shells = state?.settings?.shells ?? [];
    const listed = shells.filter((shell) => shell.moves !== false);
    // A row's name in the ask says which shell the row was; one shell needs no
    // saying, and the field is left empty for what it is the field takes.
    const named = shells.length > 1;
    const rows = [
      item('profile', () => this.run('profile', null), { now: state?.settings?.profile?.now ?? '', about: 'the model and its tools' }),
      item('model', () => this.run('model', null), { about: 'the model it runs on' }),
      item('effort', () => this.run('effort', null), { now: state?.settings?.effort?.now ?? '', about: 'how hard the model thinks' }),
      ...listed.map((shell) =>
        item(shell.name, () => this.run('shell', named ? `${shell.name} ` : null), {
          now: shell.next ? 'next' : '',
          about: shell.next ?? shell.now ?? '',
        }),
      ),
    ];

    return rows.filter((row) => !inert.has(row.name));
  }

  /**
   * The `appearance` list: one row a setting that has more than one value to
   * take. A setting with one value cannot change and is not a row, and a server
   * that said nothing of what it keeps has no list at all.
   */
  appearanceRows() {
    const preferences = this.handlers.preferences();

    if (!preferences) return [];

    const schema = preferences.schema ?? [];
    const values = preferences.values ?? {};

    return schema
      // What rings is no look of the page: `notifications` is where it is set.
      .filter((setting) => setting.key !== 'notify' && offered(setting, values).length > 1)
      .map((setting) =>
        item(setting.key, () => this.openSetting(setting.key), {
          now: values[setting.key] ?? setting.default ?? '',
          about: setting.about ?? '',
        }),
      );
  }

  /**
   * The commands that apply now, the ones reached for most first: the
   * coordinator's, then the page's own, each once. What cannot run here (a
   * stop with no turn, a session's command with no session, a command the
   * coordinator says is inert) is not listed, and neither is a row that would
   * step between fewer than two sessions or prompts, or fold what is already
   * folded.
   */
  commandRows() {
    const state = this.state;
    const session = Boolean(state?.selected);
    const inert = inertNames(state);
    // One session is the one on screen already, and one prompt is where the
    // page already stands: a step between them moves nothing. An absent list is
    // not a fact, and the rows stand as they did.
    const sessions = Array.isArray(state?.sessions) ? state.sessions.length : null;
    const several = sessions === null || sessions > 1;
    const prompts = this.handlers.promptCount();
    const folds = this.handlers.foldCounts();
    const now = {
      zoom: session ? state.zoom : '',
      effort: state?.settings?.effort?.now ?? '',
      profile: state?.settings?.profile?.now ?? '',
    };
    const applies = {
      stop: Boolean(state?.stop_token),
      withdraw: session && this.handlers.hasQueued(),
    };
    const rows = this.commands
      .filter(([name]) => (session || GLOBAL.has(name)) && (applies[name] ?? true) && !inert.has(name))
      .map(([name, about]) => item(name, () => this.run(name, null), { now: now[name] ?? '', about }));
    const named = new Set(rows.map((row) => row.name));
    const own = [];

    // A server that said nothing of what it keeps, or keeps nothing this page
    // may choose between, has no settings list to open.
    if (this.handlers.preferences() !== null && this.appearanceRows().length > 0) {
      own.push(item('appearance', () => this.open(null, 'appearance'), { now: this.handlers.themeNow(), about: 'how a session is titled, the colours, the ground, the frame' }));
    }

    if (several) {
      own.push(
        item('go to session', () => this.open(null, 'sessions'), { about: 'every session, in the order it is listed' }),
        item('next session', () => this.handlers.onStepSession('next'), { about: 'the next session the list ranks, wrapping', key: 'alt+↓' }),
        item('previous session', () => this.handlers.onStepSession('prev'), { about: 'the one above it, wrapping', key: 'alt+↑' }),
      );
    }

    own.push(item('new session', () => this.handlers.onNewSession(), { about: 'a session of the default profile' }));

    if (session && prompts > 1) {
      own.push(
        item('next prompt', () => this.handlers.onNextPrompt(), { about: 'the prompt after this one', key: 'alt+shift+↓' }),
        item('previous prompt', () => this.handlers.onPreviousPrompt(), { about: 'the prompt before this one', key: 'alt+shift+↑' }),
      );
    }

    if (session && folds.open > 0) {
      own.push(item('fold all', () => this.handlers.onFoldAll(), { about: 'close every fold on the page' }));
    }

    if (session && folds.closed > 0) {
      own.push(item('unfold all', () => this.handlers.onUnfoldAll(), { about: 'open every fold on the page' }));
    }

    // The sidebar folds only where it stands beside the page, and the row is
    // named by what pressing it does now.
    if (!NARROW.matches) {
      const folded = this.handlers.folded();

      own.push(item(folded ? 'unfold sidebar' : 'fold sidebar', () => this.handlers.onFoldSidebar(), {
        about: folded ? 'the sessions beside the page' : 'the page edge to edge',
        key: 'ctrl+b',
      }));
    }

    if (this.handlers.onStats) {
      own.push(
        item('stats', () => { this.close(); this.handlers.onStats(); }, {
          about: 'usage, cost, cache hit rate, TTFT, and dec speeds',
        }),
      );
    }

    const servers = this.handlers.servers();

    if (servers.length > 1 || (servers.length === 1 && !servers[0].active)) {
      const active = servers.find((entry) => entry.active);

      own.push(
        item('server', () => this.open(null, 'servers'), {
          now: active?.host ?? '',
          about: 'switch to another paired server',
        }),
      );
    }

    const kept = Array.isArray(state?.notices) ? state.notices : [];

    // Nothing is offered where nothing was said: a branch of no rows is no
    // branch.
    if (kept.length > 0) {
      own.push(
        item('notices', () => this.open(null, 'notices'), {
          about: 'the last words the status slot said, the latest first',
        }),
      );
    }

    if (typeof Notification !== 'undefined' && Notification.permission === 'default') {
      own.push(item('notifications', () => this.handlers.onNotifications(), { now: 'off', about: 'tell me when a session asks' }));
    } else if (typeof Notification !== 'undefined' && Notification.permission === 'granted') {
      const preferences = this.handlers.preferences();
      const setting = preferences?.schema?.find((row) => row.key === 'notify');

      if (setting) {
        const act = () => {
          this.open(null, 'appearance');
          this.openSetting('notify');
        };

        own.push(item('notifications', act, { now: preferences.values?.notify ?? setting.default, about: setting.about ?? '' }));
      }
    }

    const all = [...rows, ...own.filter((row) => !named.has(row.name) && !inert.has(row.name))];
    const rank = (row) => {
      const at = FIRST.indexOf(RANK_NAME[row.name] ?? row.name);

      return at < 0 ? FIRST.length : at;
    };

    // A stable sort: past the first few, the rows keep the order they came in.
    return all.sort((a, b) => rank(a) - rank(b));
  }

  run(name, arg) {
    this.handlers.onRunCommand(name, arg);
  }

  /** The rows the filter leaves, in their own order: every word typed stands
   *  somewhere in the row, as the terminal's menus keep one. */
  filtered() {
    const asked = words(this.dom.paletteQuery.value);

    if (asked.length === 0) return this.rows();

    return this.rows().filter((row) => holds(texts(row), asked));
  }

  /**
   * Draws the rows bottom up: the first match sits on the filter, where the
   * eye already is, and the rest climb away from it.
   */
  renderList() {
    const chosen = this.items[this.selected]?.name ?? null;

    this.items = this.filtered();

    // What the rows say now includes what of them answers the query: a query
    // that moves is a repaint, even where it leaves the same rows.
    const asked = words(this.dom.paletteQuery.value);
    const said = this.items.map(
      (row) => `${row.name}\u0000${row.now}\u0000${row.about}\u0000${row.key}\u0000${row.state}`,
    );
    const key = [asked.join(' '), ...said].join('\u0001');

    // Streaming redraws the page many times a second: rows that say the same
    // keep their nodes, and the pointer over one stays over it.
    if (key === this.listKey && this.dom.paletteList.childElementCount > 0) {
      this.paintSelection();
      return;
    }

    this.listKey = key;

    const again = chosen === null ? -1 : this.items.findIndex((row) => row.name === chosen);

    if (again >= 0) this.selected = again;
    if (this.selected >= this.items.length) this.selected = Math.max(0, this.items.length - 1);

    const frag = document.createDocumentFragment();
    // A text the command asks for is what is typed: its choices, if any,
    // are offered, and no match is no fault.
    const textAsk = this.takesText();

    if (this.items.length === 0 && !textAsk) {
      const empty = document.createElement('li');
      const query = this.dom.paletteQuery.value.trim();

      empty.className = 'palette-empty';
      empty.textContent = query === '' ? 'nothing to choose' : `nothing matches "${query}"`;
      frag.append(empty);
    }

    for (let index = this.items.length - 1; index >= 0; index -= 1) {
      frag.append(this.row(this.items[index], index, asked));
    }

    this.dom.paletteList.replaceChildren(frag);
    this.dom.paletteList.hidden = this.items.length === 0 && textAsk;
    // New rows are new ground for the selection to be brought into view, and
    // for the one they carry to be marked.
    this.scrolledTo = null;
    this.painted = null;
    this.paintSelection();
  }

  row(entry, index, asked) {
    const li = document.createElement('li');

    li.className = 'palette-item';
    li.id = `pal-opt-${index}`;
    li.dataset.index = String(index);
    li.setAttribute('role', 'option');
    if (entry.state) li.dataset.state = entry.state;
    if (entry.severity) li.dataset.severity = entry.severity;
    // A row's about is cut at its column's edge: the whole of what it says is
    // the row's own title, so a launcher line is read by resting on it.
    if (entry.about) li.title = entry.about;

    // What each of the four columns answers of the query: read here, for the
    // row this draws, and for no row the list does not draw.
    const hits = answers(texts(entry), asked);

    for (const [at, cls] of FIELDS.entries()) {
      const span = document.createElement('span');

      span.className = cls;
      span.append(...painted(String(entry[cls] ?? ''), hits[at]));
      li.append(span);
    }

    return li;
  }

  paintSelection() {
    let active = null;
    // A stream's frame repaints the list; the selection moves only when the
    // person moves it, so the show is written for a move and not for a repaint.
    const moved = this.selected !== this.painted;

    this.painted = this.selected;

    for (const li of this.dom.paletteList.children) {
      const on = li.dataset.index === String(this.selected);

      if (moved) li.setAttribute('aria-selected', String(on));
      if (on) active = li;
    }

    if (active) {
      this.dom.paletteQuery.setAttribute('aria-activedescendant', active.id);
      // The value the caret moved on to is the value the page shows. A repaint
      // that moved nothing leaves what the pointer is showing alone.
      if (moved) this.previewRow(active);
      // An exchange redraws the page many times while a turn streams: the list
      // is scrolled for a move of the selection, never for a repaint.
      if (this.scrolledTo !== this.selected) {
        active.scrollIntoView({ block: 'nearest' });
        this.scrolledTo = this.selected;
      }
    } else {
      this.dom.paletteQuery.removeAttribute('aria-activedescendant');
    }
  }

  /**
   * Runs the row chosen. A row that opens another list keeps the palette;
   * everything else closes it first, so what it runs lands on the page.
   */
  choose(entry) {
    if (this.takesText() && entry === null) {
      const name = this.ask.name;
      const text = this.dom.paletteQuery.value;

      this.close();
      this.run(name, text);
      return;
    }

    // A row of the log is a word that was said, and no control: choosing it
    // runs nothing, and leaves the list as it was.
    if (entry === null || typeof entry.act !== 'function') return;

    const from = this.mode;
    const fromCommands = from === 'commands';
    const opensSetting = from === 'appearance' && this.setting === null && this.handlers.preferences() != null;
    const opensList =
      (fromCommands &&
        (entry.name === 'appearance' || entry.name === 'go to session' || entry.name === 'notices')) ||
      opensSetting;
    const kept = entry.preview ?? null;

    if (!opensList) this.close();
    // Whatever this row opens is reached from the list it was chosen in, and
    // Escape there comes back to it. It runs before it returns, so the open
    // that follows is the one that reads this.
    this.pendingBack = from;
    entry.act();
    this.pendingBack = null;
    // The row taken is the person's: the page keeps drawing it while the owner
    // writes it down, rather than falling back to the value it had for the one
    // round trip the write takes. A refusal puts it back (`web.mjs`).
    if (kept !== null) this.handlers.onPreview(kept.key, kept.value);
  }
}
