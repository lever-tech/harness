// The page: one native workspace over the shared coordinator.
//
// The Wasm module owns what the protocol means, what may be sent, and what
// the daemon said. This module owns the document: navigation, native editing
// and selection, focus, scroll anchors, and painting what the coordinator
// states. Every string it paints is text, never markup, and it never reads or
// writes the wire JSON itself.
import { Transport, RETRY_LIMIT, randomHex } from './transport.mjs';

/** The least a page is asked to hold: the adapter's answer, in bytes. */
const OUTPUT_LIMIT = 2 * 1024 * 1024;

/** Room for adapter metadata on top of one framed daemon line. */
const INPUT_SLACK = 64 * 1024;

/** The most per-session states the page keeps, and never one with a draft. */
const MAX_VISITED = 16;

/** Per-tab draft storage key and total serialized character bound. */
const DRAFTS_KEY = `lh.drafts.v1:${location.pathname}`;
const DRAFTS_STORAGE_LIMIT = 256 * 1024;

/** The most characters of one block painted before a person asks for all of it. */
const BLOCK_PREVIEW = 12_000;

/** The most text nodes one end of a choice of text is placed through. */
const SELECTION_STEPS = 4096;

/** Total Markdown instructions kept as DOM across the transcript window. */
const MARKUP_MOST = 16_384;

/** How near the end still counts as following the tail. */
const TAIL_SLACK = 24;

/** How soon a due sight may be sampled again, and how late. */
const SIGHT_FLOOR_MS = 200;
const SIGHT_CEILING_MS = 1000;

/** How long a passing word stays in the status line. */
const FLASH_MS = 12_000;

/** A sample never sent: no session with no seq is this. */
const NO_SIGHT = '!';

// Match the CSS breakpoint at which only one pane is shown.
const NARROW = matchMedia('(max-width: 47.5rem)');

const ENCODER = new TextEncoder();
const DECODER = new TextDecoder();

const ATTENTION_WORDS = { asking: 'Approval', failed: 'Failed', unseen: 'Unread', running: 'Running', idle: '' };
const WAITING_ATTENTION = new Set(['asking', 'failed', 'unseen']);

const CONNECTION_WORDS = { offline: 'Offline', connecting: 'Connecting…', online: '', incompatible: 'Version mismatch' };

const ACTIVITY = { call: 'Tool', thought: 'Reasoning', footer: 'Turn details', note: 'Context' };
const MARKUP = new Set([
  'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'blockquote', 'pre', 'code', 'ol', 'ul', 'li',
  'strong', 'em', 'del', 'table', 'thead', 'tr', 'th', 'td', 'a', 'span',
]);

const el = {
  app: byId('app'),
  connection: byId('connection'),
  phase: byId('phase'),
  notice: byId('notice'),
  transport: byId('transport'),
  reconnect: byId('reconnect'),
  roster: byId('roster'),
  rosterHeading: byId('roster-heading'),
  rosterEmpty: byId('roster-empty'),
  recovery: byId('recovery'),
  recoveryHeading: byId('recovery-heading'),
  recoveryItems: byId('recovery-items'),
  createPanel: byId('create-panel'),
  createToggle: byId('create-toggle'),
  createForm: byId('create-form'),
  profile: byId('create-profile'),
  directory: byId('create-directory'),
  create: byId('create-submit'),
  back: byId('back'),
  name: byId('conversation-heading'),
  sessionMeta: byId('session-meta'),
  paletteOpen: byId('palette-open'),
  palette: byId('palette'),
  paletteNotify: byId('palette-notify'),
  paletteClose: byId('palette-close'),
  paletteQuery: byId('palette-query'),
  paletteList: byId('palette-list'),
  paletteForm: byId('palette-form'),
  palettePrompt: byId('palette-prompt'),
  paletteInput: byId('palette-input'),
  paletteChoices: byId('palette-choices'),
  paletteBack: byId('palette-back'),
  paletteConfirm: byId('palette-confirm'),
  stop: byId('stop'),
  continue: byId('continue'),
  empty: byId('empty'),
  transcript: byId('transcript'),
  dock: byId('dock'),
  fault: byId('fault'),
  turnState: byId('turn-state'),
  older: byId('older'),
  latest: byId('latest'),
  partial: byId('partial-note'),
  blocks: byId('blocks'),
  approval: byId('approval'),
  approvalTool: byId('approval-tool'),
  approvalArguments: byId('approval-arguments'),
  approvalWhy: byId('approval-why'),
  approvalLoads: byId('approval-loads'),
  approvalNote: byId('approval-note'),
  approvalControls: byId('approval-controls'),
  pending: byId('pending'),
  pendingText: byId('pending-text'),
  pendingNote: byId('pending-note'),
  retry: byId('retry'),
  refused: byId('refused'),
  refusedText: byId('refused-text'),
  dismissRefusal: byId('dismiss-refusal'),
  draftLimit: byId('draft-limit'),
  draft: byId('draft'),
  composer: byId('composer'),
  send: byId('send'),
};

let bridge = null;
let transport = null;
let state = null;
let fatal = '';
let flash = null;
let flashTimer = 0;

const clientId = makeClientId();

let connectedGeneration = -1;
let sightKey = NO_SIGHT;
let seenTimer = 0;
let retryAnchor = null;
let retryTimer = 0;
let warmthTimer = 0;
let followTail = true;
let composing = false;
let frame = 0;
let answerToken = null;
let answering = null;
let stopSent = null;
let continueSent = null;
let earlierPageKey = null;
let pendingRestore = null;
let renderedFirst = null;
let markupCount = 0;
let profileKey = '\u0000';
let focusConversation = false;
let focusHeld = false;
let wantedSession = hashSession();

const visits = new Map();
const refusals = new Map();
const rows = new Map();
const heldEntries = new Map();
const blockEntries = new Map();

let visitTick = 0;

// --- the adapter: two calls, one buffer of our own

class Bridge {
  constructor(exports) {
    this.exports = exports;
    this.memory = exports.memory;

    if (!this.memory) throw new Error('the module has no memory');
    if (typeof exports.lh_room !== 'function' || typeof exports.lh_take !== 'function') {
      throw new Error('the module has no lh_room and lh_take');
    }

    this.limit = exports.lh_line_limit?.();
    this.draftLimit = exports.lh_draft_limit?.();
    this.markdownLimit = exports.lh_markdown_limit?.();

    if (!Number.isInteger(this.limit) || this.limit <= 0) throw new Error('the module named no line limit');
    if (!Number.isInteger(this.draftLimit) || this.draftLimit <= 0 || this.draftLimit > this.limit) {
      throw new Error('the module named no draft limit');
    }
    if (
      !Number.isInteger(this.markdownLimit) ||
      this.markdownLimit <= 0 ||
      this.markdownLimit > this.limit ||
      typeof exports.lh_markdown !== 'function'
    ) {
      throw new Error('the module has no Markdown projection');
    }
  }

  static async open(url) {
    const response = await fetch(url, {
      cache: 'no-store',
      credentials: 'same-origin',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
    });

    if (!response.ok) throw new Error(`web.wasm answered ${response.status}`);

    const bytes = await response.arrayBuffer();
    const { instance } = await WebAssembly.instantiate(bytes, {});

    return new Bridge(instance.exports);
  }

  /** What happened, as `!action` or `+line`, answered by what to do and show. */
  call(input) {
    const answer = this.exchange(input, this.exports.lh_take);

    if (!answer || typeof answer !== 'object' || !answer.state) throw new Error('an answer without state');

    return answer;
  }

  markdown(text) {
    if (text.length === 0 || text.length > this.markdownLimit) return null;

    const input = ENCODER.encode(text);

    if (input.length > this.markdownLimit) return null;

    return this.exchange(input, this.exports.lh_markdown);
  }

  exchange(input, take) {
    if (!(input instanceof Uint8Array)) throw new Error('bytes in');
    if (input.length === 0 || input.length > this.limit + INPUT_SLACK) {
      throw new Error(`an input of ${input.length} bytes`);
    }

    const room = this.exports.lh_room(input.length);

    if (!room) throw new Error('the adapter refused the size');

    const writable = new Uint8Array(this.memory.buffer);

    if (room + input.length > writable.length) throw new Error('the adapter gave no room for it');

    writable.set(input, room);

    const framed = take(input.length);

    if (!framed) return null;

    const view = new DataView(this.memory.buffer);
    const length = view.getUint32(framed, true);
    const start = framed + 4;

    if (length === 0 || length > OUTPUT_LIMIT) throw new Error(`an answer of ${length} bytes`);
    if (start + length > this.memory.buffer.byteLength) throw new Error('an answer past its memory');

    const text = DECODER.decode(new Uint8Array(this.memory.buffer, start, length));

    try {
      return JSON.parse(text);
    } catch (error) {
      throw new Error(`an answer that is not JSON: ${error.message}`);
    }
  }
}

// --- what the coordinator says

function dispatch(action, sent = null) {
  if (!bridge || fatal !== '') return null;

  return give(ENCODER.encode(`!${JSON.stringify(action)}`), sent);
}

function feedLine(bytes) {
  if (!bridge || fatal !== '') return;

  const input = new Uint8Array(bytes.length + 1);

  input[0] = 0x2b;
  input.set(bytes, 1);
  give(input);
}

function give(input, sent = null) {
  let answer;

  try {
    answer = bridge.call(input);
  } catch (error) {
    fail(error);

    return null;
  }

  apply(answer, sent);

  return answer;
}

function apply(answer, sent = null) {
  const prev = state;
  const before = prev?.selected ?? null;
  const wasCreating = prev?.creating === true;
  const wasOnline = online(prev);
  const next = answer.state;
  const profilesUpdated = next.profiles !== undefined;
  const loadableUpdated = next.loadable !== undefined;
  const recallUpdated = next.recall !== undefined;

  if (prev) {
    if (next.sessions === undefined) next.sessions = prev.sessions;
    if (next.known === undefined) next.known = prev.known;
    if (next.blocks === undefined) next.blocks = prev.blocks;
    if (next.profiles === undefined) next.profiles = prev.profiles;
    if (next.loadable === undefined) next.loadable = prev.loadable;
    if (next.recall === undefined) next.recall = prev.recall;
    if (next.commands === undefined) next.commands = prev.commands;
  }

  state = next;

  if (typeof answer.notify === 'string' && answer.notify !== '') maybeNotify(answer.notify);
  if (el.palette.open) {
    if (
      palettePending?.kind === 'profile' &&
      (profilesUpdated || palettePending.text) &&
      Array.isArray(state.profiles) &&
      state.profiles.length > 0
    ) {
      palettePending.choices = state.profiles;
      palettePending.text = false;
      renderPalette();
    } else if ((paletteMode === 'load' && loadableUpdated) || (paletteMode === 'recall' && recallUpdated)) {
      renderPalette();
    }
  }
  scheduleWarmthTick();

  if (answer.submitted === true && sent !== null) settleSubmitted(sent);
  if (answer.refused) settleRefused(sent, answer.refused);
  if (answer.state.withdrawn) settleRefused(null, answer.state.withdrawn);
  syncRetry(answer.state.selected ?? null, answer.state.retry ?? null);

  if (Array.isArray(answer.up) && answer.up.length > 0) transport?.sendUp(answer.up);

  if (answer.state.connection === 'online') transport?.noteOnline();

  if (answer.state.connection === 'incompatible') stopFatal('This page and the daemon speak different versions.');

  const after = answer.state.selected ?? null;
  const arrived = after !== null && after !== before;

  if (after !== before) {
    switchVisit(before, after);
    syncHash(after);
  } else if (after !== null) {
    adoptRecorded(answer.recorded ?? []);
  }

  if (arrived) {
    // Remember whether closing the form will displace focus.
    const fromForm = el.createPanel.contains(document.activeElement);

    showConversation(fromForm);

    if (wasCreating && answer.state.creating !== true) el.createPanel.open = false;
  }

  // The session on screen is none to show: a page that shows one pane at a
  // time goes back to the list, by the way Back goes, and picks no other.
  if (before !== null && after === null && el.app.dataset.view === 'conversation' && NARROW.matches) {
    departed(before);
  }

  tidyVisits(state);

  if (answer.state.connection !== 'online') {
    answering = null;
    sightKey = NO_SIGHT;
  }

  if (!wasOnline && online(state)) readOpenProfiles();

  if (online(state) && wantedSession !== null) {
    const target = wantedSession;

    wantedSession = null;
    if (target !== after && Array.isArray(state.known) && state.known.includes(target)) {
      choose(target);
    }
  }

  schedule();
}

// Exchanges can outpace paint. A provisional id must not name an older
// reply when it reappears, even if no frame ran between the two replies.
function adoptRecorded(recorded) {
  for (const [from, to] of recorded) {
    const entry = blockEntries.get(from);

    if (!entry || blockEntries.has(to) || !state.blocks.some(block => block.id === to)) continue;

    blockEntries.delete(from);
    blockEntries.set(to, entry);
  }

  for (const id of ['thinking', 'saying', 'calling']) {
    const entry = blockEntries.get(id);

    if (entry && !state.blocks.some(block => block.id === id)) removeBlock(id, entry);
  }
}

function settleSubmitted(sent) {
  const visit = visits.get(sent.session);

  if (visit && visit.draft === sent.text) {
    visit.draft = '';
    saveDrafts();
  }
  if (state.selected === sent.session && el.draft.value === sent.text) el.draft.value = '';
}

function settleRefused(sent, refusal) {
  const visit = visits.get(refusal.session);
  const newer = (composing && state.selected === refusal.session) ||
    (visit && visit.draft !== '' && visit.draft !== sent?.text);
  const target = newer ? null : (visit ?? touchVisit(refusal.session));

  if (target === null) {
    rememberRefusal(refusal.session, refusal.text);
  } else {
    target.draft = refusal.text;
    target.selection = [0, refusal.text.length];
    saveDrafts();

    if (state.selected === refusal.session) {
      el.draft.value = refusal.text;
      el.draft.setSelectionRange(...target.selection);
    }
  }
}

function rememberRefusal(id, text) {
  refusals.delete(id);

  while (refusals.size >= MAX_VISITED) {
    let evicted = false;

    for (const key of refusals.keys()) {
      if (key === state?.selected) continue;

      refusals.delete(key);
      evicted = true;
      break;
    }

    if (!evicted) break;
  }

  refusals.set(id, text);
}

function fail(error) {
  if (fatal !== '') return;

  fatal = `The client adapter failed: ${error?.message ?? error}. Reload the page; a prompt already sent may have arrived.`;

  clearSight();
  clearWarmthTick();
  syncRetry(null, null);
  transport?.close();
  transport = null;
  schedule();
}

function stopFatal(said) {
  if (fatal !== '') return;

  fatal = `${said} Reload after updating one of them.`;

  clearSight();
  clearWarmthTick();
  syncRetry(null, null);
  transport?.close();
  transport = null;
  schedule();
}

// --- per-session state the page keeps: text, selection, reading position

function touchVisit(id) {
  let visit = visits.get(id);

  if (!visit) {
    if (visits.size >= MAX_VISITED && !evictVisit()) return null;

    visit = { draft: '', selection: [0, 0], scrollTop: 0, followTail: true, used: 0 };
    visits.set(id, visit);
  }

  visitTick += 1;
  visit.used = visitTick;

  return visit;
}

function evictVisit() {
  let oldest = null;

  for (const [id, visit] of visits) {
    if (visit.draft !== '') continue;
    if (oldest === null || visit.used < visits.get(oldest).used) oldest = id;
  }

  if (oldest === null) return false;

  visits.delete(oldest);

  return true;
}

function switchVisit(before, after) {
  saveVisit(before);
  restoreVisit(after);
}

function saveVisit(id) {
  if (!id) return;

  const visit = visits.get(id);

  if (!visit) return;

  if (visit.draft === el.draft.value) rememberSelection(visit);
  if (pendingRestore === null && el.transcript.clientHeight > 0) {
    visit.scrollTop = el.transcript.scrollTop;
    visit.followTail = followTail;
  }
}

function restoreVisit(id) {
  const visit = id ? touchVisit(id) : null;

  el.draft.value = visit ? visit.draft : '';

  const selection = visit ? visit.selection : [0, 0];

  try {
    el.draft.setSelectionRange(selection[0], selection[1]);
  } catch (error) {
    void error;
  }

  followTail = visit ? visit.followTail : true;
  pendingRestore = { top: visit ? visit.scrollTop : 0, followTail };
  renderedFirst = null;
  blockEntries.clear();
  markupCount = 0;
  el.blocks.replaceChildren();
  answerToken = null;
  answering = null;
  continueSent = null;
  earlierPageKey = null;
  sightKey = NO_SIGHT;
  clearSight();
}

// --- painting: one document update per animation frame

function schedule() {
  if (frame !== 0) return;

  frame = requestAnimationFrame(draw);
}

function draw() {
  frame = 0;

  const s = state;
  const connection = s?.connection ?? 'offline';

  el.app.dataset.connection = connection;
  el.connection.hidden = connection === 'online' || fatal !== '';
  el.connection.textContent = CONNECTION_WORDS[connection] ?? connection;
  const phase = s?.phase ?? null;
  const retryWord = formatRetry();
  const word = retryWord ?? phase?.label ?? '';

  el.phase.hidden = phase === null && retryWord === null;
  el.phase.dataset.active = String(Boolean(phase?.active && retryWord === null));
  setText(el.phase, word);

  const fault = s?.fault ?? '';
  el.fault.hidden = fault === '';
  setText(el.fault, fault ? `Fault: ${fault}` : '');
  el.notice.textContent = s?.notice ?? '';
  el.transport.textContent = fatal !== '' ? fatal : (flash ?? '');
  el.reconnect.hidden = fatal !== '' || connection === 'online' || connection === 'incompatible';
  el.reconnect.disabled = connection === 'connecting';

  drawRoster(s);
  drawCreate(s);
  drawRecovery(s);

  const firstBefore = renderedFirst;
  const firstTop = firstBefore?.getBoundingClientRect().top;
  const previousQuestion = answerToken;

  drawConversation(s);
  drawApproval(s);
  drawPending(s);
  drawComposer(s);
  restoreScroll(s, firstBefore, firstTop, previousQuestion !== answerToken);

  if (focusConversation) {
    focusConversation = false;
    const target = NARROW.matches ? el.name : el.transcript;
    target.focus({ preventScroll: true });
  }

  if (focusHeld) {
    focusHeld = false;
    // The heading of what is held, never a control that would clear it: the
    // words arrived here without the person asking for them.
    const target = el.recovery.hidden ? el.rosterHeading : el.recoveryHeading;
    target.focus({ preventScroll: true });
  }

  syncSight(false);
  scheduleSeen();
}

function drawRoster(s) {
  const sessions = Array.isArray(s?.sessions) ? s.sessions : [];
  const kept = new Set();
  const focused = el.roster.contains(document.activeElement) ? document.activeElement : null;

  for (const session of sessions) {
    kept.add(session.id);

    let row = rows.get(session.id);

    if (!row) {
      row = buildRow(session.id);
      rows.set(session.id, row);
    }

    paintRow(row, session, s?.selected === session.id);
  }

  for (const [id, row] of rows) {
    if (kept.has(id)) continue;

    row.root.remove();
    rows.delete(id);
  }

  sessions.forEach((session, at) => {
    const row = rows.get(session.id);

    if (el.roster.children[at] !== row.root) el.roster.insertBefore(row.root, el.roster.children[at] ?? null);
  });

  if (focused?.isConnected && document.activeElement !== focused) {
    focused.focus({ preventScroll: true });
  }

  el.rosterEmpty.hidden = !online(s) || sessions.length > 0;
}

function buildRow(id) {
  const root = document.createElement('li');
  const button = document.createElement('button');
  const head = document.createElement('span');
  const attention = document.createElement('span');
  const name = document.createElement('span');
  const summary = document.createElement('span');

  root.className = 'row';
  button.type = 'button';
  button.className = 'row-button';
  button.dataset.session = id;
  head.className = 'row-head';
  attention.className = 'attention';
  name.className = 'session-name';
  summary.className = 'session-summary';
  head.append(name, attention);
  button.append(head, summary);
  button.addEventListener('click', () => choose(id));
  root.append(button);

  return { root, button, attention, name, summary };
}

function paintRow(row, session, selected) {
  const attention = session.attention ?? 'idle';
  const word = ATTENTION_WORDS[attention] ?? attention;
  const summary = session.summary ?? '';

  row.root.style.setProperty('--depth', String(clampDepth(session.depth)));
  row.root.dataset.attention = attention;
  row.root.dataset.selected = selected ? 'true' : 'false';
  row.button.setAttribute('aria-current', selected ? 'true' : 'false');
  row.attention.textContent = word;
  row.attention.hidden = word === '';
  row.name.textContent = session.name ?? '';
  row.summary.textContent = summary;
  row.summary.hidden = summary === '';
}

function drawCreate(s) {
  const profiles = Array.isArray(s?.profiles) ? s.profiles : [];
  const key = profiles.join('\u0000');

  if (key !== profileKey) {
    const chosen = el.profile.value;

    el.profile.replaceChildren();

    for (const profile of profiles) {
      const option = document.createElement('option');

      option.value = profile;
      option.textContent = profile;
      el.profile.append(option);
    }

    if (profiles.length === 0) {
      const option = document.createElement('option');

      option.value = '';
      option.textContent = 'no profiles';
      el.profile.append(option);
    }

    el.profile.value = profiles.includes(chosen) ? chosen : (profiles[0] ?? '');
    profileKey = key;
  }

  const live = online(s) && !blocked();

  el.create.disabled = !live || s?.creating === true || el.profile.value === '';
  el.create.textContent = s?.creating === true ? 'Creating…' : 'Create';
}

/** The name of one held text: what it is, and of which session. */
function heldKey(kind, session) {
  return `${kind}\u0000${session}`;
}

/** The texts no session on screen shows: a prompt whose session left the
    list before anything settled it, a prompt still in the air from another
    session, and a draft whose session the list does not show. A draft is held
    because the connection does not list its session, never because a row is
    missing from the paint: the list is drawn from the state. */
function drawRecovery(s) {
  const listed = new Set((Array.isArray(s?.sessions) ? s.sessions : []).map((session) => session.id));
  const known = new Set(Array.isArray(s?.known) ? s.known : []);
  const selected = !NARROW.matches || el.app.dataset.view === 'conversation' ? s?.selected : null;
  const pending = s?.pending ?? null;
  const recovered = s?.recovered ?? null;
  const wanted = new Map();

  if (pending !== null && pending.session !== selected) {
    wanted.set(heldKey('waiting', pending.session), {
      kind: 'waiting',
      session: pending.session,
      text: pending.text ?? '',
      known: known.has(pending.session),
      why: pending.uncertain === true
        ? 'Nothing has confirmed this prompt: it may have arrived.'
        : 'Waiting for the daemon to confirm this prompt.',
    });
  }

  if (recovered !== null) {
    wanted.set(heldKey('kept', recovered.session), {
      kind: 'kept',
      session: recovered.session,
      text: recovered.text ?? '',
      why: 'The session left the list: this prompt may have arrived.',
    });
  }

  for (const [id, visit] of visits) {
    if (visit.draft === '' || id === selected || listed.has(id)) continue;

    wanted.set(heldKey('draft', id), {
      kind: 'draft',
      session: id,
      text: visit.draft,
      known: known.has(id),
      why: 'The list does not show it: the text stays here.',
    });
  }

  for (const [key, entry] of heldEntries) {
    if (wanted.has(key)) continue;

    entry.root.remove();
    heldEntries.delete(key);
  }

  const kept = [];

  for (const [key, want] of wanted) {
    let entry = heldEntries.get(key);

    if (!entry) {
      entry = buildHeld(want.kind, want.session);
      heldEntries.set(key, entry);
    }

    paintHeld(entry, want);
    kept.push(entry.root);
  }

  kept.forEach((node, at) => {
    const here = el.recoveryItems.children[at] ?? null;

    if (here !== node) el.recoveryItems.insertBefore(node, here);
  });

  el.recovery.hidden = kept.length === 0;
}

function buildHeld(kind, session) {
  const root = document.createElement('li');
  const head = document.createElement('p');
  const name = document.createElement('span');
  const why = document.createElement('p');
  const text = document.createElement('pre');
  const controls = document.createElement('div');
  const entry = { root, why, text, session, buttons: {} };

  root.className = 'held';
  root.dataset.kind = kind;
  head.className = 'held-head';
  name.className = 'held-session';
  name.textContent = session;
  why.className = 'held-why';
  text.className = 'held-text';
  controls.className = 'controls';
  head.append(name);
  root.append(head, why, text, controls);

  const control = (label, says, act) => {
    const button = document.createElement('button');

    button.type = 'button';
    button.dataset.act = label.toLowerCase();
    button.textContent = label;
    button.setAttribute('aria-label', says);
    button.addEventListener('click', () => {
      void act(entry);
    });
    controls.append(button);
    entry.buttons[label] = button;
  };

  if (kind !== 'kept') control('Open', 'Open this session', openHeld);
  if (kind === 'draft') control('Discard', 'Discard this draft', discardHeld);
  if (kind === 'kept') control('Clear', 'Clear this held prompt', clearHeld);
  control('Copy', 'Copy this text', copyHeld);

  return entry;
}

// The text is replaced only when it changed: a selection inside it is the
// person's, and a copy made from it is still being read.
function paintHeld(entry, want) {
  entry.session = want.session;
  if (entry.why.textContent !== want.why) entry.why.textContent = want.why;
  if (entry.text.textContent !== want.text) entry.text.textContent = want.text;

  entry.text.hidden = want.text === '';
  entry.buttons.Copy.hidden = want.text === '';

  if (entry.buttons.Open) entry.buttons.Open.hidden = want.known !== true;
}

/** Goes back to a session the list does not show, where the connection still
    holds it: nothing is chosen for the person, this is their click. */
function openHeld(entry) {
  choose(entry.session);
}

/** Hands the person the text: the clipboard where the page may write to it,
    and a selection they can copy otherwise. */
async function copyHeld(entry) {
  const text = typeof entry.raw === 'function' ? entry.raw() : (entry.text.textContent ?? '');

  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      flashStatus(entry.copied ?? 'Copied the held text.');

      return;
    }
  } catch (error) {
    void error;
  }

  if (typeof entry.expand === 'function') entry.expand();

  const range = document.createRange();
  const selection = window.getSelection();

  range.selectNodeContents(entry.text);
  selection?.removeAllRanges();
  selection?.addRange(range);
  flashStatus('The text is selected: copy it with your device.');
}

function discardHeld(entry) {
  if (entry.session === state?.selected) {
    const visit = visits.get(entry.session);

    if (!visit || !NARROW.matches || el.app.dataset.view !== 'roster') return;

    visit.draft = '';
    visit.selection = [0, 0];
    el.draft.value = '';
  } else {
    visits.delete(entry.session);
  }
  saveDrafts();
  // The control that was pressed goes with the text: focus the list it left.
  focusHeld = true;
  schedule();
}

function clearHeld() {
  dispatch({ type: 'dismiss_recovered' });
  focusHeld = true;
  schedule();
}

/** Forgets what is held for a session the connection no longer knows, where
    it holds no text and is not on screen: a slot nothing can reach again.
    The paint of the list is no measure of that; its state is. */
function tidyVisits(s) {
  const known = new Set(Array.isArray(s?.known) ? s.known : []);
  const selected = s?.selected ?? null;

  for (const [id, visit] of visits) {
    if (visit.draft !== '' || id === selected || known.has(id)) continue;

    visits.delete(id);
  }

  for (const id of refusals.keys()) {
    if (id === selected || known.has(id)) continue;

    refusals.delete(id);
  }
}

function drawConversation(s) {
  const session = (s?.sessions ?? []).find((entry) => entry.id === s?.selected) ?? null;
  const live = online(s) && !blocked();

  const name = session?.name ?? (s?.selected ? 'New session' : 'Conversation');

  el.name.textContent = name;
  drawMeta(s);
  const waiting = (s?.sessions ?? []).filter((entry) => WAITING_ATTENTION.has(entry.attention)).length;
  const baseTitle = s?.selected ? `${name} · lh` : 'lh';

  document.title = waiting > 0 ? `(${waiting}) ${baseTitle}` : baseTitle;
  el.empty.hidden = Boolean(s?.selected);
  el.transcript.hidden = !s?.selected;
  el.dock.hidden = !s?.selected;
  const continueToken = s?.continue_token ?? null;

  el.continue.hidden = !(continueToken && live);
  el.continue.disabled = !live || continueToken === continueSent;
  el.stop.hidden = !(s?.stop_token && live);
  el.stop.disabled = !live || (s?.stop_token ?? null) === stopSent;
  // The dock holds the turn's own state, and nothing of an idle one.
  el.turnState.hidden = el.phase.hidden && el.stop.hidden && el.continue.hidden;
  const refused = s?.selected ? refusals.get(s.selected) : undefined;
  el.refusedText.textContent = refused ?? '';
  el.refused.hidden = refused === undefined;

  el.older.hidden = !s?.older;
  el.older.disabled = !live || !s?.earlier_ready;

  drawBlocks(s);
}

function drawBlocks(s) {
  const shown = Array.isArray(s?.blocks) ? s.blocks : [];
  const kept = new Set();

  for (const block of shown) {
    kept.add(block.id);

    let entry = blockEntries.get(block.id);

    if (!entry) {
      entry = buildBlock(block.kind);
      blockEntries.set(block.id, entry);
    }

    paintBlock(entry, block);
  }

  for (const [id, entry] of blockEntries) {
    if (kept.has(id)) continue;

    removeBlock(id, entry);
  }

  shown.forEach((block, at) => {
    const entry = blockEntries.get(block.id);

    if (el.blocks.children[at] !== entry.root) el.blocks.insertBefore(entry.root, el.blocks.children[at] ?? null);
  });

  const note = s?.partial ? 'Some history is outside this window.' : '';

  el.partial.hidden = note === '';
  el.partial.textContent = note;

  renderedFirst = el.blocks.querySelector('.block:not([hidden])');
}

function removeBlock(id, entry) {
  entry.root.remove();
  markupCount -= entry.markup;
  blockEntries.delete(id);
}

function restoreScroll(s, firstBefore, firstTop, newQuestion) {
  if (el.transcript.clientHeight === 0) {
    el.latest.hidden = true;
    return;
  }

  if (pendingRestore !== null) {
    // Select opens an empty window before its head and first page arrive.
    if (!s?.ready || (renderedFirst === null && s.older && !s.partial)) return;

    followTail = pendingRestore.followTail;
    el.transcript.scrollTop = followTail ? el.transcript.scrollHeight : pendingRestore.top;
    pendingRestore = null;
  } else if (followTail) {
    el.transcript.scrollTop = el.transcript.scrollHeight;

    if (newQuestion && !el.approval.hidden &&
        el.approval.getBoundingClientRect().top < el.transcript.getBoundingClientRect().top) {
      // Enter a long approval at its beginning, not at the buttons.
      el.approval.scrollIntoView({ block: 'start' });
      followTail = atTail();
    }
  } else if (firstBefore !== renderedFirst && firstBefore?.isConnected) {
    el.transcript.scrollTop += firstBefore.getBoundingClientRect().top - firstTop;
  }

  el.latest.hidden = atTail();
  if (!el.latest.hidden) el.latest.textContent = approvalAhead() ? 'Review approval' : 'Latest';
}

function atTail() {
  return el.transcript.scrollHeight - el.transcript.scrollTop - el.transcript.clientHeight <= TAIL_SLACK;
}

function approvalAhead() {
  return !el.approval.hidden &&
    el.approval.getBoundingClientRect().top >= el.transcript.getBoundingClientRect().bottom;
}

function buildBlock(type) {
  const root = document.createElement('li');
  const kind = document.createElement('p');
  const text = document.createElement(type === 'answer' ? 'div' : 'pre');
  const more = document.createElement('button');
  const fold = Object.hasOwn(ACTIVITY, type);
  let summary = null;
  let copyBar = null;
  let copy = null;

  root.className = 'block';
  kind.className = type === 'failed' || type === 'queued' ? 'block-kind' : 'sr-only';
  kind.textContent = { answer: 'Assistant', you: 'You', failed: 'Failed', queued: 'Queued' }[type] ?? '';
  text.className = type === 'answer' ? 'prose' : 'plain';
  more.type = 'button';
  more.className = 'more';
  more.textContent = 'Show full text';
  more.hidden = true;

  if (fold) {
    const details = document.createElement('details');
    const body = document.createElement('div');

    copy = document.createElement('button');
    copyBar = document.createElement('div');
    summary = document.createElement('summary');
    details.className = 'activity';
    body.className = 'activity-body';
    copyBar.className = 'activity-bar';
    copy.type = 'button';
    copy.className = 'copy-button';
    copy.setAttribute('aria-label', 'Copy block text');
    copyBar.append(copy);
    body.append(copyBar, text, more);
    details.append(summary, body);
    root.append(details);
  } else {
    root.append(kind, text, more);
  }

  // `head` is what the summary shows: nothing has been painted into it yet.
  const entry = { root, type, text, more, summary, copyBar, head: null, body: '', painted: null, expanded: false, markup: 0 };

  if (copy) {
    copy.addEventListener('click', () => {
      void copyHeld({
        text: entry.text,
        raw: () => entry.body,
        expand: () => {
          if (!entry.expanded) {
            entry.expanded = true;
            paintText(entry);
          }
        },
        copied: 'Copied.',
      });
    });
  }

  more.addEventListener('click', () => {
    entry.expanded = true;
    paintText(entry);
    entry.text.tabIndex = -1;
    entry.text.focus({ preventScroll: true });
  });

  return entry;
}

function paintBlock(entry, block) {
  entry.root.dataset.blockId = block.id;
  entry.root.dataset.kind = block.kind ?? '';
  entry.root.dataset.active = String(block.active === true);
  entry.root.style.setProperty('--depth', String(clampDepth(block.depth)));

  // The coordinator words the statement: a page neither cuts one out of the
  // detail nor guesses how a block stands.
  const head = typeof block.head === 'string' ? block.head : '';
  const text = typeof block.text === 'string' ? block.text : '';
  let body = text;

  // A folded leaf keeps its statement in the summary and its detail below it;
  // a plain block, such as a list, shows the statement and what it holds.
  if (!entry.summary && head !== '') body = text === '' ? head : `${head}\n${text}`;

  entry.root.hidden = head === '' && text === '';

  if (entry.summary && head !== entry.head) {
    entry.head = head;
    entry.summary.textContent = head === '' ? ACTIVITY[entry.type] : head;
  }

  if (body !== entry.body) entry.body = body;
  if (entry.copyBar) entry.copyBar.hidden = body === '';

  paintText(entry);
}

function paintText(entry) {
  const cut = !entry.expanded && entry.body.length > BLOCK_PREVIEW;
  const shown = cut ? entry.body.slice(0, BLOCK_PREVIEW) : entry.body;

  if (entry.painted !== shown) {
    // The nodes holding a choice of this text are about to go: keep the choice
    // as text, and put it back once the new text still runs through it.
    const chosen = readChoice(entry.text);

    markupCount -= entry.markup;
    entry.markup = 0;

    const tokens = entry.type === 'answer' && markupCount < MARKUP_MOST ? readMarkdown(shown) : null;

    if (Array.isArray(tokens) && tokens.length <= MARKUP_MOST - markupCount) {
      entry.text.replaceChildren(markdownFragment(tokens));
      entry.text.classList.remove('plain');
      entry.markup = tokens.length;
      markupCount += entry.markup;
    } else {
      entry.text.textContent = shown;
      entry.text.classList.add('plain');
    }

    entry.painted = shown;
    restoreChoice(entry.text, chosen);
  }

  entry.more.hidden = !cut;
}

// --- a choice of text in an answer that is still arriving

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

function readMarkdown(text) {
  if (fatal !== '') return null;

  try {
    return bridge?.markdown(text) ?? null;
  } catch (error) {
    fail(error);
    return null;
  }
}

function markdownFragment(tokens) {
  const root = document.createDocumentFragment();
  const stack = [root];

  for (const [op, value, attr] of tokens) {
    const parent = stack.at(-1);

    if (op === 't') {
      parent.append(document.createTextNode(value));
    } else if (op === '-' && stack.length > 1) {
      stack.pop();
    } else if (op === '+' && MARKUP.has(value)) {
      const url = value === 'a' ? httpLink(attr) : null;
      const node = document.createElement(value === 'a' && url === null ? 'span' : value);

      if (url !== null) {
        node.href = url;
        node.target = '_blank';
        node.rel = 'noreferrer noopener';
      }
      if (value === 'ol' && /^\d{1,9}$/.test(attr ?? '')) node.start = Number(attr);
      if ((value === 'th' || value === 'td') && ['left', 'center', 'right'].includes(attr)) {
        node.dataset.align = attr;
      }

      if (value === 'table') {
        const scroll = document.createElement('div');

        scroll.className = 'table-scroll';
        scroll.append(node);
        parent.append(scroll);
      } else if (value === 'pre') {
        const wrap = document.createElement('div');
        const bar = document.createElement('div');
        const copy = document.createElement('button');

        wrap.className = 'code-block';
        bar.className = 'code-bar';
        if (typeof attr === 'string' && attr !== '') {
          const lang = document.createElement('span');

          lang.className = 'code-lang';
          lang.dataset.lang = attr;
          lang.setAttribute('aria-hidden', 'true');
          bar.append(lang);
        }
        copy.type = 'button';
        copy.className = 'copy-button';
        copy.setAttribute('aria-label', 'Copy code');
        copy.addEventListener('click', () => {
          void copyHeld({ text: node, copied: 'Copied code.' });
        });
        bar.append(copy);
        wrap.append(bar, node);
        parent.append(wrap);
      } else {
        parent.append(node);
      }
      stack.push(node);
    } else if (op === 'v' && (value === 'br' || value === 'hr')) {
      parent.append(document.createElement(value));
    }
  }

  return root;
}

function httpLink(raw) {
  if (typeof raw !== 'string') return null;

  try {
    const url = new URL(raw);

    if ((url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password) return url.href;
  } catch {
    return null;
  }

  return null;
}

/** Writes text only where it changed: an unchanged string keeps its nodes. */
function setText(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function drawApproval(s) {
  const question = s?.question ?? null;

  // Stop stays where it is: it ends the turn, and leaves consent alone.
  const show = !blocked() && question !== null;
  // Whether the caret was in the approval before anything of it moved.
  const owned = el.approval.contains(document.activeElement);

  if (!show) {
    el.approval.hidden = true;
    el.approvalNote.value = '';

    if (answerToken !== null || el.approvalControls.childElementCount > 0) el.approvalControls.replaceChildren();

    answerToken = null;
    answering = null;

    if (owned) handBack();

    return;
  }

  el.approval.hidden = false;
  setText(el.approvalTool, question.tool ?? '');
  setText(el.approvalArguments, question.arguments ?? '');
  setText(el.approvalWhy, question.why ?? '');
  setText(el.approvalLoads, question.loads ?? '');
  const loadsValue = el.approvalLoads.parentElement;
  const noLoads = el.approvalLoads.textContent === '';

  loadsValue.hidden = noLoads;
  loadsValue.previousElementSibling.hidden = noLoads;

  if (question.token !== answerToken) {
    el.approvalNote.value = '';
    buildAnswerControls(question.token);
  }

  const locked = blocked() || s?.connection !== 'online' || answering !== null;

  el.approvalNote.disabled = locked;
  for (const control of el.approvalControls.children) control.disabled = locked;

  // A control disabled or made for another call takes the caret with it: it
  // stays on the approval, never on a control that would give consent again.
  if (owned && !el.approval.contains(document.activeElement)) el.approval.focus({ preventScroll: true });
}

/** Hands the caret back to the conversation when the approval holding it goes. */
function handBack() {
  if (el.transcript.hidden || el.transcript.clientHeight === 0) return;

  el.transcript.focus({ preventScroll: true });
}

/** Controls made for this token alone: an older one has no listener left. */
function buildAnswerControls(token) {
  const allow = document.createElement('button');
  const deny = document.createElement('button');

  allow.type = 'button';
  allow.className = 'allow';
  allow.dataset.answer = 'allow';
  allow.textContent = 'Allow this call';
  allow.addEventListener('click', () => answer(token, true));
  deny.type = 'button';
  deny.className = 'deny';
  deny.dataset.answer = 'deny';
  deny.textContent = 'Deny';
  deny.addEventListener('click', () => answer(token, false));
  el.approvalControls.replaceChildren(allow, deny);

  if (token !== answerToken) answering = null;

  answerToken = token;
}

function answer(token, allow) {
  const s = state;

  if (blocked() || !bridge || !s || s.connection !== 'online') return;
  if (!s.selected || !s.question || s.question.token !== token) return;
  if (answering !== null) return;

  const action = { type: 'answer', session: s.selected, token, allow };

  if (!allow) {
    const note = el.approvalNote.value.trim();

    if (note !== '') {
      if (!wellFormed(note)) {
        flashStatus('The note is not text this page can send.');

        return;
      }
      if (note.length > bridge.draftLimit || ENCODER.encode(note).length > bridge.draftLimit) {
        flashStatus(`Note limit: ${bridge.draftLimit / 1024} KiB.`);

        return;
      }
      action.note = note;
    }
  }

  const reply = dispatch(action);

  if (Array.isArray(reply?.up) && reply.up.length > 0) answering = token;
  schedule();
}

function drawPending(s) {
  const pending = s?.pending ?? null;
  // What is in the air from another session is held in the list, by its own
  // name: this transcript is no place for its words.
  const shown = pending !== null && pending.session === (s?.selected ?? null);

  el.pending.hidden = !shown;

  if (!shown) {
    el.pendingText.textContent = '';
    el.pendingNote.textContent = '';
    el.retry.hidden = true;

    return;
  }

  el.pendingText.textContent = pending.text ?? '';
  el.pendingText.hidden = !pending.text;
  el.pendingNote.textContent = pending.uncertain
    ? 'The daemon has not confirmed this prompt: it may have arrived.'
    : 'Waiting for the daemon to confirm this prompt.';
  el.retry.hidden = pending.uncertain !== true;
  el.retry.disabled = blocked() || s?.connection !== 'online';
}

function drawComposer(s) {
  const visit = visits.get(s?.selected);
  const full = s?.selected && !visit;
  const ready = s?.ready === true && s.pending === null && online(s) && !blocked();
  const typed = visit && visit.draft.trim().length > 0;

  el.draft.readOnly = !visit;
  el.draftLimit.hidden = !full;
  el.draftLimit.textContent = full
    ? `${MAX_VISITED} sessions hold drafts. Clear one to write here, in its session or from the ones held here.`
    : '';
  const hasRefusal = s?.selected ? refusals.has(s.selected) : false;
  el.send.disabled = !ready || composing || !typed || hasRefusal;
}

// --- the seen sample: an end in view, in a focused page, following the tail

function sightEligibility() {
  const s = state;
  const selected = s?.selected ?? null;
  const readable =
    !blocked() &&
    document.visibilityState === 'visible' &&
    document.hasFocus() &&
    selected !== null &&
    el.transcript.clientHeight > 0 &&
    followTail;

  if (!readable) return { session: null, seq: null };

  const seq = s?.seen_seq ?? null;

  if (seq === null) return { session: selected, seq: null };

  const footer = blockEntries.get(s?.seen_block)?.root;

  if (!footer || footer.hidden) return { session: selected, seq: null };

  const rect = footer.getBoundingClientRect();
  const frame = el.transcript.getBoundingClientRect();

  if (rect.bottom <= frame.top || rect.top >= frame.bottom) return { session: selected, seq: null };

  return { session: selected, seq };
}

function syncSight(force) {
  if (!bridge || fatal !== '') return;

  if (state?.connection !== 'online') {
    sightKey = NO_SIGHT;

    return;
  }

  const { session, seq } = sightEligibility();
  const key = `${session ?? ''}\u0000${seq ?? ''}`;

  if (!force && key === sightKey) return;

  sightKey = key;

  const now = Math.floor(performance.now());
  const action = { type: 'sight' };

  if (session !== null) action.session = session;
  if (seq !== null) action.seq = seq;
  action.now_ms = now;
  action.wall_ms = Date.now();
  dispatch(action);
}

function scheduleSeen() {
  if (seenTimer !== 0) {
    clearTimeout(seenTimer);
    seenTimer = 0;
  }

  if (!bridge || fatal !== '' || state?.connection !== 'online') return;

  // Only a watch already running has a deadline. An end seen, or none watched
  // yet, waits for the arrivals and gestures that change what is in sight; a
  // timer here would sample the same answer again every second of an idle page.
  const due = state?.seen_due;

  if (typeof due !== 'number') return;

  const { session, seq } = sightEligibility();

  if (session === null || seq === null) return;

  const now = performance.now();
  const delay = Math.max(SIGHT_FLOOR_MS, Math.min(SIGHT_CEILING_MS, due - now));

  seenTimer = setTimeout(() => {
    seenTimer = 0;
    syncSight(true);
  }, delay);
}

function syncRetry(session, retry) {
  if (!session || !retry || typeof retry.attempt !== 'number' || typeof retry.in_ms !== 'number') {
    retryAnchor = null;
    if (retryTimer !== 0) {
      clearTimeout(retryTimer);
      retryTimer = 0;
    }
    return;
  }

  const unchanged =
    retryAnchor !== null &&
    retryAnchor.session === session &&
    retryAnchor.attempt === retry.attempt &&
    retryAnchor.inMs === retry.in_ms;

  if (!unchanged) {
    retryAnchor = { session, attempt: retry.attempt, inMs: retry.in_ms, atMs: performance.now() };
  }
  scheduleRetryTick();
}

function formatRetry() {
  if (!retryAnchor) return null;

  const elapsed = Math.max(0, performance.now() - retryAnchor.atMs);
  const left = Math.max(0, retryAnchor.inMs - elapsed);

  return `retry ${retryAnchor.attempt} in ${Math.ceil(left / 1000)}s`;
}

function scheduleRetryTick() {
  if (retryTimer !== 0) {
    clearTimeout(retryTimer);
    retryTimer = 0;
  }
  if (!retryAnchor) return;

  const elapsed = Math.max(0, performance.now() - retryAnchor.atMs);
  const left = Math.max(0, retryAnchor.inMs - elapsed);

  if (left <= 0) return;

  const delay = Math.max(50, ((left - 1) % 1000) + 1);

  retryTimer = setTimeout(() => {
    retryTimer = 0;
    schedule();
    scheduleRetryTick();
  }, delay);
}

function clearSight() {
  if (seenTimer !== 0) {
    clearTimeout(seenTimer);
    seenTimer = 0;
  }
}

// --- a person's actions

function choose(id) {
  if (blocked()) return;

  if (!online(state)) {
    flashStatus('A session is switched once the connection is open.');

    return;
  }

  showConversation(false);

  if (id === (state?.selected ?? null)) {
    schedule();

    return;
  }

  dispatch({ type: 'select', session: id });
  schedule();
}

/** Back to the list, from its button or from a session that left it: what a
    page shows is no view of a session it does not show. */
function leaveView(session) {
  saveVisit(session);
  el.app.dataset.view = 'roster';
  focusConversation = false;
}

/** The session on screen left the list: a narrow page shows the list again,
    and what it now holds about that session, and chooses no other. */
function departed(session) {
  leaveView(session);
  focusHeld = true;
  schedule();
}

function showConversation(fromForm) {
  const wasRoster = el.app.dataset.view === 'roster';

  el.app.dataset.view = 'conversation';
  focusConversation = focusConversation || fromForm || (wasRoster && NARROW.matches);
}

function submitDraft() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || s.ready !== true || !s.selected) return;
  if (composing || refusals.has(s.selected)) return;

  const text = visits.get(s.selected)?.draft ?? '';

  if (text.trim().length === 0) return;

  // The exchange is synchronous, so what was sent goes with it: a decline
  // leaves the draft and the composer as they were, and nothing is left over.
  dispatch({ type: 'send', session: s.selected, text }, { session: s.selected, text });
  schedule();
}

function createSession() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || s.creating === true) return;
  if (el.profile.value === '') return;

  dispatch({ type: 'create', profile: el.profile.value, directory: el.directory.value });
  schedule();
}

function stopRun() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || !s.selected || !s.stop_token) return;

  stopSent = s.stop_token;
  dispatch({ type: 'stop', session: s.selected, token: s.stop_token });
  schedule();
}

function earlierPage() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || !s.selected || !s.earlier_ready) return;

  earlierPageKey = earlierKey(s);

  dispatch({ type: 'earlier', session: s.selected });
  schedule();
}

/** The window an early ask belongs to: another page, another ask. */
function earlierKey(s) {
  return `${s?.selected ?? ''}:${renderedFirst?.dataset.blockId ?? ''}`;
}

/** Reads the page before the window when the transcript is at its top. One
    ask for each window: a scroll that asked again for what is already
    coming would empty the bound in one flick. The button stays for the
    pages a bound keeps from loading. */
function autoEarlier() {
  const s = state;

  if (el.transcript.scrollTop !== 0 || !online(s) || !s?.selected || !s.earlier_ready) return;
  if (earlierKey(s) === earlierPageKey) return;

  earlierPage();
}

function continueTurn() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || !s.selected || !s.continue_token) return;

  continueSent = s.continue_token;
  dispatch({ type: 'continue', session: s.selected, token: s.continue_token });
  schedule();
}

function retryPrompt() {
  const s = state;

  if (blocked() || !s || s.connection !== 'online' || !s.pending) return;

  dispatch({ type: 'retry_prompt' });
  schedule();
}

function reconnectNow() {
  if (!transport || fatal !== '') return;

  flashStatus('Opening a new stream.');

  transport.reconnect({ manual: true });
}

// --- bookkeeping

function online(s) {
  return s?.connection === 'online';
}

function blocked() {
  return fatal !== '' || state?.connection === 'incompatible';
}

function clampDepth(depth) {
  if (typeof depth !== 'number' || !Number.isFinite(depth)) return 0;

  return Math.max(0, Math.min(8, Math.trunc(depth)));
}

function flashStatus(text) {
  flash = text === null ? null : text;

  if (flashTimer !== 0) clearTimeout(flashTimer);

  flashTimer = 0;

  if (flash !== null) {
    flashTimer = setTimeout(() => {
      flash = null;
      flashTimer = 0;
      schedule();
    }, FLASH_MS);
  }

  schedule();
}

function lossSentence(kind, detail) {
  const why = detail ? ` (${detail})` : '';

  if (kind === 'silent') return `The stream said nothing for 45 s: reconnecting.${why}`;
  if (kind === 'malformed' || kind === 'oversize' || kind === 'truncated') return `A frame came outside the daemon's bounds: reconnecting.${why}`;
  if (kind === 'write') return 'A write did not finish: a prompt in it may have arrived. Reconnecting.';
  if (kind === 'overflow') return 'More lines were queued than the carrier takes: reconnecting.';
  if (kind === 'gone') return 'The stream this page wrote on is gone: reconnecting.';
  if (kind === 'content') return `The stream is not an event stream${why}: reconnecting.`;

  return `The connection ended${why}: reconnecting.`;
}

function makeClientId() {
  const id = randomHex(16);
  return id === '0000000000000000' ? '0000000000000001' : id;
}

// --- the page's own events

el.composer.addEventListener('submit', (event) => {
  event.preventDefault();
  submitDraft();
});

el.draft.addEventListener('compositionstart', () => {
  composing = true;
  schedule();
});

el.draft.addEventListener('compositionend', () => {
  composing = false;
  updateDraft();
});

el.draft.addEventListener('keydown', (event) => {
  if (event.key !== 'Enter') return;
  if (composing || event.isComposing || event.keyCode === 229) return;
  if (event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return;

  event.preventDefault();
  submitDraft();
});

el.draft.addEventListener('beforeinput', () => {
  const visit = visits.get(state?.selected);

  if (visit && el.draft.value === visit.draft) rememberSelection(visit);
});

el.draft.addEventListener('input', (event) => {
  if (!composing && !event.isComposing) updateDraft();
});

// A paste the draft cannot hold is refused here, before the maximum length
// cuts it in the middle: the draft and its selection stay as they were.
el.draft.addEventListener('paste', (event) => {
  if (!bridge || el.draft.readOnly || !visits.has(state?.selected)) return;

  const text = event.clipboardData?.getData('text/plain') ?? '';

  if (text === '') return;

  const start = el.draft.selectionStart ?? 0;
  const end = el.draft.selectionEnd ?? 0;
  const fault = draftFault(text, start, end);

  if (fault === '') return;

  event.preventDefault();
  flashStatus(fault);
});

/** Why the draft cannot take this paste, or '' when it can. */
function draftFault(pasted, start, end) {
  const over = `Draft limit: ${bridge.draftLimit / 1024} KiB. The paste was not kept.`;
  const draft = el.draft.value;
  const limit = bridge.draftLimit;

  // One CRLF shrinks to one LF in a textarea. No larger paste can fit.
  if (pasted.length > limit * 2) return over;

  const insert = pasted.replace(/\r\n?/g, '\n');

  if (draft.length - (end - start) + insert.length > limit) return over;

  const whole = draft.slice(0, start) + insert + draft.slice(end);

  if (!wellFormed(whole)) return 'The paste is not text this page can send. The draft was not changed.';
  if (ENCODER.encode(whole).length > limit) return over;

  return '';
}

/** Whether every code unit of `text` is a character, not half of one. */
function wellFormed(text) {
  for (let at = 0; at < text.length; at += 1) {
    const unit = text.charCodeAt(at);

    if (unit < 0xd800 || unit > 0xdfff) continue;
    if (unit > 0xdbff) return false;

    const next = text.charCodeAt(at + 1);

    if (!(next >= 0xdc00 && next <= 0xdfff)) return false;

    at += 1;
  }

  return true;
}

function rememberSelection(visit) {
  visit.selection = [el.draft.selectionStart ?? 0, el.draft.selectionEnd ?? 0];
}

function updateDraft() {
  const visit = visits.get(state?.selected);
  const text = el.draft.value;

  if (!visit || !bridge) {
    el.draft.value = '';
    return;
  }
  // UTF-16 length first bounds the encoding even for programmatic edits.
  if (text.length > bridge.draftLimit || ENCODER.encode(text).length > bridge.draftLimit) {
    el.draft.value = visit.draft;
    el.draft.setSelectionRange(...visit.selection);
    flashStatus(`Draft limit: ${bridge.draftLimit / 1024} KiB. The edit was not kept.`);
  } else {
    visit.draft = text;
    rememberSelection(visit);
    saveDrafts();
  }

  schedule();
}

el.dismissRefusal.addEventListener('click', () => {
  if (state?.selected) refusals.delete(state.selected);
  schedule();
});

el.createForm.addEventListener('submit', (event) => {
  event.preventDefault();
  createSession();
});

// Opening the form reads the current configuration, also after a reconnect.
function readOpenProfiles() {
  if (el.createPanel.open && online(state) && !blocked()) dispatch({ type: 'profiles' });
}

el.createPanel.addEventListener('toggle', readOpenProfiles);

el.stop.addEventListener('click', stopRun);
el.continue.addEventListener('click', continueTurn);
el.older.addEventListener('click', earlierPage);
el.latest.addEventListener('click', () => {
  pendingRestore = null;
  if (approvalAhead()) {
    followTail = false;
    el.approval.scrollIntoView({ block: 'start' });
    el.approval.focus({ preventScroll: true });
  } else {
    followTail = true;
    el.transcript.scrollTop = el.transcript.scrollHeight;
    el.transcript.focus({ preventScroll: true });
  }
  schedule();
});
el.retry.addEventListener('click', retryPrompt);
el.reconnect.addEventListener('click', reconnectNow);

el.back.addEventListener('click', () => {
  const session = state?.selected ?? null;
  const row = session === null ? null : rows.get(session)?.button ?? null;

  leaveView(session);

  (row ?? el.createToggle).focus();
  schedule();
});

el.transcript.addEventListener(
  'scroll',
  () => {
    if (pendingRestore !== null || el.transcript.clientHeight === 0) return;

    const atEnd = atTail();
    const visit = state?.selected ? visits.get(state.selected) : null;

    followTail = atEnd;

    if (visit) {
      visit.scrollTop = el.transcript.scrollTop;
      visit.followTail = atEnd;
    }

    autoEarlier();
    schedule();
  },
  { passive: true },
);

window.addEventListener('resize', schedule);

document.addEventListener('visibilitychange', () => {
  if (document.visibilityState !== 'visible') {
    schedule();

    return;
  }

  returnToPage();
});

window.addEventListener('online', returnToPage);
window.addEventListener('focus', () => schedule());
window.addEventListener('blur', () => schedule());

function returnToPage() {
  if (fatal === '') transport?.resume();
  schedule();
}

// --- hash deep-linking and bounded per-tab draft survival

function hashSession() {
  const raw = location.hash;

  if (!raw.startsWith('#s=')) return null;

  try {
    const id = decodeURIComponent(raw.slice(3));

    return id !== '' ? id : null;
  } catch {
    return null;
  }
}

function syncHash(selected) {
  const want = selected ? `#s=${encodeURIComponent(selected)}` : '';

  if (location.hash === want) return;

  try {
    const url = new URL(location.href);

    url.hash = want;
    history.replaceState(null, '', url);
  } catch (error) {
    void error;
  }
}

function loadDrafts(limit) {
  let raw;

  try {
    raw = sessionStorage.getItem(DRAFTS_KEY);
  } catch {
    return;
  }

  if (typeof raw !== 'string' || raw.length === 0 || raw.length > DRAFTS_STORAGE_LIMIT) return;

  let parsed;

  try {
    parsed = JSON.parse(raw);
  } catch {
    return;
  }

  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return;

  let count = 0;

  for (const [id, text] of Object.entries(parsed)) {
    if (count >= MAX_VISITED) break;
    if (typeof id !== 'string' || id === '' || id.length > 256) continue;
    if (typeof text !== 'string' || text === '' || text.length > limit) continue;
    if (!wellFormed(text) || ENCODER.encode(text).length > limit) continue;

    const visit = touchVisit(id);

    if (!visit) break;

    visit.draft = text;
    visit.selection = [text.length, text.length];
    count += 1;
  }
}

function saveDrafts() {
  const out = Object.create(null);
  let total = 2;
  let count = 0;

  for (const [id, visit] of visits) {
    if (visit.draft === '') continue;
    if (count >= MAX_VISITED) break;

    const encodedKey = JSON.stringify(id);
    const encodedDraft = JSON.stringify(visit.draft);
    const entrySize = (count > 0 ? 1 : 0) + encodedKey.length + 1 + encodedDraft.length;

    if (total + entrySize > DRAFTS_STORAGE_LIMIT) continue;

    out[id] = visit.draft;
    total += entrySize;
    count += 1;
  }

  try {
    if (count === 0) {
      sessionStorage.removeItem(DRAFTS_KEY);
    } else {
      sessionStorage.setItem(DRAFTS_KEY, JSON.stringify(out));
    }
  } catch {
    // Storage unavailable or full: in-memory visits still hold the drafts.
  }
}

window.addEventListener('hashchange', () => {
  if (blocked()) return;

  const raw = location.hash;

  if (raw === '' || raw === '#') {
    wantedSession = null;
    if (online(state) && state?.selected != null) {
      dispatch({ type: 'select', session: null });
      schedule();
    }
    return;
  }

  const target = hashSession();

  if (target === null) return;
  if (target === (state?.selected ?? null)) {
    wantedSession = null;
    return;
  }

  if (!online(state)) {
    wantedSession = target;
    return;
  }

  wantedSession = null;
  if (Array.isArray(state?.known) && state.known.includes(target)) choose(target);
});

// --- session metadata strip, notifications, and on-demand command palette

const EFFORT_CHOICES = ['default', 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];

let paletteMode = 'commands';
let palettePending = null;
let paletteSelected = 0;
let paletteReturnFocus = null;

function clearWarmthTick() {
  if (warmthTimer !== 0) {
    clearTimeout(warmthTimer);
    warmthTimer = 0;
  }
}

function scheduleWarmthTick() {
  clearWarmthTick();
  if (!bridge || fatal !== '' || !online(state)) return;
  if (!state?.meta?.cache_warmth?.startsWith('warm ')) return;
  warmthTimer = setTimeout(() => {
    warmthTimer = 0;
    if (online(state)) syncSight(true);
  }, 60_000);
}

function formatTokens(n) {
  if (typeof n !== 'number' || !Number.isFinite(n)) return '';
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}k`;
  return String(n);
}

function drawMeta(s) {
  const meta = s?.meta ?? null;

  if (!s?.selected || !meta) {
    el.sessionMeta.hidden = true;
    el.sessionMeta.textContent = '';
    return;
  }

  const parts = [];

  if (meta.profile) parts.push(meta.profile);
  if (meta.model) parts.push(meta.model);
  if (meta.effort) parts.push(meta.effort);
  if (meta.cost) parts.push(meta.cost);
  if (typeof meta.context_used === 'number') {
    const used = formatTokens(meta.context_used);
    const total = typeof meta.context_tokens === 'number' ? `/${formatTokens(meta.context_tokens)}` : '';
    parts.push(`${used}${total}`);
  }
  if (meta.cache_warmth) parts.push(meta.cache_warmth);
  if (s.zoom && s.zoom !== 'steps') parts.push(s.zoom);
  if (meta.pending_settings) parts.push('settings pending');

  const line = parts.join(' · ');
  el.sessionMeta.textContent = line;
  el.sessionMeta.hidden = line === '';
}

function maybeNotify(text) {
  if (!document.hidden) return;
  if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return;
  try {
    new Notification('lh', { body: text });
  } catch {
    // Ignore notification delivery errors in restricted contexts.
  }
}

function syncNotifyButton() {
  const canAsk = typeof Notification !== 'undefined' && Notification.permission === 'default';
  el.paletteNotify.hidden = !canAsk;
}

function openPalette() {
  if (!bridge || fatal !== '') return;
  paletteReturnFocus = document.activeElement;
  paletteMode = 'commands';
  palettePending = null;
  paletteSelected = 0;
  el.paletteQuery.value = '';
  syncNotifyButton();
  renderPalette();
  if (!el.palette.open) el.palette.showModal();
  el.paletteQuery.focus();
}

function closePalette() {
  if (el.palette.open) el.palette.close();
}

function paletteItems() {
  const query = el.paletteQuery.value.trim().toLowerCase();

  if (paletteMode === 'load') {
    const files = Array.isArray(state?.loadable) ? state.loadable : [];
    return files
      .filter((file) => !query || file.name.toLowerCase().includes(query) || file.about.toLowerCase().includes(query))
      .map((file) => ({ name: `@${file.name}`, about: file.about || 'Attach file to prompt', kind: 'load', value: file.name }));
  }

  if (paletteMode === 'recall') {
    const prompts = Array.isArray(state?.recall) ? state.recall : [];
    return prompts
      .filter((text) => !query || text.toLowerCase().includes(query))
      .map((text) => ({ name: text.slice(0, 80), about: 'Insert into draft', kind: 'recall', value: text }));
  }

  const commands = Array.isArray(state?.commands) ? state.commands : [];
  return commands
    .filter((cmd) => !query || cmd.name.toLowerCase().includes(query) || cmd.about.toLowerCase().includes(query))
    .map((cmd) => ({ name: cmd.name, about: cmd.about, argument: cmd.argument, kind: 'command' }));
}

function renderPalette() {
  if (palettePending !== null) {
    el.paletteQuery.hidden = true;
    el.paletteList.hidden = true;
    el.paletteForm.hidden = false;
    el.palettePrompt.textContent = palettePending.prompt;
    el.paletteInput.hidden = !palettePending.text;
    el.paletteInput.placeholder = palettePending.placeholder ?? '';
    el.paletteChoices.hidden = !palettePending.choices;
    el.paletteConfirm.textContent = palettePending.confirmLabel ?? 'Run';
    el.paletteConfirm.hidden = Boolean(palettePending.choices);

    el.paletteChoices.replaceChildren();
    if (palettePending.choices) {
      for (const choice of palettePending.choices) {
        const button = document.createElement('button');
        button.type = 'button';
        button.textContent = choice;
        button.addEventListener('click', () => {
          const run = palettePending.run;
          closePalette();
          run(choice);
        });
        el.paletteChoices.append(button);
      }
    }
    if (palettePending.text) el.paletteInput.focus();
    else if (palettePending.choices) el.paletteChoices.querySelector('button')?.focus();
    else if (palettePending.destructive) el.paletteBack.focus();
    else el.paletteConfirm.focus();
    return;
  }

  el.paletteForm.hidden = true;
  el.paletteQuery.hidden = false;
  el.paletteList.hidden = false;
  el.paletteList.replaceChildren();

  const items = paletteItems();
  if (paletteSelected >= items.length) paletteSelected = Math.max(0, items.length - 1);

  items.forEach((item, index) => {
    const li = document.createElement('li');
    const button = document.createElement('button');
    const nameSpan = document.createElement('span');
    const aboutSpan = document.createElement('span');

    button.type = 'button';
    button.className = 'palette-item';
    button.setAttribute('role', 'option');
    button.setAttribute('aria-selected', index === paletteSelected ? 'true' : 'false');
    nameSpan.className = 'palette-item-name';
    nameSpan.textContent = item.name;
    aboutSpan.className = 'palette-item-about';
    aboutSpan.textContent = item.about;
    button.append(nameSpan, aboutSpan);
    button.addEventListener('click', () => activatePaletteItem(item));
    li.append(button);
    el.paletteList.append(li);
    if (index === paletteSelected) button.scrollIntoView({ block: 'nearest' });
  });
}

function insertIntoDraft(text) {
  if (!state?.selected || el.draft.readOnly) return;
  const start = el.draft.selectionStart ?? el.draft.value.length;
  const end = el.draft.selectionEnd ?? el.draft.value.length;
  el.draft.value = el.draft.value.slice(0, start) + text + el.draft.value.slice(end);
  const pos = start + text.length;
  el.draft.setSelectionRange(pos, pos);
  updateDraft();
  el.draft.focus();
}

function activatePaletteItem(item) {
  if (item.kind === 'load') {
    closePalette();
    insertIntoDraft(`@${item.value} `);
    return;
  }
  if (item.kind === 'recall') {
    closePalette();
    insertIntoDraft(item.value);
    return;
  }

  const session = state?.selected ?? null;

  switch (item.name) {
    case 'stop':
      closePalette();
      stopRun();
      return;
    case 'continue':
      closePalette();
      continueTurn();
      return;
    case 'warm':
      closePalette();
      if (session) dispatch({ type: 'warm', session });
      return;
    case 'withdraw':
      closePalette();
      if (session) dispatch({ type: 'withdraw', session });
      return;
    case 'fork':
      closePalette();
      if (session) dispatch({ type: 'fork', session });
      return;
    case 'before':
      closePalette();
      dispatch({ type: 'before' });
      return;
    case 'archive':
      closePalette();
      if (session) dispatch({ type: 'archive', session });
      return;
    case 'zoom':
      closePalette();
      dispatch({ type: 'zoom', mode: 'next' });
      return;
    case 'sessions':
      closePalette();
      dispatch({ type: 'select', session: null });
      return;
    case 'new':
      closePalette();
      el.createPanel.open = true;
      readOpenProfiles();
      el.profile.focus();
      return;
    case 'load':
      if (!session) return closePalette();
      paletteMode = 'load';
      paletteSelected = 0;
      el.paletteQuery.value = '';
      dispatch({ type: 'loadable' });
      renderPalette();
      el.paletteQuery.focus();
      return;
    case 'recall':
      paletteMode = 'recall';
      paletteSelected = 0;
      el.paletteQuery.value = '';
      dispatch({ type: 'recall' });
      renderPalette();
      el.paletteQuery.focus();
      return;
    case 'review approval':
      closePalette();
      if (!el.approval.hidden) el.approval.focus();
      return;
    case 'search':
      closePalette();
      el.transcript.focus();
      return;
    case 'help':
      el.paletteQuery.value = '';
      renderPalette();
      return;
    case 'name':
      if (!session) return closePalette();
      el.paletteInput.value = '';
      palettePending = {
        prompt: 'Rename this session (leave empty to clear):',
        text: true,
        placeholder: 'Session name',
        confirmLabel: 'Save',
        run: (value) => dispatch({ type: 'set', session, name: value }),
      };
      renderPalette();
      return;
    case 'compact':
      if (!session) return closePalette();
      el.paletteInput.value = '';
      palettePending = {
        prompt: 'Compact context (optional focus):',
        text: true,
        placeholder: 'Focus (optional)',
        confirmLabel: 'Compact',
        run: (value) => dispatch({ type: 'compact', session, focus: value || null }),
      };
      renderPalette();
      return;
    case 'effort':
      if (!session) return closePalette();
      palettePending = {
        prompt: 'Choose reasoning effort:',
        choices: EFFORT_CHOICES,
        run: (effort) => dispatch({ type: 'set', session, effort }),
      };
      renderPalette();
      return;
    case 'profile':
      if (!session) return closePalette();
      if (Array.isArray(state?.profiles) && state.profiles.length > 0) {
        palettePending = {
          kind: 'profile',
          prompt: 'Switch session profile:',
          choices: state.profiles,
          run: (profile) => dispatch({ type: 'set', session, profile }),
        };
      } else {
        el.paletteInput.value = '';
        dispatch({ type: 'profiles' });
        palettePending = {
          kind: 'profile',
          prompt: 'Switch session profile:',
          text: true,
          placeholder: 'Profile name',
          confirmLabel: 'Switch',
          run: (profile) => dispatch({ type: 'set', session, profile }),
        };
      }
      renderPalette();
      return;
    case 'rewind':
      if (!session) return closePalette();
      el.paletteInput.value = '';
      palettePending = {
        prompt: 'Rewind context to record number (confirming discards later turns from context):',
        text: true,
        placeholder: 'Record sequence number',
        confirmLabel: 'Confirm rewind',
        run: (to) => {
          if (to.trim() !== '') dispatch({ type: 'rewind', session, to: to.trim() });
        },
      };
      renderPalette();
      return;
    case 'delete':
      if (!session) return closePalette();
      palettePending = {
        prompt: `Delete session ${session} and all of its files? This cannot be undone.`,
        text: false,
        destructive: true,
        confirmLabel: 'Delete session',
        run: () => dispatch({ type: 'delete', session }),
      };
      renderPalette();
      return;
    default:
      closePalette();
  }
}

el.paletteOpen.addEventListener('click', () => openPalette());
el.paletteClose.addEventListener('click', () => closePalette());
el.palette.addEventListener('close', () => {
  palettePending = null;
  paletteMode = 'commands';
  const back = paletteReturnFocus;
  paletteReturnFocus = null;
  if (back && typeof back.focus === 'function' && document.contains(back)) back.focus();
});
el.paletteNotify.addEventListener('click', async () => {
  if (typeof Notification === 'undefined') return;
  try {
    await Notification.requestPermission();
  } finally {
    syncNotifyButton();
  }
});

el.paletteQuery.addEventListener('input', () => {
  paletteSelected = 0;
  renderPalette();
});

el.paletteQuery.addEventListener('keydown', (event) => {
  const items = paletteItems();
  if (event.key === 'ArrowDown') {
    event.preventDefault();
    if (items.length > 0) {
      paletteSelected = (paletteSelected + 1) % items.length;
      renderPalette();
    }
  } else if (event.key === 'ArrowUp') {
    event.preventDefault();
    if (items.length > 0) {
      paletteSelected = (paletteSelected + items.length - 1) % items.length;
      renderPalette();
    }
  } else if (event.key === 'Enter') {
    event.preventDefault();
    const chosen = items[paletteSelected];
    if (chosen) activatePaletteItem(chosen);
  }
});

el.paletteBack.addEventListener('click', () => {
  palettePending = null;
  paletteMode = 'commands';
  renderPalette();
  el.paletteQuery.focus();
});

el.paletteForm.addEventListener('submit', (event) => {
  event.preventDefault();
  if (!palettePending) return;
  const run = palettePending.run;
  const value = el.paletteInput.value;
  closePalette();
  run(value);
});

document.addEventListener('keydown', (event) => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    if (el.palette.open) closePalette();
    else openPalette();
  }
});

// --- the start: the module, then the stream

async function boot() {
  schedule();

  let opened;

  try {
    opened = await Bridge.open(new URL('web.wasm', document.baseURI));
  } catch (error) {
    fail(error);

    return;
  }

  bridge = opened;
  el.draft.maxLength = bridge.draftLimit;
  el.approvalNote.maxLength = bridge.draftLimit;
  loadDrafts(bridge.draftLimit);

  transport = new Transport({
    base: new URL('./', document.baseURI),
    lineLimit: bridge.limit,
    fetch: (input, init) => globalThis.fetch(input, init),
    hooks: {
      onAttempt: ({ attempt }) => {
        if (attempt === 0) flashStatus(null);
        else flashStatus(`Reconnecting (${attempt}/${RETRY_LIMIT})…`);
      },
      onWaiting: ({ retry, delay }) => flashStatus(`Reconnecting in ${Math.round(delay / 1000)} s (${retry}/${RETRY_LIMIT}).`),
      onExhausted: () => flashStatus('The daemon cannot be reached. Reconnect when its carrier is back.'),
      onHeaders: ({ generation }) => {
        if (generation === connectedGeneration) return;

        connectedGeneration = generation;
        flashStatus(null);
        dispatch({
          type: 'connect',
          client: clientId,
          utc_offset_seconds: -new Date().getTimezoneOffset() * 60 || 0,
          wall_ms: Date.now(),
        });
      },
      onLine: (bytes) => feedLine(bytes),
      onLost: ({ kind, detail }) => {
        connectedGeneration = -1;
        answering = null;
        dispatch({ type: 'lost' });
        flashStatus(lossSentence(kind, detail));
        schedule();
      },
      onUndeliverable: ({ lines }) => flashStatus(`${lines} line${lines === 1 ? '' : 's'} could not be sent: the stream is not open.`),
    },
  });

  transport.start();
  schedule();
}

function byId(id) {
  const node = document.getElementById(id);

  if (!node) throw new Error(`no #${id} in the page`);

  return node;
}

boot();
