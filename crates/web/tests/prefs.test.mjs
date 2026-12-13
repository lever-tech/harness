// The preferences: what this device keeps (`device.mjs`) and the rows the panel
// draws of everything the page may set (`prefRows`). No DOM: storage is a map
// and a row is data, so this is the page's own accounting of a choice.
import assert from 'node:assert/strict';
import { test } from 'node:test';

globalThis.matchMedia = () => ({ matches: false, addEventListener() {} });

const { DEVICE_KEY, DEVICE_SCHEMA, isDevice, readDevice, sendsOn, writeDevice } = await import('../site/device.mjs');
const { offered, prefRows } = await import('../site/views/prefs.mjs');

/** A storage that keeps what it is given, as `localStorage` does. */
function memory(initial = {}) {
  const held = new Map(Object.entries(initial));

  return {
    held,
    getItem: (key) => (held.has(key) ? held.get(key) : null),
    setItem: (key, value) => held.set(key, String(value)),
    removeItem: (key) => held.delete(key),
  };
}

const DEFAULTS = Object.fromEntries(DEVICE_SCHEMA.map((row) => [row.key, row.default]));

test('a device that kept nothing reads as the defaults', () => {
  assert.deepEqual(readDevice(memory()), DEFAULTS);
});

test('what this page never wrote reads as the defaults, and stops nothing', () => {
  for (const junk of ['not json', '[1,2]', 'null', '{"column":"huge","send":7}']) {
    assert.deepEqual(readDevice(memory({ [DEVICE_KEY]: junk })), DEFAULTS, junk);
  }

  const throwing = { getItem() { throw new Error('restricted'); } };

  assert.deepEqual(readDevice(throwing), DEFAULTS, 'storage that refuses to be read');
});

test('a choice is kept, and only what differs from the defaults is written', () => {
  const storage = memory();
  const after = writeDevice(storage, 'column', 'wide');

  assert.equal(after.column, 'wide');
  assert.deepEqual(JSON.parse(storage.held.get(DEVICE_KEY)), { column: 'wide' });
  assert.deepEqual(readDevice(storage), after, 'and reads back as it was written');

  writeDevice(storage, 'send', 'ctrl+enter');
  assert.deepEqual(JSON.parse(storage.held.get(DEVICE_KEY)), { column: 'wide', send: 'ctrl+enter' });

  writeDevice(storage, 'column', 'normal');
  writeDevice(storage, 'send', 'enter');
  assert.equal(storage.held.has(DEVICE_KEY), false, 'every default again is no entry at all');
});

test('a key or a value the schema does not have is refused, not dropped', () => {
  assert.throws(() => writeDevice(memory(), 'theme', 'dark'), /no device setting `theme`/);
  assert.throws(() => writeDevice(memory(), 'column', 'huge'), /`column` is one of normal, wide; not `huge`/);

  const full = { getItem: () => null, setItem() { throw new Error('quota'); }, removeItem() {} };

  assert.throws(() => writeDevice(full, 'column', 'wide'), /quota/, 'a write storage refused is said');
});

test('the server keeps its settings, the device its own', () => {
  assert.equal(isDevice('column'), true);
  assert.equal(isDevice('notify'), true);
  assert.equal(isDevice('theme'), false);
  assert.equal(isDevice('layout'), false);
});

test('which press sends is the device choice, and ctrl+enter always sends', () => {
  const press = (extra = {}) => ({ key: 'Enter', shiftKey: false, altKey: false, ctrlKey: false, metaKey: false, ...extra });

  assert.equal(sendsOn(press(), 'enter', false), true);
  assert.equal(sendsOn(press(), 'ctrl+enter', false), false, 'a bare Enter breaks the line under ctrl+enter');
  assert.equal(sendsOn(press({ ctrlKey: true }), 'ctrl+enter', false), true);
  assert.equal(sendsOn(press({ metaKey: true }), 'enter', false), true, 'cmd+enter sends under either');
  assert.equal(sendsOn(press({ shiftKey: true }), 'enter', false), false, 'shift+enter is always a new line');
  assert.equal(sendsOn(press(), 'enter', true), false, 'a touch keyboard return breaks the line');
  assert.equal(sendsOn(press({ ctrlKey: true }), 'enter', true), true);
  assert.equal(sendsOn({ ...press(), key: 'a' }, 'enter', false), false);
});

const SERVER = {
  schema: [
    { key: 'title', about: 'how a session is called', values: ['name', 'id', 'opening'], default: 'name' },
    { key: 'theme', about: 'the colours', values: ['system', 'light', 'dark'], default: 'system' },
    { key: 'ground', about: 'painted or ruled', values: ['solid', 'clear'], default: 'solid' },
  ],
  values: { theme: 'dark' },
};

/** Every setting the page has, as `web.mjs` merges them. */
const all = (server, device = DEFAULTS) => ({
  schema: [...(server?.schema ?? []), ...DEVICE_SCHEMA],
  values: { ...(server?.values ?? {}), ...device },
});

test('the rows are the server settings, then the device ones, each saying who keeps it', () => {
  const rows = prefRows(all(SERVER), isDevice);

  assert.deepEqual(rows.map((row) => [row.key, row.where]), [
    ['title', 'server'],
    ['theme', 'server'],
    ...DEVICE_SCHEMA.map((row) => [row.key, 'device']),
  ]);
  assert.equal(rows.find((row) => row.key === 'theme').now, 'dark', 'a value the server holds');
  assert.equal(rows.find((row) => row.key === 'title').now, 'name', 'and the default where it holds none');
});

test('a setting with one value to take is no choice, and no row', () => {
  assert.deepEqual(offered(SERVER.schema[2], {}), ['solid'],
    'the clear ground is a desktop host one, not offered in a page');
  assert.ok(!prefRows(all(SERVER), isDevice).some((row) => row.key === 'ground'));

  const held = { ...SERVER, values: { ground: 'clear' } };

  assert.deepEqual(prefRows(all(held), isDevice).find((row) => row.key === 'ground').values, ['solid', 'clear'],
    'a value the server already holds is listed, so the one that is now is never lost');
});

test('a server that said nothing leaves the device settings standing', () => {
  assert.deepEqual(prefRows(all(null), isDevice).map((row) => row.key), DEVICE_SCHEMA.map((row) => row.key));
});
