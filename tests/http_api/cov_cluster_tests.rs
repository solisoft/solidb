//! The cluster administration routes on a single node that has the cluster
//! pieces (keyfile, sync log, shard coordinator, cluster manager, blob
//! rebalance worker): info and status, the sync log's stats and prune,
//! cleanup and reshard between nodes, blob distribution, and the routes
//! only a peer may call. Then the same routes on a node with none of it.

use serde_json::{json, Value};

use crate::cov_harness::{get, post, App, SECRET};

#[tokio::test(flavor = "multi_thread")]
async fn a_clustered_node_reports_itself_and_its_log() {
    let app = App::clustered();
    app.db("d", &["c"]).await;
    app.insert("d", "c", &[json!({"_key": "a"}), json!({"_key": "b"})])
        .await;
    let viewer = app.user("cl_viewer", &["viewer"]);
    // A blob, so the distribution has chunks to count.
    let (s, b) = app
        .send(crate::cov_harness::upload(
            "/_api/blob/d/files",
            crate::cov_harness::multipart(&[("file", Some("f.bin"), None, b"chunk data")]),
            0,
            "",
        ))
        .await;
    assert_eq!(s, 200, "{b}");
    app.assert_rows(vec![
        get(
            "/_api/cluster/blob-distribution",
            200,
            r#""collection":"files""#,
        ),
        get("/_api/cluster/info", 200, r#""node_id":"n1""#),
        get("/_api/cluster/status", 200, r#""node_id""#),
        get("/_api/cluster/sync-log/stats", 200, r#""disabled":false"#),
        get("/_api/cluster/sync-log/stats", 403, "").by_user(&viewer),
        post(
            "/_api/cluster/sync-log/prune",
            json!({"before_sequence": 0}),
            200,
            r#""removed":0"#,
        ),
        post(
            "/_api/cluster/sync-log/prune",
            json!({"before_sequence": 0}),
            403,
            "",
        )
        .by_user(&viewer),
        post(
            "/_api/cluster/rebalance",
            Value::Null,
            200,
            r#""success":true"#,
        ),
        get("/_api/cluster/blob-distribution", 200, r#""total_chunks""#),
        post(
            "/_api/cluster/blob-rebalance",
            json!({}),
            200,
            r#""needs_rebalancing":false"#,
        ),
        post(
            "/_api/cluster/blob-rebalance",
            json!({"force": true}),
            200,
            "triggered",
        ),
        // The scrape shows the cluster and the sharding.
        get("/metrics", 200, r#"solidb_cluster_info{node_id="n1"} 1"#),
        get("/metrics", 200, "solidb_sharding_enabled 1"),
        get("/metrics", 401, "metrics require authentication").anon(),
        get("/metrics", 401, "").by_user(&viewer),
    ])
    .await;
    let (_, stats) = app
        .json("GET", "/_api/cluster/sync-log/stats", Value::Null)
        .await;
    let current = stats["current_sequence"].as_u64().unwrap();
    assert!(current > 0, "{stats}");
    let (s, v) = app
        .json(
            "POST",
            "/_api/cluster/sync-log/prune",
            json!({"before_sequence": current + 1}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(v["removed"].as_u64().unwrap() > 0, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_and_reshard_answer_only_the_cluster_secret() {
    let app = App::clustered();
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    let keys: Vec<Value> = (0..12).map(|i| json!({"_key": format!("k{i}")})).collect();
    app.insert("d", "s", &keys).await;
    // The placement is down to one shard before the nodes are asked to
    // empty the removed one (as `broadcast_reshard_removed_shards` runs).
    app.engine
        .get_database("d")
        .unwrap()
        .get_collection("s")
        .unwrap()
        .set_shard_config(&solidb::sharding::coordinator::CollectionShardConfig {
            num_shards: 1,
            shard_key: "_key".to_string(),
            replication_factor: 1,
            zones: None,
        })
        .unwrap();
    let reshard = json!({"database": "d", "collection": "s", "old_shards": 2, "new_shards": 1, "removed_shard_id": 1});
    let gone = json!({"database": "d", "collection": "s", "old_shards": 3, "new_shards": 2, "removed_shard_id": 7});
    app.assert_rows(vec![
        post(
            "/_api/cluster/cleanup",
            Value::Null,
            400,
            "Invalid cluster secret",
        )
        .anon(),
        post(
            "/_api/cluster/cleanup",
            Value::Null,
            200,
            r#""success":true"#,
        )
        .anon()
        .h("X-Cluster-Secret", SECRET),
        post("/_api/cluster/cleanup", json!([]), 200, r#""cleaned""#)
            .anon()
            .h("X-Cluster-Secret", SECRET),
        post(
            "/_api/cluster/reshard",
            reshard.clone(),
            400,
            "Invalid cluster secret",
        )
        .anon()
        .h("X-Cluster-Secret", "wrong"),
        post(
            "/_api/cluster/reshard",
            gone,
            200,
            "Shard not found locally",
        )
        .anon()
        .h("X-Cluster-Secret", SECRET),
        // Shard 1's documents go to shard 0, the one shard left.
        post(
            "/_api/cluster/reshard",
            reshard.clone(),
            200,
            r#""success":true"#,
        )
        .anon()
        .h("X-Cluster-Secret", SECRET),
        get(
            "/_api/database/d/collection/s_s1/count",
            200,
            r#""count":0"#,
        ),
        // Nothing left to move.
        post(
            "/_api/cluster/reshard",
            reshard,
            200,
            "No documents to migrate",
        )
        .anon()
        .h("X-Cluster-Secret", SECRET),
    ])
    .await;
    let (_, v) = app
        .json("GET", "/_api/database/d/collection/s_s0/count", Value::Null)
        .await;
    assert_eq!(v["count"], json!(12), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_placement_routes_are_for_peers_only() {
    let app = App::clustered();
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    let (s, tables) = app
        .send(get("/_api/cluster/shard-tables", 0, "").anon().internal())
        .await;
    assert_eq!(s, 200, "{tables}");
    let tables: Value = serde_json::from_str(&tables).unwrap();
    assert!(
        tables
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["collection"] == "s"),
        "{tables}"
    );
    app.assert_rows(vec![
        get(
            "/_api/cluster/shard-tables",
            403,
            "only a node of the cluster",
        ),
        post(
            "/_api/cluster/shard-tables",
            tables.clone(),
            403,
            "only a node of the cluster",
        ),
        // The same tables again are not newer: none adopted.
        post("/_api/cluster/shard-tables", tables, 200, r#""adopted":0"#)
            .anon()
            .internal(),
        post(
            "/_api/cluster/shard-copy",
            json!({"database": "d", "collection": "s", "shard": 0, "source": "n9"}),
            403,
            "only a node of the cluster",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_the_cluster_pieces_says_it_is_not_a_cluster() {
    let app = App::new();
    app.assert_rows(vec![
        get("/_api/cluster/info", 200, r#""is_cluster_mode":false"#),
        get("/_api/cluster/status", 200, ""),
        get("/_api/cluster/sync-log/stats", 500, "Replication log not available"),
        post("/_api/cluster/sync-log/prune", json!({"before_sequence": 1}), 500, "Replication log not available"),
        post("/_api/cluster/rebalance", Value::Null, 400, ""),
        post("/_api/cluster/remove-node", json!({"node_address": "x:1"}), 400, ""),
        get("/_api/cluster/blob-distribution", 400, ""),
        post("/_api/cluster/blob-rebalance", json!({}), 400, ""),
        post("/_api/cluster/cleanup", Value::Null, 500, "Cluster keyfile not configured").anon(),
        post("/_api/cluster/reshard", json!({"database": "d", "collection": "s", "old_shards": 2, "new_shards": 1, "removed_shard_id": 1}), 500, "Cluster keyfile not configured").anon(),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_node_moves_its_shards() {
    let app = App::with(crate::cov_harness::Opts {
        keyfile: true,
        sync_log: true,
        coordinator: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    app.assert_rows(vec![post(
        "/_api/cluster/remove-node",
        json!({"node_address": "10.0.0.9:6745"}),
        200,
        r#""removed_node":"10.0.0.9:6745""#,
    )])
    .await;
}
