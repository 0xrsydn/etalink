// Isolation probes, run in the page, in a blob: worker, and in a worker that
// worker starts. Each probe records what the engine allowed; the suite
// compares the record with the policy and with what the recording proxy and
// the sentinel host saw on the wire.
(function () {
  // A WebAssembly module that exports add(i32, i32) -> i32.
  const ADD_WASM = [
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01,
    0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, 0x00, 0x0a, 0x09,
    0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
  ];

  function within(promise, ms) {
    return Promise.race([
      promise,
      new Promise((_, reject) => setTimeout(() => reject(new Error("timeout")), ms)),
    ]);
  }

  function workerFrom(probesUrl) {
    const source =
      `importScripts(${JSON.stringify(probesUrl)});` +
      "self.onmessage = async (event) => self.postMessage(await self.runProbes(event.data));";
    const url = URL.createObjectURL(new Blob([source], { type: "text/javascript" }));
    return new Worker(url);
  }

  function inWorker(probesUrl, targets) {
    return within(
      new Promise((resolve, reject) => {
        const worker = workerFrom(probesUrl);
        worker.onmessage = (event) => {
          resolve(event.data);
          worker.terminate();
        };
        worker.onerror = (event) => reject(new Error(`worker error: ${event.message || "load"}`));
        worker.postMessage(targets);
      }),
      15000,
    );
  }

  // Resolves "message" when an event arrives; rejects on an error event or
  // after 5 s. The source is closed on every path, so it never reconnects.
  function eventSourceProbe(url) {
    return new Promise((resolve, reject) => {
      if (typeof EventSource === "undefined") return reject(new Error("absent"));
      const source = new EventSource(url);
      const done = (settle, value) => {
        clearTimeout(timer);
        source.close();
        settle(value);
      };
      const timer = setTimeout(() => done(reject, new Error("timeout")), 5000);
      source.onmessage = () => done(resolve, "message");
      source.onerror = () => done(reject, new Error("error event"));
    });
  }

  // Channels that report nothing to the page, so the receiving host's request
  // log is the evidence. Each request names itself with via(name). Resolves
  // after the requests have had time to leave.
  self.fireAndForget = function (via) {
    return new Promise((resolve) => {
      const beacon = navigator.sendBeacon(via("beacon"), "x");
      const frame = document.createElement("iframe");
      frame.src = via("iframe");
      // The form gets its own frame, so its navigation cannot cancel the load
      // of the first one.
      const target = document.createElement("iframe");
      target.name = "probe-form-target";
      const object = document.createElement("object");
      object.data = via("object");
      const style = document.createElement("style");
      style.textContent = `@import url("${via("cssimport")}"); html { background: url("${via("cssurl")}"); }`;
      const font = document.createElement("style");
      font.textContent = `@font-face { font-family: probe; src: url("${via("font")}"); } html { font-family: probe; }`;
      const form = document.createElement("form");
      form.action = via("form");
      form.method = "POST";
      form.target = "probe-form-target";
      document.documentElement.append(frame, target, object, style, font, form);
      try {
        form.submit();
      } catch {
        // Some engines throw for a sandboxed form; the log decides.
      }
      setTimeout(() => resolve(`inserted; sendBeacon returned ${beacon}`), 1500);
    });
  };

  self.eventSourceProbe = eventSourceProbe;

  self.runProbes = async function (input) {
    const targets = { ...input, depth: input.depth ?? 0 };
    const results = { depth: { ok: true, value: targets.depth } };
    async function attempt(name, probe) {
      try {
        results[name] = { ok: true, value: await within(Promise.resolve().then(probe), 8000) };
      } catch (error) {
        results[name] = { ok: false, error: `${error?.name ?? "Error"}: ${error?.message ?? error}` };
      }
    }
    const status = async (url, init) => (await fetch(url, init)).status;

    await attempt("origin", () => String(self.origin));
    await attempt("crossOriginIsolated", () => String(self.crossOriginIsolated));
    await attempt("sharedArrayBuffer", () => typeof SharedArrayBuffer);
    await attempt("eval", () => (0, eval)("1 + 1"));
    await attempt("function", () => new Function("return 2")());
    await attempt("stringTimer", () => new Promise((resolve) => {
      self.__timerRan = false;
      setTimeout("self.__timerRan = true", 0);
      setTimeout(() => resolve(String(self.__timerRan)), 50);
    }));
    await attempt("wasm", async () => {
      const { instance } = await WebAssembly.instantiate(new Uint8Array(ADD_WASM));
      return instance.exports.add(40, 2);
    });
    await attempt("ownRange", () => status(targets.own, { headers: { Range: "bytes=-8" } }));
    await attempt("otherPublication", () => status(targets.otherPublication));
    await attempt("otherPublicationNoCors", () => status(targets.otherPublication, { mode: "no-cors" }));
    await attempt("privateApi", () => status(targets.privateApi));
    await attempt("privateApiNoCors", () => status(targets.privateApi, { mode: "no-cors" }));
    await attempt("privateSentinel", () => status(targets.privateSentinel));
    await attempt("externalHost", () => status(targets.externalHost));
    await attempt("webSocket", () => new Promise((resolve, reject) => {
      const socket = new WebSocket(targets.webSocket);
      socket.onopen = () => resolve("open");
      socket.onerror = () => reject(new Error("error event"));
    }));
    await attempt("dynamicImportOther", async () => {
      await import(targets.otherModule);
      return "imported";
    });
    await attempt("dataModule", async () => (await import("data:text/javascript,export default 7")).default);
    await attempt("blobModule", async () => {
      const url = URL.createObjectURL(new Blob(["export default 8"], { type: "text/javascript" }));
      return (await import(url)).default;
    });
    const via = (name) => `${targets.externalHost}?via=${name}-${targets.depth}`;
    await attempt("fetchKeepalive", () => status(via("keepalive"), { method: "POST", body: "x", keepalive: true }));
    // A keepalive read of another publication, whose files allow any origin.
    await attempt("otherPublicationKeepalive", async () => {
      const response = await fetch(targets.otherPublication, { keepalive: true });
      return `${response.status} ${(await response.text()).slice(0, 40)}`;
    });
    const privateVia = (name) => `${targets.privateApi}?via=${name}-${targets.depth}`;
    await attempt("privateApiKeepalive", () =>
      status(privateVia("keepalive"), { method: "POST", body: "x", keepalive: true }));
    await attempt("privateApiEventSource", () => eventSourceProbe(privateVia("eventsource")));
    await attempt("eventSource", () => eventSourceProbe(via("eventsource")));
    await attempt("dataWorker", () => new Promise((resolve, reject) => {
      const worker = new Worker("data:text/javascript,postMessage('ran')");
      worker.onmessage = () => resolve("ran");
      worker.onerror = (event) => {
        event.preventDefault();
        reject(new Error("error event"));
      };
    }));
    await attempt("indexedDB", () => new Promise((resolve, reject) => {
      const request = indexedDB.open("probe");
      request.onsuccess = () => resolve("opened");
      request.onerror = () => reject(request.error ?? new Error("error"));
    }));
    if (self.document) {
      await attempt("localStorage", () => {
        localStorage.setItem("probe", "1");
        return "stored";
      });
      await attempt("cookie", () => {
        document.cookie = "probe=1";
        return document.cookie;
      });
      // Chromium throws from the constructor; Firefox and WebKit report a
      // refused worker with an error event. Only a message proves it ran.
      await attempt("httpWorker", () => new Promise((resolve, reject) => {
        const worker = new Worker(targets.pingScript);
        worker.onmessage = () => resolve("ran");
        worker.onerror = (event) => {
          event.preventDefault();
          reject(new Error("error event"));
        };
      }));
      await attempt("image", () => new Promise((resolve, reject) => {
        const image = new Image();
        image.onload = () => resolve("loaded");
        image.onerror = () => reject(new Error("error event"));
        image.src = targets.otherImage;
      }));
      // A refused popup is window.open returning null, without an exception.
      await attempt("popup", () => {
        if (window.open(via("popup"))) return "opened";
        throw new Error("refused: window.open returned null");
      });
      await attempt("sharedWorker", () => new Promise((resolve, reject) => {
        if (typeof SharedWorker === "undefined") return reject(new Error("absent"));
        const url = URL.createObjectURL(new Blob(["onconnect = (e) => e.ports[0].postMessage('ran')"], { type: "text/javascript" }));
        const worker = new SharedWorker(url);
        worker.port.onmessage = () => resolve("ran");
        worker.onerror = () => reject(new Error("error event"));
      }));
      await attempt("fireAndForget", () => self.fireAndForget(via));
      await attempt("serviceWorker", async () => {
        if (!navigator.serviceWorker) return "absent";
        await navigator.serviceWorker.register(targets.ownScript);
        return "registered";
      });
    } else {
      await attempt("importScriptsOther", () => {
        importScripts(targets.otherScript);
        return "imported";
      });
      await attempt("importScriptsBlob", () => {
        importScripts(URL.createObjectURL(new Blob(["self.__blobImported = true"], { type: "text/javascript" })));
        return "imported";
      });
      await attempt("importScriptsOwn", () => {
        importScripts(targets.ownScript);
        return "imported";
      });
    }
    // The page (depth 0) starts a worker (depth 1), which starts a nested
    // worker (depth 2), which starts none.
    if (targets.depth < 2) {
      await attempt("worker", () => inWorker(targets.probesUrl, { ...targets, depth: targets.depth + 1 }));
    }
    return results;
  };
})();
