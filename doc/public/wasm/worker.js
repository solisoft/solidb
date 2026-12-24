// Dedicated Web Worker running embedded SoliDB (solidb-wasm) off the main thread.
import init, { SoliDb } from "./solidb_wasm.js";

const DB_NAME = "demo";

const SEED_USERS = [
  { _key: "alice", name: "Alice Martin", country: "FR", role: "admin", active: true },
  { _key: "bob", name: "Bob Chen", country: "US", role: "engineer", active: true },
  { _key: "carol", name: "Carol Diaz", country: "ES", role: "designer", active: true },
  { _key: "dan", name: "Dan Okafor", country: "US", role: "engineer", active: false },
  { _key: "eve", name: "Eve Laurent", country: "FR", role: "product", active: true }
];

const SEED_ORDERS = [
  { _key: "o1", user: "alice", item: "Pro Plan", amount: 120, status: "paid" },
  { _key: "o2", user: "alice", item: "Extra Seats", amount: 60, status: "paid" },
  { _key: "o3", user: "bob", item: "Team Plan", amount: 240, status: "paid" },
  { _key: "o4", user: "carol", item: "Starter", amount: 29, status: "pending" },
  { _key: "o5", user: "eve", item: "Pro Plan", amount: 120, status: "paid" },
  { _key: "o6", user: "bob", item: "Support Add-on", amount: 90, status: "paid" }
];

const SEED_EVENTS = [
  { _key: "e1", type: "signup", user: "alice", ts: "2026-12-20T09:12:00Z" },
  { _key: "e2", type: "query", user: "bob", ts: "2026-12-21T14:03:00Z" },
  { _key: "e3", type: "upgrade", user: "alice", ts: "2026-12-22T18:45:00Z" },
  { _key: "e4", type: "query", user: "eve", ts: "2026-12-23T11:20:00Z" }
];

const SEED_FOLLOWS = [
  { _key: "f1", _from: "users/alice", _to: "users/bob", since: 2024 },
  { _key: "f2", _from: "users/alice", _to: "users/eve", since: 2025 },
  { _key: "f3", _from: "users/bob", _to: "users/carol", since: 2025 },
  { _key: "f4", _from: "users/eve", _to: "users/carol", since: 2026 },
  { _key: "f5", _from: "users/carol", _to: "users/dan", since: 2026 }
];

const SEED_ARTICLES = [
  { _key: "a1", title: "Distributed Consensus", topic: "systems", embedding: [0.92, 0.15, 0.10, 0.85] },
  { _key: "a2", title: "Query Optimization", topic: "databases", embedding: [0.88, 0.25, 0.20, 0.78] },
  { _key: "a3", title: "Vector Indexing HNSW", topic: "ai", embedding: [0.30, 0.95, 0.80, 0.40] },
  { _key: "a4", title: "CSS Grid Layouts", topic: "frontend", embedding: [0.05, 0.20, 0.90, 0.10] },
  { _key: "a5", title: "Hybrid Search with BM25", topic: "ai", embedding: [0.45, 0.88, 0.65, 0.55] }
];

const SEED_METRICS = [
  { region: "eu-west", service: "api", latency_ms: 14.2, requests: 1200 },
  { region: "eu-west", service: "api", latency_ms: 18.6, requests: 980 },
  { region: "eu-west", service: "search", latency_ms: 42.1, requests: 340 },
  { region: "us-east", service: "api", latency_ms: 21.4, requests: 1850 },
  { region: "us-east", service: "search", latency_ms: 39.0, requests: 510 },
  { region: "ap-south", service: "api", latency_ms: 28.5, requests: 760 }
];

let db = null;

function seedFresh() {
  db = new SoliDb();
  db.create_database(DB_NAME);
  db.create_collection(DB_NAME, "users", "document");
  db.create_collection(DB_NAME, "orders", "document");
  db.create_collection(DB_NAME, "events", "document");
  db.create_collection(DB_NAME, "follows", "edge");
  db.create_collection(DB_NAME, "articles", "document");
  db.bulk_insert(DB_NAME, "users", JSON.stringify(SEED_USERS));
  db.bulk_insert(DB_NAME, "orders", JSON.stringify(SEED_ORDERS));
  db.bulk_insert(DB_NAME, "events", JSON.stringify(SEED_EVENTS));
  db.bulk_insert(DB_NAME, "follows", JSON.stringify(SEED_FOLLOWS));
  db.bulk_insert(DB_NAME, "articles", JSON.stringify(SEED_ARTICLES));
  // Pre-seed one secondary, one full-text, and one vector index for the demo.
  try {
    db.create_index(DB_NAME, "users", "idx_users_country", JSON.stringify(["country"]), "persistent", false);
    db.create_fulltext_index(DB_NAME, "articles", "ft_articles_title", JSON.stringify(["title"]), 2);
    db.create_vector_index(DB_NAME, "articles", JSON.stringify({
      name: "vec_articles_embedding",
      field: "embedding",
      dimension: 4,
      metric: "Cosine"
    }));
  } catch (_) {}
  try {
    db.create_columnar(DB_NAME, "metrics", JSON.stringify([
      { name: "region", data_type: "string", nullable: false },
      { name: "service", data_type: "string", nullable: false },
      { name: "latency_ms", data_type: "float64", nullable: false },
      { name: "requests", data_type: "int64", nullable: false }
    ]));
    db.insert_columnar(DB_NAME, "metrics", JSON.stringify(SEED_METRICS));
    db.create_columnar_index(DB_NAME, "metrics", "region");
  } catch (err) {
    console.error("[solidb-wasm seed columnar]", err);
  }
}

function getStats() {
  const names = JSON.parse(db.list_collections(DB_NAME)).sort();
  return names.map((rawName) => {
    const isColumnar = rawName.startsWith("_columnar_");
    const name = isColumnar ? rawName.slice("_columnar_".length) : rawName;
    let count = 0;
    let indexCount = 0;
    try {
      const safe = name.replace(/`/g, "");
      const q = isColumnar
        ? `FOR r IN \`${safe}\` COLLECT WITH COUNT INTO c RETURN c`
        : `RETURN LENGTH(\`${safe}\`)`;
      const res = JSON.parse(db.query(DB_NAME, q, null));
      count = Array.isArray(res) && res.length ? res[0] : 0;
    } catch (err) {
      console.error("[solidb-wasm count]", name, err);
    }
    if (!isColumnar) {
      try {
        const idx = JSON.parse(db.list_indexes(DB_NAME, rawName));
        indexCount = (idx.indexes?.length || 0) + (idx.fulltext?.length || 0) + (idx.vector?.length || 0);
      } catch (_) {}
    }
    return { name, count, indexCount, isColumnar };
  });
}

function isWriteQuery(mode, src) {
  if (mode === "sql") {
    return /^\s*(INSERT|UPDATE|DELETE|CREATE|DROP)\b/i.test(src);
  }
  return /\b(INSERT|UPDATE|REMOVE|UPSERT|REPLACE|CREATE|DROP)\b/i.test(src);
}

self.onmessage = async (event) => {
  const { id, type, payload } = event.data;
  try {
    switch (type) {
      case "init": {
        const t0 = performance.now();
        await init();
        if (payload && payload.snapshot) {
          db = new SoliDb();
          db.create_database(DB_NAME);
          db.import_snapshot(DB_NAME, payload.snapshot);
        } else {
          seedFresh();
        }
        self.postMessage({
          id,
          ok: true,
          data: {
            ms: Number((performance.now() - t0).toFixed(0)),
            restored: Boolean(payload && payload.snapshot),
            collections: getStats()
          }
        });
        break;
      }
      case "reset": {
        seedFresh();
        self.postMessage({
          id,
          ok: true,
          data: { collections: getStats() }
        });
        break;
      }
      case "query": {
        const { mode, src, bind } = payload;
        const t0 = performance.now();
        let result;
        let sdbql = null;
        if (mode === "sql") {
          const out = JSON.parse(db.sql(DB_NAME, src));
          sdbql = out.sdbql;
          result = out.result;
        } else {
          result = JSON.parse(db.query(DB_NAME, src, bind || null));
        }
        const ms = Number((performance.now() - t0).toFixed(2));
        const mutated = isWriteQuery(mode, src);
        self.postMessage({
          id,
          ok: true,
          data: {
            result,
            sdbql,
            ms,
            mutated,
            collections: getStats()
          }
        });
        break;
      }
      case "export": {
        const snapshot = db.export_snapshot(DB_NAME);
        self.postMessage({ id, ok: true, data: { snapshot } });
        break;
      }
      case "import_collection": {
        const { name, docs } = payload;
        const clean = String(name || "imported")
          .replace(/[^a-zA-Z0-9_-]/g, "_")
          .slice(0, 64) || "imported";
        const existing = JSON.parse(db.list_collections(DB_NAME));
        if (!existing.includes(clean)) {
          db.create_collection(DB_NAME, clean, "document");
        }
        const inserted = db.bulk_insert(DB_NAME, clean, JSON.stringify(docs));
        self.postMessage({
          id,
          ok: true,
          data: { name: clean, inserted, collections: getStats() }
        });
        break;
      }
      case "explain": {
        const { src, bind } = payload;
        const t0 = performance.now();
        const plan = JSON.parse(db.explain(DB_NAME, src, bind || null));
        const ms = Number((performance.now() - t0).toFixed(2));
        self.postMessage({ id, ok: true, data: { plan, ms } });
        break;
      }
      case "drop_collection": {
        db.drop_collection(DB_NAME, payload.name);
        self.postMessage({
          id,
          ok: true,
          data: { collections: getStats() }
        });
        break;
      }
      case "list_indexes": {
        const indexes = JSON.parse(db.list_indexes(DB_NAME, payload.collection));
        self.postMessage({ id, ok: true, data: indexes });
        break;
      }
      case "create_index": {
        const { collection, name, fields, indexType, unique } = payload;
        const stats = JSON.parse(
          db.create_index(DB_NAME, collection, name, JSON.stringify(fields), indexType, Boolean(unique))
        );
        self.postMessage({ id, ok: true, data: { stats, collections: getStats() } });
        break;
      }
      case "drop_index": {
        const { collection, name, kind } = payload;
        if (kind === "fulltext") db.drop_fulltext_index(DB_NAME, collection, name);
        else if (kind === "vector") db.drop_vector_index(DB_NAME, collection, name);
        else db.drop_index(DB_NAME, collection, name);
        self.postMessage({ id, ok: true, data: { collections: getStats() } });
        break;
      }
      case "import_snapshot": {
        const info = JSON.parse(db.import_snapshot(DB_NAME, payload.snapshot));
        self.postMessage({
          id,
          ok: true,
          data: { ...info, collections: getStats() }
        });
        break;
      }
      default:
        throw new Error(`Unknown worker message type: ${type}`);
    }
  } catch (err) {
    self.postMessage({
      id,
      ok: false,
      error: err instanceof Error ? err.message : String(err)
    });
  }
};
