// Phone app service worker (P12-T4). Caches the app shell only, so the app opens without
// a round trip and says "can't reach your PC" when the PC is off. Never caches the API,
// media (proxies, sprites) or exports: those stay on the PC.
const SHELL = "dailies-shell-v1";

self.addEventListener("install", (e) => {
  e.waitUntil(
    caches
      .open(SHELL)
      .then((c) => c.addAll(["/m/", "/m/manifest.webmanifest"]))
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== SHELL).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (e) => {
  const req = e.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith("/m/api/") || url.pathname.startsWith("/m/media/")) return;

  // The page itself: network first (a new build shows up at once), the cached copy offline.
  if (req.mode === "navigate") {
    e.respondWith(
      fetch(req)
        .then((r) => {
          if (r.ok) {
            const copy = r.clone();
            caches.open(SHELL).then((c) => c.put("/m/", copy));
          }
          return r;
        })
        .catch(() => caches.match("/m/").then((r) => r ?? Response.error())),
    );
    return;
  }

  // Hashed bundles and icons: cache first, filled on first use.
  if (url.pathname.startsWith("/m/assets/") || url.pathname.startsWith("/m/icons/")) {
    e.respondWith(
      caches.match(req).then(
        (hit) =>
          hit ??
          fetch(req).then((r) => {
            if (r.ok) {
              const copy = r.clone();
              caches.open(SHELL).then((c) => c.put(req, copy));
            }
            return r;
          }),
      ),
    );
  }
});
