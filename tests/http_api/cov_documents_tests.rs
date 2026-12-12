//! The document routes' contract beyond a plain insert: the node-to-node
//! endpoints (`_batch`, `_replica`, `_replicate`, `_verify`, `_copy_shard`),
//! writes staged in a transaction (`X-Transaction-ID` on a document route and
//! on `/cursor`), conditional updates, and a sharded collection served by a
//! single node's shard coordinator.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts};

const D: &str = "/_api/database/d";

fn sharded() -> App {
    App::with(Opts {
        keyfile: true,
        sync_log: true,
        coordinator: true,
        manager: false,
        ..Default::default()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn node_to_node_document_endpoints_answer_only_a_peer() {
    let app = App::with(Opts {
        keyfile: true,
        ..Default::default()
    });
    app.db("d", &["c", "c_s0", "order_sales2026"]).await;
    app.insert("d", "c", &[json!({"_key": "a", "v": 1})]).await;

    app.assert_rows(vec![
        // `_batch`: refused without the internal marker, upserts into a
        // shard's copy, inserts into a plain collection.
        post(&format!("{D}/document/c/_batch"), json!([{"_key": "b"}]), 400, "requires X-Shard-Direct"),
        post(&format!("{D}/document/c/_batch"), json!([{"_key": "b"}, {"_key": "b2"}]), 200, r#""inserted":2"#).internal(),
        post(&format!("{D}/document/c_s0/_batch"), json!([{"_key": "x", "v": 1}, {"_key": "x", "v": 2}, {"v": 3}]), 200, r#""success":true"#).internal(),
        get(&format!("{D}/document/c_s0/x"), 200, r#""v":2"#),
        // A name containing "_s" and ending in digits is not enough to skip key generation.
        post(&format!("{D}/document/order_sales2026/_batch"), json!([{"v":3}]), 200, r#""inserted":1"#).internal(),
        // A migration batch is stored the same way.
        post(&format!("{D}/document/c/_batch"), json!([{"_key": "m1"}]), 200, r#""inserted":1"#).internal().h("X-Migration", "1"),
        get(&format!("{D}/document/c/m1"), 200, r#""_key":"m1""#),
        // `_replica`: upsert by key, a document without one is skipped.
        post(&format!("{D}/document/c/_replica"), json!([{"_key": "r1"}]), 400, "requires X-Shard-Direct"),
        post(&format!("{D}/document/c/_replica"), json!([{"_key": "r1", "v": 7}, {"v": 8}]), 200, r#""inserted":1"#).internal(),
        get(&format!("{D}/document/c/r1"), 200, r#""v":7"#),
        // `_verify`: a key-existence oracle, for peers only.
        post(&format!("{D}/document/c/_verify"), json!({"keys": ["a"]}), 403, "internal cluster endpoint"),
        post(&format!("{D}/document/c/_verify"), json!({"keys": ["a", "zz", 3]}), 200, r#""found":["a"],"missing":["zz"],"total_checked":2"#).internal(),
        post(&format!("{D}/document/c/_verify"), json!({}), 400, "Missing 'keys'").internal(),
        // `_replicate`: only a shard's copy, created when missing; a null
        // document deletes, an op without a key is skipped.
        post(&format!("{D}/document/c/_replicate"), json!([]), 400, "requires X-Shard-Direct"),
        post(&format!("{D}/document/c/_replicate"), json!([]), 400, "is not a shard's collection").internal(),
        post(&format!("{D}/document/fresh_s1/_replicate"), json!([{"key": "k1", "doc": {"_key": "k1", "v": 1}}, {"key": "gone", "doc": null}, {"doc": {}}]), 200, r#""applied":2"#).internal(),
        get(&format!("{D}/document/fresh_s1/k1"), 200, r#""v":1"#),
        post(&format!("{D}/document/fresh_s1/_replicate"), json!([{"key": "k1"}]), 200, r#""applied":1"#).internal(),
        get(&format!("{D}/document/fresh_s1/k1"), 404, ""),
        // `_copy_shard` sends this node's secret onwards: the caller must
        // hold it, and the source must be a known member.
        post(&format!("{D}/collection/c/_copy_shard"), json!({"source_address": "127.0.0.1:9"}), 403, "requires a valid cluster secret"),
        post(&format!("{D}/collection/c/_copy_shard"), json!({"source_address": "127.0.0.1:9"}), 403, "Cluster operations are not enabled").h("X-Cluster-Secret", crate::cov_harness::SECRET),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_a_keyfile_refuses_copy_shard() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.assert_rows(vec![post(
        &format!("{D}/collection/c/_copy_shard"),
        json!({"source_address": "127.0.0.1:9"}),
        403,
        "no keyfile configured",
    )])
    .await;
}

async fn begin(app: &App) -> String {
    let (s, v) = app
        .json("POST", &format!("{D}/transaction/begin"), json!({}))
        .await;
    assert_eq!(s, 200, "{v}");
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn document_writes_with_a_transaction_id_wait_for_the_commit() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert(
        "d",
        "c",
        &[json!({"_key": "old", "v": 0}), json!({"_key": "doomed"})],
    )
    .await;
    let tx = begin(&app).await;

    app.assert_rows(vec![
        post(
            &format!("{D}/document/c"),
            json!({"_key": "new", "v": 1}),
            200,
            r#""_key":"new""#,
        )
        .h("X-Transaction-ID", &tx),
        // Staged: not visible outside the transaction.
        get(&format!("{D}/document/c/new"), 404, ""),
        put(
            &format!("{D}/document/c/old?replace=true"),
            json!({"v": 9}),
            400,
            "replace=true is not supported inside a transaction",
        )
        .h("X-Transaction-ID", &tx),
        put(
            &format!("{D}/document/c/old"),
            json!({"v": 2}),
            200,
            r#""v":2"#,
        )
        .h("X-Transaction-ID", &tx),
        delete(&format!("{D}/document/c/doomed"), 204, "").h("X-Transaction-ID", &tx),
        get(&format!("{D}/document/c/doomed"), 200, "doomed"),
        // An unknown transaction.
        post(&format!("{D}/document/c"), json!({"_key": "z"}), 404, "")
            .h("X-Transaction-ID", "tx:999999999"),
        put(&format!("{D}/document/c/old"), json!({"v": 3}), 404, "")
            .h("X-Transaction-ID", "999999999"),
        delete(&format!("{D}/document/c/old"), 404, "").h("X-Transaction-ID", "999999999"),
        post(
            &format!("{D}/transaction/{tx}/commit"),
            Value::Null,
            200,
            "",
        ),
        get(&format!("{D}/document/c/new"), 200, r#""v":1"#),
        get(&format!("{D}/document/c/old"), 200, r#""v":2"#),
        get(&format!("{D}/document/c/doomed"), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_with_if_match_compares_the_revision() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert("d", "c", &[json!({"_key": "k", "v": 0})]).await;
    let (_, doc) = app
        .json("GET", &format!("{D}/document/c/k"), Value::Null)
        .await;
    let rev = doc["_rev"].as_str().unwrap().to_string();
    app.assert_rows(vec![
        put(&format!("{D}/document/c/k"), json!({"v": 1}), 409, "").h("If-Match", "\"stale-rev\""),
        put(
            &format!("{D}/document/c/k"),
            json!({"v": 1}),
            200,
            r#""v":1"#,
        )
        .h("If-Match", &format!("\"{rev}\"")),
        // The revision moved on: the same If-Match now fails.
        put(&format!("{D}/document/c/k"), json!({"v": 2}), 409, "").h("If-Match", &rev),
        put(
            &format!("{D}/document/c/k?replace=true"),
            json!({"w": 1}),
            200,
            r#""w":1"#,
        )
        .without(r#""v":"#),
        put(
            &format!("{D}/document/c/nokey?upsert=true"),
            json!({"u": 1}),
            200,
            r#""_key":"nokey""#,
        ),
        put(&format!("{D}/document/c/missing"), json!({"u": 1}), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_with_a_transaction_id_stages_its_writes() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert(
        "d",
        "c",
        &[
            json!({"_key": "a", "n": 1}),
            json!({"_key": "b", "n": 2}),
            json!({"_key": "r1"}),
            json!({"_key": "r2"}),
        ],
    )
    .await;
    let tx = begin(&app).await;
    let cur = format!("{D}/cursor");
    let q = |q: &str| json!({ "query": q });
    let qb = |q: &str, b: Value| json!({ "query": q, "bindVars": b });

    app.assert_rows(vec![
        // A read runs at once.
        post(&cur, q("FOR d IN c SORT d._key RETURN d._key"), 200, r#"["a","b","r1","r2"]"#).h("X-Transaction-ID", &tx),
        post(&cur, qb("FOR d IN c FILTER d.n == @n RETURN d._key", json!({"n": 2})), 200, r#"["b"]"#).h("X-Transaction-ID", &tx),
        // Writes are staged.
        post(&cur, q("FOR x IN [1, 2] INSERT {_key: CONCAT('t', x), n: x} INTO c"), 200, r#""mutationCount":2"#).h("X-Transaction-ID", &tx),
        post(&cur, qb("LET xs = @xs FOR x IN xs INSERT {_key: x} INTO c", json!({"xs": ["u1", "u2"]})), 200, r#""mutationCount":2"#).h("X-Transaction-ID", &tx),
        post(&cur, q("LET k = 'a' UPDATE k WITH {u: 1} IN c"), 200, r#""mutationCount":1"#).h("X-Transaction-ID", &tx),
        post(&cur, q("FOR d IN c FILTER d._key == 'b' LET z = 5 UPDATE d WITH {z: z} IN c"), 200, r#""mutationCount":1"#).h("X-Transaction-ID", &tx),
        post(&cur, q("FOR d IN c FILTER d._key == 'r1' REMOVE d IN c"), 200, r#""mutationCount":1"#).h("X-Transaction-ID", &tx),
        post(&cur, q("LET k = 'r2' REMOVE k IN c"), 200, r#""mutationCount":1"#).h("X-Transaction-ID", &tx),
        // Selectors that name no document.
        post(&cur, q("UPDATE 5 WITH {u: 1} IN c"), 400, "selector must be a string key").h("X-Transaction-ID", &tx),
        post(&cur, q("UPDATE {n: 1} WITH {u: 1} IN c"), 400, "selector object must have a _key").h("X-Transaction-ID", &tx),
        post(&cur, q("REMOVE 5 IN c"), 400, "selector must be a string key").h("X-Transaction-ID", &tx),
        post(&cur, q("REMOVE {n: 1} IN c"), 400, "selector object must have a _key").h("X-Transaction-ID", &tx),
        post(&cur, q("FOR d IN nope INSERT {} INTO c"), 404, "").h("X-Transaction-ID", &tx),
        // Nothing is visible before the commit.
        post(&cur, q("FOR d IN c COLLECT WITH COUNT INTO n RETURN n"), 200, "[4]"),
        post(&format!("{D}/transaction/{tx}/commit"), Value::Null, 200, ""),
        post(&cur, q("FOR d IN c SORT d._key RETURN [d._key, d.u, d.z]"), 200, r#"[["a",1,null],["b",null,5],["t1",null,null],["t2",null,null],["u1",null,null],["u2",null,null]]"#),
        // A string selector outside a transaction.
        post(&cur, q("REMOVE 'zz' IN c"), 404, "zz"),
        // An unknown transaction.
        post(&cur, q("RETURN 1"), 404, "").h("X-Transaction-ID", "424242424242"),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_collection_is_served_through_the_coordinator() {
    let app = sharded();
    app.db("d", &["plain"]).await;
    let coll = format!("{D}/collection");
    let doc = format!("{D}/document/s");

    app.assert_rows(vec![
        post(
            &coll,
            json!({"name": "s", "numShards": 2, "replicationFactor": 1}),
            200,
            r#""numShards":2"#,
        ),
        post(&doc, json!({"_key": "k1", "v": 1}), 200, r#""_key":"k1""#),
        post(&doc, json!({"_key": "k2", "v": 2}), 200, r#""_key":"k2""#),
        post(&doc, json!({"_key": "k3", "v": 3}), 200, r#""_key":"k3""#),
        get(&format!("{doc}/k1"), 200, r#""_replicas""#),
        put(&format!("{doc}/k1"), json!({"w": 1}), 200, r#""w":1"#),
        put(
            &format!("{doc}/k1?replace=true"),
            json!({"only": true}),
            200,
            r#""only":true"#,
        )
        .without(r#""v":1"#),
        put(
            &format!("{doc}/k1?replace=true"),
            json!({"x": 1}),
            400,
            "If-Match is not supported for a replace",
        )
        .h("If-Match", "abc"),
        put(
            &format!("{doc}/k1"),
            json!({"x": 1}),
            409,
            "has been modified",
        )
        .h("If-Match", "abc"),
        delete(&format!("{doc}/k2"), 204, ""),
        get(&format!("{doc}/k2"), 404, ""),
        get(&format!("{coll}/s/count"), 200, r#""count":2"#),
        get(&format!("{coll}/s/stats"), 200, r#""document_count":2"#),
        get(&format!("{coll}/s/sharding"), 200, r#""num_shards":2"#),
        get(&coll, 200, r#""name":"s""#),
        // A sharded collection read inside a transaction's write.
        post(
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN s INSERT {_key: d._key, v: d.v} INTO plain"}),
            404,
            "",
        )
        .h("X-Transaction-ID", "1"),
    ])
    .await;

    let tx = begin(&app).await;
    app.assert_rows(vec![
        // Read and written through the shards inside a transaction too.
        post(
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN s SORT d._key RETURN d._key"}),
            200,
            r#"["k1","k3"]"#,
        )
        .h("X-Transaction-ID", &tx),
        post(
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN s INSERT {_key: d._key} INTO plain"}),
            200,
            r#""mutationCount":2"#,
        )
        .h("X-Transaction-ID", &tx),
        post(
            &format!("{D}/transaction/{tx}/commit"),
            Value::Null,
            200,
            "",
        ),
        post(
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN plain SORT d._key RETURN d._key"}),
            200,
            r#"["k1","k3"]"#,
        ),
        // Dropping the logical collection drops its shards too.
        delete(&format!("{coll}/s"), 204, ""),
        get(&format!("{coll}/s_s0/count"), 404, ""),
        get(&format!("{coll}/s_s1/count"), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shards_copy_is_written_directly_by_a_peer() {
    let app = sharded();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        post(
            &format!("{D}/collection"),
            json!({"name": "s", "numShards": 2}),
            200,
            "created",
        ),
        // A peer's direct write to the logical collection is stored locally.
        post(
            &format!("{D}/document/s"),
            json!({"_key": "direct"}),
            200,
            r#""_key":"direct""#,
        )
        .internal(),
        // This node is the shards' primary: a direct write to a shard copy
        // is accepted and stored there.
        post(
            &format!("{D}/document/s_s0"),
            json!({"_key": "p0", "v": 1}),
            200,
            r#""_key":"p0""#,
        )
        .internal(),
        put(
            &format!("{D}/document/s_s0/p0"),
            json!({"v": 2}),
            200,
            r#""v":2"#,
        )
        .internal(),
        delete(&format!("{D}/document/s_s0/p0"), 204, "").internal(),
        get(&format!("{D}/document/s_s0/p0"), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_collection_without_a_coordinator_refuses_writes() {
    // The collection's metadata says sharded, this node has no coordinator.
    let app = App::new();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        post(
            &format!("{D}/collection"),
            json!({"name": "s", "numShards": 2}),
            200,
            r#""numShards":2"#,
        ),
        post(
            &format!("{D}/document/s"),
            json!({"_key": "k"}),
            500,
            "requires ShardCoordinator",
        ),
        get(&format!("{D}/collection/s/count"), 200, r#""count":0"#),
        get(
            &format!("{D}/collection/s/stats"),
            200,
            r#""document_count":0"#,
        ),
        get(
            &format!("{D}/collection/s/sharding"),
            200,
            r#""num_shards":2"#,
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_creation_checks_zones_and_options() {
    let plain = App::new();
    plain.db("d", &[]).await;
    let zones = json!({"field": "country", "map": {"FR": "eu", "US": "us"}, "default": "eu"});
    let coll = format!("{D}/collection");
    plain
        .assert_rows(vec![
            post(&coll, json!({"name": "z0", "zones": zones}), 400, "zones needs numShards"),
            post(&coll, json!({"name": "z1", "numShards": 2, "type": "blob", "zones": zones}), 400, "zones are for document and edge"),
            post(&coll, json!({"name": "z2", "numShards": 2, "zones": zones}), 400, "zones need a cluster"),
            post(&coll, json!({"name": "ai", "autoIndex": true}), 200, "created"),
            post(&coll, json!({"name": "ver", "versioning": true, "schema": {"type": "object"}, "validationMode": "lenient"}), 200, "created"),
            post(&coll, json!({"name": "str", "schema": {"type": "object", "required": ["a"]}, "validationMode": "strict"}), 200, "created"),
            post(&format!("{D}/document/str"), json!({"b": 1}), 400, ""),
        ])
        .await;

    let app = sharded();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        post(
            &coll,
            json!({"name": "z3", "numShards": 2, "zones": zones}),
            400,
            "no node of zone",
        ),
        // Versioned on creation, with a sync log: the creation is logged.
        post(
            &coll,
            json!({"name": "v", "versioning": true}),
            200,
            "created",
        ),
    ])
    .await;
    let log = app.sync_log.as_ref().unwrap();
    let ops: Vec<String> = log
        .get_entries_after(0, 1000)
        .into_iter()
        .filter(|e| e.collection == "v")
        .map(|e| format!("{:?}", e.operation))
        .collect();
    assert!(ops.iter().any(|o| o == "CreateCollection"), "{ops:?}");
    assert!(ops.iter().any(|o| o == "SetVersioning"), "{ops:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_collection_is_logged_and_system_collections_stay() {
    let app = sharded();
    app.db("d", &["gone"]).await;
    app.assert_rows(vec![
        delete(&format!("{D}/collection/gone"), 204, ""),
        delete(&format!("{D}/collection/gone"), 404, ""),
        delete(
            "/_api/database/_system/collection/_admins",
            400,
            "Cannot delete protected system collection",
        ),
    ])
    .await;
    let log = app.sync_log.as_ref().unwrap();
    assert!(log
        .get_entries_after(0, 1000)
        .into_iter()
        .any(|e| e.collection == "gone" && format!("{:?}", e.operation) == "DeleteCollection"));
}

#[tokio::test(flavor = "multi_thread")]
async fn recount_reports_the_cached_and_the_actual_count() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert("d", "c", &[json!({"a": 1}), json!({"a": 2})])
        .await;
    app.assert_rows(vec![
        put(
            &format!("{D}/collection/c/recount"),
            Value::Null,
            200,
            r#""actual_count":2"#,
        ),
        put(
            &format!("{D}/collection/c/recount"),
            Value::Null,
            200,
            r#""match":true"#,
        ),
        put(
            &format!("{D}/collection/nope/recount"),
            Value::Null,
            404,
            "",
        ),
    ])
    .await;
}

/// Every shape of a read over a sharded collection finds its documents:
/// `RETURN d` answered `[]` while `RETURN d._key` found them.
#[tokio::test]
async fn every_read_shape_of_a_sharded_collection_finds_its_documents() {
    let app = sharded();
    app.db("d", &[]).await;
    let coll = format!("{D}/collection");
    let doc = format!("{D}/document/s");
    let cursor = format!("{D}/cursor");
    app.assert_rows(vec![
        post(
            &coll,
            json!({"name": "s", "numShards": 2, "replicationFactor": 1}),
            200,
            r#""numShards":2"#,
        ),
        post(&doc, json!({"_key": "k1", "v": 1}), 200, r#""_key":"k1""#),
        post(&doc, json!({"_key": "k2", "v": 2}), 200, r#""_key":"k2""#),
        post(
            &cursor,
            json!({"query": "FOR d IN s SORT d._key RETURN d._key"}),
            200,
            r#"["k1","k2"]"#,
        ),
        post(
            &cursor,
            json!({"query": "FOR d IN s RETURN d"}),
            200,
            r#""_key":"k2""#,
        ),
        post(
            &cursor,
            json!({"query": "FOR d IN s RETURN d.v"}),
            200,
            r#"2"#,
        ),
        post(
            &cursor,
            json!({"query": "FOR d IN s RETURN {v: d.v}"}),
            200,
            r#"{"v":2}"#,
        ),
        post(
            &cursor,
            json!({"query": "FOR d IN s LIMIT 5 RETURN d"}),
            200,
            r#""_key":"k1""#,
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_reads_its_writes_and_validates_serializable_reads() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert(
        "d",
        "c",
        &[json!({"_key":"a","n":1}), json!({"_key":"b","n":2})],
    )
    .await;
    let (status, v) = app
        .json(
            "POST",
            &format!("{D}/transaction/begin"),
            json!({"isolationLevel":"serializable"}),
        )
        .await;
    assert_eq!(status, 200);
    let id = v["id"].as_str().unwrap();
    let cur = format!("{D}/cursor");
    let tx = |q: &str, code, frag: &str| {
        post(&cur, json!({"query":q}), code, frag).h("X-Transaction-ID", id)
    };
    app.assert_rows(vec![
        tx("FOR d IN c FILTER d._key=='a' RETURN d.n", 200, "[1]"),
        tx(
            "UPSERT {_key:'b'} INSERT {_key:'b'} UPDATE {n:55} IN c",
            200,
            r#""mutationCount":1"#,
        ),
        tx("FOR d IN c FILTER d._key=='b' RETURN d.n", 200, "[55]"),
        tx("FOR d IN c FILTER d.n > @v REMOVE d IN c", 400, "@v"),
        put(&format!("{D}/document/c/a"), json!({"n":3}), 200, ""),
        post(
            &format!("{D}/transaction/{id}/commit"),
            Value::Null,
            409,
            "",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_creation_validates_before_publishing_and_preserves_false() {
    let app = App::new();
    app.db("d", &[]).await;
    let collections = format!("{D}/collection");
    app.assert_rows(vec![
        post(
            &collections,
            json!({"name":"events_s1","validationMode":"strict","schema":{"type":"wrong"}}),
            400,
            "Invalid JSON Schema",
        ),
        post(
            &collections,
            json!({"name":"events_s1","validationMode":"strcit"}),
            400,
            "validationMode",
        ),
        post(
            &collections,
            json!({"name":"events_s1","autoIndex":false}),
            200,
            "",
        ),
        get(&collections, 200, "events_s1"),
        get(&collections, 200, r#""autoIndexOverride":false"#),
        post(
            &collections,
            json!({"name":"events","numShards":2}),
            409,
            "",
        ),
    ])
    .await;
}
