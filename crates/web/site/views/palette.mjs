// Command palette (<dialog> with Bayer 4x4 scrim) + new-session dialog.

/** What the palette runs itself, beside the coordinator's own commands. */
const LOCAL_COMMANDS = [
  ['theme', 'toggle light/dark theme'],
  ['go to session', 'every session, in the order it is listed'],
  ['next prompt', 'the prompt after this one'],
  ['previous prompt', 'the prompt before this one'],
  ['fold all', 'close every fold on the page'],
  ['unfold all', 'open every fold on the page'],
];

/** The handler each local command calls. */
const LOCAL_HANDLERS = {
  theme: 'onToggleTheme',
  'go to session': 'onSessions',
  'next prompt': 'onNextPrompt',
  'previous prompt': 'onPreviousPrompt',
  'fold all': 'onFoldAll',
  'unfold all': 'onUnfoldAll',
};

function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

export class PaletteView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.commands = [];
    this.ask = null;
    this.mode = 'commands';
    this.sessions = [];
    this.selected = 0;
    this.profileKey = '\u0000';
    this.profilesReady = false;
    this.online = false;
    this.lastDirectory = '';

    this.dom.paletteOpen.addEventListener('click', () => this.open());
    this.dom.mobilePalette.addEventListener('click', () => this.open());
    this.dom.mobileRosterPalette.addEventListener('click', () => this.open());
    this.dom.paletteClose.addEventListener('click', () => this.close());
    this.dom.palette.addEventListener('click', (e) => {
      if (e.target === this.dom.palette) this.close();
    });

    this.dom.paletteNotify.addEventListener('click', async () => {
      if (typeof Notification === 'undefined') return;
      try {
        await Notification.requestPermission();
      } finally {
        this.syncNotifyButton();
      }
    });

    this.dom.paletteQuery.addEventListener('input', () => {
      this.selected = 0;
      this.renderList();
    });

    // Arrows, Enter and Escape are the dialog's: the query owns the caret but
    // the list is the dialog's.
    this.dom.palette.addEventListener('keydown', (event) => {
      if (!this.isOpen()) return;

      const items = this.filteredItems();

      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        if (items.length > 0) {
          const step = event.key === 'ArrowDown' ? 1 : items.length - 1;

          this.selected = (this.selected + step) % items.length;
          this.renderList();
        }
      } else if (event.key === 'Enter' && event.target === this.dom.paletteQuery) {
        event.preventDefault();
        this.choose(items[this.selected]);
      }
    });

    // New session dialog
    this.dom.createClose.addEventListener('click', () => this.closeCreate());
    this.dom.createDialog.addEventListener('click', (e) => {
      if (e.target === this.dom.createDialog) this.closeCreate();
    });
    this.dom.createDirectory.addEventListener('input', () => {
      this.lastDirectory = this.dom.createDirectory.value.trim();
    });
    this.dom.createForm.addEventListener('submit', (event) => {
      event.preventDefault();
      const profile = this.dom.createProfile.value;
      const directory = this.dom.createDirectory.value.trim();

      if (!profile) return;
      this.lastDirectory = directory;
      this.closeCreate();
      this.handlers.onCreate(profile, directory);
    });
  }

  setCommands(commands) {
    this.commands = commands;
  }

  /** Commands the palette runs itself, beside the coordinator's. */
  allCommands() {
    const offered = new Set(this.commands.map(([name]) => name));

    return [...this.commands, ...LOCAL_COMMANDS.filter(([name]) => !offered.has(name))];
  }

  isOpen() {
    return this.dom.palette.open;
  }

  open(ask = null, mode = ask ? 'ask' : 'commands') {
    // One modal at a time: a dialog stacked under another is a trap.
    this.closeCreate();
    this.ask = ask;
    this.mode = mode;
    this.selected = 0;
    const about = this.commands.find(([name]) => name === ask?.name)?.[1];

    setText(
      this.dom.paletteHeading,
      mode === 'sessions' ? 'sessions' : ask ? `${ask.name}${about ? ` · ${about}` : ''}` : 'commands',
    );
    this.dom.paletteQuery.value = ask?.text ?? '';
    this.syncNotifyButton();
    this.renderList();
    if (!this.dom.palette.open) this.dom.palette.showModal();
    this.dom.paletteQuery.focus();
  }

  /** The sessions themselves, as the palette's list. */
  openSessions() {
    this.open(null, 'sessions');
  }

  close() {
    if (this.dom.palette.open) this.dom.palette.close();
    this.dom.paletteQuery.removeAttribute('aria-activedescendant');
    this.ask = null;
    this.mode = 'commands';
  }

  toggle() {
    if (this.isOpen()) this.close();
    else this.open();
  }

  openCreate() {
    this.handlers.onRequestProfiles();
    this.close();
    this.dom.createDirectory.value = this.lastDirectory;
    if (!this.dom.createDialog.open) this.dom.createDialog.showModal();
    this.renderCreateReason();
    this.dom.createDirectory.focus();
  }

  closeCreate() {
    this.lastDirectory = this.dom.createDirectory.value.trim();
    if (this.dom.createDialog.open) this.dom.createDialog.close();
  }

  renderCreateReason() {
    let reason = '';

    if (!this.online) reason = 'offline';
    else if (!this.profilesReady) reason = 'loading profiles';
    else if (this.dom.createProfile.options.length === 0) reason = 'no profiles';

    this.dom.createSubmit.disabled = reason !== '';
    setText(this.dom.createReason, reason);
  }

  render(state) {
    if (Array.isArray(state?.sessions)) this.sessions = state.sessions;

    this.renderProfiles(state);
  }

  renderProfiles(state) {
    const online = state?.connection === 'online';
    const profiles = state?.profiles ?? null;

    this.online = online;

    if (profiles !== null) {
      this.profilesReady = true;

      const key = profiles.join('\u0000');

      if (key !== this.profileKey) {
        this.profileKey = key;
        const previous = this.dom.createProfile.value;
        const frag = document.createDocumentFragment();

        for (const name of profiles) {
          const opt = document.createElement('option');

          opt.value = name;
          opt.textContent = name;
          frag.append(opt);
        }
        this.dom.createProfile.replaceChildren(frag);
        if (profiles.includes(previous)) this.dom.createProfile.value = previous;
      }
    }

    if (state?.creating) {
      this.dom.createSubmit.disabled = true;
      setText(this.dom.createReason, 'creating');
      return;
    }

    this.renderCreateReason();
  }

  syncNotifyButton() {
    this.dom.paletteNotify.hidden =
      typeof Notification === 'undefined' || Notification.permission !== 'default';
  }

  filteredItems() {
    if (this.mode === 'sessions') return this.sessionRows();

    const query = this.dom.paletteQuery.value.trim().toLowerCase();
    const items = this.mode === 'ask' ? this.ask?.choices ?? [] : this.allCommands();

    return items.filter((item) => {
      if (!query) return true;
      const haystack = this.mode === 'ask' ? item[0] : item.join(' ');

      return haystack.toLowerCase().includes(query);
    });
  }

  /** The sessions the owner listed, in its order, matched by what each says. */
  sessionRows() {
    const query = this.dom.paletteQuery.value.trim().toLowerCase();

    return this.sessions.filter((session) => {
      if (!query) return true;

      return [session.name, session.attention, session.summary]
        .filter(Boolean)
        .join(' ')
        .toLowerCase()
        .includes(query);
    });
  }

  renderList() {
    const items = this.filteredItems();

    if (this.selected >= items.length) {
      this.selected = Math.max(0, items.length - 1);
    }

    const frag = document.createDocumentFragment();

    if (items.length === 0) {
      const empty = document.createElement('li');

      empty.className = 'palette-empty';
      empty.textContent = `no ${this.mode === 'sessions' ? 'session' : 'command'} matches "${this.dom.paletteQuery.value.trim()}"`;
      frag.append(empty);
    }

    if (this.mode === 'sessions') {
      items.forEach((session, index) => {
        const li = document.createElement('li');
        const nameSpan = document.createElement('span');
        const aboutSpan = document.createElement('span');

        li.className = 'palette-item';
        li.id = `pal-opt-${index}`;
        li.tabIndex = -1;
        li.dataset.session = session.id;
        li.setAttribute('role', 'option');
        li.setAttribute('aria-selected', index === this.selected ? 'true' : 'false');
        nameSpan.textContent = session.name;
        aboutSpan.className = 'palette-item-about';
        aboutSpan.textContent = [session.attention, session.summary].filter(Boolean).join(' · ');
        li.append(nameSpan, aboutSpan);
        li.addEventListener('click', () => this.choose(session));
        frag.append(li);
      });

      this.dom.paletteList.replaceChildren(frag);
      this.syncActiveDescendant();
      this.dom.paletteList.children[this.selected]?.scrollIntoView({ block: 'nearest' });
      return;
    }

    items.forEach(([name, about], index) => {
      const li = document.createElement('li');
      const nameSpan = document.createElement('span');

      li.className = 'palette-item';
      li.id = `pal-opt-${index}`;
      li.tabIndex = -1;
      li.setAttribute('role', 'option');
      li.setAttribute('aria-selected', index === this.selected ? 'true' : 'false');
      nameSpan.textContent = name;
      li.append(nameSpan);

      if (!this.ask && about) {
        const aboutSpan = document.createElement('span');

        aboutSpan.className = 'palette-item-about';
        aboutSpan.textContent = about;
        li.append(aboutSpan);
      }

      li.addEventListener('click', () => this.choose([name, about]));
      frag.append(li);
    });

    this.dom.paletteList.replaceChildren(frag);
    this.syncActiveDescendant();
    this.dom.paletteList.children[this.selected]?.scrollIntoView({ block: 'nearest' });
  }

  syncActiveDescendant() {
    const active = this.dom.paletteList.children[this.selected];

    if (active?.id) this.dom.paletteQuery.setAttribute('aria-activedescendant', active.id);
    else this.dom.paletteQuery.removeAttribute('aria-activedescendant');
  }

  choose(item) {
    const ask = this.ask;
    const mode = this.mode;

    this.close();

    if (mode === 'sessions') {
      if (item) this.handlers.onSelectSession(item.id);
      return;
    }

    if (!ask) {
      if (!item) return;
      const local = LOCAL_HANDLERS[item[0]];

      if (local) {
        this.handlers[local]?.();
        return;
      }
      this.handlers.onRunCommand(item[0], null);
    } else if (item) {
      this.handlers.onRunCommand(ask.name, item[1]);
    } else if (ask.text != null) {
      this.handlers.onRunCommand(ask.name, this.dom.paletteQuery.value);
    }
  }
}
