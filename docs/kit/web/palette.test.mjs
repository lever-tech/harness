// What the palette lists, against a state that states the new facts and one
// that does not: a row is hidden for a fact its owner states, and stands where
// the owner says nothing. The view is taken without its DOM — the rows are
// worked out from `state` and the handlers alone — so this is the page's own
// logic under both shapes of the state, with no browser.
import assert from 'node:assert/strict';
import { test } from 'node:test';

globalThis.matchMedia = () => ({ matches: false });

const { PaletteView } = await import('../../../crates/web/site/views/palette.mjs');
const { answers, hits } = await import('../../../crates/web/site/views/marks.mjs');

const COMMANDS = [
  ['zoom', 'how much of the log shows'],
  ['effort', 'change the effort'],
  ['profile', 'go on as another profile'],
  ['shell', "change what a shell's commands run through"],
  ['attach', 'attach a local file to the prompt'],
  ['compact', 'summarize the context now'],
];

const PREFERENCES = {
  schema: [
    { key: 'ground', values: ['solid', 'clear'], default: 'solid' },
    { key: 'theme', values: ['system', 'light', 'dark'], default: 'system' },
  ],
  values: {},
};

/** The rows the palette would list, taken without the DOM it draws them in. */
function view(state, handlers = {}, commands = COMMANDS) {
  const palette = Object.create(PaletteView.prototype);

  palette.state = state;
  palette.commands = commands;
  palette.handlers = {
    preferences: () => PREFERENCES,
    themeNow: () => 'system',
    servers: () => [],
    hasQueued: () => false,
    promptCount: () => 0,
    foldCounts: () => ({ open: 0, closed: 0 }),
    folded: () => false,
    onRunCommand: () => {},
    ...handlers,
  };

  return palette;
}

const names = (rows) => rows.map((row) => row.name);

/** The palette listing its commands under `query`, drawn nowhere. */
function filtering(state, query, handlers = {}) {
  const palette = view(state, handlers);

  palette.mode = 'commands';
  palette.dom = { paletteQuery: { value: query } };

  return palette;
}

const SESSION = {
  connection: 'online',
  selected: 's1',
  sessions: [{ id: 's1', name: 'one', attention: 'idle' }],
  settings: { profile: { now: 'chat' }, effort: { now: 'high' }, efforts: ['none', 'low', 'high', 'xhigh'], shells: [] },
  zoom: 'story',
};

test('a state without the new facts lists what it always did', () => {
  const state = {
    ...SESSION,
    settings: { ...SESSION.settings, shells: [{ name: 'shell' }] },
  };
  const palette = view(state);

  assert.deepEqual(names(palette.settingRows()), ['profile', 'effort', 'shell']);
  assert.equal(palette.settingRows()[2].about, '', 'a shell with no where yet says nothing, not `undefined`');
  assert.ok(names(palette.commandRows()).includes('profile'), 'a profile picker stands while nothing says it is inert');
  assert.ok(names(palette.commandRows()).includes('shell'));
});

test('a command the coordinator names inert leaves both lists', () => {
  const palette = view({ ...SESSION, inert: ['profile', 'attach', 'compact'] });

  assert.deepEqual(names(palette.commandRows()).filter((name) => ['profile', 'attach', 'compact'].includes(name)), []);
  assert.deepEqual(names(palette.settingRows()), ['effort']);
});

test('a shell that cannot move is not a settings row, and one that can is', () => {
  const state = (shells) => ({ ...SESSION, settings: { ...SESSION.settings, shells } });

  assert.deepEqual(names(view(state([{ name: 'box', moves: false }])).settingRows()), ['profile', 'effort']);
  assert.deepEqual(names(view(state([{ name: 'box', moves: true }])).settingRows()), ['profile', 'effort', 'box']);
  assert.deepEqual(names(view(state([{ name: 'box' }])).settingRows()), ['profile', 'effort', 'box'],
    'a shell whose owner says nothing about its moves stands as it did');
});

test('the sole shell is asked for with an empty field; two are named', () => {
  const calls = [];
  const state = (shells) => ({
    ...SESSION,
    settings: { ...SESSION.settings, shells },
  });
  const handlers = { onRunCommand: (name, arg) => calls.push([name, arg]) };
  const one = view(state([{ name: 'box', moves: true }]), handlers).settingRows().find((row) => row.name === 'box');
  const two = view(state([{ name: 'box', moves: true }, { name: 'sandbox', moves: true }]), handlers)
    .settingRows()
    .find((row) => row.name === 'box');

  one.act();
  two.act();
  assert.deepEqual(calls, [['shell', null], ['shell', 'box ']], 'a row names its shell only where there is more than one');
});

test('a step between one session is not listed, and one between two is', () => {
  const one = names(view({ ...SESSION }).commandRows());
  const two = names(view({ ...SESSION, sessions: [{ id: 's1' }, { id: 's2' }] }).commandRows());

  for (const name of ['go to session', 'next session', 'previous session']) {
    assert.ok(!one.includes(name), `${name} moves nothing with one session`);
    assert.ok(two.includes(name), `${name} steps between two`);
  }
});

test('a prompt jump and a fold are listed only where they move something', () => {
  const still = names(view({ ...SESSION }, { promptCount: () => 1 }).commandRows());

  assert.ok(!still.includes('next prompt'));
  assert.ok(!still.includes('previous prompt'));
  assert.ok(!still.includes('fold all'));
  assert.ok(!still.includes('unfold all'));

  const open = names(view({ ...SESSION }, { promptCount: () => 2, foldCounts: () => ({ open: 1, closed: 0 }) }).commandRows());
  const shut = names(view({ ...SESSION }, { promptCount: () => 2, foldCounts: () => ({ open: 0, closed: 2 }) }).commandRows());

  assert.ok(open.includes('next prompt') && open.includes('fold all') && !open.includes('unfold all'));
  assert.ok(shut.includes('unfold all') && !shut.includes('fold all'));
});

test('the sidebar row is named by the fold it produces', () => {
  assert.ok(names(view({ ...SESSION }, { folded: () => false }).commandRows()).includes('fold sidebar'));
  assert.ok(names(view({ ...SESSION }, { folded: () => true }).commandRows()).includes('unfold sidebar'));
  assert.ok(!names(view({ ...SESSION }, { folded: () => true }).commandRows()).includes('fold sidebar'));
});

test('a setting with one value to take is not a row', () => {
  assert.deepEqual(names(view({ ...SESSION }).appearanceRows()), ['theme'],
    'the clear ground is not offered here, so the ground has one value and is no choice');
  assert.deepEqual(names(view({ ...SESSION }, { preferences: () => null }).appearanceRows()), []);
});

test('the chip opens the one setting it holds, and the list where it holds more', () => {
  const calls = [];
  const handlers = { onRunCommand: (name, arg) => calls.push([name, arg]) };
  const one = view({ ...SESSION, inert: ['profile'] }, handlers);

  one.openSettings();
  assert.deepEqual(calls, [['effort', null]], 'one setting to change is opened by the press that asked for the list');

  let opened = null;
  const many = view({ ...SESSION, inert: ['profile'], settings: { ...SESSION.settings, shells: [{ name: 'box', moves: true }] } }, handlers);

  many.open = (ask, mode) => {
    opened = { ask, mode };
  };
  many.openSettings();
  assert.deepEqual(opened, { ask: null, mode: 'settings' }, 'two settings are a list');
});

test('a row answers the query whatever the case of either, in any script', () => {
  assert.deepEqual(hits('model settings', 'se'), [[6, 8]]);
  assert.deepEqual(hits('Model Settings', 'SE'), [[6, 8]], 'the range is the text\'s own, not the folded one');
  assert.deepEqual(hits('模型 Settings', '型'), [[1, 2]], 'a character of another script answers where it stands');
  assert.deepEqual(hits('模型 Settings', 'ttings'), [[5, 11]]);
  assert.deepEqual(hits('İstanbul', 'i'), [[0, 1]], 'a character whose lower case is two units is painted whole');
  assert.deepEqual(hits('👨‍👩 settings', 'settings'), [[6, 14]], 'a character of two units moves no range past it');
  assert.deepEqual(hits('ΑΣ', 'ς'), [[1, 2]], 'a lower case that turns on the character beside it still answers');
  assert.deepEqual(hits('aaaa', 'aa'), [[0, 4]], 'two finds that meet are one stretch of paint');
  assert.deepEqual(hits('model', 'zz'), [], 'a query the text does not hold answers nothing');
  assert.deepEqual(hits('model', ''), [], 'nothing typed answers nothing');
});

test('the texts a row is matched by are read as the one line the filter reads', () => {
  const row = ['model', 'settings', 'the effort'];

  assert.deepEqual(answers(row, 'settings'), [[], [[0, 8]], []], 'a word of one text answers in that text alone');
  assert.deepEqual(answers(row, 'model settings'), [[[0, 5]], [[0, 8]], []],
    'a query that runs from one text into the next is cut where the two meet');
  assert.deepEqual(answers(row, 'l se'), [[[4, 5]], [[0, 2]], []],
    'the space between them answers nothing of its own');
});

test('a row the filter keeps says what of it answers the query', () => {
  const rows = filtering({ ...SESSION }, 'eff').filtered();

  assert.deepEqual(names(rows), ['effort'], 'one row answers it, in its name and in its about');
  assert.deepEqual(rows[0].hit, { name: [[0, 3]], now: [], about: [[11, 14]] });

  const zoom = filtering({ ...SESSION }, 'log').filtered().find((row) => row.name === 'zoom');

  assert.deepEqual(zoom.hit, { name: [], now: [], about: [[16, 19]] }, 'a row kept by its about answers there');
  assert.deepEqual(filtering({ ...SESSION }, 'zz').filtered(), [], 'a row that answers nothing is no row');
});

test('nothing typed paints nothing', () => {
  const rows = filtering({ ...SESSION }, '').filtered();

  assert.ok(rows.length > 0);
  assert.ok(rows.every((row) => row.hit === undefined), 'a row is painted as it stands while nothing is typed');
});
