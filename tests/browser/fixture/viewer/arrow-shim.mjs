// The members of "apache-arrow" that duckdb-browser.mjs 1.32.0 reads, taken
// from the UMD build's global. A missing member fails loudly in the suite.
const Arrow = globalThis.Arrow;
if (!Arrow) {
  throw new Error("vendor/Arrow.es2015.min.js did not define globalThis.Arrow");
}
export const Type = Arrow.Type;
export const Table = Arrow.Table;
export const RecordBatchReader = Arrow.RecordBatchReader;
export const tableToIPC = Arrow.tableToIPC;
export const tableFromIPC = Arrow.tableFromIPC;
