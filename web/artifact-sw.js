// Public offline notice only. Never store navigations, APIs, documents or tokens.
const CACHE = 'harness-artifact-shell-v1';
const PUBLIC = ['/artifact-offline.html', '/artifact-offline.js', '/app.css', '/icon.svg', '/artifact-icon-192.png', '/artifact-icon-512.png'];
const TYPES = ['text/html', 'javascript', 'text/css', 'image/svg+xml', 'image/png', 'image/png'];
self.addEventListener('install', event => {
  event.waitUntil((async () => {
    const cache = await caches.open(CACHE);
    for (let i = 0; i < PUBLIC.length; i++) {
      // Transport gates may need same-origin access cookies. The app marks only
      // these generic files; a gate's HTML challenge must never enter this cache.
      const response = await fetch(PUBLIC[i], { credentials: 'same-origin', cache: 'reload', redirect: 'error' });
      if (!response.ok || response.redirected || new URL(response.url).pathname !== PUBLIC[i]
          || response.headers.get('x-harness-public-asset') !== 'artifact-shell-v1'
          || !response.headers.get('content-type')?.includes(TYPES[i])) throw new Error('Public shell unavailable');
      await cache.put(PUBLIC[i], response);
    }
    await self.skipWaiting();
  })());
});
self.addEventListener('activate', event => event.waitUntil((async () => {
  for (const key of await caches.keys()) if (key.startsWith('harness-artifact-shell-') && key !== CACHE) await caches.delete(key);
  await self.clients.claim();
})()));
self.addEventListener('fetch', event => {
  const request = event.request;
  const url = new URL(request.url);
  if (request.method !== 'GET' || url.origin !== self.location.origin || request.headers.has('authorization') || url.search) return;
  if (PUBLIC.includes(url.pathname)) {
    event.respondWith(caches.open(CACHE).then(cache => cache.match(url.pathname)).then(hit => hit || fetch(request)));
  } else if (request.mode === 'navigate' && /^\/artifact-app\/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(url.pathname)) {
    // Successful online HTML is never cached (it may carry a per-response CSP nonce).
    event.respondWith(fetch(request).catch(async () => (await caches.open(CACHE)).match('/artifact-offline.html')));
  }
});
