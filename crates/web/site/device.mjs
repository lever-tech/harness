// What this device keeps of the page, apart from what the server keeps: the
// column a conversation reads in, how a prompt is sent, whether the page
// moves, and whether it may tell the system a session wants the person. Each
// belongs to one screen — a phone and a desk want different answers — so the
// server never hears of them (`prefs.rs` says the same of the rail's width).
//
// No DOM: storage is handed in, and what a value looks like on the page is
// `web.mjs`'s to draw. `theme.js` reads the same key before the first paint.

export const DEVICE_KEY = 'lh.device.v1';

/** Every device setting there is, in the shape the server states its own. */
export const DEVICE_SCHEMA = [
  {
    key: 'column',
    about: 'how wide a conversation reads',
    values: ['normal', 'wide'],
    default: 'normal',
  },
  {
    key: 'send',
    about: 'the key that sends a prompt; the other one breaks the line',
    values: ['enter', 'ctrl+enter'],
    default: 'enter',
  },
  {
    key: 'motion',
    about: 'whether work in progress shines',
    values: ['system', 'reduced'],
    default: 'system',
  },
  {
    key: 'notify',
    about: 'tell the system when a session asks, fails or finishes',
    values: ['on', 'off'],
    default: 'on',
  },
];

/** The setting `key` is, or null where this device keeps no such setting. */
function setting(key) {
  return DEVICE_SCHEMA.find((row) => row.key === key) ?? null;
}

/** Whether `key` is this device's to keep, not the server's. */
export function isDevice(key) {
  return setting(key) !== null;
}

/**
 * The values this device keeps, every key present: what storage holds where
 * it holds a value the schema takes, and the default everywhere else. Storage
 * that throws, holds nothing, or holds what this page never wrote all read as
 * the defaults — a page is never stopped by its own cache.
 */
export function readDevice(storage) {
  let saved = {};

  try {
    const parsed = JSON.parse(storage.getItem(DEVICE_KEY) ?? '{}');

    if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) saved = parsed;
  } catch {
    saved = {};
  }

  const values = {};

  for (const row of DEVICE_SCHEMA) {
    const held = saved[row.key];

    values[row.key] = row.values.includes(held) ? held : row.default;
  }

  return values;
}

/**
 * Keeps `value` for `key`, writing only what differs from the defaults, and
 * returns the values now kept. Throws where the key or the value is not one
 * the schema has, and where storage refuses the write: a choice that is not
 * kept is said, never dropped.
 */
export function writeDevice(storage, key, value) {
  const row = setting(key);

  if (row === null) throw new Error(`no device setting \`${key}\``);
  if (!row.values.includes(value)) throw new Error(`\`${key}\` is one of ${row.values.join(', ')}; not \`${value}\``);

  const values = { ...readDevice(storage), [key]: value };
  const kept = {};

  for (const each of DEVICE_SCHEMA) {
    if (values[each.key] !== each.default) kept[each.key] = values[each.key];
  }

  if (Object.keys(kept).length === 0) storage.removeItem(DEVICE_KEY);
  else storage.setItem(DEVICE_KEY, JSON.stringify(kept));

  return values;
}

/**
 * Whether a key press sends the draft: `send` is the device's choice, and a
 * touch keyboard's return always breaks the line, its send being the button.
 * Ctrl or Cmd with Enter sends whatever the choice is, so the one chord that
 * works everywhere keeps working.
 */
export function sendsOn(event, send, touch) {
  if (event.key !== 'Enter' || event.shiftKey || event.altKey) return false;
  if (event.ctrlKey || event.metaKey) return true;

  return send === 'enter' && !touch;
}
