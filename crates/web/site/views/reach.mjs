// The one question an app's page has before it has a server: which. A browser
// tab is always some server's page and never sees this; an app opened from its
// icon, on a phone that has paired with nothing yet, sees only this.
//
// What a person hands it is what they were given: the address `lh serve
// --public-url` prints under its code, the `lh://pair` link, or the address of
// a server already paired (`link.mjs` `pairing`). It answers by navigating to
// the page `Link.boot` reads, so pairing here and pairing by a deep link are
// one path, and the code is spent where every code is.

import { pairing } from '../link.mjs';
import { setText } from './sidebar.mjs';

export class ReachView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;

    this.dom.reach.addEventListener('submit', (event) => {
      event.preventDefault();
      this.submit();
    });

    // A word about the last try is about that try: typing again is a new one.
    this.dom.reachAddress.addEventListener('input', () => this.say(''));
    this.dom.reachBack.addEventListener('click', () => this.hide());
    this.dom.reach.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && !this.dom.reachBack.hidden) this.hide();
    });
  }

  /**
   * Shows the question, over everything else of the page. `said` is what went
   * wrong with the last answer. A page that already talks to a server — the
   * palette's `add a server` — can go back to it; one that has none cannot.
   */
  show(said = '') {
    this.dom.reachBack.hidden = !this.handlers.reachable();
    this.dom.app.hidden = true;
    this.dom.reach.hidden = false;
    this.say(said);
    this.renderSaved();
    this.dom.reachAddress.focus({ preventScroll: true });
  }

  hide() {
    this.dom.reach.hidden = true;
    this.dom.app.hidden = false;
  }

  say(text) {
    setText(this.dom.reachSaid, text);
    this.dom.reachSaid.dataset.severity = text === '' ? '' : 'problem';
  }

  /** The servers this device already holds a bearer for, one press each. */
  renderSaved() {
    const saved = this.handlers.saved();
    const frag = document.createDocumentFragment();

    for (const entry of saved) {
      const row = document.createElement('li');
      const open = document.createElement('button');

      open.type = 'button';
      open.className = 'reach-server';
      open.textContent = entry.path === '/' ? entry.host : `${entry.host}${entry.path}`;
      open.addEventListener('click', () => this.handlers.go(new URL(entry.base), null));
      row.append(open);
      frag.append(row);
    }

    this.dom.reachSaved.replaceChildren(frag);
    this.dom.reachSaved.hidden = saved.length === 0;
  }

  submit() {
    const asked = pairing(this.dom.reachAddress.value);

    if (asked === null) {
      this.say('That is not a pairing address: it is the server\'s address, then /pair/ and a code.');
      return;
    }

    // An address with no code is a server reached by its own key or one this
    // device paired with before; anything else has nothing to ask with.
    if (asked.code === null && !this.handlers.canReach(asked.server)) {
      this.say('That server is not paired here: give the address with its code.');
      return;
    }

    this.handlers.go(asked.server, asked.code);
  }
}
