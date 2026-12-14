// Fixture viewer: DuckDB-WASM (single-threaded "eh" build) in one blob:
// worker, reading this version's Parquet file over HTTP ranges.
//
// An opaque-origin document cannot construct a worker from an HTTP URL, so the
// worker is a blob: whose only statement imports the real worker script by its
// absolute URL inside this version route. The worker inherits the page's
// content security policy.
import * as duckdb from "./vendor/duckdb-browser.mjs";

const base = new URL("./", document.baseURI).href;
const absolute = (path) => new URL(path, base).href;

export function blobWorker(scriptUrl) {
  const bootstrap = `importScripts(${JSON.stringify(scriptUrl)});`;
  const url = URL.createObjectURL(new Blob([bootstrap], { type: "text/javascript" }));
  return new Worker(url);
}

let opened;
async function open() {
  const started = performance.now();
  const worker = blobWorker(absolute("vendor/duckdb-browser-eh.worker.js"));
  const db = new duckdb.AsyncDuckDB(new duckdb.VoidLogger(), worker);
  await db.instantiate(absolute("vendor/duckdb-eh.wasm"));
  await db.open({
    query: { castBigIntToDouble: true },
    // Read Parquet with HTTP ranges only. Without this, DuckDB-WASM 1.32.0
    // downloads the whole file on first use. With it, a server that cannot
    // answer the reader's ranges makes the query fail instead of silently
    // fetching everything.
    filesystem: { reliableHeadRequests: true, allowFullHTTPReads: false, forceFullHTTPReads: false },
    // Extension signatures stay checked.
    allowUnsignedExtensions: false,
  });
  const conn = await db.connect();
  // Extensions come only from this bundle: the signed Parquet extension sits
  // under ext/ in the repository layout DuckDB expects
  // ({repository}/{version}/{platform}/{name}.duckdb_extension.wasm). Nothing
  // is loaded implicitly.
  await conn.query("SET autoinstall_known_extensions = false");
  await conn.query("SET autoload_known_extensions = false");
  await conn.query(`SET custom_extension_repository = '${absolute("ext")}'`);
  await conn.query("LOAD parquet");
  await db.registerFileURL(
    "laws.parquet",
    absolute("data/laws.parquet"),
    duckdb.DuckDBDataProtocol.HTTP,
    false,
  );
  return { db, conn, openMs: performance.now() - started };
}

const longTasks = [];
let longTaskObserver = null;
try {
  longTaskObserver = new PerformanceObserver((list) => {
    for (const entry of list.getEntries()) longTasks.push(entry.duration);
  });
  longTaskObserver.observe({ type: "longtask", buffered: true });
} catch {
  // Not every engine reports long tasks.
}

window.viewer = {
  base,
  version: await (async () => {
    const response = await fetch(absolute("version.json"));
    return (await response.json()).label;
  })(),
  async open() {
    opened ??= open();
    const { openMs } = await opened;
    return { openMs };
  },
  async query(sql) {
    opened ??= open();
    const { conn } = await opened;
    const started = performance.now();
    try {
      const table = await conn.query(sql);
      const rows = table.toArray().map((row) => row.toJSON());
      return { ok: true, rows, ms: performance.now() - started };
    } catch (error) {
      return { ok: false, error: String(error?.message ?? error), ms: performance.now() - started };
    }
  },
  // Started from a page task, not from the test driver's call stack: a
  // DevTools evaluation may be exempt from the policy's eval restriction.
  probes(targets) {
    return new Promise((resolve) => {
      setTimeout(() => self.runProbes(targets).then(resolve), 0);
    });
  },
  // takeRecords() drains entries the observer has not delivered yet.
  longTasks: () => {
    for (const entry of longTaskObserver?.takeRecords() ?? []) longTasks.push(entry.duration);
    return longTasks.slice();
  },
};
document.getElementById("status").textContent = "ready";
