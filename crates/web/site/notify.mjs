// A ring of the coordinator's, as the device shows it. Which need rings and
// when is the coordinator's; whether the device lets a page ring is the
// browser's, and how it is shown is all that is decided here.

const LAST_KEY = 'lh.ring.v1';
const SAME_MS = 10_000;

export class Notifier {
  /** `onOpen(session)` is what a click on a ring asks for: null names none. */
  constructor(onOpen, scope = globalThis) {
    this.onOpen = onOpen;
    this.scope = scope;
    this.worker = null;

    const workers = scope.navigator?.serviceWorker;

    if (!workers || !this.supported()) return;
    // An origin that takes no worker still has the page's own notifications.
    workers
      .register('sw.js')
      .then((worker) => {
        this.worker = worker;
      })
      .catch(() => {});
    workers.addEventListener('message', (event) => this.onOpen(event.data?.session ?? null));
  }

  supported() {
    return typeof this.scope.Notification !== 'undefined';
  }

  /** `granted`, `denied`, `default`, or `none` where there is nothing to ask. */
  permission() {
    return this.supported() ? this.scope.Notification.permission : 'none';
  }

  /** Whether no other tab of this browser said the same a moment ago. */
  first(what) {
    const now = Date.now();

    try {
      const last = JSON.parse(this.scope.localStorage.getItem(LAST_KEY) ?? 'null');

      if (last?.what === what && now - last.at >= 0 && now - last.at < SAME_MS) return false;
      this.scope.localStorage.setItem(LAST_KEY, JSON.stringify({ what, at: now }));
    } catch {
      // Where nothing is kept, two tabs say it twice: better than never.
    }
    return true;
  }

  async show({ session = null, title, body }) {
    if (this.permission() !== 'granted' || !this.first(`${session}\n${body}`)) return;

    // One tag a session: a later ring takes the place of the one before it.
    const options = { body, tag: `lh:${session ?? ''}`, renotify: true, icon: 'icons/icon-192.png', data: { session } };

    try {
      const shown = new this.scope.Notification(title, options);

      shown.onclick = () => {
        shown.close();
        this.scope.focus?.();
        this.onOpen(session);
      };
    } catch {
      // A phone's page may not make one itself.
      await this.worker?.showNotification(title, options).catch(() => {});
    }
  }
}
