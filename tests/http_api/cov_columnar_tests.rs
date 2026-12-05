//! The columnar routes' contract: a collection's whole life (columns,
//! rows, schema changes, retention, aggregates, indexes, tags, branches),
//! the shard endpoints a coordinating node calls, and a sharded columnar
//! collection on a single node.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts, Row};

const C: &str = "/_api/database/d/columnar";

fn metrics_columns() -> Value {
    json!([
        {"name": "host", "type": "string", "nullable": true},
        {"name": "cpu", "type": "float64", "nullable": true},
        {"name": "n", "type": "int64", "nullable": true},
        {"name": "up", "type": "bool", "nullable": true},
        {"name": "at", "type": "timestamp", "nullable": true},
        {"name": "meta", "type": "json", "nullable": true}
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_columnar_collection_from_creation_to_drop() {
    let app = App::new();
    app.db("d", &[]).await;
    let m = format!("{C}/m");
    let rows = json!({"rows": [
        {"host": "a", "cpu": 0.5, "n": 1, "up": true, "at": "2026-01-01T00:00:00Z", "meta": {"k": 1}},
        {"host": "b", "cpu": 0.7, "n": 2, "up": false, "at": "2026-01-02T00:00:00Z", "meta": [1]},
        {"host": "a", "cpu": 0.9, "n": 3, "up": true, "at": "2026-01-03T00:00:00Z", "meta": null}
    ]});
    app.assert_rows(vec![
        post(C, json!({"name": "bad", "columns": [{"name": "x", "type": "decimal"}]}), 400, "Unknown column type: decimal"),
        post(C, json!({"name": "bad", "columns": [{"name": "x", "type": "int"}], "compression": "zstd"}), 400, "Unknown compression type: zstd"),
        post(C, json!({"name": "raw", "columns": [{"name": "x", "type": "BOOLEAN"}, {"name": "y", "type": "DATE"}, {"name": "z", "type": "OBJECT"}], "compression": "none"}), 200, r#""columns":3"#),
        post(C, json!({"name": "m", "columns": metrics_columns()}), 200, r#""status":"created""#),
        get(C, 200, r#""name":"m""#),
        post(&format!("{m}/insert"), rows.clone(), 200, r#""inserted":3"#),
        get(&m, 200, r#""row_count":3"#),
        get(&m, 200, r#""compression_ratio""#),
        // Aggregates: one, grouped, and an operation that is not one.
        post(&format!("{m}/aggregate"), json!({"column": "cpu", "operation": "MAX"}), 200, "0.9"),
        post(&format!("{m}/aggregate"), json!({"column": "n", "operation": "SUM", "group_by": ["host"]}), 200, r#""groups""#),
        post(&format!("{m}/aggregate"), json!({"column": "n", "operation": "MEDIAN"}), 400, "Unknown aggregation operation: MEDIAN"),
        // Schema changes.
        post(&format!("{m}/columns"), json!({"name": "region", "type": "string"}), 201, r#""status":"added""#),
        post(&format!("{m}/columns"), json!({"name": "bad", "type": "money"}), 400, "Unknown column type: money"),
        put(&format!("{m}/columns/region"), json!({"name": "zone"}), 200, r#""was":"region""#),
        delete(&format!("{m}/columns/zone"), 200, r#""status":"dropped""#),
        get(&m, 200, "").without("zone"),
        // Retention and prune.
        put(&format!("{m}/retention"), json!({"seconds": 86400}), 200, r#""retention_secs":86400"#),
        put(&format!("{m}/retention"), json!({"seconds": null}), 200, r#""retention_secs":null"#),
        post(&format!("{m}/prune"), Value::Null, 200, r#""deleted":0"#),
        post(&format!("{m}/compact"), Value::Null, 200, r#""blocks_after""#),
        // Deleting rows: by filter, or neither form.
        post(&format!("{m}/delete"), json!({"filter": {"column": "host", "op": "eq", "value": "b"}}), 200, r#""deleted":1"#),
        post(&format!("{m}/delete"), json!({}), 400, "give either 'ids' or 'filter'"),
        post(&format!("{m}/delete"), json!({"ids": []}), 200, r#""deleted":0"#),
        get(&m, 200, r#""row_count":2"#),
        // Not inside a transaction.
        post(&format!("{m}/delete"), json!({"ids": []}), 501, "not supported in a transaction").h("X-Transaction-ID", "1"),
        put(&format!("{m}/truncate"), Value::Null, 501, "not supported in a transaction").h("X-Transaction-ID", "1"),
        put(&format!("{m}/truncate"), Value::Null, 200, r#""status":"truncated""#),
        get(&m, 200, r#""row_count":0"#),
        get(&format!("{C}/nope"), 404, ""),
        delete(&format!("{C}/raw"), 200, r#""status":"deleted""#),
        get(C, 200, "").without(r#""raw""#),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn columnar_indexes_build_in_place_or_in_the_background() {
    let app = App::new();
    app.db("d", &[]).await;
    let m = format!("{C}/m");
    app.call(
        "POST",
        C,
        json!({"name": "m", "columns": metrics_columns()}),
    )
    .await;
    app.call(
        "POST",
        &format!("{m}/insert"),
        json!({"rows": [{"host": "a", "n": 1}, {"host": "b", "n": 2}]}),
    )
    .await;
    app.assert_rows(vec![
        post(
            &format!("{m}/index"),
            json!({"column": "host", "index_type": "minmax"}),
            400,
            "The minmax index type was removed",
        ),
        post(
            &format!("{m}/index"),
            json!({"column": "host", "index_type": "btree"}),
            400,
            "Unknown index type: btree",
        ),
        post(
            &format!("{m}/index"),
            json!({"column": "host", "index_type": "bloom"}),
            200,
            r#""status":"created""#,
        ),
        post(
            &format!("{m}/index?rebuild=true"),
            json!({"column": "host", "index_type": "bloom"}),
            200,
            r#""status":"created""#,
        ),
        post(
            &format!("{m}/index"),
            json!({"column": "n", "index_type": "sorted"}),
            200,
            "created",
        ),
        get(&format!("{m}/indexes"), 200, r#""host""#),
        get(&format!("{m}/index/host"), 200, r#""created""#),
        post(
            &format!("{m}/indexes/check"),
            Value::Null,
            200,
            r#""consistent":true"#,
        ),
        post(
            &format!("{m}/indexes/check"),
            Value::Null,
            200,
            r#""rows":2"#,
        ),
        delete(&format!("{m}/index/n"), 200, ""),
        get(&format!("{m}/index/n"), 404, ""),
    ])
    .await;

    // In the background: answered at once, followed by its column.
    let (s, v) = app
        .json(
            "POST",
            &format!("{m}/index?wait=false"),
            json!({"column": "n"}),
        )
        .await;
    assert_eq!(s, 202, "{v}");
    assert!(v["job"].is_string(), "{v}");
    let mut status = String::new();
    for _ in 0..100 {
        let (_, v) = app.json("GET", &format!("{m}/index/n"), Value::Null).await;
        status = v["status"].as_str().unwrap_or("").to_string();
        if status == "created" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(status, "created");
}

#[tokio::test(flavor = "multi_thread")]
async fn tags_and_branches_keep_a_collections_rows() {
    let app = App::new();
    app.db("d", &[]).await;
    let m = format!("{C}/m");
    app.call(
        "POST",
        C,
        json!({"name": "m", "columns": metrics_columns()}),
    )
    .await;
    app.call(
        "POST",
        &format!("{m}/insert"),
        json!({"rows": [{"host": "a"}, {"host": "b"}]}),
    )
    .await;
    app.assert_rows(vec![
        post(&format!("{m}/tags"), json!({"tag": "q1"}), 201, r#""q1""#),
        get(&format!("{m}/tags"), 200, r#""q1""#),
        post(
            &format!("{m}/insert"),
            json!({"rows": [{"host": "c"}]}),
            200,
            r#""inserted":1"#,
        ),
        get(&m, 200, r#""row_count":3"#),
        post(
            &format!("{m}/tags/q1/restore"),
            Value::Null,
            501,
            "not supported in a transaction",
        )
        .h("X-Transaction-ID", "1"),
        post(
            &format!("{m}/tags/q1/restore"),
            Value::Null,
            200,
            r#""status":"restored""#,
        ),
        get(&m, 200, r#""row_count":2"#),
        post(&format!("{m}/tags/nope/restore"), Value::Null, 404, ""),
        // A branch from the tag, and one from now.
        post(
            &format!("{m}/branches"),
            json!({"branch": "trial", "from": "q1"}),
            201,
            r#""rows":2"#,
        ),
        post(
            &format!("{m}/branches"),
            json!({"branch": "now"}),
            201,
            r#""name":"now""#,
        ),
        get(&format!("{m}/branches"), 200, r#""trial""#),
        get(&format!("{C}/trial"), 200, r#""branch_of""#),
        // A tag a branch reads stays until the branch goes.
        delete(&format!("{m}/tags/q1"), 409, "drop the branch first"),
        delete(&format!("{C}/trial"), 200, ""),
        delete(&format!("{m}/tags/q1"), 200, r#""status":"dropped""#),
        get(&format!("{m}/tags"), 200, "").without(r#""q1""#),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_is_not_restored_while_the_node_replicates() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    let m = format!("{C}/m");
    app.call(
        "POST",
        C,
        json!({"name": "m", "columns": metrics_columns()}),
    )
    .await;
    app.assert_rows(vec![
        post(&format!("{m}/tags"), json!({"tag": "t"}), 201, ""),
        post(
            &format!("{m}/tags/t/restore"),
            Value::Null,
            501,
            "refused while this node replicates",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shard_endpoints_serve_only_a_coordinating_node() {
    let app = App::with(Opts {
        keyfile: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    let m = format!("{C}/m");
    app.call(
        "POST",
        C,
        json!({"name": "m", "columns": metrics_columns()}),
    )
    .await;
    app.call(
        "POST",
        &format!("{m}/insert"),
        json!({"rows": [{"host": "a", "n": 1}]}),
    )
    .await;

    // Rows written under ids the coordinator gave them.
    let id = uuid::Uuid::now_v7().to_string();
    let mut row = serde_json::Map::new();
    row.insert("host".into(), json!("z"));
    row.insert("n".into(), json!(9));
    let good = rmp_serde::to_vec(&vec![(id.clone(), row.clone())]).unwrap();
    let bad_id = rmp_serde::to_vec(&vec![("not-a-uuid".to_string(), row)]).unwrap();

    let fold = json!({
        "clauses": [{"For": {"variable": "r", "collection": "m"}}],
        "binds": {}
    });
    app.assert_rows(vec![
        get(
            &format!("{m}/rows"),
            400,
            "This endpoint serves the nodes of a cluster",
        ),
        Row::new(
            "POST",
            &format!("{m}/rows"),
            Value::Null,
            400,
            "X-Shard-Direct",
        )
        .raw(good.clone()),
        Row::new(
            "POST",
            &format!("{m}/rows"),
            Value::Null,
            200,
            r#""inserted":1"#,
        )
        .raw(good)
        .internal(),
        Row::new(
            "POST",
            &format!("{m}/rows"),
            Value::Null,
            400,
            "a shard row's id is a UUID",
        )
        .raw(bad_id)
        .internal(),
        Row::new(
            "POST",
            &format!("{m}/rows"),
            Value::Null,
            400,
            "shard rows:",
        )
        .raw(b"\xc1garbage".to_vec())
        .internal(),
        get(&format!("{m}/rows"), 200, &id).internal(),
        post(&format!("{m}/fold"), fold.clone(), 400, "X-Shard-Direct"),
        post(
            &format!("{m}/fold"),
            json!({"clauses": [], "binds": {}}),
            400,
            "The clauses read the shard the path names",
        )
        .internal(),
    ])
    .await;
    let (s, _) = app
        .send(post(&format!("{m}/fold"), fold, 0, "").internal())
        .await;
    // The fold state comes back as MessagePack, or the clause shape is
    // refused by the executor: either way not the path checks above.
    assert!(s == 200 || s == 400 || s == 422, "{s}");
    let rows = app.query("d", "FOR r IN m SORT r.n RETURN r.host").await;
    assert_eq!(rows, vec![json!("a"), json!("z")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_columnar_collection_on_one_node() {
    let app = App::with(Opts {
        keyfile: true,
        sync_log: true,
        coordinator: true,
        manager: false,
        ..Default::default()
    });
    app.db("d", &[]).await;
    let s = format!("{C}/s");
    app.assert_rows(vec![
        post(C, json!({"name": "s", "columns": metrics_columns(), "num_shards": 2}), 400, "needs a shard_key column"),
        post(C, json!({"name": "s", "columns": metrics_columns(), "num_shards": 2, "shard_key": "host", "replication_factor": 1}), 200, r#""status":"created""#),
        post(&format!("{s}/insert"), json!({"rows": [{"host": "a", "n": 1}, {"host": "b", "n": 2}, {"host": "c", "n": 3}]}), 200, r#""inserted":3"#),
        delete(&s, 200, r#""status":"deleted""#),
        get(&s, 404, ""),
    ])
    .await;
}
