//! Collection maintenance routes: truncate (a sharded collection's shards
//! with it, logged for the peers), compact, repair, prune, and properties
//! (type, versioning, auto-index, shard count and copies, and what they
//! refuse).

use serde_json::{json, Value};

use crate::cov_harness::{get, post, put, App, Opts};

const C: &str = "/_api/database/d/collection";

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
async fn truncating_a_sharded_collection_empties_every_shard() {
    let app = sharded();
    app.db("d", &["plain"]).await;
    app.call("POST", C, json!({"name": "s", "numShards": 2}))
        .await;
    app.insert(
        "d",
        "s",
        &[
            json!({"_key": "a"}),
            json!({"_key": "b"}),
            json!({"_key": "c"}),
        ],
    )
    .await;
    app.insert("d", "plain", &[json!({"_key": "p"})]).await;
    app.assert_rows(vec![
        get(&format!("{C}/s/count"), 200, r#""count":3"#),
        put(&format!("{C}/s/truncate"), Value::Null, 200, ""),
        get(&format!("{C}/s/count"), 200, r#""count":0"#),
        get(&format!("{C}/s_s0/count"), 200, r#""count":0"#),
        get(&format!("{C}/s_s1/count"), 200, r#""count":0"#),
        // The shard config survives the truncate.
        get(&format!("{C}/s/sharding"), 200, r#""num_shards":2"#),
        put(&format!("{C}/plain/truncate"), Value::Null, 200, ""),
        get(&format!("{C}/plain/count"), 200, r#""count":0"#),
        put(&format!("{C}/nope/truncate"), Value::Null, 404, ""),
    ])
    .await;
    let ops: Vec<String> = app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .into_iter()
        .filter(|e| format!("{:?}", e.operation) == "TruncateCollection")
        .map(|e| e.collection)
        .collect();
    assert!(ops.contains(&"plain".to_string()), "{ops:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_repair_and_prune() {
    let plain = App::new();
    plain.db("d", &["c"]).await;
    plain.insert("d", "c", &[json!({"_key": "a"})]).await;
    plain
        .assert_rows(vec![
            put(
                &format!("{C}/c/compact"),
                Value::Null,
                200,
                r#""status":"compacted""#,
            ),
            post(&format!("{C}/c/repair"), Value::Null, 400, ""),
            post(
                &format!("{C}/c/prune"),
                json!({"older_than": "yesterday"}),
                400,
                "Invalid timestamp format",
            ),
            post(
                &format!("{C}/c/prune"),
                json!({"older_than": "1960-01-01T00:00:00Z"}),
                400,
                "Timestamp cannot be negative",
            ),
            post(
                &format!("{C}/c/prune"),
                json!({"older_than": "2000-01-01T00:00:00Z"}),
                200,
                r#""deleted""#,
            ),
        ])
        .await;

    let app = sharded();
    app.db("d", &[]).await;
    app.call("POST", C, json!({"name": "s", "numShards": 2}))
        .await;
    app.assert_rows(vec![post(
        &format!("{C}/s/repair"),
        Value::Null,
        200,
        r#""status":"repaired""#,
    )])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn properties_change_and_their_refusals() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let props = format!("{C}/c/properties");
    app.assert_rows(vec![
        put(
            &props,
            json!({"versioning": true}),
            200,
            r#""versioning":true"#,
        ),
        put(
            &props,
            json!({"autoIndex": true}),
            200,
            r#""autoIndex":true"#,
        ),
        put(
            &props,
            json!({"auto_index": false}),
            200,
            r#""autoIndex":false"#,
        ),
        put(&props, json!({"type": "edge"}), 200, ""),
        put(
            &props,
            json!({"numShards": 0}),
            400,
            "Number of shards must be >= 1",
        ),
        put(
            &props,
            json!({"replicationFactor": 0}),
            400,
            "Replication factor must be >= 1",
        ),
        put(
            &props,
            json!({"replicationFactor": 3}),
            400,
            "replicationFactor 3 needs 3 nodes; 1 are available",
        ),
        put(
            &props,
            json!({"numShards": 3, "propagate": false}),
            200,
            r#""num_shards":3"#,
        ),
        put(
            &props,
            json!({"numShards": 3, "propagate": false}),
            200,
            r#""num_shards":3"#,
        ),
        put(&format!("{C}/nope/properties"), json!({}), 404, ""),
    ])
    .await;

    let app = sharded();
    app.db("d", &[]).await;
    app.call("POST", C, json!({"name": "s", "numShards": 2}))
        .await;
    app.insert("d", "s", &[json!({"_key": "a"}), json!({"_key": "b"})])
        .await;
    app.assert_rows(vec![
        put(
            &format!("{C}/s/properties"),
            json!({"numShards": 4, "replicationFactor": 1}),
            200,
            r#""num_shards":4"#,
        ),
        put(
            &format!("{C}/s/properties"),
            json!({"versioning": true}),
            200,
            r#""versioning":true"#,
        ),
    ])
    .await;
    // The rebalance runs in the background: the documents stay readable.
    let mut count = Value::Null;
    for _ in 0..50 {
        let (_, v) = app.json("GET", &format!("{C}/s/count"), Value::Null).await;
        count = v["count"].clone();
        if count == json!(2) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(count, json!(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn sharding_never_claims_an_existing_collection() {
    let app = sharded();
    app.db("d", &["orders", "orders_s1", "sales_s3"]).await;
    app.insert("d", "orders_s1", &[json!({"_key":"keep"})])
        .await;
    app.assert_rows(vec![
        put(
            &format!("{C}/orders/properties"),
            json!({"numShards":2}),
            409,
            "orders_s1",
        ),
        crate::cov_harness::delete(&format!("{C}/orders"), 204, ""),
        get(&format!("{C}/orders_s1/count"), 200, r#""count":1"#),
        post(C, json!({"name":"sales","numShards":2}), 200, "sales"),
        put(
            &format!("{C}/sales/properties"),
            json!({"numShards":4}),
            409,
            "sales_s3",
        ),
        get(&format!("{C}/sales/sharding"), 200, r#""num_shards":2"#),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn enabling_shards_cannot_strand_existing_or_pending_rows() {
    let app = sharded();
    app.db("d", &["sales", "empty"]).await;
    app.insert("d", "sales", &[json!({"_key":"keep"})]).await;
    let (status, tx) = app
        .json("POST", "/_api/database/d/transaction/begin", json!({}))
        .await;
    assert_eq!(status, 200, "{tx}");
    let id = tx["id"].as_str().unwrap();
    app.assert_rows(vec![
        put(
            &format!("{C}/sales/properties"),
            json!({"numShards":2,"versioning":true}),
            409,
            "populated",
        ),
        get("/_api/database/d/document/sales/keep", 200, "keep"),
        post(
            "/_api/database/d/document/empty",
            json!({"_key":"pending"}),
            200,
            "pending",
        )
        .h("X-Transaction-ID", id),
        put(
            &format!("{C}/empty/properties"),
            json!({"numShards":2}),
            200,
            "",
        ),
        post(
            &format!("/_api/database/d/transaction/{id}/commit"),
            json!({}),
            409,
            "shards",
        ),
    ])
    .await;
}

/// A schema and its mode are properties too: each may change alone, and a
/// schema that is not one changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn properties_set_the_schema_and_its_mode() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let props = format!("{C}/c/properties");
    let doc = "/_api/database/d/document/c";
    let schema = json!({
        "type": "object",
        "properties": {"age": {"type": "integer"}},
        "required": ["age"]
    });
    app.assert_rows(vec![
        put(
            &props,
            json!({"validationMode": "strict"}),
            400,
            "validationMode requires a schema",
        ),
        put(
            &props,
            json!({"schema": schema, "validationMode": "sometimes"}),
            400,
            "",
        ),
        put(&props, json!({"schema": {"type": 12}}), 400, ""),
        post(doc, json!({"_key": "free", "age": "old"}), 200, "free"),
        // No mode given: strict.
        put(&props, json!({"schema": schema}), 200, "updated"),
        post(doc, json!({"_key": "bad", "age": "old"}), 400, ""),
        post(doc, json!({"_key": "good", "age": 4}), 200, "good"),
        // The mode alone keeps the schema.
        put(&props, json!({"validationMode": "off"}), 200, "updated"),
        post(doc, json!({"_key": "off", "age": "old"}), 200, "off"),
        put(&props, json!({"validationMode": "strict"}), 200, "updated"),
        post(doc, json!({"_key": "bad", "age": "old"}), 400, ""),
    ])
    .await;
}
