// A service worker with no fetch handler: registration is the probe.
self.addEventListener("install", () => self.skipWaiting());
