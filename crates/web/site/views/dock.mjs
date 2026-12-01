// Unified bottom control dock: shared composer + approval note, mention picker, 1px context horizon.

import { utf8Length, wellFormed, MAX_VISITED } from '../drafts.mjs';

const NO_SLOT =
  `${MAX_VISITED} sessions hold drafts. Clear one to write here, in its session or from the ones held here.`;
const MENTION_MOST = 8;

function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

/** A size as a person reads it: bytes, KiB, or MiB to one decimal. */
function humanBytes(bytes) {
  const size = Number(bytes);

  if (!Number.isFinite(size) || size < 0) return '';
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${Math.round(size / 1024)} KiB`;

  return `${(size / (1024 * 1024)).toFixed(1)} MiB`;
}

export class DockView {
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
    this.noSlot = false;
    this.loadable = [];
    this.lastValid = { text: '', start: 0, end: 0 };
    this.mentionMatches = [];
    this.mentionRange = null;
    this.mentionIndex = 0;
    this.mentionKey = '';
    this.growFrame = 0;
    this.uploading = false;
    this.attachKey = '';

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
    this.dom.continue.addEventListener('click', () => this.handlers.onContinue());
    this.dom.retry.addEventListener('click', () => this.handlers.onRetryPrompt());
    this.dom.dismissRefusal.addEventListener('click', () => this.handlers.onDismissRefusal());
    this.dom.dockCommands.addEventListener('click', () => this.handlers.onOpenPalette());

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
      this.handlers.onDetach(off.dataset.detach);
    });

    this.dom.profileSelect.addEventListener('change', () => {
      const value = this.dom.profileSelect.value;

      if (value !== '') this.handlers.onSetting('profile', value);
    });
    this.dom.effortSelect.addEventListener('change', () => {
      const value = this.dom.effortSelect.value;

      if (value !== '') this.handlers.onSetting('effort', value);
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
    // A dialog owns the caret while it is open: never pull it back out.
    if (!document.querySelector('dialog[open]')?.contains(document.activeElement)) {
      this.dom.draft.focus();
    }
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

  syncControls() {
    const text = this.dom.draft.value;

    if (this.activeQuestion) {
      const hasText = text.trim().length > 0;
      const fault = this.validateDraft(text);

      this.dom.approvalDeny.dataset.active = String(hasText && fault === '');
      this.dom.approvalDeny.disabled = fault !== '';
      this.dom.approvalAllow.disabled = false;
      return;
    }

    const hasText = text.trim().length > 0;
    const fault = this.validateDraft(text);
    // A prompt waits for its file: the owner is not asked to send what it has
    // not received.
    const canSend =
      !this.fatal && !this.noSlot && this.ready && hasText && fault === '' && !this.uploading;

    this.dom.send.disabled = !canSend;
    this.dom.send.classList.toggle('primary', canSend);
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
    if (this.activeQuestion || !this.ready || this.noSlot || this.fatal) return;

    const text = this.dom.draft.value;

    if (text.trim().length === 0 || this.validateDraft(text) !== '') return;
    this.hideMentions();
    this.handlers.onSend(text);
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

    const query = range.query.toLowerCase();
    const matches = [];

    for (const file of this.loadable) {
      const name = String(file?.name ?? '');
      const about = String(file?.about ?? '');

      if (query !== '' && !name.toLowerCase().includes(query) && !about.toLowerCase().includes(query)) {
        continue;
      }
      matches.push(file);
      if (matches.length >= MENTION_MOST) break;
    }

    if (matches.length === 0) {
      this.hideMentions();
      return;
    }

    this.mentionRange = range;
    this.mentionMatches = matches;
    if (this.mentionIndex >= matches.length) this.mentionIndex = 0;
    this.paintMentions();
  }

  paintMentions() {
    const list = this.dom.mentionList;
    const key = this.mentionMatches
      .map((file) => `${String(file?.name ?? '')}\u0000${String(file?.about ?? '')}`)
      .join('\u0001');

    if (key !== this.mentionKey) {
      const frag = document.createDocumentFragment();

      this.mentionMatches.forEach((file, index) => {
        const li = document.createElement('li');
        const name = document.createElement('span');
        const about = document.createElement('span');

        li.className = 'mention-item';
        li.id = `mention-opt-${index}`;
        li.dataset.mention = String(index);
        li.setAttribute('role', 'option');
        name.className = 'mention-name';
        name.textContent = String(file?.name ?? '');
        about.className = 'mention-about';
        about.textContent = String(file?.about ?? '');
        li.append(name, about);
        frag.append(li);
      });

      this.mentionKey = key;
      list.replaceChildren(frag);
    }

    list.hidden = false;
    this.dom.draft.setAttribute('aria-controls', 'mention-list');

    for (const [index, item] of [...list.children].entries()) {
      item.setAttribute('aria-selected', String(index === this.mentionIndex));
    }

    const active = list.children[this.mentionIndex];

    if (active) this.dom.draft.setAttribute('aria-activedescendant', active.id);
  }

  hideMentions() {
    this.mentionMatches = [];
    this.mentionRange = null;
    this.mentionIndex = 0;
    this.mentionKey = '';
    if (!this.dom.mentionList.hidden) this.dom.mentionList.hidden = true;
    if (this.dom.mentionList.childElementCount > 0) this.dom.mentionList.replaceChildren();
    this.dom.draft.removeAttribute('aria-activedescendant');
  }

  mentionKeyDown(event) {
    if (this.dom.mentionList.hidden || this.mentionMatches.length === 0) return false;

    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : this.mentionMatches.length - 1;

      this.mentionIndex = (this.mentionIndex + step) % this.mentionMatches.length;
      this.paintMentions();
      return true;
    }

    if (event.key === 'Enter' || event.key === 'Tab') {
      event.preventDefault();
      this.chooseMention(this.mentionIndex);
      return true;
    }

    if (event.key === 'Escape') {
      event.preventDefault();
      this.hideMentions();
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

  render(state, refusalText, retryLabel, fatal = false, noSlot = false) {
    const selected = state?.selected ?? null;

    this.dom.dock.hidden = !selected;
    if (!selected) {
      this.lastSession = null;
      this.activeQuestion = null;
      this.parkedDraft = null;
      this.uploading = false;
      this.attachKey = '';
      this.hideMentions();
      this.dom.attachments.hidden = true;
      this.dom.attachments.replaceChildren();
      this.dom.draftLimit.hidden = true;
      return;
    }

    if (selected !== this.lastSession) {
      this.lastSession = selected;
      this.activeQuestion = null;
      this.parkedDraft = null;
      this.hideMentions();
    }

    const online = state.connection === 'online';
    const question = state.question ?? null;
    const prevQuestion = this.activeQuestion;

    this.activeQuestion = question;
    this.fatal = fatal;
    this.noSlot = noSlot && !question;
    this.ready = Boolean(state.ready && online && !state.pending);
    this.uploading = state.uploading === true;
    this.loadable = Array.isArray(state.loadable) ? state.loadable : [];

    // Typing is allowed while the head loads; only an explicit reason locks it.
    this.dom.draft.readOnly = fatal || !online || this.noSlot;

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

      this.parkedDraft = null;
      this.writeField(parked.text, parked.start, parked.end);
    }

    // 1px Context Horizon: the share the coordinator reports, never a guess
    // read back out of the `meta` line's prose.
    const pct =
      typeof state.context_percent === 'number'
        ? Math.max(0, Math.min(100, state.context_percent))
        : 0;

    this.dom.composerShell.dataset.approval = question ? 'open' : 'closed';
    this.dom.contextFill.style.width = question ? '100%' : `${pct}%`;

    const approvalHadFocus =
      this.dom.approval.contains(document.activeElement) ||
      this.dom.slotApproval.contains(document.activeElement);

    // Approval docked above shared input; × / ✓ replace send button in place
    this.dom.approval.hidden = !question;
    this.dom.slotApproval.hidden = !question;
    this.dom.slotSend.hidden = Boolean(question);

    if (approvalHadFocus && (this.dom.approval.hidden || this.dom.slotApproval.hidden)) {
      this.dom.transcript.focus({ preventScroll: true });
    }

    if (question) {
      const from = question.from ? ` · ${question.from}` : '';
      const queued = Number(question.queued) || 0;

      setText(this.dom.approvalTitle, `approval · ${question.tool}${from}`);
      setText(this.dom.approvalMeta, queued > 1 ? `${question.index ?? 1} / ${queued}` : '');
      this.dom.approvalPrev.hidden = queued <= 1;
      this.dom.approvalNext.hidden = queued <= 1;
      setText(this.dom.approvalArguments, `${question.call}${question.asks}`);

      this.dom.approvalWhy.hidden = !question.why;
      setText(this.dom.approvalWhy, question.why ? `policy: ${question.why}` : '');

      this.dom.approvalLoads.hidden = !question.loads;
      setText(this.dom.approvalLoads, question.loads ? `loads:\n${question.loads}` : '');

      this.dom.draft.placeholder = 'optional note';
      if (!prevQuestion || prevQuestion.token !== question.token) {
        this.dom.approvalAllow.disabled = false;
        this.dom.approvalDeny.disabled = false;
      }
    } else {
      this.dom.draft.placeholder = '';
      this.dom.approvalPrev.hidden = true;
      this.dom.approvalNext.hidden = true;
    }

    // Fault / pending / refused banners
    const fault = state.fault ?? '';

    this.dom.fault.hidden = fault === '';
    setText(this.dom.fault, fault);

    const pending = state.pending && state.pending.session === selected ? state.pending : null;

    this.dom.pending.hidden = !pending;
    if (pending) {
      setText(this.dom.pendingText, pending.text);
      setText(this.dom.pendingNote, pending.uncertain ? 'delivery uncertain' : 'sending');
      this.dom.retry.hidden = !pending.uncertain || !online;
    }

    this.dom.refused.hidden = !refusalText;
    if (refusalText) {
      setText(this.dom.refusedText, refusalText);
    }

    // Slim bar strictly beneath rounded input
    setText(this.dom.sessionMeta, state.meta ?? '');
    this.dom.sessionMeta.title = state.meta ?? '';

    const phaseText = retryLabel || state.phase?.label || '';

    this.dom.phase.hidden = phaseText === '';
    this.dom.phase.dataset.active = String(Boolean(state.phase?.active));
    setText(this.dom.phase, phaseText);

    this.dom.stop.hidden = !state.stop_token || !online;
    this.dom.steer.hidden = !(Boolean(state.can_steer) && online && !question);
    this.dom.continue.hidden = !state.continue_token || !online;

    // A single writer for the steady cap reason: hidden unless a slot is owed.
    const noSlotText = this.noSlot ? NO_SLOT : '';

    setText(this.dom.draftLimit, noSlotText);
    this.dom.draftLimit.hidden = noSlotText === '';

    // A file is only taken by a stream that is up: the row says so by being
    // reachable only then.
    this.dom.attachBtn.disabled = !online;

    this.renderAttachments(state);
    this.renderSettings(state);
    this.syncControls();
    this.syncMentions();
  }

  /** The files this session holds, and whether one is still arriving. */
  renderAttachments(state) {
    const held = Array.isArray(state.attachments) ? state.attachments : [];
    const uploading = state.uploading === true;
    const list = this.dom.attachments;
    const key =
      (uploading ? 'uploading\u0001' : '') +
      held.map((item) => `${item.id}\u0000${item.name}\u0000${item.bytes}`).join('\u0001');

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

  /** What the session runs on and at: its profile and effort, and what is staged. */
  renderSettings(state) {
    const profiles = Array.isArray(state.profiles) ? state.profiles : [];
    const settings = state.settings ?? null;
    const efforts = Array.isArray(settings?.efforts) ? settings.efforts : [];

    this.syncPicker(this.dom.profileField, this.dom.profileSelect, this.dom.profileNext, profiles, settings?.profile ?? null);
    this.syncPicker(this.dom.effortField, this.dom.effortSelect, this.dom.effortNext, efforts, settings?.effort ?? null);
  }

  /**
   * One setting, as the composer shows it: the value in force in the field
   * itself, and what a mid-turn change staged beside it. The field never holds
   * a value the session has not got, so picking one is a request, not a claim.
   */
  syncPicker(field, select, staged, offered, setting) {
    const now = setting?.now ?? null;
    const next = setting?.next ?? null;

    // A session can run at a value the offer does not list: it is still shown.
    const options = now !== null && !offered.includes(now) ? [now, ...offered] : offered;

    field.hidden = options.length === 0;
    if (options.length === 0) return;

    const key = `${now === null ? 'unset\u0001' : ''}${options.join('\u0000')}`;

    if (key !== select.dataset.options) {
      const frag = document.createDocumentFragment();

      select.dataset.options = key;
      if (now === null) {
        const unset = document.createElement('option');

        unset.value = '';
        unset.disabled = true;
        unset.textContent = 'not set';
        frag.append(unset);
      }
      for (const value of options) {
        const option = document.createElement('option');

        option.value = value;
        option.textContent = value;
        frag.append(option);
      }
      select.replaceChildren(frag);
    }

    select.value = now === null ? '' : now;
    setText(staged, next === null ? '' : `→ ${next}`);
    staged.hidden = next === null;
  }
}
