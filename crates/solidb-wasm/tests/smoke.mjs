// Runs the bundle the browser loads, under Node: a call that compiles for
// wasm32 but panics there (a clock, a thread, a file) fails here.
//
//   node crates/solidb-wasm/tests/smoke.mjs doc/public/wasm
import assert from "node:assert/strict";
import { copyFileSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const dir = process.argv[2];
// No package.json marks the bundle as an ES module, so load it as .mjs.
const tmp = mkdtempSync(join(tmpdir(), "solidb-wasm-"));
let mod;
try {
  const glue = join(tmp, "solidb_wasm.mjs");
  copyFileSync(join(dir, "solidb_wasm.js"), glue);
  mod = await import(pathToFileURL(glue).href);
} finally {
  rmSync(tmp, { recursive: true });
}
mod.initSync({ module: readFileSync(join(dir, "solidb_wasm_bg.wasm")) });

const db = new mod.SoliDb();
const query = (q, binds) => JSON.parse(db.query("t", q, binds && JSON.stringify(binds)));

db.create_database("t");
db.create_collection("t", "users", "document");
db.create_collection("t", "follows", "edge");
assert.equal(db.bulk_insert("t", "users", JSON.stringify([
  { _key: "alice", country: "FR", age: 30 },
  { _key: "bob", country: "US", age: 40 },
  { _key: "carol", country: "FR", age: 50 },
])), 3);
db.insert("t", "follows", JSON.stringify({ _from: "users/alice", _to: "users/bob" }));

assert.deepEqual(
  query("FOR u IN users FILTER u.country == @c SORT u._key RETURN u._key", { c: "FR" }),
  ["alice", "carol"],
);
assert.deepEqual(
  query("FOR u IN users COLLECT c = u.country AGGREGATE s = SUM(u.age) SORT c RETURN [c, s]"),
  [["FR", 80], ["US", 40]],
);
assert.deepEqual(query("FOR v IN 1..1 OUTBOUND 'users/alice' follows RETURN v._key"), ["bob"]);
assert.equal(typeof query("RETURN DATE_NOW()")[0], "number");
assert.deepEqual(
  JSON.parse(db.sql("t", "SELECT age FROM users WHERE country = 'US'")).result,
  [{ age: 40 }],
);

query("UPDATE 'bob' WITH { age: 41 } IN users");
db.create_index("t", "users", "by_country", '["country"]', "persistent", false);
assert.deepEqual(query("FOR u IN users FILTER u.country == 'US' RETURN u.age"), [41]);

db.create_collection("t", "places", "document");
db.bulk_insert("t", "places", JSON.stringify([
  { _key: "paris", at: { lat: 48.85, lon: 2.35 }, v: [1, 0], about: "Café de la gare" },
  { _key: "lyon", at: { lat: 45.76, lon: 4.84 }, v: [0, 1], about: "Bouchon" },
]));
const snapshot = JSON.parse(db.export_snapshot("t"));
snapshot.collections.places.index_specs = [
  { kind: "geo", name: "near", field: "at" },
  { kind: "ttl", name: "gone", field: "until", expire_after_seconds: 60 },
  { kind: "vector", name: "vec", field: "v", dimension: 2, metric: "Cosine" },
  { kind: "fulltext", name: "words", fields: ["about"], min_length: 3, fold_accents: true },
  { kind: "regular", name: "bad", fields: ["a", "b", "c"], index_type: "Trigram" },
];
const third = new mod.SoliDb();
const restored = JSON.parse(third.import_snapshot("t", JSON.stringify(snapshot)));
assert.equal(restored.documents, 6);
assert.equal(restored.index_errors.length, 1);
assert.match(restored.index_errors[0], /^places\.bad: /);
// Every family goes through an export and an import.
const again = JSON.parse(third.export_snapshot("t")).collections.places;
assert.deepEqual(again.index_specs.map((i) => i.name).sort(), ["gone", "near", "vec", "words"]);
assert.equal(again.index_specs.find((i) => i.name === "words").fold_accents, true);

// A snapshot of 3.11.0 and before.
const old = new mod.SoliDb();
assert.deepEqual(JSON.parse(old.import_snapshot("t", JSON.stringify({ collections: { c: {
  kind: "document", docs: [{ _key: "a", n: 1, t: "word", v: [1, 0] }],
  indexes: [{ name: "n", fields: ["n"], index_type: "Persistent", unique: false, sparse: true }],
  fulltext: [{ name: "t", fields: ["t"], min_length: 3 }],
  vector: [{ name: "v", field: "v", dimension: 2, metric: "Cosine", m: 16, ef_construction: 200, multivector: false }],
} } }))).index_errors, []);
assert.equal(JSON.parse(old.export_snapshot("t")).collections.c.index_specs.length, 3);

const other = new mod.SoliDb();
other.import_snapshot("t", db.export_snapshot("t"));
assert.equal(JSON.parse(other.get("t", "users", "bob")).age, 41);
assert.equal(JSON.parse(other.list_indexes("t", "users")).indexes[0].name, "by_country");

assert.throws(() => db.query("t", "FOR u IN"));
console.log("solidb-wasm smoke test passed");
