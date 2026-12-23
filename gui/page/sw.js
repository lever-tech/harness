// The page's service worker. It caches nothing and answers no request: a phone
// shows a notification only through one, and a press on it comes back here with
// the session it was about.
self.addEventListener('notificationclick', (event) => {
  const session = event.notification.data ?? '';

  event.notification.close();
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((pages) => {
      const page = pages[0];

      if (!page) return self.clients.openWindow(session ? `./#${session}` : './');
      page.postMessage(session);
      return page.focus();
    }),
  );
});
