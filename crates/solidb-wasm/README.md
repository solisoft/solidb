# `solidb-wasm`

Embedded in-memory **SoliDB** compiled to `wasm32-unknown-unknown` using `solidb-kv`'s pure-Rust `engine-memory` backend (no `solistore` disk I/O, no cluster/network deps).

Includes:
- **Document & edge collections** (`create_collection`, `drop_collection`, `insert`, `bulk_insert`, `get`, `delete`)
- **SDBQL query engine** (`query` with optional JSON `bind_vars`) — filtering, joins, `COLLECT ... AGGREGATE`, graph traversals (`OUTBOUND`/`INBOUND`), vector similarity (`VECTOR_SIMILARITY`), mutations
- **SQL → SDBQL translator & runner** (`sql`, returns `{ sdbql, result }`)
- **Snapshot persistence** (`export_snapshot` / `import_snapshot`, preserving collection `kind` for IndexedDB/OPFS/file backup)

## Prerequisites

- Rust `wasm32-unknown-unknown` target:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- `wasm-bindgen-cli` matching the version in `Cargo.toml` (`0.2.126`):
  ```bash
  cargo install wasm-bindgen-cli --version 0.2.126
  ```

## Build & Bundle

```bash
scripts/build_wasm.sh
```

It builds the crate, writes the ES module bundle to `doc/public/wasm`, and runs
`tests/smoke.mjs` on it under Node. The bundle is not committed: run the script
once to use `/playground` locally. CI (`wasm` in `ci.yml`) runs it on every
change, and `deploy-www.yml` builds the bundle the live site serves.

Current bundle size (`doc/public/wasm/solidb_wasm_bg.wasm`): **~9.6 MB raw** / **~3.1 MB gzipped**.

## JavaScript Usage (Browser / Web Worker)

```js
import init, { SoliDb } from "./solidb_wasm.js";

await init();
const db = new SoliDb();
db.create_database("demo");
db.create_collection("demo", "users", "document");
db.bulk_insert("demo", "users", JSON.stringify([
  { _key: "alice", name: "Alice", country: "FR" },
  { _key: "bob", name: "Bob", country: "US" }
]));

const rows = JSON.parse(db.query("demo", "FOR u IN users FILTER u.country == @c RETURN u", JSON.stringify({ c: "FR" })));
const sqlOut = JSON.parse(db.sql("demo", "SELECT name FROM users WHERE country = 'FR'"));
const snapshot = db.export_snapshot("demo");
```

See the live browser demo at `/playground` (`doc/app/views/playground/index.html.slv` and `doc/public/wasm/worker.js`).

## Known Limitations

- Single-threaded (run inside a Web Worker to avoid blocking the UI thread).
- In-memory storage by default; persist via `export_snapshot`/`import_snapshot` (IndexedDB in the playground demo).
- Remote HTTP/LLM features (remote embeddings, `http_client`, cluster replication/sharding) are disabled on `wasm32`.
