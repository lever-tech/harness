// The page's service worker. It caches nothing and answers no request: a phone
// shows a notification only through one, and a click on it comes back here.
self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((pages) => {
      const page = pages[0];

      if (!page) return undefined;
      page.postMessage({ session: event.notification.data?.session ?? null });
      return page.focus();
    }),
  );
});
