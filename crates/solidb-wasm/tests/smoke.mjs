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

const other = new mod.SoliDb();
other.import_snapshot("t", db.export_snapshot("t"));
assert.equal(JSON.parse(other.get("t", "users", "bob")).age, 41);
assert.equal(JSON.parse(other.list_indexes("t", "users")).indexes[0].name, "by_country");

assert.throws(() => db.query("t", "FOR u IN"));
console.log("solidb-wasm smoke test passed");
