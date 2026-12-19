// drover service worker (fallback when --ui-dir has no sw.js): Web Push alerts only, no caching.
// A push shows its title/body; a tap focuses an open drover tab on the alert's url, or opens one.
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
self.addEventListener('push', (e) => {
  let j = {};
  try { j = e.data ? e.data.json() : {}; } catch (_) { j = { body: e.data ? e.data.text() : '' }; }
  e.waitUntil(self.registration.showNotification(j.title || 'drover', {
    body: j.body || '',
    tag: j.tag || undefined,
    // A repeat alert under the same tag (a repo rate-limited again) should buzz again, not replace silently.
    renotify: !!j.tag,
    data: j.url || '/',
  }));
});
self.addEventListener('notificationclick', (e) => {
  e.notification.close();
  const url = new URL(e.notification.data || '/', self.location.origin).href;
  e.waitUntil(self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((ws) => {
    const w = ws.find((c) => new URL(c.url).origin === self.location.origin);
    if (!w) return self.clients.openWindow(url);
    // Focus first, while the tap still counts as user activation. navigate() rejects for a tab this worker
    // doesn't control (e.g. after a hard reload), so fall back to opening the alert's page.
    return w.focus()
      .then((f) => (f || w).navigate(url))
      .catch(() => self.clients.openWindow(url));
  }));
});
