'use strict';
// Plex Couch service worker: caches the app shell so the app opens even when the PC is off.
// /api/* is never cached (always network); the page shows "PC-ul nu răspunde" when it fails.
// Posters (/img/*) are cached in their own bounded cache (least recently used out), so they show
// offline too. The page keeps its own copy of the last /api answers (app.js, Cache API).

const VERSION = 'plex-couch-v15';
const IMG_CACHE = 'plex-couch-img-v1';
const IMG_MAX = 300;
const IMG_TIMEOUT_MS = 8000;
const SHELL = [
  '/',
  '/app.js',
  '/style.css',
  '/tokens.css',
  '/fonts/figtree-latin.woff2',
  '/fonts/figtree-latin-ext.woff2',
  '/manifest.webmanifest',
  '/icon.svg',
  '/icon-192.png',
  '/icon-512.png',
  '/icon-maskable-512.png',
  '/apple-touch-icon.png',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(VERSION)
      .then((cache) => cache.addAll(SHELL.map((u) => new Request(u, { cache: 'reload' }))))
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== VERSION && k !== IMG_CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

// Keep the poster cache small: drop the least recently used entries beyond IMG_MAX.
async function trimImages(cache) {
  const keys = await cache.keys();
  for (let i = 0; i < keys.length - IMG_MAX; i++) await cache.delete(keys[i]);
}

function posterFromCacheFirst(event, url) {
  event.respondWith(
    caches.open(IMG_CACHE).then(async (cache) => {
      const cached = await cache.match(url.pathname);
      if (cached) {
        // Used again: to the end of the list, so it is the last to go.
        const copy = cached.clone();
        event.waitUntil(cache.delete(url.pathname).then(() => cache.put(url.pathname, copy)).catch(() => {}));
        return cached;
      }
      let res;
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), IMG_TIMEOUT_MS);
      try {
        res = await fetch(event.request, { signal: ctrl.signal });
      } catch (e) {
        return new Response('', { status: 504 });
      } finally {
        clearTimeout(timer);
      }
      // Only real images; a 401 or 404 must not stick.
      const type = res.headers.get('Content-Type') || '';
      if (res.ok && res.status === 200 && type.startsWith('image/')) {
        event.waitUntil(cache.put(url.pathname, res.clone()).then(() => trimImages(cache)));
      }
      return res;
    }),
  );
}

self.addEventListener('fetch', (event) => {
  const req = event.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/api/')) return; // network only, never cached
  if (url.pathname.startsWith('/img/')) return posterFromCacheFirst(event, url);

  const key = req.mode === 'navigate' ? '/' : url.pathname;
  if (!SHELL.includes(key)) return;

  // Stale-while-revalidate: answer from the cache at once (instant start, works offline),
  // refresh the cached copy in the background for the next launch.
  event.respondWith(
    caches.open(VERSION).then(async (cache) => {
      const cached = await cache.match(key);
      const network = fetch(key, { cache: 'no-cache' })
        .then((res) => {
          if (res && res.ok) cache.put(key, res.clone());
          return res;
        })
        .catch(() => null);
      if (cached) {
        event.waitUntil(network);
        return cached;
      }
      const res = await network;
      return res || new Response('PC-ul nu răspunde.', {
        status: 503, headers: { 'Content-Type': 'text/plain; charset=utf-8' },
      });
    }),
  );
});
