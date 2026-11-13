/* Feather shell cache. API calls always go to the network. */
const CACHE = 'feather-shell-v4';
const SHELL = ['/', '/mobile.css', '/mobile.js', '/icon.svg', '/manifest.webmanifest'];

self.addEventListener('install', (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys().then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k)))).then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (url.origin !== self.location.origin || url.pathname.startsWith('/api/')) return;
  event.respondWith(
    caches.match(event.request).then((hit) => hit || fetch(event.request).then((res) => {
      const copy = res.clone();
      caches.open(CACHE).then((cache) => cache.put(event.request, copy)).catch(() => {});
      return res;
    }))
  );
});

/* Web Push. The hub sends an encrypted JSON payload; the browser decrypts it
   before this handler runs, so only the fields below are visible here. */
self.addEventListener('push', (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch (err) {
    data = {};
  }
  const title = data.title || 'Feather';
  const options = {
    body: data.body || 'New message',
    tag: data.tag || 'feather',
    icon: '/icon.svg',
    badge: '/icon.svg',
    data: { conv: data.conv || 0 },
  };
  event.waitUntil(self.registration.showNotification(title, options));
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const conv = event.notification.data && event.notification.data.conv;
  const target = conv ? '/?chat=' + conv : '/';
  event.waitUntil((async () => {
    const all = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
    for (const client of all) {
      if ('focus' in client) {
        await client.focus();
        if (conv) client.postMessage({ openConv: conv });
        return;
      }
    }
    await self.clients.openWindow(target);
  })());
});
