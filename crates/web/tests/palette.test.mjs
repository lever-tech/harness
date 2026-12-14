// What the palette lists, against a state that states the new facts and one
// that does not: a row is hidden for a fact its owner states, and stands where
// the owner says nothing. The view is taken without its DOM — the rows are
// worked out from `state` and the handlers alone — so this is the page's own
// logic under both shapes of the state, with no browser.
import assert from 'node:assert/strict';
import { test } from 'node:test';

globalThis.matchMedia = () => ({ matches: false });

const { PaletteView } = await import('../site/views/palette.mjs');
const { answers, holds, words } = await import('../site/views/marks.mjs');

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

test('a state without the new facts lists its settings, with the model among them', () => {
  const state = {
    ...SESSION,
    settings: { ...SESSION.settings, shells: [{ name: 'shell' }] },
  };
  const palette = view(state);

  assert.deepEqual(names(palette.settingRows()), ['profile', 'model', 'effort', 'shell']);
  assert.equal(palette.settingRows()[3].about, '', 'a shell with no where yet says nothing, not `undefined`');
  assert.ok(names(palette.commandRows()).includes('profile'), 'a profile picker stands while nothing says it is inert');
  assert.ok(names(palette.commandRows()).includes('shell'));
});

test('a command the coordinator names inert leaves both lists', () => {
  const palette = view({ ...SESSION, inert: ['profile', 'attach', 'compact'] });

  assert.deepEqual(names(palette.commandRows()).filter((name) => ['profile', 'attach', 'compact'].includes(name)), []);
  assert.deepEqual(names(palette.settingRows()), ['model', 'effort']);
});

test('a shell that cannot move is not a settings row, and one that can is', () => {
  const state = (shells) => ({ ...SESSION, settings: { ...SESSION.settings, shells } });

  assert.deepEqual(names(view(state([{ name: 'box', moves: false }])).settingRows()), ['profile', 'model', 'effort']);
  assert.deepEqual(names(view(state([{ name: 'box', moves: true }])).settingRows()), ['profile', 'model', 'effort', 'box']);
  assert.deepEqual(names(view(state([{ name: 'box' }])).settingRows()), ['profile', 'model', 'effort', 'box'],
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
  const one = view({ ...SESSION, inert: ['profile', 'model'] }, handlers);

  one.openSettings();
  assert.deepEqual(calls, [['effort', null]], 'one setting to change is opened by the press that asked for the list');

  let opened = null;
  const many = view({ ...SESSION, inert: ['profile', 'model'], settings: { ...SESSION.settings, shells: [{ name: 'box', moves: true }] } }, handlers);

  many.open = (ask, mode) => {
    opened = { ask, mode };
  };
  many.openSettings();
  assert.deepEqual(opened, { ask: null, mode: 'settings' }, 'two settings are a list');
});

test('a query is read as the words the person typed, whatever their case', () => {
  assert.deepEqual(words(' Mo  sE '), ['mo', 'se']);
  assert.deepEqual(words('model\tsettings'), ['model', 'settings'], 'any run of space is one split');
  assert.deepEqual(words(''), []);
  assert.deepEqual(words('   '), [], 'nothing typed is no word at all');
});

test('a row answers the query whatever the case of either, in any script', () => {
  assert.deepEqual(answers(['model settings'], words('se')), [[[6, 8]]]);
  assert.deepEqual(answers(['Model Settings'], words('SE')), [[[6, 8]]], 'the range is the text\'s own, not the folded one');
  assert.deepEqual(answers(['模型 Settings'], words('型')), [[[1, 2]]], 'a character of another script answers where it stands');
  assert.deepEqual(answers(['模型 Settings'], words('ttings')), [[[5, 11]]]);
  assert.deepEqual(answers(['İstanbul'], words('i')), [[[0, 1]]], 'a character whose lower case is two units is painted whole');
  assert.deepEqual(answers(['👨‍👩 settings'], words('settings')), [[[6, 14]]], 'a character of two units moves no range past it');
  assert.deepEqual(answers(['ΑΣ'], words('ς')), [[[1, 2]]], 'a lower case that turns on the character beside it still answers');
  assert.deepEqual(answers(['aaaa'], words('aa')), [[[0, 4]]], 'two finds that meet are one stretch of paint');
  assert.deepEqual(answers(['model'], words('zz')), [[]], 'a query the text does not hold answers nothing');
  assert.deepEqual(answers(['model settings'], words('mo se')), [[[0, 2], [6, 8]]],
    'every word answers somewhere in the row, and each keeps its own place');
});

test('a row is kept by every word typed, wherever in it they stand', () => {
  assert.equal(holds(['model settings'], words('mo se')), true, 'two words, two places: as the terminal keeps a row');
  assert.equal(holds(['model settings'], words('mo')), true);
  assert.equal(holds(['model settings'], words('mo zz')), false, 'one word the row does not hold leaves it out');
  assert.equal(holds(['a.md', 'the model'], words('a mo')), true, 'a row of two texts holds words across them');
  assert.equal(holds(['anything'], words('')), true, 'nothing typed keeps every row');

  // The walk that keeps a row and the walk that paints it are the same walk:
  // every row either holds every word, or answers nothing anywhere.
  const rows = [['model settings'], ['模型', 'a b'], ['ΑΣ', ''], ['', 'ctrl+m'], ['zoom', 'how much of the log shows']];
  const queries = ['mo se', 'MO', 'i', 'İ', '型', 'effort', 'm', 'zz', 'ctrl', 'b a', 'ς', 'σ', 'log'];

  for (const texts of rows) {
    // Nothing typed is no word at all: every row stands and nothing is
    // painted, which the lists that filter keep apart themselves.
    assert.equal(holds(texts, []), true);
    assert.deepEqual(answers(texts, []), texts.map(() => []));

    for (const query of queries) {
      const asked = words(query);
      const drawn = answers(texts, asked).some((ranges) => ranges.length > 0);

      assert.equal(holds(texts, asked), drawn, `${JSON.stringify(texts)} / ${query}`);
    }
  }
});

test('the texts a row is matched by are read as the one line the filter reads', () => {
  const row = ['model', 'settings', 'the effort'];

  assert.deepEqual(answers(row, words('settings')), [[], [[0, 8]], []], 'a word of one text answers in that text alone');
  assert.deepEqual(answers(row, words('model settings')), [[[0, 5]], [[0, 8]], []],
    'a query that runs from one text into the next is cut where the two meet');
  assert.deepEqual(answers(row, words('l se')), [[[4, 5]], [[0, 2]], []],
    'the space between them answers nothing of its own');
});

test('a row the filter keeps is one every word stands somewhere in', () => {
  assert.deepEqual(names(filtering({ ...SESSION }, 'zo sh').filtered()), ['zoom'],
    'two words of one row, in two of its texts');
  assert.deepEqual(names(filtering({ ...SESSION }, 'zoom zzz').filtered()), [], 'one word missing leaves the row out');
  assert.deepEqual(names(filtering({ ...SESSION }, 'ctrl').filtered()), ['fold sidebar'],
    'the key a row shows is one of its texts, as the terminal reads a row\'s aside');
});

test('nothing typed keeps every row as it stands', () => {
  const rows = filtering({ ...SESSION }, '').filtered();

  assert.ok(rows.length > 0);
  assert.deepEqual(names(rows.filter((row) => row.key === 'ctrl+b')), ['fold sidebar']);
  assert.deepEqual(names(rows), names(view({ ...SESSION }).rows()), 'the list is the one the palette opens on');
});

test('the log is offered where something was said, and not where nothing was', () => {
  const notice = { text: 'cache warmed', severity: 'info', id: 1 };
  const said = names(view({ ...SESSION, notices: [notice] }).commandRows());
  const quiet = names(view({ ...SESSION, notices: [] }).commandRows());

  assert.ok(said.includes('notices'), 'a branch of no rows is no branch');
  assert.ok(!quiet.includes('notices'));
  assert.ok(!names(view({ ...SESSION }).commandRows()).includes('notices'),
    'a state that says nothing of a log offers none');
});

test('the notices are listed as they were said, the latest first, and as they read', () => {
  const notices = [
    { text: 'going back…', severity: 'info', id: 1, at: '09:15:02' },
    { text: 'not sent: the session is gone', severity: 'problem', id: 2, at: '09:15:07' },
  ];
  const palette = view({ ...SESSION, notices });

  palette.mode = 'notices';

  const rows = palette.rows();

  assert.deepEqual(names(rows), ['not sent: the session is gone', 'going back…']);
  assert.deepEqual(rows.map((row) => row.severity), ['problem', 'info']);
  assert.deepEqual(rows.map((row) => row.now), ['09:15:07', '09:15:02'],
    'the column says when, as the terminal\'s help says it');
  assert.equal(rows[0].act, null, 'a word that was said is no control');
});

test('a row of the log is read where the caret is on it, and nothing runs', () => {
  const palette = view({
    ...SESSION,
    notices: [{ text: 'cache warmed', severity: 'info', id: 1, at: '09:15:02' }],
  });

  palette.mode = 'notices';
  palette.items = palette.rows();
  palette.selected = 0;

  const chosen = () => palette.choose(palette.items[palette.selected]);

  assert.doesNotThrow(chosen, 'return on a row that is no control runs nothing');
  assert.equal(palette.mode, 'notices', 'and the list it was reading stays open');
});

test('the twenty the log keeps are all listed', () => {
  const notices = Array.from(
    { length: 20 },
    (_, at) => ({ text: `said ${at}`, severity: 'info', id: at + 1, at: '09:15:02' }),
  );
  const palette = view({ ...SESSION, notices });

  palette.mode = 'notices';

  const rows = palette.rows();

  assert.equal(rows.length, 20, 'every one the coordinator bounds is read');
  assert.equal(rows[0].name, 'said 19', 'the newest is nearest the filter');
  assert.equal(rows[19].name, 'said 0');
});
