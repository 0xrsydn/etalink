// Probes what a page may do in its origin. Every probe records an outcome;
// none may throw past `attempt`. The suite reads `window.__result`.
(async () => {
  const result = {};
  const mark = location.host;
  const attempt = async (name, probe) => {
    try {
      result[name] = { ok: true, value: await probe() };
    } catch (error) {
      result[name] = { ok: false, error: String((error && error.name) || error) };
    }
  };
  await attempt("origin", () => self.origin);
  await attempt("version", () => self.SITE_VERSION || 1);
  await attempt("localStorageBefore", () => localStorage.getItem("marker"));
  await attempt("visits", () => {
    const visits = Number(localStorage.getItem("visits") || 0) + 1;
    localStorage.setItem("visits", String(visits));
    localStorage.setItem("marker", mark);
    return visits;
  });
  await attempt("indexedDB", () => new Promise((resolve, reject) => {
    const open = indexedDB.open("probe", 1);
    open.onupgradeneeded = () => open.result.createObjectStore("store");
    open.onerror = () => reject(open.error);
    open.onsuccess = () => {
      const transaction = open.result.transaction("store", "readwrite");
      const store = transaction.objectStore("store");
      const before = store.get("marker");
      before.onsuccess = () => store.put(mark, "marker");
      transaction.oncomplete = () => resolve(before.result === undefined ? null : before.result);
      transaction.onerror = () => reject(transaction.error);
    };
  }));
  await attempt("cookie", () => {
    const before = document.cookie;
    document.cookie = "marker=" + mark.split(":")[0] + "; Path=/; SameSite=Lax";
    return { before, after: document.cookie };
  });
  await attempt("cacheStorage", async () => {
    const cache = await caches.open("probe");
    const before = (await cache.keys()).length;
    await cache.put("/cached", new Response(mark));
    return before;
  });
  await attempt("worker", () => new Promise((resolve, reject) => {
    const worker = new Worker("worker.js");
    worker.onmessage = (event) => resolve(event.data);
    worker.onerror = () => reject(new Error("worker failed"));
  }));
  await attempt("serviceWorker", async () => {
    const registration = await navigator.serviceWorker.register("sw.js");
    return new URL(registration.scope).pathname;
  });
  await attempt("crossOriginIsolated", () => self.crossOriginIsolated === true);
  await attempt("sharedArrayBuffer", () => new SharedArrayBuffer(8).byteLength);
  await attempt("wasm", async () => {
    await WebAssembly.instantiate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
    return true;
  });
  await attempt("ownFile", async () => (await fetch("data.json")).status);
  await attempt("ownRange", async () => {
    const response = await fetch("data.json", { headers: { Range: "bytes=0-3" } });
    return [response.status, (await response.text()).length];
  });
  // Requests the policy must refuse. `no-cors` resolves for any reachable
  // URL, so a rejection is the policy and not CORS.
  const probes = JSON.parse(new URLSearchParams(location.search).get("probes") || "{}");
  for (const [name, url] of Object.entries(probes)) {
    await attempt("fetch:" + name, async () => (await fetch(url, { mode: "no-cors" })).type);
    await attempt("image:" + name, () => new Promise((resolve, reject) => {
      const image = new Image();
      image.onload = () => resolve("loaded");
      image.onerror = () => reject(new Error("blocked"));
      image.src = url;
    }));
    await attempt("frame:" + name, () => new Promise((resolve, reject) => {
      const frame = document.createElement("iframe");
      const blocked = (event) => {
        if (event.effectiveDirective === "frame-src") reject(new Error("blocked"));
      };
      document.addEventListener("securitypolicyviolation", blocked, { once: true });
      frame.onload = () => setTimeout(() => resolve("loaded"), 200);
      frame.src = url;
      document.documentElement.appendChild(frame);
    }));
  }
  window.__result = result;
})();
