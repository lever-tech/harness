import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Notifier } from '../site/notify.mjs';

/** A device: what it keeps, what it lets a page do, and what it showed. */
function device({ permission = 'granted', page = true, store = new Map() } = {}) {
  const shown = [];

  class Notification {
    static permission = permission;

    constructor(title, options) {
      if (!page) throw new TypeError('Illegal constructor');
      shown.push({ by: 'page', title, options, notification: this });
    }

    close() {}
  }

  const worker = {
    showNotification: async (title, options) => {
      shown.push({ by: 'worker', title, options });
    },
  };
  const scope = {
    Notification,
    navigator: { serviceWorker: { register: async () => worker, addEventListener() {} } },
    localStorage: { getItem: (key) => store.get(key) ?? null, setItem: (key, value) => store.set(key, value) },
  };

  return { scope, shown, store };
}

const RING = { session: 'a', title: 'fix login', body: 'asks you' };

test('a ring is shown once for two tabs, and a click opens its session', async () => {
  const one = device();
  const two = device({ store: one.store });
  const opened = [];

  await new Notifier((session) => opened.push(session), one.scope).show(RING);
  await new Notifier(() => {}, two.scope).show(RING);

  assert.equal(one.shown.length, 1);
  assert.equal(two.shown.length, 0);
  assert.equal(one.shown[0].title, 'fix login');
  one.shown[0].notification.onclick();
  assert.deepEqual(opened, ['a']);
});

test('a device whose page may not show one shows it by the worker', async () => {
  const phone = device({ page: false });
  const notifier = new Notifier(() => {}, phone.scope);

  await Promise.resolve();
  await notifier.show(RING);
  assert.deepEqual(phone.shown.map(({ by, title }) => [by, title]), [['worker', 'fix login']]);
});

test('nothing is shown where the person has not allowed it, or nothing can', async () => {
  const denied = device({ permission: 'denied' });

  await new Notifier(() => {}, denied.scope).show(RING);
  assert.equal(denied.shown.length, 0);
  assert.equal(new Notifier(() => {}, {}).permission(), 'none');
});
