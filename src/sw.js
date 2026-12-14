// Offline support: when the server can't be reached, serve the page, the notes list
// and attachments from the last copies seen. Writes are queued by the page, not here.
const CACHE = 'textpod-v1';

self.addEventListener('install', (event) => {
    event.waitUntil(caches.open(CACHE).then((cache) => cache.add('/')));
    self.skipWaiting();
});

self.addEventListener('activate', (event) => {
    event.waitUntil(self.clients.claim());
});

self.addEventListener('fetch', (event) => {
    const url = new URL(event.request.url);
    // /sync/ is live data (the event stream never ends, so it can't be cached)
    if (event.request.method !== 'GET' || url.origin !== self.location.origin || url.pathname.startsWith('/sync/')) {
        return;
    }
    if (url.pathname.startsWith('/attachments/')) {
        // Uploads get unique names, so a cached copy stays valid.
        // shortcut: the cache only grows; add eviction if attachments get large.
        event.respondWith(caches.match(event.request).then((hit) => hit || fetchAndCache(event.request)));
    } else {
        event.respondWith(networkFirst(event.request));
    }
});

async function fetchAndCache(request, init) {
    const response = await fetch(request, init);
    if (response.ok) {
        const cache = await caches.open(CACHE);
        await cache.put(request, response.clone());
    }
    return response;
}

async function networkFirst(request) {
    try {
        // An unreachable tailnet host can hang for a long time; fall back to the cache quickly.
        return await fetchAndCache(request, { signal: AbortSignal.timeout(4000) });
    } catch (err) {
        // ignoreSearch: "/?q=..." is the same page as "/"
        const hit = await caches.match(request, { ignoreSearch: true });
        if (hit) {
            return hit;
        }
        throw err;
    }
}
