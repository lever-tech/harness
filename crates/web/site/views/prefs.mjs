// The preferences: one panel, raised from the foot of the sidebar, for what a
// person sets about the page itself — never about a session, which is the
// composer chip's. Two kinds live in it, and each row says nothing of which:
// what the server keeps (`prefs.rs`: the same on every device of the server)
// and what this device keeps (`device.mjs`: the column, the send key, motion,
// notifications). Every value is one press, drawn at once and kept at once;
// a value the server refused is drawn back by `web.mjs`.

import { setText } from './sidebar.mjs';

/**
 * What the page does not offer, whatever the server keeps: the clear ground is
 * a desktop host's, whose window draws the page over its own wallpaper. A
 * browser tab has nothing behind the page, so a clear ground there is a hole
 * with nothing to show through it — the sheet keeps the mode, and a host says
 * so in its own configuration rather than in a menu. A value the server
 * already holds is still listed, so the value that is `now` is never lost.
 */
const NOT_OFFERED = { ground: new Set(['clear']) };

/** The values one server setting offers, less those this page never offers. */
export function offered(setting, values) {
  const held = values[setting.key] ?? '';
  const off = NOT_OFFERED[setting.key] ?? null;

  if (off === null) return setting.values ?? [];

  return (setting.values ?? []).filter((value) => value === held || !off.has(value));
}

/**
 * The rows the panel draws, from the one list of settings the page has: a row
 * is `{ key, about, values, now, where }`, `where` naming who keeps it — the
 * server, the same on every device of it, or this device alone. A setting
 * with one value to take is no choice and no row. Pure: the panel, the
 * palette and their tests read the same list.
 */
export function prefRows(settings, isDevice) {
  const values = settings?.values ?? {};
  const rows = [];

  for (const setting of settings?.schema ?? []) {
    const choices = offered(setting, values);

    if (choices.length < 2) continue;

    rows.push({
      key: setting.key,
      about: setting.about ?? '',
      values: choices,
      now: values[setting.key] ?? setting.default ?? '',
      where: isDevice(setting.key) ? 'device' : 'server',
    });
  }

  // The server's first, then the device's: one heading each.
  return [...rows.filter((row) => row.where === 'server'), ...rows.filter((row) => row.where === 'device')];
}

const GROUP_NAMES = { server: 'every device', device: 'this device' };

/** The panel's width on a desk, placed before it shows; a phone gives it the frame's. */
const PANEL_WIDTH = 380;

export class PrefsView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    // The control the panel stands on while it is open.
    this.anchor = null;

    // Each way in is the panel's own invoker (`popovertarget`), so the browser
    // keeps `aria-expanded`, dismisses the panel on Escape and a press
    // elsewhere, and gives the caret back when it closes. The press says
    // which control it came from before the panel opens.
    for (const button of [this.dom.prefsOpen, this.dom.sidebarPrefs]) {
      button.addEventListener('click', () => {
        this.anchor = button;
      });
    }

    this.dom.prefs.addEventListener('beforetoggle', (event) => {
      if (event.newState !== 'open') return;

      this.render();
      this.place();
    });

    this.dom.prefs.addEventListener('toggle', (event) => {
      // The browser tells assistive technology which invoker is expanded, but
      // writes nothing the sheet can read: the button the panel stands on says
      // so itself, and is drawn pressed while it does.
      for (const button of [this.dom.prefsOpen, this.dom.sidebarPrefs]) {
        button.setAttribute('aria-expanded', String(event.newState === 'open' && button === this.anchor));
      }

      if (event.newState !== 'open') return;

      this.dom.prefs.querySelector('[role="radio"][tabindex="0"]')?.focus({ preventScroll: true });
    });

    // A window that moves under the open panel moves the button it stands on.
    window.addEventListener('resize', () => {
      if (this.isOpen()) this.place();
    });

    this.dom.prefs.addEventListener('keydown', (event) => this.walk(event));
    this.dom.prefs.addEventListener('click', (event) => {
      const choice = event.target.closest?.('[data-value]');

      if (choice !== null && choice !== undefined) this.pick(choice);
    });
  }

  isOpen() {
    return this.dom.prefs.matches(':popover-open');
  }

  /**
   * Opens from anywhere that is not its own button — the palette's row: it
   * stands on the sidebar's foot where that is on screen, and in the frame's
   * own corner where it is not.
   */
  open() {
    if (this.isOpen()) return;

    this.anchor = [this.dom.prefsOpen, this.dom.sidebarPrefs].find((button) => button.checkVisibility()) ?? null;
    this.dom.prefs.showPopover();
  }

  close() {
    if (this.isOpen()) this.dom.prefs.hidePopover();
  }

  /**
   * Stands the panel on the control it came from, growing up from it as every
   * menu of the page grows up from where it was asked, and inside the room the
   * frame keeps clear of what the screen cut out: the panel is in the top
   * layer, outside `#app`, so it reads that room from the frame's own padding
   * rather than answering the cut-outs a second time. With no control on
   * screen to stand on — the palette's row, on a phone's conversation — it
   * stands in the frame's bottom corner.
   */
  place() {
    const panel = this.dom.prefs;
    const app = this.dom.app;
    const frame = app.getBoundingClientRect();
    const pad = getComputedStyle(app);
    const room = {
      top: frame.top + parseFloat(pad.paddingTop) + 8,
      right: frame.right - parseFloat(pad.paddingRight) - 8,
      bottom: frame.bottom - parseFloat(pad.paddingBottom) - 8,
      left: frame.left + parseFloat(pad.paddingLeft) + 8,
    };
    const anchor = this.anchor?.isConnected && this.anchor.checkVisibility() ? this.anchor : null;
    const box = anchor?.getBoundingClientRect() ?? { left: room.left, top: room.bottom + 6 };
    const narrow = this.handlers.narrow();
    const width = narrow ? room.right - room.left : Math.min(PANEL_WIDTH, room.right - room.left);
    const left = narrow ? room.left : Math.max(room.left, Math.min(box.left, room.right - width));
    const bottom = Math.min(box.top - 6, room.bottom);

    panel.style.left = `${Math.round(left)}px`;
    panel.style.width = `${Math.round(width)}px`;
    panel.style.bottom = `${Math.round(innerHeight - bottom)}px`;
    panel.style.maxHeight = `${Math.round(Math.max(0, bottom - room.top))}px`;
  }

  /** Draws the rows as they stand now. A closed panel draws nothing. */
  refresh() {
    if (this.isOpen()) this.render();
  }

  render() {
    const rows = prefRows(this.handlers.settings(), this.handlers.isDevice);
    const held = document.activeElement;
    const focusKey = this.dom.prefs.contains(held) ? held.closest('[data-key]')?.dataset.key ?? null : null;
    const frag = document.createDocumentFragment();
    let group = null;

    for (const row of rows) {
      if (row.where !== group) {
        group = row.where;

        const head = document.createElement('h3');

        head.className = 'prefs-group';
        head.textContent = GROUP_NAMES[group];
        frag.append(head);
      }

      frag.append(this.row(row));
    }

    // What stands between a choice and its effect, where something does: a
    // browser that blocks notifications, a server that keeps nothing.
    // A note may carry the one thing that settles it, as a word to press.
    for (const note of this.handlers.notes()) {
      const line = document.createElement('p');

      line.className = 'prefs-note';
      line.textContent = note.text;

      if (note.act) {
        const act = document.createElement('button');

        act.type = 'button';
        act.className = 'link';
        act.textContent = note.label;
        act.addEventListener('click', note.act);
        line.append(' ', act);
      }

      frag.append(line);
    }

    this.dom.prefsBody.replaceChildren(frag);

    // A redraw while the caret is in a row leaves it on that row's choice.
    if (focusKey !== null) {
      this.dom.prefsBody.querySelector(`[data-key="${focusKey}"] [tabindex="0"]`)?.focus({ preventScroll: true });
    }
  }

  /** One setting: its name and what it is for, over its values side by side. */
  row(entry) {
    const row = document.createElement('div');
    const label = document.createElement('div');
    const name = document.createElement('span');
    const about = document.createElement('span');
    const group = document.createElement('div');
    const nameId = `pref-${entry.key}`;

    row.className = 'pref';
    row.dataset.key = entry.key;
    row.dataset.where = entry.where;
    label.className = 'pref-label';
    name.className = 'pref-name';
    name.id = nameId;
    setText(name, entry.key);
    about.className = 'pref-about';
    about.id = `${nameId}-about`;
    setText(about, entry.about);
    label.append(name, about);

    group.className = 'seg';
    group.setAttribute('role', 'radiogroup');
    group.setAttribute('aria-labelledby', nameId);
    group.setAttribute('aria-describedby', about.id);

    for (const value of entry.values) {
      const choice = document.createElement('button');
      const on = value === entry.now;

      choice.type = 'button';
      choice.setAttribute('role', 'radio');
      choice.setAttribute('aria-checked', String(on));
      choice.tabIndex = on ? 0 : -1;
      choice.dataset.value = value;
      choice.textContent = value;
      group.append(choice);
    }

    row.append(label, group);

    return row;
  }

  /** Takes the value a choice names, unless it is the one the row has. */
  pick(choice) {
    if (choice.getAttribute('aria-checked') === 'true') return;

    const row = choice.closest('[data-key]');

    this.handlers.onChange(row.dataset.key, choice.dataset.value);
    this.render();
  }

  /**
   * A radio group's keys: the arrows step its values and take each one, as a
   * group of radios does, and Tab goes on to the next setting.
   */
  walk(event) {
    const step = { ArrowLeft: -1, ArrowUp: -1, ArrowRight: 1, ArrowDown: 1 }[event.key] ?? 0;

    if (step === 0) return;

    const choice = event.target.closest?.('[role="radio"]');

    if (!choice) return;

    event.preventDefault();

    const choices = [...choice.parentElement.children];
    const next = choices[(choices.indexOf(choice) + step + choices.length) % choices.length];

    this.pick(next);
  }
}
