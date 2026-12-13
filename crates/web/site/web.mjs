// Lever Harness web client spine: connects Wasm coordinator, Transport, and focused DOM views.

import { Transport, RETRY_LIMIT, randomHex } from './transport.mjs';
import { Link } from './link.mjs';
import { ReachView } from './views/reach.mjs';
import { Objects, objectPath } from './objects.mjs';
import { Bridge } from './bridge.mjs';
import { Slot } from './notice.mjs';
import { Visits, NEW_SESSION, giveBack, makeOpening } from './drafts.mjs';
import { SidebarView, NARROW, neighbor, setText, PANE_MIN, RAIL_DEFAULT, RAIL_MAX } from './views/sidebar.mjs';
import { TranscriptView } from './views/transcript.mjs';
import { ComposerView } from './views/composer.mjs';
import { PaletteView } from './views/palette.mjs';
import { PrefsView } from './views/prefs.mjs';
import { DEVICE_SCHEMA, isDevice, readDevice, writeDevice } from './device.mjs';
import { StatsView, statsAnswer } from './views/stats.mjs';

const THEME_KEY = 'lh.theme.v1';
const GROUND_KEY = 'lh.ground.v1';
const LAYOUT_KEY = 'lh.layout.v1';
const RAIL_KEY = 'lh.rail.v1';
const SIGHT_FLOOR_MS = 200;
const SIGHT_CEILING_MS = 1000;
/** The longest a page waits to look again at an instant the coordinator
 * names: a timer counts milliseconds in a signed 32-bit word, and nothing
 * about a countdown or a window is worth trusting that far ahead. */
const DUE_STEP_MS = 6 * 60 * 60 * 1000;
const FLASH_MS = 12_000;
const NO_SIGHT = '!';

/** The most raw bytes of one file a prompt carries (`UPLOAD_LIMIT`). */
const UPLOAD_MAX = 8 * 1024 * 1024;
// The most files one prompt carries (`lh_core::media::FILES_LIMIT`).
const FILES_MOST = 16;

/** How long a swipe's session is the only one a swipe may reach for. */
const SWIPE_LAND_MS = 1500;

const CONNECTION_WORDS = {
  offline: 'offline',
  connecting: 'connecting',
  online: '',
  incompatible: 'version mismatch',
};

function byId(id) {
  const node = document.getElementById(id);

  if (!node) throw new Error(`no #${id} in the page`);

  return node;
}

function makeClientId() {
  const hex = randomHex(16);

  return /^0+$/.test(hex) ? '0000000000000001' : hex;
}

let malformedLink = false;

function hashSession() {
  const raw = location.hash.replace(/^#/, '');

  if (!raw) return null;

  try {
    return decodeURIComponent(raw);
  } catch {
    malformedLink = true;
    return null;
  }
}

function syncHash(selected) {
  const next = selected ? `#${encodeURIComponent(selected)}` : '';

  if (location.hash !== next) {
    history.replaceState(null, '', next || location.pathname + location.search);
  }
}

const LOSS_WORDS = {
  status: 'connection lost',
  gone: 'connection lost',
  closed: 'connection lost',
  write: 'connection lost',
  silent: 'connection timed out',
  handshake: 'connection timed out',
  oversize: 'line exceeded protocol limit',
  overflow: 'line exceeded protocol limit',
  truncated: 'stream cut short',
  malformed: 'stream not understood',
};

/** What a loss says to the person: the raw detail stays in `#transport`'s title. */
function lossSentence(kind) {
  return LOSS_WORDS[kind] ?? 'connection lost';
}

const dom = {
  app: byId('app'),
  sidebarHome: byId('sidebar-home'),
  sidebarCommands: byId('sidebar-commands'),
  sidebarPrefs: byId('sidebar-prefs'),
  prefsOpen: byId('prefs-open'),
  prefs: byId('prefs'),
  prefsBody: byId('prefs-body'),
  sidebarFold: byId('sidebar-fold'),
  newSessionOpen: byId('new-session-open'),
  newWord: byId('new-session-word'),
  roster: byId('roster'),
  recovery: byId('recovery'),
  recoveryItems: byId('recovery-items'),
  unfold: byId('unfold'),
  unfoldAsks: byId('unfold-asks'),
  newSessionCorner: byId('new-session-corner'),
  chatCommands: byId('chat-commands'),
  railStrip: byId('rail-strip'),
  viewportWrap: byId('viewport-wrap'),
  transcript: byId('transcript'),
  windowHead: byId('window-head'),
  earlier: byId('earlier-sentinel'),
  partial: byId('partial-note'),
  blocks: byId('blocks'),
  fault: byId('fault'),
  turnSpine: byId('turn-spine'),
  swipePeek: byId('swipe-peek'),
  swipeName: byId('swipe-name'),
  swipeAbout: byId('swipe-about'),
  latest: byId('latest'),
  pane: byId('conversation-pane'),
  dock: byId('dock'),
  composerShell: byId('composer-shell'),
  draftView: byId('draft-view'),
  pending: byId('pending'),
  pendingText: byId('pending-text'),
  pendingNote: byId('pending-note'),
  retry: byId('retry'),
  approval: byId('approval'),
  approvalTitle: byId('approval-title'),
  approvalWhy: byId('approval-why'),
  approvalArguments: byId('approval-arguments'),
  approvalLoads: byId('approval-loads'),
  attachments: byId('attachments'),
  mentionList: byId('mention-list'),
  composer: byId('composer'),
  draft: byId('draft'),
  toolbarLeft: byId('toolbar-left'),
  attachBtn: byId('attach-btn'),
  fileUpload: byId('file-upload'),
  settingsChip: byId('settings-chip'),
  chipProfile: byId('chip-profile'),
  chipEffort: byId('chip-effort'),
  context: byId('context'),
  limits: byId('limits'),
  approvalQueue: byId('approval-queue'),
  approvalPrev: byId('approval-prev'),
  approvalMeta: byId('approval-meta'),
  approvalNext: byId('approval-next'),
  connection: byId('connection'),
  notice: byId('notice'),
  transport: byId('transport'),
  phase: byId('phase'),
  reconnect: byId('reconnect'),
  navConnection: byId('nav-connection'),
  navReconnect: byId('nav-reconnect'),
  steer: byId('steer'),
  stop: byId('stop'),
  send: byId('send'),
  approvalDeny: byId('approval-deny'),
  approvalAllow: byId('approval-allow'),
  palette: byId('palette'),
  paletteList: byId('palette-list'),
  paletteHeading: byId('palette-heading'),
  paletteQuery: byId('palette-query'),
  paletteKept: byId('palette-kept'),
  paletteClose: byId('palette-close'),
  back: byId('back'),
  navAsks: byId('nav-asks'),
  navCommands: byId('nav-commands'),
  reach: byId('reach'),
  reachAddress: byId('reach-address'),
  reachSaid: byId('reach-said'),
  reachSaved: byId('reach-saved'),
  reachBack: byId('reach-back'),
};

const clientId = makeClientId();
// Where the page talks to, before anything talks: an app's own bundle names
// its server in the address bar, and a page a server served is its own.
const link = Link.boot();
const objects = new Objects({ request: link.request.bind(link), url: (path) => link.url(path) });
const visits = new Visits(link.newDraftKey(location.pathname));
const noticeSlot = new Slot();

let bridge = null;
let transport = null;
let state = null;
let fatal = '';
let flash = '';
let flashDetail = '';
let flashTone = '';
let flashTimer = 0;
let connectedGeneration = -1;
let sightKey = NO_SIGHT;
let seenTimer = 0;
let retryAnchor = null;
let retryTimer = 0;
let dueTimer = 0;
let noticeTimer = 0;
let saveDraftTimer = 0;
let draftSaveFailed = false;
/** How long after the last edit what is typed is the owner's: the most a page
 * that goes can lose. A session left, a page hidden and a prompt sent save at
 * once. A tab closed while the connection stalls can still lose the last edit
 * typed inside this window: the page holds it and the owner does not have it
 * yet, and a page that is gone cannot hand it over. */
const DRAFT_SAVE_MS = 300;
/** How long a save the owner refused waits before it is tried again, and how
 * many times it is tried: twice as long each time, so a page is not asking a
 * thousand times a second for what the owner will not take. The view holds
 * the same bound, in its own hand. */
const DRAFT_BACKOFF_MS = 1000;
const DRAFT_TRIES = 5;
let frame = 0;
let wantedSession = hashSession();
// A roster entry being taken back by the head's own control: the popstate that
// restores it must not save the pane it is restoring into, and a second press
// before it lands must not take a second entry with it.
let leavingRoster = false;
// The session the draft written with none selected is going to: null, or
// `{ phase: 'making' }` while the owner makes it, then `{ phase: 'made',
// session }` until it can take the draft. Its first send makes it.
let opening = null;
// Files picked with no session selected, `{ id, file }`: shown in the
// composer, and sent up once the first send has made the session.
let heldFiles = [];
let heldCount = 0;
// A resize asked for the tail: the next draw re-anchors it (M3).
let reflowTail = false;

function noteDraftSave(result) {
  if (result.ok || draftSaveFailed) return;

  draftSaveFailed = true;
  flashProblem('Drafts not saved: storage full.');
}

/**
 * What is typed in `session` is the owner's, beside that session's log: the
 * page holds it only until it is saved, and a save of what is already there,
 * or of what is already on its way, is no line at all. A save is written from
 * the revision of the draft the page knows: the owner takes it only from the
 * one it holds, and answers a save from another with that draft, which is
 * joined with this page's rather than written over it.
 */
function saveDraft(session, entry) {
  if (!session || !entry) return;
  // What is typed is new words: a draft the owner refused as often as a page
  // tries is asked again for what has not changed, and for this only.
  if (entry.tried !== entry.draft) {
    entry.tried = entry.draft;
    entry.tries = 0;
  }
  if (entry.draft === entry.saved || entry.draft === entry.sent) return;
  if (entry.tries >= DRAFT_TRIES) return;
  if (state?.connection !== 'online') return;

  entry.sent = entry.draft;
  dispatch({ type: 'draft', session, text: entry.draft, caret: entry.end, from: entry.revision });
}

/** Every draft typed and not saved yet is the owner's, except the one with
 * no session at all, which is the page's alone and kept in storage. */
function flushDraftSave() {
  if (saveDraftTimer) {
    clearTimeout(saveDraftTimer);
    saveDraftTimer = 0;
  }
  if (state?.selected) saveDraft(state.selected, visits.get(state.selected));

  // The new session's draft has no session to be kept in, so it is kept here,
  // and the last document's is read back when the next one starts.
  scheduleNewDraftSave();
}

/**
 * A prompt given back to `session` by a refusal, a withdrawal or a rewind: in
 * an empty draft it is the draft, and where something is written it follows a
 * blank line below, as one step of the field's own undo. It says what it did
 * where it did not simply become the draft.
 */
function putBack(session, text, why, recalled) {
  if (!text) return;

  const entry = visits.touch(session);
  const put = giveBack(entry.draft, text, why, recalled);

  // Nowhere to put it: recall has it, and what is written stays as it is.
  if (put === null) {
    if (session === state?.selected) flashStatus('the prompt is in recall');
    return;
  }

  entry.draft = put.draft;
  entry.start = put.draft.length;
  entry.end = put.draft.length;
  if (session === state?.selected) {
    composerView.setDraftText(put.draft, put.end, put.end);
    if (put.added) flashStatus(`${why}: added after the draft`);
  }
  scheduleDraftSave();
}

function scheduleDraftSave() {
  clearTimeout(saveDraftTimer);
  saveDraftTimer = setTimeout(() => {
    saveDraftTimer = 0;
    if (state?.selected) saveDraft(state.selected, visits.get(state.selected));
  }, DRAFT_SAVE_MS);
}

/**
 * The draft the owner holds, as another connection saved it: the page takes
 * it only where what is written here is still what it last knew the owner
 * held — a draft it went on from is followed, and nothing of this page's is
 * replaced under the person. It says so where it cannot take it, and says
 * where the text it held went where the owner took it to recall.
 */
function adoptDraft(draft) {
  const entry = visits.touch(draft.session);

  if (entry.draft !== entry.saved) {
    flashStatus('draft also changed elsewhere');
    return;
  }

  // The owner does not drop what a person typed to make room for another:
  // a draft that says nothing of what was held was kept in recall first.
  const replaced = entry.saved.trim() !== '' && !draft.text.includes(entry.saved);

  entry.draft = draft.text;
  entry.saved = draft.text;
  entry.sent = null;
  entry.tries = 0;
  entry.revision = draft.revision;
  entry.start = draft.caret;
  entry.end = draft.caret;
  if (state?.selected === draft.session) {
    composerView.setDraftText(draft.text, draft.caret, draft.caret);
  }
  if (replaced) flashStatus('draft changed elsewhere; the previous one is in recall');
  schedule();
}

/**
 * What the owner holds, as this page's own save came back: the save is kept
 * at the revision it was given, and what is typed since goes from there.
 */
function ownDraft(draft) {
  const entry = visits.touch(draft.session);

  entry.saved = draft.text;
  entry.sent = null;
  entry.tries = 0;
  entry.tried = draft.text;
  entry.revision = draft.revision;
  if (entry.draft !== entry.saved && draft.session === state?.selected) {
    scheduleDraftSave();
  }
}

/**
 * The owner holds another draft than the one saved from: nothing was
 * replaced, and the two are joined here, the owner's first, a blank line
 * between — what neither could replace is not lost by either. The join is the
 * draft's now, and is saved again from the revision the owner named.
 */
function joinDraft(conflict) {
  const entry = visits.touch(conflict.session);
  const held = conflict.text;
  const mine = entry.draft;
  entry.sent = null;
  entry.revision = conflict.revision;

  // The owner's draft says nothing, or is part of what is written here: what
  // is written stands, and is saved from the revision named. The same text on
  // both sides is nothing to save at all.
  if (held.trim() === '' || mine.startsWith(held)) {
    entry.saved = held;
    if (mine === held) {
      entry.saved = mine;
    } else {
      scheduleDraftSave();
    }
    return;
  }

  // What is written here is already in the owner's draft: there is nothing
  // of this page's to add, and the owner's is taken whole, caret and all.
  if (held.includes(mine)) {
    entry.draft = held;
    entry.saved = held;
    entry.start = conflict.caret;
    entry.end = conflict.caret;
    if (state?.selected === conflict.session) {
      composerView.setDraftText(held, conflict.caret, conflict.caret);
    }
    return;
  }

  // Neither says the other: both are kept, the owner's first, with the caret
  // where it was in what the person wrote.
  const next = `${held}\n\n${mine}`;
  const caret = held.length + 2 + entry.start;

  entry.draft = next;
  entry.saved = held;
  entry.start = caret;
  entry.end = caret;
  if (state?.selected === conflict.session) {
    composerView.setDraftText(next, caret, caret);
    flashStatus('draft changed elsewhere: both are kept');
  }
  scheduleDraftSave();
}

/**
 * A save the owner did not keep: what is typed is the person's still, and it
 * goes again once this page has heard why.
 */
function retryDraft(failed) {
  const entry = visits.get(failed);

  if (!entry) return;

  entry.sent = null;
  if (entry.tried !== entry.draft) {
    entry.tried = entry.draft;
    entry.tries = 0;
  }
  entry.tries += 1;

  // Further apart each time, and given up on: what the owner keeps refusing
  // is said to be here alone rather than asked again for ever. The next key
  // typed is a new save, and a connection come back is a new try.
  if (entry.tries >= DRAFT_TRIES) {
    flashProblem('draft not saved: the draft is kept only here');
    return;
  }
  if (failed !== state?.selected) return;

  clearTimeout(saveDraftTimer);
  saveDraftTimer = setTimeout(() => {
    saveDraftTimer = 0;
    if (state?.selected) saveDraft(state.selected, visits.get(state.selected));
  }, DRAFT_BACKOFF_MS << (entry.tries - 1));
}

let newDraftTimer = 0;

/** The new session's draft, which only this page keeps, is written once the
 * person stops: storage is asked nothing on every key. */
function scheduleNewDraftSave() {
  clearTimeout(newDraftTimer);
  newDraftTimer = setTimeout(() => {
    newDraftTimer = 0;
    noteDraftSave(visits.save());
  }, DRAFT_SAVE_MS);
}

/**
 * Hands `text` to the clipboard where the page may write to it, and to a
 * selection the person can copy otherwise. The result is what happened, so a
 * control never claims a copy that did not occur.
 */
async function copyText(text, fallbackNode) {
  if (!text) return false;

  try {
    await navigator.clipboard.writeText(text);
    const lines = text.split('\n').length;

    flashStatus(lines > 1 ? `copied ${lines} lines` : `copied ${[...text].length} chars`);
    return 'copied';
  } catch {
    if (fallbackNode && fallbackNode.isConnected) {
      try {
        const range = document.createRange();
        const selection = document.getSelection();

        range.selectNodeContents(fallbackNode);
        selection?.removeAllRanges();
        selection?.addRange(range);
        flashProblem('The text is selected: copy it with your device.');
        return 'selected';
      } catch {
        // A restricted context may refuse the selection too.
      }
    }

    flashProblem('clipboard unavailable');
    return false;
  }
}

/**
 * Saves a stored file of the session shown under its own name. An image the
 * page drew is the address it already holds; any other file is fetched for
 * this save alone, so a large one is not kept after it.
 */
async function saveFile(file) {
  const session = state?.selected;

  if (!session) return;

  let address = null;
  let held = false;

  try {
    if (objects.held.has(`${session}/${file.sha256}`)) {
      address = await objects.address(session, file.sha256);
      held = true;
    } else {
      const response = await link.request(link.url(objectPath(session, file.sha256)));

      if (response.ok) address = URL.createObjectURL(await response.blob());
    }
  } catch {
    address = null;
  }

  if (address === null) {
    flashProblem(`could not fetch ${file.name}`);
    return;
  }

  const anchor = document.createElement('a');

  anchor.href = address;
  anchor.download = file.name;
  anchor.hidden = true;
  document.body.append(anchor);
  anchor.click();
  anchor.remove();

  // The browser reads the address after the click returns: it is let go a
  // while later, not at once.
  if (!held) setTimeout(() => URL.revokeObjectURL(address), 60_000);
}

/**
 * What the server says the page's settings are: its schema, the values in
 * force, and the writing of them a change is made against. Null until it has
 * answered, and after an answer that was not one.
 */
let preferences = null;

/** The theme chosen: `light` or `dark` always, or `system` to follow it. */
function themeNow() {
  const theme = document.documentElement.dataset.theme;

  return theme === 'light' || theme === 'dark' ? theme : 'system';
}

/** The ground each theme paints, for the browser chrome, which reads no CSS. */
const THEME_GROUND = { dark: '#000000', light: '#ffffff' };

/**
 * The `theme-color` metas name the ground the page is drawn on: a theme
 * chosen in the palette wins over the scheme the metas carry.
 */
function syncThemeColor() {
  const mode = themeNow();

  for (const meta of document.querySelectorAll('meta[name="theme-color"]')) {
    const scheme = mode === 'system' ? (meta.media.includes('dark') ? 'dark' : 'light') : mode;

    meta.content = THEME_GROUND[scheme];
  }
}

/** What this device keeps of the page: read once here, and again from what
 *  each write leaves (`device.mjs`). */
let device = readDevice(storage());

/** The page's storage, or one that keeps nothing where the page may not keep
 *  anything: a device setting then holds for as long as the page is open. */
function storage() {
  try {
    return window.localStorage;
  } catch {
    return { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  }
}

/**
 * Every setting the page has, in the one shape the server states its own: the
 * server's (the same on every device of it) and this device's own. What the
 * server has not said yet is not listed; the device's always are.
 */
function settings() {
  return {
    schema: [...(preferences?.schema ?? []), ...DEVICE_SCHEMA],
    values: { ...(preferences?.values ?? {}), ...asked, ...device },
  };
}

/**
 * One setting, drawn on the page as it stands: the theme, the ground, the
 * frame, the name a row is listed by, the column and the motion. Nothing here
 * is written down. A value that is the default is drawn by taking the
 * attribute away.
 */
function drawPreference(key, value) {
  const root = document.documentElement;

  if (key === 'theme') {
    if (value === 'light' || value === 'dark') root.dataset.theme = value;
    else delete root.dataset.theme;
    syncThemeColor();
  } else if (key === 'ground') {
    // A host that made its window see-through asked for the clear ground
    // before any of this page ran (`theme.js`): its word stands over the
    // server's, which cannot know the window it is drawn in.
    if (value === 'clear' || root.dataset.hostGround === 'clear') root.dataset.ground = 'clear';
    else delete root.dataset.ground;
  } else if (key === 'layout') {
    if (value === 'bento') root.dataset.layout = 'bento';
    else delete root.dataset.layout;
    // The frame decides how much of the window stands between the two panes, so
    // it decides the rail's ceiling with it: the separator is drawn again at the
    // width this frame allows, and the person's own width stands underneath.
    if (sidebarView.dom.railStrip.checkVisibility()) sidebarView.drawRail();
  } else if (key === 'title') {
    sidebarView.setTitleMode(value);
  } else if (key === 'column') {
    if (value === 'wide') root.dataset.column = 'wide';
    else delete root.dataset.column;
  } else if (key === 'motion') {
    if (value === 'reduced') root.dataset.reduceMotion = '';
    else delete root.dataset.reduceMotion;
  }
}

/** Where this device keeps a copy of the server's settings, for the frame
 *  before the server answers: `theme.js` reads the same keys before the first
 *  paint. */
const CACHED = { theme: THEME_KEY, ground: GROUND_KEY, layout: LAYOUT_KEY };

/**
 * Sets one of the server's settings and keeps it as this device's copy: the
 * setting is the server's to state and the page's to paint before it has an
 * answer, and a cache is what that takes. Nothing here tells the server.
 */
function applyPreference(key, value) {
  drawPreference(key, value);

  try {
    if (key === 'theme') {
      if (value === 'light' || value === 'dark') localStorage.setItem(THEME_KEY, value);
      else localStorage.removeItem(THEME_KEY);
    } else if (value === (key === 'ground' ? 'clear' : 'bento')) {
      localStorage.setItem(CACHED[key], value);
    } else {
      localStorage.removeItem(CACHED[key]);
    }
  } catch {
    // A device that keeps nothing is drawn as the server says, for as long as
    // it is open: the choice itself is not lost, since the server has it.
  }
}

/**
 * Reads or writes the server's page settings, returning the parsed document or
 * null when the server did not answer.
 */
async function requestPreferences(init = {}) {
  try {
    const response = await link.request(link.url('api/preferences'), {
      cache: 'no-store',
      credentials: 'same-origin',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
      ...init,
      headers: { accept: 'application/json', ...init.headers },
    });

    return response.ok ? await response.json() : null;
  } catch {
    return null;
  }
}

const PREF_DEFAULTS = { theme: 'system', ground: 'solid', layout: 'compact', title: 'name' };

function syncPreferences(values, persist) {
  for (const [key, fallback] of Object.entries(PREF_DEFAULTS)) {
    const value = values[key] ?? fallback;

    if (persist && key in CACHED) applyPreference(key, value);
    else drawPreference(key, value);
  }
}

/**
 * The settings as the server has them, drawn: the theme, the ground and the
 * frame on the root, and the title mode in the list. The server's answer wins
 * over this device's copy, which is only what the page is painted with before
 * it comes.
 */
function applyPreferences(answer) {
  preferences = answer;
  if (answer) syncPreferences(answer.values ?? {}, true);
  prefsView.refresh();
}

/**
 * The value the server has, drawn again: a write that was refused leaves the
 * page saying what the server says rather than what was asked for.
 */
function revertPreferences() {
  syncPreferences(preferences?.values ?? {}, false);
  prefsView.refresh();
}

/** One setting changed, as the server then has it: null where it refused. */
function writePreference(key, value) {
  return requestPreferences({
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ rev: preferences?.rev ?? 0, set: { [key]: value } }),
  });
}

/**
 * Changes one setting. A device's own is kept here and drawn at once. A
 * server's is drawn at once too — the person's hand is on it — and then drawn
 * as the server says it is after the write: a change the server did not take
 * says so, and the page goes back to the setting it had.
 */
function changePreference(key, value) {
  if (isDevice(key)) {
    changeDevice(key, value);
    return;
  }

  asked = { ...asked, [key]: value };
  writesLeft += 1;
  drawPreference(key, value);
  prefsView.refresh();

  // One write at a time, each against the revision the one before it left:
  // two presses in a row would otherwise both name the same revision, and the
  // server refuses the second as a conflict with the first.
  preferenceWrites = preferenceWrites.then(() => sendPreference(key, value));
}

/** The writes in flight, in the order they were asked for, and how many. */
let preferenceWrites = Promise.resolve();
let writesLeft = 0;

/** What the person chose that the server has not answered yet: drawn over
 *  the server's values until the last write in flight is answered. */
let asked = {};

async function sendPreference(key, value) {
  const saved = await writePreference(key, value);

  writesLeft -= 1;

  if (saved === null) {
    const { [key]: _, ...rest } = asked;

    asked = rest;
    flashProblem('the setting was not saved', 'the server did not take it');
  } else {
    // The revision moves on with every answer, so the next write names it.
    preferences = saved;
  }

  // An answer while a later write waits would draw a value the person has
  // already passed: only the last one draws what the server has.
  if (writesLeft > 0) return;

  // Where the server never said what it keeps, the page goes back to what it
  // drew before any of this was asked.
  asked = {};
  if (preferences) applyPreferences(preferences);
  else revertPreferences();
  schedule();
}

/** One of this device's settings, kept and drawn; a write storage refused is
 *  said, and the value holds for this page alone. */
function changeDevice(key, value) {
  try {
    device = writeDevice(storage(), key, value);
  } catch (error) {
    device = { ...device, [key]: value };
    flashProblem('the setting holds for this page only', error instanceof Error ? error.message : String(error));
  }

  drawPreference(key, value);
  if (key === 'notify' && value === 'on') askToNotify();
  prefsView.refresh();
  schedule();
}

/** Whether the system may be told a session wants the person, now. */
function notifies() {
  return device.notify === 'on' && typeof Notification !== 'undefined' && Notification.permission === 'granted';
}

/** Asks the browser once, where it has not been asked: the person's press is
 *  the gesture a browser wants before it asks them. */
function askToNotify() {
  if (typeof Notification === 'undefined' || Notification.permission !== 'default') return;

  void Notification.requestPermission().then((answer) => {
    if (answer !== 'granted') flashProblem('notifications not allowed', 'the browser was asked and said no');
    prefsView.refresh();
  });
}

/**
 * What stands between a preference and its effect, said under the panel's
 * rows: only where something does.
 */
function prefsNotes() {
  const notes = [];

  if (preferences === null) notes.push({ text: 'The server did not say what it keeps: only this device’s settings are here.' });

  if (device.notify === 'on') {
    if (typeof Notification === 'undefined') notes.push({ text: 'This browser shows no notifications.' });
    else if (Notification.permission === 'denied') notes.push({ text: 'The browser blocks notifications for this page.' });
    else if (Notification.permission === 'default') {
      notes.push({ text: 'Notifications wait for the browser’s permission.', label: 'ask', act: askToNotify });
    }
  }

  return notes;
}

/** What `setRailWidth` writes, and the only thing read back as a width: `Number`
    would take `0x10c`, `460px` or ` 460 ` for one too, and none of them came
    from here. */
const RAIL_SAVED = /^[0-9]+$/;

/**
 * The width the person left the rail at. Storage restricted, nothing saved, or
 * a value that is not a plain whole number of pixels within the rail's bounds
 * all mean the same thing: the page opens on the width the sheet declares.
 */
function savedRailWidth() {
  let saved = '';

  try {
    saved = localStorage.getItem(RAIL_KEY) ?? '';
  } catch {
    return RAIL_DEFAULT;
  }

  if (!RAIL_SAVED.test(saved)) return RAIL_DEFAULT;

  const px = Number(saved);

  return px >= PANE_MIN && px <= RAIL_MAX ? px : RAIL_DEFAULT;
}

function setRailWidth(px) {
  try {
    localStorage.setItem(RAIL_KEY, String(px));
  } catch {
    flashProblem('The rail width holds for this page only: storage is restricted.');
  }
}

const sidebarView = new SidebarView(dom, {
  onSelect: (id) => selectSession(id),
  onNewSession: () => startNewSession(),
  onHome: () => returnToConversation(),
  onRailWidth: (px) => setRailWidth(px),
  onBack: () => {
    // `display: none` resets scrollTop: keep the reading position first.
    snapshotCurrentSession();
    if (state?.selected && location.hash) {
      history.pushState({ view: 'roster' }, '', location.pathname + location.search);
    }
    sidebarView.showRoster(true);
    // The view switch hides the transcript and rewrites `#recovery`: draw now.
    schedule();
  },
  onCopyText: (text, node, button) => {
    void copyText(text, node).then((result) => {
      if (!button || (result !== 'copied' && result !== 'selected')) return;
      const prev = button.textContent;

      button.textContent = result;
      setTimeout(() => {
        button.textContent = prev;
      }, 1100);
    });
  },
  onDiscardHeld: (item) => {
    // A prompt whose session left the list, and whether it arrived is not
    // this page's to say: the person has its text, and puts it away.
    if (item.kind === 'recovered') dispatch({ type: 'dismiss_recovered' });
    schedule();
  },
});

// The rail opens at the width saved for it. The width lives in the sheet until
// this runs, so the page may paint one frame of the default 264px: reading it
// from a blocking script would mean a second script in the head, and the page's
// CSP and its asset test pin what is already there.
sidebarView.applyRail(savedRailWidth());

const transcriptView = new TranscriptView(dom, {
  onEarlier: () => {
    if (state?.selected && state.earlier_ready) {
      dispatch({ type: 'earlier', session: state.selected });
    }
  },
  onScroll: () => {
    syncSight(false);
    snapshotCurrentSession();
  },
  onCopyText: (text, node) => copyText(text, node),
  fileAddress: (sha256) => {
    if (!state?.selected || objects === null) return null;
    return objects.address(state.selected, sha256);
  },
  onSaveFile: (file) => void saveFile(file),
  onRewindBlock: (block) => {
    if (!state?.selected) return;
    dispatch({ type: 'rewind', session: state.selected, block });
  },
  onNeedRedraw: () => schedule(),
  onLatest: () => {
    if (state?.question) dom.approval.focus({ preventScroll: true });
  },
  // Landing on a session that is asking selects and stops: the approval is the
  // person's to answer, never a control a gesture presses for them.
  onSwipeSelect: (id) => selectBySwipe(id),
});

const composerView = new ComposerView(dom, {
  onDraftChange: (text, start, end) => {
    const entry = visits.touch(state?.selected ?? NEW_SESSION);

    entry.draft = text;
    entry.start = start;
    entry.end = end;
    scheduleDraftSave();
  },
  onSend: (text) => {
    if (!state?.selected) {
      // The first send of a new session makes it; the draft goes once it is there.
      if (opening !== null) return;
      opening = { phase: 'making' };
      dispatch({ type: 'create' });
      return;
    }

    const target = state.selected;

    dispatch({ type: 'send', session: target, text }, { session: target, text });
  },
  onAnswer: (session, token, allow, note) => {
    dispatch({ type: 'answer', session, token, allow, note });
  },
  onReview: (way, token) => {
    if (!state?.selected) return;
    dispatch({ type: 'review', session: state.selected, token, way });
  },
  onSteer: () => {
    if (!state?.selected) return;
    dispatch({ type: 'steer', session: state.selected });
  },
  onMention: (name) => dispatch({ type: 'run', name: 'load', arg: name }),
  onStop: () => {
    if (state?.selected && state.stop_token) {
      dispatch({ type: 'stop', session: state.selected, token: state.stop_token });
    }
  },
  onRetryPrompt: () => dispatch({ type: 'retry_prompt' }),
  onSettings: () => paletteView.openSettings(),
  onFiles: (files) => void onUploadFiles(files),
  onDetach: (id, slot) => {
    if (!state?.selected) {
      heldFiles = heldFiles.filter((held) => held.id !== id);
      schedule();
      return;
    }
    dispatch({ type: 'detach', session: state.selected, id, ...(slot !== undefined ? { slot } : {}) });
  },
  onRecall: () => dispatch({ type: 'run', name: 'recall', arg: null }),
  sendKey: () => device.send,
  onFlash: (text) => flashProblem(text),
});

const statsView = new StatsView(async (query) => {
  const path = query ? `api/stats?${query}` : 'api/stats';
  const response = await link.request(link.url(path), {
    headers: { accept: 'application/json' },
  });
  return statsAnswer(response);
});

const paletteView = new PaletteView(dom, {
  onStats: () => statsView.open(),
  onRunCommand: (name, arg) => dispatch({ type: 'run', name, arg }),
  onSelectSession: (id) => selectSession(id),
  onNewSession: () => startNewSession(),
  onStepSession: (way) => stepSession(way),
  onNextPrompt: () => transcriptView.jumpPrompt('next'),
  onPreviousPrompt: () => transcriptView.jumpPrompt('prev'),
  promptCount: () => transcriptView.promptCount(),
  onFoldAll: () => transcriptView.setAllFolds(false),
  onUnfoldAll: () => transcriptView.setAllFolds(true),
  foldCounts: () => transcriptView.foldCounts(),
  folded: () => sidebarView.folded(),
  onFoldSidebar: () => sidebarView.toggleSidebar(),
  hasQueued: () => transcriptView.hasQueued(),
  onPreferences: () => prefsView.open(),
  servers: () => link.saved(),
  bundled: () => link.bundled(),
  onAddServer: () => reachView.show(),
  onSwitchServer: (base) => {
    const target = Link.target(location.href, base);

    if (target === null) return;
    snapshotCurrentSession();
    flushDraftSave();
    objects.clear();
    location.assign(target);
  },
  onForgetServer: (origin) => {
    link.forget(origin);
    flashStatus(`forgot ${origin}`);
  },
});

const prefsView = new PrefsView(dom, {
  settings,
  isDevice,
  notes: prefsNotes,
  narrow: () => NARROW.matches,
  onChange: (key, value) => void changePreference(key, value),
});

/** Says what happened in the stream's own line: it reads muted. */
function flashStatus(text, detail = '') {
  says(text, detail, 'info');
}

/** Says what did not happen there: it reads in the fault, as a notice of the
 *  coordinator's does. */
function flashProblem(text, detail = '') {
  says(text, detail, 'problem');
}

/** One word in the stream's line, put away after [`FLASH_MS`] or when another
 *  takes its place. */
function says(text, detail, severity) {
  clearTimeout(flashTimer);
  flashTimer = 0;
  flash = text || '';
  flashDetail = flash ? detail : '';
  flashTone = flash ? severity : '';
  if (flash) {
    flashTimer = setTimeout(() => {
      flash = '';
      flashDetail = '';
      flashTone = '';
      flashTimer = 0;
      schedule();
    }, FLASH_MS);
  }
  schedule();
}

/** What a pairing that failed comes to, in words a person can act on. */
function pairingSentence(error) {
  const said = error instanceof Error ? error.message : String(error);

  if (/\(404\)/.test(said)) return 'That code is spent or a minute old: ask the server for a new one.';
  if (/\(403\)/.test(said)) return 'The server refused this app: is its address the one --public-url gives?';
  if (error instanceof TypeError || error?.name === 'TimeoutError') {
    return 'The server did not answer at that address. Is this device on its network, and allowed to reach it?';
  }

  return `Pairing failed: ${said}.`;
}

function fail(error) {
  fatal = error instanceof Error ? error.message : String(error);
  clearTimeout(retryTimer);
  retryTimer = 0;
  retryAnchor = null;
  clearTimeout(dueTimer);
  dueTimer = 0;
  transport?.close?.();
  schedule();
}

function dispatch(action, sent = null) {
  if (!bridge || fatal !== '') return;

  try {
    const answer = bridge.action(action);

    if (answer === null) {
      flashProblem('action unavailable');
      return;
    }
    apply(answer, sent);
  } catch (error) {
    fail(error);
  }
}

function feedLine(bytes) {
  if (!bridge || fatal !== '') return;

  try {
    apply(bridge.line(bytes), null);
  } catch (error) {
    fail(error);
  }
}

/** Keeps the reading position, caret and tail choice of the session shown. */
function snapshotCurrentSession() {
  if (!state?.selected) return;

  const entry = visits.touch(state.selected);

  if (dom.transcript.clientHeight > 0) {
    entry.scrollTop = dom.transcript.scrollTop;
    entry.followTail = transcriptView.followTail;
  }
  if (!composerView.activeQuestion) {
    entry.start = dom.draft.selectionStart ?? entry.start;
    entry.end = dom.draft.selectionEnd ?? entry.end;
  }
  scheduleDraftSave();
}

/** On a phone, the page that just opened takes the caret at its top. */
function focusConversation() {
  if (!NARROW.matches) return;

  dom.transcript.focus({ preventScroll: true });
}

function selectSession(id) {
  snapshotCurrentSession();
  // The draft of the session being left is the owner's before another takes
  // the composer: nothing typed here waits for a later moment.
  flushDraftSave();
  wantedSession = id;
  sidebarView.showConversation();
  if (id) {
    const hash = `#${encodeURIComponent(id)}`;

    if (location.hash !== hash) history.pushState({ session: id }, '', hash);
  }
  dispatch({ type: 'select', session: id });
  focusConversation();
}

/**
 * The one step to the session beside this one, in the order the list keeps it:
 * what both hotkeys and the palette's two rows take. False where there is no
 * other session to go to.
 */
function stepSession(way) {
  const next = neighbor(state?.sessions, state?.selected, way);

  if (next === null) return false;
  selectSession(next.id);
  return true;
}

/**
 * The session a cycle key lands on. The list is the owner's own order, and the
 * owner's order is the answer to "where is a person needed first": `roster::list`
 * ranks an ask before a fault, a fault before a turn nobody has seen, that
 * before what runs, and the rest by when they last ran — so one step through
 * the list is one step through that rank, and the page keeps no ladder of its
 * own (it never orders sessions).
 *
 * One step past the last session wraps to the first, which is the one that needs
 * a person most, so a key pressed from anywhere lands there soonest. With no
 * session on screen at all — a draft waiting for a session it does not have yet
 * — both ways land where the list begins.
 */
function cycleSession(way) {
  const sessions = state?.sessions ?? [];
  const current = state?.selected ?? null;
  const at = current !== null && sessions.some((session) => session.id === current) ? current : null;
  const next = at === null ? sessions[0] ?? null : neighbor(sessions, at, way);

  if (next === null) return false;
  selectSession(next.id);
  return true;
}

/**
 * Back to the conversation the roster stands in front of: the session the list
 * was left from, or the new-session composer where none is shown. It is the
 * other half of the phone's `sessions` button, so where that button left an
 * entry behind, this takes the entry back rather than writing a second one in
 * front of it.
 */
function returnToConversation() {
  // The pane that holds the reading position is about to go: keep it first, as
  // the way into the roster does.
  snapshotCurrentSession();

  if (history.state?.view === 'roster') {
    if (leavingRoster) return;
    leavingRoster = true;
    // The popstate that restores the entry puts the conversation back, at the
    // place it was read.
    history.back();
    return;
  }

  sidebarView.showConversation();

  if (state?.selected) {
    const hash = `#${encodeURIComponent(state.selected)}`;

    if (location.hash !== hash) history.pushState({ session: state.selected }, '', hash);
    transcriptView.restoreReading(visits.get(state.selected));
    focusConversation();
  } else {
    transcriptView.restoreReading(visits.get(NEW_SESSION));
  }

  schedule();
}

/**
 * The page of a session not made yet: nothing selected, the draft written for
 * it, and the composer. The first send makes the session.
 */
function startNewSession() {
  snapshotCurrentSession();
  wantedSession = null;
  sidebarView.showConversation();
  if (location.hash) history.pushState({ view: 'new' }, '', location.pathname + location.search);
  if (state?.selected) dispatch({ type: 'select', session: null });
  else schedule();
  dom.draft.focus({ preventScroll: true });
}

/**
 * Hands the draft written with no session to the session made for it: it
 * is that session's now, and the new-session row holds nothing.
 */
function adoptNewDraft(session) {
  const text = visits.get(NEW_SESSION)?.draft ?? '';
  const entry = visits.touch(session);

  entry.draft = text;
  entry.start = text.length;
  entry.end = text.length;

  // The draft has a session now, so it is that session's and the owner's:
  // nothing of it is left in the one place no owner keeps.
  visits.forget(NEW_SESSION);
  noteDraftSave(visits.save());
  saveDraft(session, entry);
}

/**
 * Moves a new session's first prompt along: the session it asked for is made
 * and can take it, or it is not, and the draft stays the person's.
 */
function advanceOpening(next) {
  if (opening === null) return false;

  if (next.connection !== 'online') {
    opening = null;
    return false;
  }

  if (opening.phase === 'making') {
    // The first selection after the ask is the session made for the draft,
    // whichever answer brings it: the page answers its own saves while it
    // works, and one of those lands before the create's answer does.
    opening = makeOpening(opening, next.selected, next.creating);
    if (opening === null) return false;
  }

  if (opening?.phase !== 'made') return false;

  if (next.selected !== opening.session) {
    opening = null;
    return false;
  }

  if (!next.ready || next.pending) return false;

  // Files held for it go up first; the prompt goes once the owner has them all.
  if (heldFiles.length > 0) {
    const files = heldFiles.map((held) => held.file);

    heldFiles = [];
    opening = { phase: 'uploading', session: opening.session };
    void uploadHeld(opening.session, files);
    return false;
  }

  if (next.uploading) return false;

  const target = opening.session;
  const text = dom.draft.value;

  opening = null;
  if (text.trim() === '' && (next.attachments?.length ?? 0) === 0) return false;

  dispatch({ type: 'send', session: target, text }, { session: target, text });

  return true;
}

/**
 * Sends up the files held for a new session, now that it is made. Every one
 * arrived: its first prompt goes, carrying them. One did not: its notice says
 * why, the rest stay attached, and the draft stays the person's.
 */
async function uploadHeld(session, files) {
  let all = true;

  for (const file of files) {
    if (opening?.session !== session) return;
    if (!(await uploadOne(session, file))) all = false;
  }

  if (opening?.phase !== 'uploading' || opening.session !== session) return;

  if (!all) {
    opening = null;
    schedule();
    return;
  }

  opening = { phase: 'made', session };
  if (state) advanceOpening(state);
  schedule();
}

let swipeTarget = null;
let swipeUntil = 0;

/**
 * A swipe is one session per gesture: until the session it asked for is on
 * screen — or a moment and a half has passed — another swipe is ignored. A
 * fast double gesture would otherwise skip past the session it aimed at.
 */
function selectBySwipe(id) {
  if (!id || id === state?.selected) return false;

  const now = performance.now();

  if (swipeTarget !== null && state?.selected !== swipeTarget && now < swipeUntil) return false;

  swipeTarget = id;
  swipeUntil = now + SWIPE_LAND_MS;
  selectSession(id);

  return true;
}

/**
 * Takes the files a person picked, dropped or pasted: the coordinator numbers
 * each one for this session, and the bytes go up on the stream carrying it.
 * A file the owner cannot take is named before any of it is sent.
 */
async function onUploadFiles(files) {
  if (!bridge || !transport || fatal !== '') return;

  for (const file of files) {
    if (!(file instanceof Blob) || file.size === 0) continue;
    if (file.size > UPLOAD_MAX) {
      flashProblem(`${file.name}: larger than 8 MiB`);
      continue;
    }

    // The session can be left between two files: the rest are not sent under
    // an id nobody is looking at.
    const session = state?.selected ?? null;

    if (session !== null) {
      await uploadOne(session, file);
      continue;
    }

    // With none selected, a file waits for the session the first send makes.
    if (heldFiles.length >= FILES_MOST) {
      flashProblem(`at most ${FILES_MOST} files can be attached`);
      break;
    }

    heldCount += 1;
    heldFiles.push({ id: `held-${heldCount}`, file });
    schedule();
  }
}

/**
 * Sends one file to `session`: the coordinator numbers it, and the bytes go
 * up on the stream carrying it. True when the owner answered that it has them.
 */
async function uploadOne(session, file) {
  let answer = null;

  try {
    answer = bridge.action({ type: 'start_upload', session, name: file.name });
  } catch (error) {
    fail(error);
    return false;
  }

  if (answer === null) {
    flashProblem('action unavailable');
    return false;
  }

  apply(answer, null);

  // No number is the coordinator declining it: its own notice says why.
  if (answer.upload_tag == null) return false;

  let result;

  try {
    result = await transport.uploadFile({
      session,
      name: file.name,
      tag: answer.upload_tag,
      file,
    });
  } catch (error) {
    dispatch({ type: 'cancel_upload', tag: answer.upload_tag });
    flashProblem(`${file.name}: ${error?.message || 'connection lost'}`);
    return false;
  }

  if (!result.ok) {
    dispatch({ type: 'cancel_upload', tag: answer.upload_tag });
    flashProblem(`${file.name}: ${result.text || `upload answered ${result.status}`}`);
    return false;
  }

  return true;
}

function apply(answer, sent) {
  const prevConnection = state?.connection ?? null;
  const prevSelected = state?.selected ?? null;
  const prevSessions = state?.sessions ?? null;
  const prevKnown = state?.known ?? null;
  const prevProfiles = state?.profiles ?? null;
  const prevBlocks = state?.blocks ?? null;
  const prevLoadable = state?.loadable ?? null;
  const prevNotices = state?.notices ?? null;

  const next = answer.state;

  // Coordinator omits unchanged collection fields; carry forward cached arrays.
  if (next.sessions === undefined) next.sessions = prevSessions;
  if (next.known === undefined) next.known = prevKnown;
  if (next.profiles === undefined) next.profiles = prevProfiles;
  if (next.blocks === undefined && next.selected === prevSelected) next.blocks = prevBlocks;
  if (next.loadable === undefined && next.selected === prevSelected) next.loadable = prevLoadable;
  if (next.notices === undefined) next.notices = prevNotices;

  state = next;

  if (prevConnection !== 'online' && next.connection === 'online') {
    transport?.noteOnline();
    // What could not be saved while there was no owner goes again, as if it
    // had never been refused.
    for (const entry of visits.all()) {
      entry.tries = 0;
      entry.tried = undefined;
      entry.sent = null;
    }
    if (state?.selected) scheduleDraftSave();
  }

  // Settled ids and provisional lines belong to the session on screen: a drop
  // must not leave `thinking`/`saying` standing until some later frame.
  if (next.selected !== null && next.selected === prevSelected) {
    transcriptView.adoptRecorded(answer.recorded ?? [], next.blocks);
  }

  if (answer.submitted && sent) {
    const entry = visits.touch(sent.session);

    entry.draft = '';
    entry.start = 0;
    entry.end = 0;
    // The text was taken as a prompt: the draft the owner holds is the empty
    // one, and it is that now rather than a moment later.
    saveDraft(sent.session, entry);
    if (state.selected === sent.session) {
      composerView.setDraftText('');
    }
  }

  for (const draft of answer.drafts ?? []) {
    if (draft.own) ownDraft(draft);
    else adoptDraft(draft);
  }

  // The owner holds another draft than the one saved from: the two are
  // joined here, and saved again from the revision it named.
  for (const conflict of answer.conflicts ?? []) joinDraft(conflict);

  // A save it did not keep goes again, and the notice says why it did not.
  for (const failed of answer.draftFailed ?? []) retryDraft(failed);

  // A prompt the owner did not take is the person's again: in an empty draft
  // it is the draft, and where something is written it follows a blank line
  // below, as one step of the field's own undo.
  if (answer.refused) {
    putBack(answer.refused.session, answer.refused.text, 'not sent');
  }

  // What waited, what went unsaid and what a rewind took out of the
  // transcript is put back the same way: nothing typed here is ever replaced
  // under the person.
  if (answer.returned) {
    const entry = visits.get(answer.returned.session);
    const appended = (entry?.draft ?? '').trim() !== '';

    putBack(
      answer.returned.session,
      answer.returned.text,
      answer.returned.why,
      answer.returned.recalled,
    );
    if (!appended) schedule();
  }

  if (next.selected !== prevSelected) {
    transcriptView.reset();
    syncHash(next.selected);

    // The session made for the new-session draft takes it.
    if (opening?.phase === 'making' && prevSelected === null && next.selected !== null) {
      adoptNewDraft(next.selected);
    }

    const entry = visits.get(next.selected ?? NEW_SESSION);

    composerView.setDraftText(entry?.draft ?? '', entry?.start ?? 0, entry?.end ?? 0);

    if (next.selected) {
      transcriptView.restoreReading(entry);
      sidebarView.showConversation();
      focusConversation();
    } else {
      transcriptView.restoreReading(null);
    }
  }

  if (Array.isArray(next.known)) visits.tidy(next.known, next.selected);

  // The session on screen left the list with a prompt nothing could settle:
  // the roster is where that text is held. A session's draft is the owner's,
  // and comes back to the list with the session.
  const left = Array.isArray(next.known) && !next.known.includes(prevSelected);

  if (prevSelected && next.selected === null && left && next.recovered?.session === prevSelected) {
    sidebarView.showRoster();
  }

  if (answer.insert) {
    composerView.insertAtCaret(answer.insert);
  }

  if (answer.ask) {
    paletteView.open(answer.ask);
  }

  if (answer.notify && document.hidden && notifies()) {
    try {
      // One notice of a session at a time: a second replaces the first, and
      // pressing it brings the page back.
      const said = new Notification('lever harness', { body: answer.notify, tag: 'lh-attention' });

      said.onclick = () => {
        window.focus();
        said.close();
      };
    } catch {
      // A context that may not show one (a phone's tab) shows none.
    }
  }

  if (Array.isArray(answer.up) && answer.up.length > 0) {
    transport?.sendUp(answer.up);
  }

  if (answer.reconnect) {
    transport?.reconnect?.();
  }

  syncRetry(next.retry);
  scheduleDueTick();
  scheduleNoticeTick();
  schedule();
  syncSight(false);

  // A new session's first prompt goes as soon as its session can take it:
  // that send is an exchange of its own, which draws everything after it.
  if (advanceOpening(next)) return;

  // Deep-link resolution is last: `insert`, `ask`, `sendUp` and `reconnect`
  // of the exchange that brought the page online are already on their way, so
  // asking for the linked session cannot swallow them.
  if (wantedSession && next.connection === 'online' && !next.selected && Array.isArray(next.known)) {
    if (next.known.includes(wantedSession)) {
      const target = wantedSession;

      wantedSession = null;
      dispatch({ type: 'select', session: target });
      return;
    }
    // The address names a session the list does not hold: the list is where a
    // person sees what there is.
    wantedSession = null;
    sidebarView.showRoster();
    schedule();
  }
}

function syncRetry(retry) {
  clearTimeout(retryTimer);
  retryTimer = 0;

  if (!retry) {
    retryAnchor = null;
    return;
  }

  retryAnchor = { attempt: retry.attempt, until: performance.now() + retry.in_ms };
  retryTimer = setInterval(() => schedule(), 1000);
}

function formatRetry() {
  if (!retryAnchor) return '';

  const left = Math.max(0, Math.ceil((retryAnchor.until - performance.now()) / 1000));

  return `retry #${retryAnchor.attempt} in ${left}s`;
}

/* A word of the line changes at an instant the coordinator names on this
   page's own clock — a countdown turning its minute, the end of the countdown
   a miss was measured at, or a plan's window resetting — and the reading past
   it is not said: the page looks again then. Nothing of the owner's is asked
   for that look beyond what a sight says. */
function scheduleDueTick() {
  clearTimeout(dueTimer);
  dueTimer = 0;
  if (!bridge || fatal !== '' || state?.connection !== 'online') return;

  const due = state?.due;
  if (typeof due !== 'number') return;

  /* A timer is a signed 32-bit count of milliseconds: an instant more than
     about twenty-four days off waits in six-hour steps, and each step looks
     again and names the next. */
  const wait = Math.min(Math.max(0, due - performance.now()), DUE_STEP_MS);

  dueTimer = setTimeout(() => {
    dueTimer = 0;
    if (state?.connection === 'online') syncSight(true);
  }, wait);
}

/* A notice stands for as long as the coordinator said it does, counted on this
   page's own clock: the slot is emptied here, on a timer of the page's, and
   nothing of the owner's is asked for that look. */
function scheduleNoticeTick() {
  clearTimeout(noticeTimer);
  noticeTimer = 0;

  const now = performance.now();
  // The page reads the state's notice as it arms, and asks when that word is
  // up: a row said without a time of its own is no timer's.
  if (noticeSlot.said(state?.notice ?? null, now) === null) return;

  const due = noticeSlot.due(now);

  if (due === null) return;

  noticeTimer = setTimeout(() => {
    noticeTimer = 0;
    schedule();
  }, Math.max(0, due - now));
}

function syncSight(force) {
  clearTimeout(seenTimer);
  seenTimer = 0;

  if (!bridge || fatal !== '' || state?.connection !== 'online') return;

  const eligible =
    !document.hidden &&
    Boolean(state.selected) &&
    Boolean(state.seen_seq) &&
    transcriptView.atTail();

  const session = eligible ? state.selected : null;
  const seq = eligible ? state.seen_seq : null;
  const nextKey = session && seq ? `${session}:${seq}` : NO_SIGHT;

  if (!force && nextKey === sightKey) {
    if (eligible && typeof state.seen_due === 'number') {
      const wait = Math.max(SIGHT_FLOOR_MS, Math.min(SIGHT_CEILING_MS, state.seen_due - performance.now()));

      seenTimer = setTimeout(() => syncSight(true), wait);
    }
    return;
  }

  sightKey = nextKey;
  dispatch({
    type: 'sight',
    session,
    seq,
    now_ms: performance.now(),
    wall_ms: Date.now(),
  });
}

function schedule() {
  if (frame) return;
  frame = requestAnimationFrame(() => {
    frame = 0;
    draw();
  });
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

function draw() {
  const conn = fatal !== ''
    ? 'offline'
    : (state?.connection ?? (transport ? 'offline' : 'connecting'));

  // A stream redraws the page many times a second: the frame's own attributes
  // are written when they changed, and a draw that changed nothing writes none.
  if (dom.app.dataset.connection !== conn) dom.app.dataset.connection = conn;

  const zoom = state?.zoom ?? '';

  if (dom.app.dataset.zoom !== zoom) dom.app.dataset.zoom = zoom;

  const showReconnect = fatal !== '' || (conn === 'offline' && Boolean(transport));

  const word = fatal || (CONNECTION_WORDS[conn] ?? '');

  setText(dom.connection, word);
  setText(dom.navConnection, word);
  // The slot's word while it stands, and nothing once it is up: the
  // connection's own word and the stream's are what a person reads again.
  const notice = noticeSlot.said(state?.notice ?? null, performance.now());
  const severity = notice?.severity ?? '';

  setText(dom.notice, notice?.text ?? '');
  if ((dom.notice.dataset.severity ?? '') !== severity) dom.notice.dataset.severity = severity;
  setText(dom.transport, flash);
  if ((dom.transport.dataset.severity ?? '') !== flashTone) dom.transport.dataset.severity = flashTone;
  // The engine's own words, for whoever asks what went wrong.
  if (dom.transport.title !== flashDetail) dom.transport.title = flashDetail;
  for (const button of [dom.reconnect, dom.navReconnect]) {
    setText(button, fatal !== '' ? 'reload' : 'reconnect');
    if (button.hidden !== !showReconnect) button.hidden = !showReconnect;
  }

  sidebarView.render(state, visits);
  paletteView.render(state);

  transcriptView.render(state, readMarkdown);

  composerView.render(
    state,
    formatRetry(),
    fatal !== '',
    opening !== null,
    heldFiles.map((held) => ({ id: held.id, name: held.file.name, bytes: held.file.size })),
  );

  if (reflowTail) {
    reflowTail = false;
    if (transcriptView.followTail && dom.transcript.clientHeight > 0) transcriptView.scrollToTail();
  }
}

// Global controls & shortcuts
function reconnectNow() {
  if (fatal !== '') {
    location.reload();
    return;
  }
  transport?.reconnect({ manual: true });
}

dom.reconnect.addEventListener('click', reconnectNow);
dom.navReconnect.addEventListener('click', reconnectNow);

document.addEventListener('visibilitychange', () => {
  if (!document.hidden) transport?.resume();
  else flushDraftSave();
  syncSight(false);
  // A word whose time ran out while the page was away is still painted: the
  // frame that reads the slot again is what puts it away.
  schedule();
});
window.addEventListener('online', () => transport?.resume());
window.addEventListener('pageshow', (event) => {
  if (event.persisted) transport?.resume();
  schedule();
});
window.addEventListener('pagehide', () => {
  snapshotCurrentSession();
  flushDraftSave();
});
for (const type of ['input', 'beforeinput', 'keyup', 'blur']) {
  dom.draft.addEventListener(type, () => snapshotCurrentSession());
}

window.addEventListener('hashchange', () => {
  const next = hashSession();

  if (!next) {
    if (location.hash) flashProblem('ignored malformed session link');
    return;
  }
  if (next !== state?.selected) selectSession(next);
});

window.addEventListener('popstate', () => {
  const next = hashSession();
  const restoring = leavingRoster;

  leavingRoster = false;
  // The entry being restored was written from the roster, where the conversation
  // was already saved and drawn by nothing: there is no reading position in it
  // to take again.
  if (!restoring) snapshotCurrentSession();
  if (next) {
    // An address that names a session is the conversation, whichever entry the
    // gesture came from, and a session already shown keeps the place it was
    // read at.
    sidebarView.showConversation();
    if (next !== state?.selected) {
      wantedSession = next;
      dispatch({ type: 'select', session: next });
    } else {
      transcriptView.restoreReading(visits.get(next));
      focusConversation();
    }
    schedule();
    return;
  }
  sidebarView.showRoster();
  schedule();
});

/** Whether a key belongs to the field it was typed in, and to nothing else. */
function inField(node) {
  return (
    node instanceof Element &&
    (node.matches('input, textarea, select') || node.isContentEditable)
  );
}

/** The approval's own keys, while the approval holds the caret. */
function approvalKey(event) {
  const active = document.activeElement;

  if (paletteView.isOpen() || inField(active)) return false;
  if (!dom.approval.contains(active) && active !== dom.approvalAllow && active !== dom.approvalDeny) return false;

  if (event.key === 'y' || event.key === 'n') {
    event.preventDefault();
    composerView.submitApproval(event.key === 'y');
    return true;
  }
  if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
    event.preventDefault();
    composerView.pageApproval(event.key === 'ArrowLeft' ? 'prev' : 'next');
    return true;
  }

  return false;
}

document.addEventListener('keydown', (event) => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    paletteView.toggle();
    return;
  }
  if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key === ',') {
    event.preventDefault();
    paletteView.close();
    if (prefsView.isOpen()) prefsView.close();
    else prefsView.open();
    return;
  }
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'b') {
    // On the narrow pane there is one column: folding it would blank the page.
    if (NARROW.matches) return;
    event.preventDefault();
    sidebarView.toggleSidebar();
    return;
  }

  if (event.defaultPrevented || paletteView.isOpen()) return;

  // The approval answers to y, n and the two arrows while it holds the caret.
  if (approvalKey(event)) return;

  const typing = inField(event.target);

  // Alt+[ and Alt+] step through the sessions, and so do the terminal's
  // Alt+, and Alt+.: a browser can type the brackets, and the keys the two
  // clients share are worth having in both.
  if (event.altKey && !event.ctrlKey && !event.metaKey && !typing) {
    const forward = event.key === ']' || event.key === '.';
    if (forward || event.key === '[' || event.key === ',') {
      if (!stepSession(forward ? 'next' : 'prev')) return;
      event.preventDefault();
      return;
    }
  }

  // Ctrl+Shift+Left and Ctrl+Shift+Right step through the sessions, where the
  // page is not taking the keys a field takes: a draft keeps Ctrl+Shift+arrow
  // for choosing words, and Alt+arrow for the caret, exactly as before.
  if (
    (event.ctrlKey || event.metaKey) && event.shiftKey && !event.altKey && !typing &&
    (event.key === 'ArrowLeft' || event.key === 'ArrowRight')
  ) {
    if (!cycleSession(event.key === 'ArrowRight' ? 'next' : 'prev')) return;
    event.preventDefault();
    return;
  }

  // Alt+Up and Alt+Down are the session step wherever the person is, the
  // composer included: another session asking is exactly what a person writing
  // in this one wants to reach, and Alt+Left and Alt+Right stay the field's own.
  if (
    event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey &&
    (event.key === 'ArrowDown' || event.key === 'ArrowUp')
  ) {
    if (!cycleSession(event.key === 'ArrowUp' ? 'prev' : 'next')) return;
    event.preventDefault();
    return;
  }

  // The prompt jumps type nothing, so an empty draft lets them through; a
  // draft with words keeps alt+shift+arrow for the caret's own movement in it.
  if (
    event.altKey && event.shiftKey && !event.ctrlKey && !event.metaKey &&
    (event.key === 'ArrowDown' || event.key === 'ArrowUp') &&
    (!typing || (event.target === dom.draft && dom.draft.value === ''))
  ) {
    event.preventDefault();
    transcriptView.jumpPrompt(event.key === 'ArrowDown' ? 'next' : 'prev');
    return;
  }

  // A bare slash is the way to the prompt from anywhere on the page.
  if (event.key === '/' && !event.metaKey && !event.ctrlKey && !event.altKey && !typing) {
    event.preventDefault();
    dom.draft.focus();
  }
});

// A soft keyboard, a rotated phone or a resized window moves the tail: the
// page that was reading at the tail stays at it.
function anchorTail() {
  reflowTail = true;
  schedule();
}

window.addEventListener('resize', anchorTail);
window.visualViewport?.addEventListener('resize', anchorTail);

/**
 * Keeps the page inside what is visible. A browser that lays the page out at
 * full height under a soft keyboard (Safari ignores `interactive-widget`)
 * would hide the composer under it and scroll the whole page to find the
 * caret: the page takes the visual viewport's height instead, and stays at
 * the top. Zoomed in, the person is looking closer: the page is left alone,
 * so zooming back out finds it as it was.
 */
function fitViewport() {
  const view = window.visualViewport;

  if (!view) return;

  const root = document.documentElement;

  if (view.scale > 1.01) {
    root.style.removeProperty('--app-h');
    delete dom.app.dataset.keyboard;
    return;
  }

  const full = window.innerHeight;
  const height = Math.round(view.height);

  root.style.setProperty('--app-h', `${height}px`);

  // Shorter than the window by more than a toolbar is a keyboard.
  if (full - height > 120) {
    dom.app.dataset.keyboard = '';
  } else {
    delete dom.app.dataset.keyboard;
  }

  if (window.scrollY !== 0 || window.scrollX !== 0) window.scrollTo(0, 0);
}

window.visualViewport?.addEventListener('resize', fitViewport);
window.visualViewport?.addEventListener('scroll', fitViewport);
fitViewport();

// The dock stands over the pane's bottom edge instead of under the transcript, so
// the transcript keeps the pane's whole height and its scrollbar runs edge to
// edge. What the column leaves under its last words is the dock's own height,
// measured here: the sheet's `--dock-h` is the dock at rest, for the frames
// before this first runs. A pane the page is not drawing measures nothing, and
// the height it last had stands.
let dockHeight = 0;

const dockWatch = new ResizeObserver(() => {
  const height = Math.round(dom.dock.offsetHeight);

  if (height === 0 || height === dockHeight) return;

  dockHeight = height;
  dom.pane.style.setProperty('--dock-h', `${height}px`);
});

dockWatch.observe(dom.dock);

/**
 * The address the page opens on: one that names a session (`#id`) opens on it,
 * and every other opens on a new session's composer, since the first thing the
 * chat is for is a chat. `?new` — what a home screen opens — asks for the same
 * composer and takes the caret there, and the address loses the word, so a
 * reload stays where the person went.
 */
function openAskedSession() {
  const url = new URL(location.href);
  const asked = url.searchParams.has('new');

  if (asked) {
    url.searchParams.delete('new');
    history.replaceState(history.state, '', url.pathname + url.search + url.hash);
  }

  if (wantedSession) return;

  sidebarView.showConversation();
  if (asked) dom.draft.focus({ preventScroll: true });
}

/**
 * The question an app's page asks when it has no server: which. Answering it
 * opens the page `Link.boot` reads, so a code typed here is spent where one a
 * deep link carried is.
 */
const reachView = new ReachView(dom, {
  saved: () => Link.saved(),
  reachable: () => link.reachable() && bridge !== null,
  canReach: (server) => Link.saved().some((entry) => entry.origin === server.origin) || new Link({ base: server }).keyed,
  go: (server, code) => {
    const target = Link.paired(location.href, server, code);

    if (target !== null) location.assign(target);
  },
});

async function boot() {
  syncThemeColor();
  schedule();

  // An app's page that was pointed at nothing asks which server, and does
  // nothing else: there is no one to ask anything of yet.
  if (!link.reachable()) {
    reachView.show();
    return;
  }

  // A link that carried a code is traded for a bearer before the stream is
  // opened: the code is spent once, and every request after carries the token
  // it came to. A refusal is the last word on it, and the page says so.
  if (link.pending !== null) {
    try {
      await link.pair();
    } catch (error) {
      // An app that holds nothing else asks again, saying what went wrong; a
      // page that still reaches its server says so in its own line.
      if (!link.reachable()) {
        reachView.show(pairingSentence(error));
        return;
      }

      fail(error);
      return;
    }
  }

  // Start fetching server preferences in parallel with Wasm compilation.
  const prefsPromise = requestPreferences();

  try {
    bridge = await Bridge.open(new URL('web.wasm', document.baseURI));
  } catch (error) {
    fail(error);
    return;
  }

  composerView.setDraftLimit(bridge.draftLimit);
  paletteView.setCommands(bridge.commands);
  visits.load(bridge.draftLimit);

  openAskedSession();

  // A page that opens on no session opens on the draft written for a new one.
  if (!wantedSession) {
    const entry = visits.get(NEW_SESSION);

    composerView.setDraftText(entry?.draft ?? '', entry?.start ?? 0, entry?.end ?? 0);
  }

  transport = new Transport({
    // The module is always this page's own asset; the data goes where the link
    // says, which is another server for an app.
    base: link.base,
    lineLimit: bridge.limit,
    fetch: link.request.bind(link),
    hooks: {
      onAttempt: ({ attempt }) => {
        if (attempt === 0) flashStatus('');
        else flashStatus(`reconnecting (${attempt}/${RETRY_LIMIT})`);
      },
      onWaiting: ({ retry, delay }) => {
        flashStatus(`reconnecting in ${Math.round(delay / 1000)}s (${retry}/${RETRY_LIMIT})`);
      },
      onExhausted: () => flashProblem('daemon unreachable'),
      onHeaders: ({ generation }) => {
        if (generation === connectedGeneration) return;
        connectedGeneration = generation;
        flashStatus('');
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
        dispatch({ type: 'lost' });
        flashProblem(lossSentence(kind), detail);
      },
      onUndeliverable: ({ lines }) => {
        flashProblem(`${lines} line${lines === 1 ? '' : 's'} unsent: stream closed`);
      },
    },
  });

  transport.start();
  schedule();

  // What the server says the page's settings are, drawn over this device's
  // copy of them: one frame of a choice made elsewhere, at worst.
  applyPreferences(await prefsPromise);
  schedule();

  if (malformedLink) {
    malformedLink = false;
    flashProblem('ignored malformed session link');
  }
}

boot();
