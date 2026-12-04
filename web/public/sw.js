// WhaleTape's service worker: it shows the alerts the server pushes and
// opens the site when one is tapped. Nothing else. It has no fetch handler on
// purpose, so it never caches or serves a page: loading stays the network's.

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));

self.addEventListener('push', (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    data = { body: event.data ? event.data.text() : '' };
  }
  event.waitUntil(
    self.registration.showNotification(data.title || 'WhaleTape', {
      body: data.body || '',
      icon: '/icon-192.png?v=1',
      data: { url: data.url || '/' },
      // Each alert is its own: a newer one never replaces an unread one.
      timestamp: Date.now(),
    }),
  );
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const url = new URL(event.notification.data?.url || '/', self.location.origin);
  // Only this site is opened from a notification.
  const target = url.origin === self.location.origin ? url.href : self.location.origin + '/';
  event.waitUntil(
    (async () => {
      const open = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
      const tab = open.find((c) => new URL(c.url).origin === self.location.origin);
      if (tab) {
        if (target !== self.location.origin + '/' && 'navigate' in tab) await tab.navigate(target).catch(() => {});
        return tab.focus();
      }
      return self.clients.openWindow(target);
    })(),
  );
});
