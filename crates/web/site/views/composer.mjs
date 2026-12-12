// The composer: the draft, what is about it (a prompt in flight, files, an
// approval), and one row under it of what the session runs on and the one
// action that fits now.

import { utf8Length, wellFormed } from '../drafts.mjs';
import { hits, painted } from './marks.mjs';
import { setText } from './sidebar.mjs';

const MENTION_MOST = 8;

/** A device whose pointer is a finger: its keyboard is on the screen. */
const TOUCH = matchMedia('(pointer: coarse)');

/** A size as a person reads it: bytes, KiB, or MiB to one decimal. */
function humanBytes(bytes) {
  const size = Number(bytes);

  if (!Number.isFinite(size) || size < 0) return '';
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${Math.round(size / 1024)} KiB`;

  return `${(size / (1024 * 1024)).toFixed(1)} MiB`;
}

export class ComposerView {
  constructor(dom, handlers) {
    this.dom = dom;
    this.handlers = handlers;
    this.composing = false;
    this.draftLimit = 64 * 1024;
    this.lastSession = null;
    this.activeQuestion = null;
    this.parkedDraft = null;
    this.ready = false;
    this.fatal = false;
    this.loadable = [];
    // Whether the profile's files were read at all: read and none is a page
    // that has nothing to mention, which is not the same as not read yet.
    this.loadableKnown = false;
    this.lastValid = { text: '', start: 0, end: 0 };
    this.mentionMatches = [];
    this.mentionRange = null;
    // What the open list was filtered by: what its rows were marked for.
    this.mentionSought = '';
    this.mentionIndex = 0;
    this.mentionKey = '';
    this.mentionEmpty = false;
    this.growFrame = 0;
    this.uploading = false;
    this.hasAttachments = false;
    // What the action slot last offered: a keystroke and a stream's frame both
    // run through `syncControls`, and only a change is written.
    this.slotKey = '';
    this.attachKey = '';
    // What the slot offers besides send, from the last state: typing decides
    // between them, so they are kept for the keystrokes between states.
    this.offers = { stop: false, steer: false, goOn: false, online: false };

    this.dom.draft.addEventListener('compositionstart', () => {
      this.composing = true;
    });
    this.dom.draft.addEventListener('compositionend', () => {
      this.composing = false;
      this.onInput();
    });
    this.dom.draft.addEventListener('input', () => this.onInput());
    this.dom.draft.addEventListener('paste', (event) => this.onPaste(event));
    this.dom.draft.addEventListener('keydown', (event) => {
      if (this.mentionKeyDown(event)) return;
      // An empty prompt's first line holds nothing: up is the way back to a
      // prompt written before.
      if (this.emptyDraftRecallKey(event)) return;
      if (event.key !== 'Enter' || event.shiftKey || this.composing || event.isComposing) return;
      // An open approval takes Enter as a newline in its optional note: only
      // the explicit × and ✓ controls answer it.
      if (this.activeQuestion) return;
      // A touch keyboard's return key is how a line breaks there: the send
      // button sends. A keyboard's ctrl or cmd with Enter still does.
      if (TOUCH.matches && !event.ctrlKey && !event.metaKey) return;
      event.preventDefault();
      this.submitDraft();
    });

    this.dom.mentionList.addEventListener('click', (event) => {
      const item = event.target.closest?.('[data-mention]');

      if (!item) return;
      this.chooseMention(Number(item.dataset.mention));
    });

    this.dom.composer.addEventListener('submit', (event) => {
      event.preventDefault();
      this.submitDraft();
    });

    this.dom.approvalAllow.addEventListener('click', () => this.submitApproval(true));
    this.dom.approvalDeny.addEventListener('click', () => this.submitApproval(false));
    this.dom.approvalPrev.addEventListener('click', () => this.pageApproval('prev'));
    this.dom.approvalNext.addEventListener('click', () => this.pageApproval('next'));
    this.dom.stop.addEventListener('click', () => this.handlers.onStop());
    this.dom.steer.addEventListener('click', () => this.handlers.onSteer());
    this.dom.retry.addEventListener('click', () => this.handlers.onRetryPrompt());
    this.dom.settingsChip.addEventListener('click', () => this.handlers.onSettings());

    // A device file arrives two ways: the `+` row, and a drop or a paste of
    // one. Both hand the same list of files to the same place.
    this.dom.attachBtn.addEventListener('click', () => this.dom.fileUpload.click());
    this.dom.fileUpload.addEventListener('change', () => {
      const files = [...(this.dom.fileUpload.files ?? [])];

      // The same file twice in a row is two picks, and both are wanted.
      this.dom.fileUpload.value = '';
      if (files.length > 0) this.handlers.onFiles(files);
    });

    this.dom.composerShell.addEventListener('dragover', (event) => {
      if (!event.dataTransfer?.types?.includes('Files')) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = 'copy';
    });
    this.dom.composerShell.addEventListener('drop', (event) => {
      const files = [...(event.dataTransfer?.files ?? [])];

      // Dropped text is the browser's to place: only files are this page's.
      if (files.length === 0) return;
      event.preventDefault();
      this.handlers.onFiles(files);
    });

    this.dom.attachments.addEventListener('click', (event) => {
      const off = event.target.closest?.('[data-detach]');

      if (!off) return;
      const slot = off.dataset.detachSlot ? Number(off.dataset.detachSlot) : undefined;
      this.handlers.onDetach(off.dataset.detach, Number.isFinite(slot) ? slot : undefined);
    });
  }

  setDraftLimit(limit) {
    this.draftLimit = limit;
    this.dom.draft.maxLength = limit;
  }

  setDraftText(text, start = text.length, end = text.length) {
    this.parkedDraft = null;
    this.writeField(text, start, end);
  }

  writeField(text, start = text.length, end = text.length) {
    this.dom.draft.value = text;
    try {
      this.dom.draft.setSelectionRange(start, end);
    } catch {
      // Unfocused textarea in some browsers.
    }
    this.lastValid = { text, start, end };
    this.autoGrow();
    this.syncControls();
    this.syncMentions();
  }

  insertAtCaret(text) {
    if (this.dom.draft.readOnly) return;

    const start = this.dom.draft.selectionStart ?? this.dom.draft.value.length;
    const end = this.dom.draft.selectionEnd ?? this.dom.draft.value.length;
    const next = this.dom.draft.value.slice(0, start) + text + this.dom.draft.value.slice(end);
    const pos = start + text.length;

    this.setDraftText(next, pos, pos);
    this.handlers.onDraftChange(next, pos, pos);
    // The palette owns the caret while it is open: never pull it back out.
    if (this.dom.palette.hidden) this.dom.draft.focus();
  }

  autoGrow() {
    if (this.growFrame) return;
    this.growFrame = requestAnimationFrame(() => {
      this.growFrame = 0;

      const el = this.dom.draft;

      el.style.height = 'auto';
      el.style.height = `${Math.min(el.scrollHeight, Math.floor(window.innerHeight * 0.5))}px`;
    });
  }

  fits(text) {
    return text.length <= this.draftLimit && utf8Length(text) <= this.draftLimit && wellFormed(text);
  }

  restoreLastValid() {
    const el = this.dom.draft;
    const { text, start, end } = this.lastValid;

    el.value = text;
    try {
      el.setSelectionRange(Math.min(start, text.length), Math.min(end, text.length));
    } catch {
      // Unfocused textarea in some browsers.
    }
    this.autoGrow();
    this.syncControls();
    this.syncMentions();
  }

  onInput() {
    this.autoGrow();

    const el = this.dom.draft;
    const text = el.value;
    const start = el.selectionStart ?? text.length;
    const end = el.selectionEnd ?? text.length;

    if (!this.activeQuestion) {
      if (!this.fits(text)) {
        this.restoreLastValid();
        this.handlers.onFlash(
          `Draft limit: ${Math.round(this.draftLimit / 1024)} KiB. The edit was not kept.`,
        );
        return;
      }
      this.lastValid = { text, start, end };
      this.syncControls();
      this.handlers.onDraftChange(text, start, end);
      this.syncMentions();
      return;
    }

    this.hideMentions();
    this.syncControls();
  }

  /**
   * Refuses a paste the draft cannot hold before the maximum length can cut
   * it: the refusal touches neither the value nor the selection.
   */
  onPaste(event) {
    const files = [...(event.clipboardData?.files ?? [])];

    if (files.length > 0) {
      event.preventDefault();
      this.handlers.onFiles(files);
      return;
    }

    if (this.activeQuestion) return;

    const insert = (event.clipboardData?.getData('text/plain') ?? '').replace(/\r\n?/g, '\n');

    if (insert === '') return;

    const value = this.dom.draft.value;
    const start = this.dom.draft.selectionStart ?? value.length;
    const end = this.dom.draft.selectionEnd ?? value.length;
    const next = value.slice(0, start) + insert + value.slice(end);

    if (next.length > this.draftLimit || utf8Length(next) > this.draftLimit || !wellFormed(next)) {
      event.preventDefault();
      this.handlers.onFlash(
        `Draft limit: ${Math.round(this.draftLimit / 1024)} KiB. The paste was not kept.`,
      );
    }
  }

  validateDraft(text) {
    if (!wellFormed(text)) return 'invalid unicode sequence';

    const bytes = utf8Length(text);

    if (bytes > this.draftLimit) {
      return `exceeds ${this.draftLimit.toLocaleString()} byte limit`;
    }

    return '';
  }

  /**
   * The slot: allow and deny while a call waits; otherwise stop while a turn
   * runs and nothing is typed, and send once there is something to send — or
   * nothing at all, where the session waits on the model and nothing typed is
   * how a person says to go on.
   */
  syncControls() {
    const text = this.dom.draft.value;
    const hasText = text.trim().length > 0;
    const hasContent = hasText || this.hasAttachments;
    const fault = this.validateDraft(text);
    const asking = this.activeQuestion !== null;
    const { online } = this.offers;
    const stop = !asking && this.offers.stop && online && !hasContent;
    const steer = !asking && this.offers.steer && online && !hasContent;
    // Nothing typed, and the session waits on the model: the send button is
    // the way on, and says so.
    const goOn = !asking && this.offers.goOn && online && !hasContent && !stop;
    // A prompt waits for its file: the owner is not asked to send what it has
    // not received. And a note too long to send cannot go with a denial.
    const canSend =
      !asking &&
      !this.fatal &&
      this.ready &&
      (hasContent || goOn) &&
      fault === '' &&
      !this.uploading;
    const denyOk = !asking || fault === '';
    // Typing runs through here on every keystroke, and a stream's frame on
    // every exchange: what the slot offers is written when it changed, so a
    // control that is already in its place is never touched.
    const key = `${asking}\u0000${stop}\u0000${goOn}\u0000${steer}\u0000${canSend}\u0000${denyOk}`;

    if (key === this.slotKey) return;

    this.slotKey = key;
    this.dom.approvalDeny.hidden = !asking;
    this.dom.approvalAllow.hidden = !asking;
    this.dom.stop.hidden = !stop;
    this.dom.steer.hidden = !steer;
    this.dom.send.hidden = asking || stop;

    if (asking) {
      this.dom.approvalDeny.disabled = !denyOk;
      this.dom.approvalAllow.disabled = false;
      return;
    }

    const label = goOn ? 'go on' : 'send';

    this.dom.send.setAttribute('aria-label', label);
    this.dom.send.title = label;
    this.dom.send.disabled = !canSend;
    this.dom.send.classList.toggle('primary', canSend);
  }

  /**
   * Whether the page is doing nothing with the keyboard: an empty draft and no
   * caret in a field of the person's (the page, the transcript, or that draft).
   */
  atRest() {
    const active = document.activeElement;

    return (
      this.dom.draft.value === '' &&
      (active === null ||
        active === document.body ||
        active === this.dom.transcript ||
        active === this.dom.draft)
    );
  }

  /** `ArrowUp` in an empty draft, at its very start, with no list open. */
  emptyDraftRecallKey(event) {
    if (event.key !== 'ArrowUp' || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return false;
    if (!this.dom.mentionList.hidden) return false;
    if (this.dom.draft.value.trim() !== '') return false;
    if (this.dom.draft.selectionStart !== 0 || this.dom.draft.selectionEnd !== 0) return false;

    event.preventDefault();
    this.handlers.onRecall?.();

    return true;
  }

  submitDraft() {
    if (this.activeQuestion || !this.ready || this.fatal || this.uploading) return;

    const text = this.dom.draft.value;
    const hasContent = text.trim().length > 0 || this.hasAttachments;

    // Nothing typed is a way on where the session waits on the model, and
    // nothing anywhere else.
    if (!hasContent && !this.offers.goOn) return;
    if (this.validateDraft(text) !== '') return;
    this.hideMentions();
    this.handlers.onSend(hasContent ? text : '');
  }

  submitApproval(allow) {
    if (!this.activeQuestion || !this.lastSession) return;

    const raw = this.dom.draft.value;
    const note = !allow && raw.trim().length > 0 ? raw : null;

    if (note && this.validateDraft(note) !== '') return;

    const q = this.activeQuestion;

    if (!allow && note) {
      this.writeField('');
    }
    // The answer is about the session on screen: its call may belong to a
    // descendant, but the selection is what this page is looking at.
    this.handlers.onAnswer(this.lastSession, q.token, allow, note);
  }

  pageApproval(way) {
    if (!this.activeQuestion) return;
    this.handlers.onReview(way, this.activeQuestion.token);
  }

  // ── Inline @-mention picker over `state.loadable` ──────────────────────

  mentionQuery() {
    const el = this.dom.draft;
    const caret = el.selectionStart ?? el.value.length;
    const before = el.value.slice(0, caret);
    const match = /(?:^|\s)@([^\s]*)$/.exec(before);

    if (!match) return null;

    return { query: match[1], start: caret - match[1].length - 1, end: caret };
  }

  syncMentions() {
    // A read-only field cannot take a mention: never offer what it would refuse.
    if (this.activeQuestion || this.dom.draft.readOnly) {
      this.hideMentions();
      return;
    }

    const range = this.mentionQuery();

    if (!range) {
      this.hideMentions();
      return;
    }

    // A profile whose files are read and hold none has nothing to mention: the
    // list stays away rather than opening on one row that cannot be taken.
    if (this.loadableKnown && this.loadable.length === 0) {
      this.hideMentions();
      return;
    }

    const query = range.query.toLowerCase();
    const matches = [];

    for (const file of this.loadable) {
      const name = String(file?.name ?? '');
      const about = String(file?.about ?? '');
      const held = { name: hits(name, query), about: hits(about, query) };

      if (query !== '' && held.name.length === 0 && held.about.length === 0) continue;

      // A row carries what of it answers the query, so that its paint is the
      // walk that kept it, and not a second reading of the same words.
      matches.push({ ...file, held });
      if (matches.length >= MENTION_MOST) break;
    }

    this.mentionRange = range;
    this.mentionSought = query;

    if (matches.length === 0) {
      // `@` is answered even with nothing to offer: a list that says so beats
      // one that stays away, as the palette's own emptiness does.
      this.mentionIndex = 0;
      this.paintNoMentions();
      return;
    }

    this.mentionMatches = matches;
    if (this.mentionIndex >= matches.length) this.mentionIndex = 0;
    this.paintMentions();
  }

  /** One inert row, where a mention is open and no file can be chosen. */
  paintNoMentions() {
    const list = this.dom.mentionList;

    this.mentionMatches = [];

    if (!this.mentionEmpty) {
      const row = document.createElement('li');

      this.mentionEmpty = true;
      this.mentionKey = '';
      row.className = 'mention-item mention-empty';
      row.textContent = 'no files to mention';
      row.setAttribute('aria-disabled', 'true');
      list.replaceChildren(row);
    }

    list.hidden = false;
    this.dom.draft.setAttribute('aria-controls', 'mention-list');
    this.dom.draft.removeAttribute('aria-activedescendant');
  }

  paintMentions() {
    const list = this.dom.mentionList;
    // What a row says includes what of it answers the query: a query that
    // moves is a repaint, even where it leaves the same rows.
    const said = this.mentionMatches.map((file) => `${String(file?.name ?? '')}\u0000${String(file?.about ?? '')}`);
    const key = [this.mentionSought, ...said].join('\u0001');

    if (key !== this.mentionKey || this.mentionEmpty) {
      const frag = document.createDocumentFragment();

      // Drawn bottom up, as the palette is: the first match sits on the
      // draft, where the eye already is, and the rest climb away from it.
      for (let index = this.mentionMatches.length - 1; index >= 0; index -= 1) {
        const file = this.mentionMatches[index];
        const li = document.createElement('li');
        const name = document.createElement('span');
        const about = document.createElement('span');

        li.className = 'mention-item';
        li.id = `mention-opt-${index}`;
        li.dataset.mention = String(index);
        li.setAttribute('role', 'option');
        name.className = 'mention-name';
        name.append(...painted(String(file?.name ?? ''), file?.held?.name ?? []));
        about.className = 'mention-about';
        about.append(...painted(String(file?.about ?? ''), file?.held?.about ?? []));
        li.append(name, about);
        frag.append(li);
      }

      this.mentionKey = key;
      this.mentionEmpty = false;
      list.replaceChildren(frag);
    }

    list.hidden = false;
    this.dom.draft.setAttribute('aria-controls', 'mention-list');

    // The rows are drawn bottom up: the one a row is stands on its own
    // `data-mention`, never on where it happens to sit in the list.
    for (const item of list.children) {
      item.setAttribute(
        'aria-selected',
        String(item.dataset.mention === String(this.mentionIndex)),
      );
    }

    const active = list.querySelector(`[data-mention="${this.mentionIndex}"]`);

    if (active) this.dom.draft.setAttribute('aria-activedescendant', active.id);
  }

  hideMentions() {
    this.mentionMatches = [];
    this.mentionRange = null;
    this.mentionIndex = 0;
    this.mentionKey = '';
    this.mentionEmpty = false;
    if (!this.dom.mentionList.hidden) this.dom.mentionList.hidden = true;
    if (this.dom.mentionList.childElementCount > 0) this.dom.mentionList.replaceChildren();
    this.dom.draft.removeAttribute('aria-activedescendant');
  }

  mentionKeyDown(event) {
    if (this.dom.mentionList.hidden) return false;

    if (event.key === 'Escape') {
      event.preventDefault();
      this.hideMentions();
      return true;
    }

    // A row that says there is nothing to mention takes no key of its own.
    if (this.mentionMatches.length === 0) return false;

    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      // The list reads upward from the draft, as the palette does: up is
      // the next match.
      const step = event.key === 'ArrowUp' ? 1 : this.mentionMatches.length - 1;

      this.mentionIndex = (this.mentionIndex + step) % this.mentionMatches.length;
      this.paintMentions();
      return true;
    }

    if (event.key === 'Enter' || event.key === 'Tab') {
      event.preventDefault();
      this.chooseMention(this.mentionIndex);
      return true;
    }

    return false;
  }

  chooseMention(index) {
    const file = this.mentionMatches[index];
    const range = this.mentionRange;

    if (!file || !range || this.dom.draft.readOnly) return;

    const value = this.dom.draft.value;
    const next = value.slice(0, range.start) + value.slice(range.end);
    const caret = range.start;

    this.hideMentions();
    this.writeField(next, caret, caret);
    this.handlers.onDraftChange(next, caret, caret);
    // The coordinator's `answer.insert` places `@name ` at the caret: the page
    // never formats the mention twice.
    this.handlers.onMention(String(file.name ?? ''));
    this.dom.draft.focus();
  }

  /**
   * Draws the composer for `state`. `opening` is a session being made for the
   * draft written with none selected: until it is, the draft waits.
   */
  render(state, retryLabel, fatal = false, opening = false, held = []) {
    const selected = state?.selected ?? null;
    const online = state?.connection === 'online';

    if (selected !== this.lastSession) {
      this.lastSession = selected;
      this.activeQuestion = null;
      this.parkedDraft = null;
      this.hideMentions();
    }

    const question = selected ? state.question ?? null : null;
    const prevQuestion = this.activeQuestion;
    // Read before anything below hides the controls that hold it.
    const approvalHadFocus =
      this.dom.approval.contains(document.activeElement) ||
      this.dom.approvalAllow === document.activeElement ||
      this.dom.approvalDeny === document.activeElement;
    // Read before the draft is parked, so a prompt being written keeps the
    // caret: only a page at rest hands its keys to the ask.
    const rest = this.atRest();

    this.activeQuestion = question;
    this.fatal = fatal;
    // With no session, the first send makes one: ready is the owner's
    // connection and no session already being made. A session just made for
    // the draft takes it on its own, files first, so nothing is sent twice.
    this.ready = selected
      ? Boolean(state.ready && online && !state.pending && !opening)
      : online && !state?.creating && !opening;
    this.uploading = selected ? state.uploading === true : false;
    this.loadable = selected && Array.isArray(state.loadable) ? state.loadable : [];
    this.loadableKnown = Boolean(selected) && state?.loadable_known === true;
    this.offers = {
      stop: Boolean(selected && state.stop_token),
      steer: Boolean(selected && state.can_steer),
      goOn: Boolean(selected && state.can_continue),
      online,
    };

    // Typing is allowed while the head loads; only an explicit reason locks it.
    this.dom.draft.readOnly = fatal || !online;

    // Park the user's unsent draft while the textarea serves as an optional denial note.
    if (!prevQuestion && question) {
      this.parkedDraft = {
        text: this.dom.draft.value,
        start: this.dom.draft.selectionStart ?? this.dom.draft.value.length,
        end: this.dom.draft.selectionEnd ?? this.dom.draft.value.length,
      };
      this.writeField('');
    } else if (prevQuestion && question && prevQuestion.token !== question.token) {
      this.writeField('');
    } else if (prevQuestion && !question && this.parkedDraft !== null) {
      const parked = this.parkedDraft;
      const note = this.dom.draft.value;

      this.parkedDraft = null;
      // The field served as the note while the ask was open, and an allow
      // sends none: what was typed there is the person's still. It goes under
      // the draft that was parked, a blank line between, and either stands
      // alone where the other is empty.
      if (parked.text !== '') {
        if (note.trim() === '') this.writeField(parked.text, parked.start, parked.end);
        else this.writeField(`${parked.text}\n\n${note}`);
      }
    }

    this.renderContext(state, selected, question);
    this.renderApproval(question, approvalHadFocus, !prevQuestion && question !== null, rest);
    this.renderNotes(state, selected, online);

    // The first send of a new session makes it first: the row says so while the
    // owner makes it, so a press that takes a round trip is answered visibly.
    const making = !selected && state?.creating === true;
    const phaseText = selected ? retryLabel || state.phase?.label || '' : (making ? 'making the session' : '');

    this.dom.phase.hidden = phaseText === '';
    setText(this.dom.phase, phaseText);
    this.dom.phase.dataset.active = String(Boolean((selected && state.phase?.active) || making));

    // A file is only taken by a stream that is up. With no session shown it
    // is held here, and goes up once the first send has made one.
    this.dom.attachBtn.disabled = !online;

    this.renderAttachments(selected ? state : { attachments: held });
    this.syncControls();
    this.syncMentions();
  }

  /**
   * The count in the row under the draft: what the coordinator states the window
   * holds, with `meta` on the readout's own title and nowhere in the number.
   * With no session shown it is the window the next send's session will have,
   * empty.
   */
  renderContext(state, selected, question) {
    const context = state?.context ?? '';

    setText(this.dom.context, context);
    this.dom.context.hidden = context === '';
    this.dom.context.title = selected ? state.meta ?? '' : '';

    // The plan's rate windows, where its provider says them, in the voice the
    // coordinator names: nothing at all where there is no reading.
    const limits = selected ? state?.limits : null;
    setText(this.dom.limits, limits?.text ?? '');
    this.dom.limits.hidden = !limits?.text;
    this.dom.limits.dataset.level = limits?.level ?? '';

    // With no session shown, the chip says what the next send makes. What runs
    // and the numbers stand apart by the row's own air, not by a mark between
    // them: each is a thing of its own, and a `·` is a third thing to read.
    this.renderSettings(state);
    // What runs and the numbers give way to the queue while a call waits.
    this.dom.toolbarLeft.hidden = question !== null;
  }

  /**
   * The call waiting for the person, as the terminal asks it, and its queue.
   * `arrived` is the ask coming up, and `rest` where the page was at it.
   */
  renderApproval(question, approvalHadFocus, arrived, rest) {
    this.dom.approval.hidden = !question;

    // The ask's own controls are hidden with it: hand the caret on rather than
    // let it drop to the body. The draft is what is written next; a phone's
    // keyboard would cover the page for it, so there the transcript takes it.
    if (approvalHadFocus && !question) {
      if (TOUCH.matches) this.dom.transcript.focus({ preventScroll: true });
      else this.dom.draft.focus({ preventScroll: true });
    }

    // An empty draft asks for what it holds: the word the plane says is the
    // word the person writes there, and an ask that is being answered says what
    // it wants instead.
    if (!question) {
      this.dom.draft.placeholder = 'Reply';
      this.dom.approvalQueue.hidden = true;
      return;
    }

    const queued = Number(question.queued) || 0;
    const why = question.why ?? '';
    // The tool is already this line's first word: the reason comes without it.
    const reason = question.tool && why.startsWith(`${question.tool} `)
      ? why.slice(question.tool.length + 1)
      : why;

    setText(this.dom.approvalTitle, question.from ? `${question.tool} · ${question.from}` : question.tool);
    setText(this.dom.approvalWhy, reason);
    this.dom.approvalWhy.hidden = reason === '';
    setText(this.dom.approvalArguments, `${question.call}${question.asks}`);
    setText(this.dom.approvalLoads, question.loads ? `loads:\n${question.loads}` : '');
    this.dom.approvalLoads.hidden = !question.loads;

    this.dom.approvalQueue.hidden = queued <= 1;
    setText(this.dom.approvalMeta, queued > 1 ? `${question.index ?? 1} of ${queued}` : '');

    this.dom.draft.placeholder = 'note';

    // `y`, `n` and the two arrows are the ask's own keys while it holds the
    // caret: a call that arrives on a page at rest takes it, so the keys the
    // buttons name answer instead of falling on the body.
    if (arrived && rest) this.dom.approval.focus({ preventScroll: true });
  }

  /** A prompt in flight, and a fault. */
  renderNotes(state, selected, online) {
    const fault = selected ? state.fault ?? '' : '';

    this.dom.fault.hidden = fault === '';
    setText(this.dom.fault, fault);

    const pending = selected && state.pending && state.pending.session === selected ? state.pending : null;

    this.dom.pending.hidden = !pending;
    if (pending) {
      setText(this.dom.pendingText, pending.text);
      setText(this.dom.pendingNote, pending.uncertain ? 'delivery uncertain' : 'sending');
      this.dom.retry.hidden = !pending.uncertain || !online;
    }
  }

  /** The files this session holds, and whether one is still arriving. */
  renderAttachments(state) {
    const held = Array.isArray(state.attachments) ? state.attachments : [];
    const uploading = state.uploading === true;
    this.hasAttachments = held.length > 0;
    const list = this.dom.attachments;
    const key =
      (uploading ? 'uploading\u0001' : '') +
      held.map((item) => `${item.slot ?? ''}\u0000${item.id}\u0000${item.name}\u0000${item.bytes}`).join('\u0001');

    list.hidden = held.length === 0 && !uploading;
    if (key === this.attachKey) return;
    this.attachKey = key;

    const frag = document.createDocumentFragment();

    for (const item of held) {
      const chip = document.createElement('li');
      const name = document.createElement('span');
      const size = document.createElement('span');
      const off = document.createElement('button');

      chip.className = 'attachment';
      name.className = 'attachment-name';
      name.textContent = String(item.name ?? '');
      size.className = 'attachment-size';
      size.textContent = humanBytes(item.bytes);
      off.type = 'button';
      off.className = 'attachment-x';
      off.dataset.detach = String(item.id ?? '');
      if (item.slot !== undefined) off.dataset.detachSlot = String(item.slot);
      off.title = 'detach';
      off.setAttribute('aria-label', `detach ${String(item.name ?? '')}`.trim());
      off.textContent = '×';
      chip.append(name, size, off);
      frag.append(chip);
    }

    // Named for what is happening, with no verb of its own: a file is arriving.
    if (uploading) {
      const chip = document.createElement('li');

      chip.className = 'attachment attachment-waiting';
      chip.textContent = 'uploading';
      frag.append(chip);
    }

    list.replaceChildren(frag);
  }

  /**
   * What the session runs on and at, as one chip: its profile and effort,
   * each with what a mid-turn change staged (`→ next`). A click opens the
   * palette at them. A setting the person cannot change is no readout: one
   * profile is the only one there is, and one effort is what the session runs
   * at whatever the menu says. A list not yet read is not a fact either way,
   * and its word stands as it did.
   */
  renderSettings(state) {
    const settings = state?.settings ?? null;
    const profiles = state?.profiles;
    const efforts = settings?.efforts;
    const manyProfiles = !Array.isArray(profiles) || profiles.length > 1;
    const manyEfforts = !Array.isArray(efforts) || efforts.length > 1;
    const profile = manyProfiles ? word(settings?.profile) : '';
    const effort = manyEfforts ? word(settings?.effort) : '';

    setText(this.dom.chipProfile, profile);
    setText(this.dom.chipEffort, effort);
    this.dom.settingsChip.hidden = profile === '' && effort === '';
  }
}

/** One setting as the chip says it: what it is, and what is staged. */
function word(setting) {
  const now = setting?.now ?? '';
  const next = setting?.next ?? '';

  if (next === '') return now;

  return now === '' ? `→ ${next}` : `${now} → ${next}`;
}
