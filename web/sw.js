// Service worker: precache the whole app (stamped at build time) and serve
// cache-first so launches are instant and work offline.
const VERSION = "__VERSION__";
const CACHE = "focus-" + VERSION;
const PRECACHE = __PRECACHE__;

self.addEventListener("install", (e) => {
  // cache: "reload" skips the browser's HTTP cache: Cloudflare rewrites our "no-cache" to a
  // 4-hour max-age on .js files, which would otherwise install a new version with stale code.
  e.waitUntil(
    caches.open(CACHE)
      .then((c) => c.addAll(PRECACHE.map((u) => new Request(u, { cache: "reload" }))))
      .then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k.startsWith("focus-") && k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

// The page asks which version is running (shown in Settings).
self.addEventListener("message", (e) => {
  if (e.data === "version" && e.ports[0]) e.ports[0].postMessage(VERSION);
});

// A reminder was clicked: bring Focus forward and open the item (see checkReminders in app.js).
self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const id = e.notification.data?.id;
  e.waitUntil((async () => {
    const wins = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    const w = wins.find((c) => c.focused) || wins[0];
    if (w) {
      await w.focus().catch(() => {});
      if (id) w.postMessage({ open: id });
    } else {
      await self.clients.openWindow(id ? "./?open=" + encodeURIComponent(id) : "./");
    }
  })());
});

self.addEventListener("fetch", (e) => {
  const req = e.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return; // never touch WebDAV traffic
  e.respondWith(
    caches.match(req, { ignoreSearch: true }).then((hit) => {
      if (hit) return hit;
      if (req.mode === "navigate") return caches.match("./");
      return fetch(req);
    })
  );
});
