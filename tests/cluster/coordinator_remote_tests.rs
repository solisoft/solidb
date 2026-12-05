//! The shard coordinator across nodes, each a real HTTP API in this
//! process (`mini_cluster`): what a call on one node leaves on the node
//! that holds the shard.

use crate::mini_cluster::{self, config, key_with_primary, node, physical, publish, shard};
use serde_json::json;
use solidb::cluster::node::Node;
use solidb::cluster::state::NodeStatus;
use solidb::sharding::coordinator::{ShardAssignment, ShardTable};
use solidb::DbError;
use std::collections::HashMap;

/// Wait up to five seconds for `check` to hold.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn document_writes_and_reads_reach_the_remote_primary() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(4, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let k = key_with_primary(&table, "n1", "k");
    let phys = physical(&table, &k);

    let inserted = a
        .coord
        .insert("d", "c", &cfg, json!({"_key": k, "v": 1}))
        .await
        .unwrap();
    assert_eq!(inserted["_key"], k.as_str());
    assert_eq!(b.doc("d", &phys, &k).unwrap()["v"], 1);
    assert!(a.doc("d", &phys, &k).is_none(), "the shard is n1's only");

    // Read through the node that does not hold it.
    let got = a.coord.get("d", "c", &k).await.unwrap();
    assert_eq!(got["v"], 1);
    let rev = got["_rev"].as_str().unwrap().to_string();
    assert!(matches!(
        a.coord.get("d", "c", "nope").await,
        Err(DbError::DocumentNotFound(_)) | Err(DbError::InternalError(_))
    ));
    let missing = key_with_primary(&table, "n1", "missing");
    assert!(matches!(
        a.coord.get("d", "c", &missing).await,
        Err(DbError::DocumentNotFound(_))
    ));

    // A guarded update with a revision that moved on reports the conflict.
    let merged = a
        .coord
        .update_guarded("d", "c", &cfg, &k, json!({"w": 2}), Some(rev.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged["w"], 2);
    let stale = a
        .coord
        .update_guarded("d", "c", &cfg, &k, json!({"w": 3}), Some(rev.as_str()))
        .await
        .unwrap();
    assert!(stale.is_none(), "an old revision is a conflict: {stale:?}");
    assert_eq!(b.doc("d", &phys, &k).unwrap()["w"], 2);

    let updated = a
        .coord
        .update("d", "c", &cfg, &k, json!({"w": 4}))
        .await
        .unwrap();
    assert_eq!(updated["v"], 1, "an update merges");
    assert_eq!(b.doc("d", &phys, &k).unwrap()["w"], 4);

    let replaced = a
        .coord
        .replace("d", "c", &cfg, &k, json!({"x": 5}))
        .await
        .unwrap();
    assert_eq!(replaced["x"], 5);
    let on_b = b.doc("d", &phys, &k).unwrap();
    assert_eq!(on_b["x"], 5);
    assert!(on_b.get("v").is_none(), "a replace drops the old fields");
    assert!(a
        .coord
        .replace("d", "c", &cfg, &missing, json!({"x": 1}))
        .await
        .is_err());
    assert!(a
        .coord
        .update("d", "c", &cfg, &missing, json!({"x": 1}))
        .await
        .is_err());

    // A second insert of the key is the conflict it is on n1.
    let again = a
        .coord
        .insert("d", "c", &cfg, json!({"_key": k}))
        .await
        .unwrap_err();
    assert!(matches!(again, DbError::ConflictError(_)), "{again:?}");

    a.coord.delete("d", "c", &cfg, &k).await.unwrap();
    assert!(b.doc("d", &phys, &k).is_none());
    assert!(a.coord.delete("d", "c", &cfg, &k).await.is_err());

    // A key whose shard is local stays here.
    let here = key_with_primary(&table, "n0", "h");
    a.coord
        .insert("d", "c", &cfg, json!({"_key": here}))
        .await
        .unwrap();
    assert!(a.doc("d", &physical(&table, &here), &here).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_counts_and_stats_span_both_nodes() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(4, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;

    let docs: Vec<serde_json::Value> = (0..40)
        .map(|i| json!({"_key": format!("b{i}"), "i": i}))
        .collect();
    let (ok, failed) = a.coord.insert_batch("d", "c", &cfg, docs).await.unwrap();
    assert_eq!((ok, failed), (40, 0));
    // Every document on its shard's primary, and only there.
    for i in 0..40 {
        let k = format!("b{i}");
        let s = solidb::sharding::router::ShardRouter::route(&k, 4);
        let holder = node(&nodes, &table.assignments[&s].primary_node);
        assert_eq!(holder.doc("d", &physical(&table, &k), &k).unwrap()["i"], i);
    }
    let remote_docs: usize = (0..4u16)
        .filter(|s| table.assignments[s].primary_node == "n1")
        .map(|s| b.count("d", &format!("c_s{s}")).unwrap())
        .sum();
    assert!(remote_docs > 0 && remote_docs < 40, "{remote_docs}");

    // Counted from either node, the remote shards asked over HTTP.
    assert_eq!(a.coord.get_total_count("d", "c", None).await.unwrap(), 40);
    assert_eq!(b.coord.get_total_count("d", "c", None).await.unwrap(), 40);
    let (docs_total, _chunks, _bytes) = a.coord.get_total_stats("d", "c", None).await.unwrap();
    assert_eq!(docs_total, 40);
    // A physical shard is counted where it is.
    let s0 = format!("c_s{}", 0);
    let holder = node(&nodes, &table.assignments[&0].primary_node);
    assert_eq!(
        holder.coord.get_total_count("d", &s0, None).await.unwrap(),
        holder.count("d", &s0).unwrap()
    );

    // Upserted again with new values: replaced where they are.
    let batch: Vec<(String, serde_json::Value)> = (0..40)
        .map(|i| {
            (
                format!("b{i}"),
                json!({"_key": format!("b{i}"), "i": i * 2}),
            )
        })
        .collect();
    let mut done = a
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, batch)
        .await
        .unwrap();
    done.sort();
    assert_eq!(done.len(), 40);
    assert_eq!(a.coord.get_total_count("d", "c", None).await.unwrap(), 40);
    let k = key_with_primary(&table, "n1", "b");
    assert_eq!(
        a.coord.get("d", "c", &k).await.unwrap()["i"],
        k[1..].parse::<i64>().unwrap() * 2
    );

    // A shard nobody can be asked about makes the count an error, never
    // a smaller number.
    let mut broken = table.clone();
    broken.assignments.get_mut(&0).unwrap().primary_node = "ghost".to_string();
    broken.assignments.get_mut(&0).unwrap().replica_nodes = vec!["ghost2".to_string()];
    a.coord.update_shard_table_cache(broken);
    assert!(matches!(
        a.coord.get_total_count("d", "c", None).await,
        Err(DbError::Unavailable(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collection_sharded_by_a_field_is_searched_on_every_node() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(4, 1, "tenant");
    let table = shard(&nodes, "d", "t", &cfg, None).await;
    // A tenant whose shard is on n1.
    let tenant = key_with_primary(&table, "n1", "tenant");
    a.coord
        .insert(
            "d",
            "t",
            &cfg,
            json!({"_key": "doc", "tenant": tenant, "v": 1}),
        )
        .await
        .unwrap();
    let phys = physical(&table, &tenant);
    assert!(b.doc("d", &phys, "doc").is_some());
    // Found by key alone: every shard is asked.
    assert_eq!(a.coord.get("d", "t", "doc").await.unwrap()["v"], 1);
    assert!(matches!(
        a.coord.get("d", "t", "none").await,
        Err(DbError::DocumentNotFound(_))
    ));
    let updated = a
        .coord
        .update("d", "t", &cfg, "doc", json!({"v": 2}))
        .await
        .unwrap();
    assert_eq!(updated["v"], 2);
    assert_eq!(b.doc("d", &phys, "doc").unwrap()["v"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blob_on_a_remote_shard_is_uploaded_and_served_through_another_node() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(2, 1, "_key");
    let table = shard(&nodes, "d", "files", &cfg, Some("blob")).await;
    let k = key_with_primary(&table, "n1", "f");
    let phys = physical(&table, &k);
    let stored = a
        .coord
        .upload_blob(
            "d",
            "files",
            &cfg,
            json!({"_key": k, "name": "r.txt", "type": "text/plain", "chunks": 2, "size": 12}),
            vec![(0, b"remote ".to_vec()), (1, b"bytes".to_vec())],
        )
        .await
        .unwrap();
    assert_eq!(stored["_key"], k.as_str());
    let shard_coll = b.db("d").get_collection(&phys).unwrap();
    assert!(shard_coll.get(&k).is_ok());
    assert_eq!(
        shard_coll.get_blob_chunk(&k, 1).unwrap().as_deref(),
        Some(&b"bytes"[..])
    );

    let response = a.coord.download_blob("d", "files", &cfg, &k).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"remote bytes");

    let missing = key_with_primary(&table, "n1", "nofile");
    assert!(a
        .coord
        .download_blob("d", "files", &cfg, &missing)
        .await
        .is_err());
}

/// `d.c`, 3 shards over n0..n2 with a table set by hand; every holder's
/// copy filled with `per_shard` documents of that shard.
async fn hand_placed(
    nodes: &[mini_cluster::TestNode],
    placement: &[(&str, &str)],
    per_shard: usize,
) -> ShardTable {
    let n = placement.len() as u16;
    let cfg = config(n, 2, "_key");
    for node in nodes {
        let _ = node.storage.create_database("d".to_string());
        let db = node.db("d");
        db.create_collection("c".to_string(), None).unwrap();
        db.get_collection("c")
            .unwrap()
            .set_shard_config(&cfg)
            .unwrap();
        for s in 0..n {
            db.create_collection(format!("c_s{s}"), None).unwrap();
        }
    }
    let assignments: HashMap<u16, ShardAssignment> = placement
        .iter()
        .enumerate()
        .map(|(s, (primary, replica))| {
            (
                s as u16,
                ShardAssignment {
                    shard_id: s as u16,
                    primary_node: primary.to_string(),
                    replica_nodes: vec![replica.to_string()],
                },
            )
        })
        .collect();
    let table = ShardTable {
        database: "d".to_string(),
        collection: "c".to_string(),
        num_shards: n,
        replication_factor: 2,
        shard_key: "_key".to_string(),
        assignments,
        version: 0,
        syncing: Default::default(),
        frozen: false,
        zones: None,
    };
    publish(nodes, &table);
    for s in 0..n {
        let keys: Vec<String> = (0..)
            .map(|i| format!("s{s}k{i}"))
            .filter(|k| solidb::sharding::router::ShardRouter::route(k, n) == s)
            .take(per_shard)
            .collect();
        let a = &table.assignments[&s];
        for holder in std::iter::once(&a.primary_node).chain(&a.replica_nodes) {
            // A holder not among `nodes` (a ghost) holds nothing.
            let Some(holder) = nodes.iter().find(|n| &n.id == holder) else {
                continue;
            };
            let coll = holder.db("d").get_collection(&format!("c_s{s}")).unwrap();
            for k in &keys {
                coll.insert(json!({"_key": k})).unwrap();
            }
        }
    }
    table
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healing_refills_copies_and_adds_replicas_for_a_dead_node() {
    let nodes = mini_cluster::start(3).await;
    let n0 = &nodes[0];
    let table = hand_placed(
        &nodes,
        &[
            ("n1", "n0"), // s0: n0's copy falls behind
            ("n1", "n2"), // s1: replica dead, n0 takes it
            ("n2", "n1"), // s2: primary dead, n0 takes a copy from n1
            ("n0", "n2"), // s3: replica dead, n1 is told to copy from n0
            ("n1", "n0"), // s4: n0's copy holds one too many
        ],
        5,
    )
    .await;
    n0.db("d")
        .get_collection("c_s0")
        .unwrap()
        .truncate()
        .unwrap();
    for s in [1, 2] {
        n0.db("d")
            .get_collection(&format!("c_s{s}"))
            .unwrap()
            .truncate()
            .unwrap();
    }
    nodes[1]
        .db("d")
        .get_collection("c_s3")
        .unwrap()
        .truncate()
        .unwrap();
    n0.db("d")
        .get_collection("c_s4")
        .unwrap()
        .insert(json!({"_key": "extra"}))
        .unwrap();
    n0.manager.state().mark_status("n2", NodeStatus::Dead);

    let healed = n0.coord.heal_shards().await.unwrap();
    assert!(healed >= 5, "healed {healed}");
    for s in 0..5 {
        assert_eq!(n0.count("d", &format!("c_s{s}")), Some(5), "c_s{s} on n0");
    }
    assert!(n0.doc("d", "c_s4", "extra").is_none());
    // n1 was told to copy c_s3 from n0; that copy itself fails today (see
    // `a_node_told_to_copy_a_shard_fills_its_copy`), so only the table is
    // checked for it here.

    // The table now names the new copies.
    let healed_table = n0.coord.get_shard_table("d", "c").unwrap();
    assert!(healed_table.assignments[&1]
        .replica_nodes
        .contains(&"n0".to_string()));
    assert!(healed_table.assignments[&2]
        .replica_nodes
        .contains(&"n0".to_string()));
    assert!(healed_table.assignments[&3]
        .replica_nodes
        .contains(&"n1".to_string()));
    let _ = table;

    // Nothing left to do.
    let mut settled = 0;
    for _ in 0..2 {
        settled = n0.coord.heal_shards().await.unwrap();
    }
    assert_eq!(settled, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_primary_is_skipped_for_reads_and_refused_for_writes() {
    let mut nodes = mini_cluster::start(2).await;
    let ghost_addr = mini_cluster::dead_address().await;
    let table = hand_placed(&nodes, &[("ghost", "n1"), ("n1", "ghost")], 3).await;
    let n0 = nodes.remove(0);
    // A member n0 believes alive, at an address nobody answers.
    n0.manager.state().add_member(
        Node::new("ghost".into(), ghost_addr.clone(), ghost_addr),
        NodeStatus::Active,
    );
    let cfg = config(2, 2, "_key");
    let k0 = (0..)
        .map(|i| format!("s0k{i}"))
        .find(|k| solidb::sharding::router::ShardRouter::route(k, 2) == 0)
        .unwrap();
    // The primary does not answer: its replica does.
    assert!(n0.coord.get("d", "c", &k0).await.is_ok());
    assert_eq!(n0.coord.get_total_count("d", "c", None).await.unwrap(), 6);

    // Taken for dead: replicas only, and no write until the writer node
    // promotes one.
    n0.manager.state().mark_status("ghost", NodeStatus::Dead);
    assert!(n0.coord.get("d", "c", &k0).await.is_ok());
    let k0x = (0..)
        .map(|i| format!("new{i}"))
        .find(|k| solidb::sharding::router::ShardRouter::route(k, 2) == 0)
        .unwrap();
    let refused2 = n0
        .coord
        .insert("d", "c", &cfg, json!({"_key": k0x}))
        .await
        .unwrap_err();
    assert!(matches!(refused2, DbError::Unavailable(_)), "{refused2:?}");
    let _ = table;
    // In a cluster a node promotes nothing on its own.
    assert!(n0.coord.promote_replica("d", "c", 0).is_none());

    // Without a writer node, a rebalance has nobody to ask.
    let e = n0.coord.rebalance().await.unwrap_err();
    assert!(e.to_string().contains("no writer node"), "{e}");
    assert!(!n0.coord.is_placement_authority());
    assert!(n0.coord.placement_authority_address().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_broadcast_drops_the_copies_a_published_table_moved_away() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let mut table = hand_placed(&nodes, &[("n0", "n1"), ("n1", "n0")], 2).await;
    // Published: shard 1 is n0's alone now.
    table.version = 5;
    table.assignments.get_mut(&1).unwrap().primary_node = "n0".to_string();
    table.assignments.get_mut(&1).unwrap().replica_nodes.clear();
    a.coord.update_shard_table_cache(table.clone());
    a.coord.broadcast_cleanup_orphaned_shards().await.unwrap();
    eventually("n1 dropped c_s1", || {
        b.db("d").get_collection("c_s1").is_err()
    })
    .await;
    assert!(b.db("d").get_collection("c_s0").is_ok());
    assert!(a.db("d").get_collection("c_s1").is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repair_in_a_cluster_checks_the_remote_shard_before_moving() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(2, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let local_shard = (0..2u16)
        .find(|s| table.assignments[s].primary_node == "n0")
        .unwrap();
    // A document of n1's shard left in n0's.
    let stray = key_with_primary(&table, "n1", "stray");
    let dup = key_with_primary(&table, "n1", "dup");
    a.coord
        .insert("d", "c", &cfg, json!({"_key": dup}))
        .await
        .unwrap();
    let here = a
        .db("d")
        .get_collection(&format!("c_s{local_shard}"))
        .unwrap();
    here.insert(json!({"_key": stray, "moved": true})).unwrap();
    here.insert(json!({"_key": dup, "copy": true})).unwrap();

    let report = a.coord.repair_collection("d", "c").await.unwrap();
    assert!(
        report.contains("Total: 1 duplicates removed, 1 docs moved, 0 errors."),
        "{report}"
    );
    assert!(here.get(&stray).is_err() && here.get(&dup).is_err());
    let phys = physical(&table, &stray);
    assert_eq!(b.doc("d", &phys, &stray).unwrap()["moved"], true);
    assert!(b
        .doc("d", &physical(&table, &dup), &dup)
        .unwrap()
        .get("copy")
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blob_repair_pushes_the_chunks_a_peer_lacks() {
    use solidb::sharding::{BlobRebalanceWorker, RebalanceConfig};
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    for n in &nodes {
        n.storage.create_database("d".to_string()).unwrap();
        n.db("d")
            .create_collection("files".to_string(), Some("blob".to_string()))
            .unwrap();
    }
    let files = a.db("d").get_collection("files").unwrap();
    files.insert(json!({"_key": "doc"})).unwrap();
    files.put_blob_chunk("doc", 0, b"first").unwrap();
    files.put_blob_chunk("doc", 1, b"second").unwrap();

    let config = std::sync::Arc::new(RebalanceConfig {
        min_chunks_to_rebalance: 1,
        imbalance_threshold: 0.1,
        ..RebalanceConfig::default()
    });
    let worker = BlobRebalanceWorker::new(
        a.storage.clone(),
        a.coord.clone(),
        Some(a.manager.clone()),
        config,
    );
    assert_eq!(worker.config().min_chunks_to_rebalance, 1);
    let summary = worker.repair_under_replicated().await.unwrap();
    assert_eq!(summary.chunks_checked, 2);
    assert_eq!(summary.replicas_missing, 2);
    assert_eq!(summary.replicas_restored, 2);
    assert_eq!(summary.failures, 0);
    let on_b = b.db("d").get_collection("files").unwrap();
    assert_eq!(
        on_b.get_blob_chunk("doc", 0).unwrap().as_deref(),
        Some(&b"first"[..])
    );
    assert_eq!(
        on_b.get_blob_chunk("doc", 1).unwrap().as_deref(),
        Some(&b"second"[..])
    );

    // Every copy there now: nothing to push.
    let again = worker.repair_under_replicated().await.unwrap();
    assert_eq!((again.chunks_checked, again.replicas_missing), (2, 0));

    // The full pass: repair, then the distribution (n0 holds two chunks,
    // n1's figures are not asked for yet), then a plan with nothing to move.
    worker.check_and_rebalance().await.unwrap();
    let stats = worker.collect_node_stats().await.unwrap();
    assert_eq!(stats.len(), 2);
    let local = stats.iter().find(|s| s.node_id == "n0").unwrap();
    assert_eq!(local.chunk_count, 2);
    assert_eq!(local.total_bytes, 11);
    let metrics = worker.calculate_distribution_metrics(&stats).unwrap();
    assert_eq!(metrics.total_chunks, 2);
    assert_eq!(metrics.mean_chunks, 1.0);

    // A peer that does not answer: an unknown, not a missing copy.
    let ghost = mini_cluster::dead_address().await;
    a.manager.state().add_member(
        Node::new("ghost".into(), ghost.clone(), ghost),
        NodeStatus::Active,
    );
    let unsure = worker.repair_under_replicated().await.unwrap();
    assert!(unsure.failures > 0, "{unsure:?}");
    assert_eq!(unsure.replicas_missing, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sharded_columnar_collection_spans_both_nodes() {
    use solidb::sharding::columnar as sc;
    use solidb::storage::{ColumnDef, ColumnarCollection, CompressionType};
    let nodes = std::sync::Arc::new(mini_cluster::start(2).await);
    for n in nodes.iter() {
        n.storage.create_database("m".to_string()).unwrap();
    }
    let ns = nodes.clone();
    // The shard calls block on HTTP: off the runtime's workers.
    tokio::task::spawn_blocking(move || {
        let (a, b) = (&ns[0], &ns[1]);
        let db = a.db("m");
        let columns: Vec<ColumnDef> = serde_json::from_value(json!([
            {"name": "sensor", "data_type": "string", "nullable": false},
            {"name": "n", "data_type": "int64", "nullable": false},
            {"name": "v", "data_type": "float64", "nullable": true},
            {"name": "ok", "data_type": "bool", "nullable": true},
            {"name": "at", "data_type": "timestamp", "nullable": true},
            {"name": "extra", "data_type": "json", "nullable": true},
        ]))
        .unwrap();
        // The shard key has to be a column.
        assert!(sc::create(
            Some(&*a.coord),
            &db,
            Some(&*a.log),
            "bad",
            columns.clone(),
            CompressionType::None,
            2,
            "nope",
            1
        )
        .is_err());
        sc::create(
            Some(&*a.coord),
            &db,
            Some(&*a.log),
            "metrics",
            columns,
            CompressionType::Lz4,
            2,
            "sensor",
            1,
        )
        .unwrap();
        let shards = ColumnarCollection::load("metrics".to_string(), "m", db.db_arc())
            .unwrap()
            .sharding()
            .unwrap();
        let remote: Vec<u16> = (0..2)
            .filter(|s| shards.assignments[s].primary_node == "n1")
            .collect();
        assert_eq!(remote.len(), 1, "{:?}", shards.assignments);
        let remote_phys = sc::physical("metrics", remote[0]);
        // n1 holds its shard, n0 does not.
        assert!(ColumnarCollection::load(remote_phys.clone(), "m", b.db("m").db_arc()).is_ok());
        assert!(ColumnarCollection::load(remote_phys.clone(), "m", db.db_arc()).is_err());

        let rows: Vec<serde_json::Value> = (0..20)
            .map(|i| json!({"sensor": format!("s{i}"), "n": i, "v": 0.5, "ok": true}))
            .collect();
        let ids = sc::insert(Some(&*a.coord), &db, "metrics", rows).unwrap();
        assert_eq!(ids.len(), 20);
        let on_b = ColumnarCollection::load(remote_phys.clone(), "m", b.db("m").db_arc())
            .unwrap()
            .count();
        assert!(on_b > 0 && on_b < 20, "{on_b}");
        let all = sc::gather(Some(&*a.coord), &db, "metrics", &shards).unwrap();
        assert_eq!(all.len(), 20);
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(all.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), sorted);

        // A fold asked of the node holding the shard, with a request it
        // cannot read: its refusal comes back.
        let refused = sc::fold_shard(
            Some(&*a.coord),
            &db,
            "metrics",
            &shards,
            remote[0],
            &json!({"nonsense": true}),
            |_| unreachable!("the shard is not here"),
        );
        assert!(refused.is_err());
        // The local shard is folded here.
        let local_shard = 1 - remote[0];
        let here = sc::fold_shard(
            Some(&*a.coord),
            &db,
            "metrics",
            &shards,
            local_shard,
            &json!({}),
            |c| Ok(c.count().to_le_bytes().to_vec()),
        )
        .unwrap();
        assert_eq!(here.len(), 8);
        // No assignment for that shard.
        assert!(sc::fold_shard(
            Some(&*a.coord),
            &db,
            "metrics",
            &shards,
            9,
            &json!({}),
            |_| Ok(vec![])
        )
        .is_err());

        sc::drop(Some(&*a.coord), &db, Some(&*a.log), "metrics", &shards).unwrap();
        assert!(ColumnarCollection::load(remote_phys.clone(), "m", b.db("m").db_arc()).is_err());
        assert!(ColumnarCollection::load("metrics".to_string(), "m", db.db_arc()).is_err());
    })
    .await
    .unwrap();
}

/// Every key of `d.c` held by some node, in any of its `0..n` shards.
fn held_keys(nodes: &[mini_cluster::TestNode], n: u16) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();
    for node in nodes {
        for s in 0..n {
            if let Ok(c) = node.db("d").get_collection(&format!("c_s{s}")) {
                keys.extend(c.scan(None).into_iter().map(|d| d.key));
            }
        }
    }
    keys
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cluster_reshard_through_the_module_loses_no_document() {
    let nodes = mini_cluster::start(2).await;
    let a = &nodes[0];
    let cfg = config(2, 1, "_key");
    shard(&nodes, "d", "c", &cfg, None).await;
    let docs: Vec<serde_json::Value> = (0..30).map(|i| json!({"_key": format!("r{i}")})).collect();
    assert_eq!(
        a.coord.insert_batch("d", "c", &cfg, docs).await.unwrap(),
        (30, 0)
    );
    let all: std::collections::BTreeSet<String> = (0..30).map(|i| format!("r{i}")).collect();
    assert_eq!(held_keys(&nodes, 2), all);

    let tables = std::sync::RwLock::new(std::collections::HashMap::from([(
        "d.c".to_string(),
        a.coord.get_shard_table("d", "c").unwrap(),
    )]));
    let rebalancing = std::sync::atomic::AtomicBool::new(false);
    let last = std::sync::RwLock::new(None);
    let mgr = Some(a.manager.clone());
    let (tables_ref, rebalancing_ref, last_ref, mgr_ref) = (&tables, &rebalancing, &last, &mgr);
    let run = move |n: u16| {
        a.db("d")
            .get_collection("c")
            .unwrap()
            .set_shard_config(&config(n, 1, "_key"))
            .unwrap();
        solidb::sharding::rebalance::rebalance(
            &a.storage,
            mgr_ref,
            tables_ref,
            rebalancing_ref,
            last_ref,
            "n0",
            mini_cluster::SECRET,
        )
    };
    // Grown to 3: what moves to a shard of this node is moved and checked
    // here; what would go to the other node is left where it was.
    run(3).await.unwrap();
    assert_eq!(tables.read().unwrap()["d.c"].num_shards, 3);
    assert_eq!(held_keys(&nodes, 3), all);
    let table = tables.read().unwrap()["d.c"].clone();
    for s in 0..3u16 {
        if table.assignments[&s].primary_node != "n0" {
            continue;
        }
        if let Ok(c) = a.db("d").get_collection(&format!("c_s{s}")) {
            for d in c.scan(None) {
                let home = solidb::sharding::router::ShardRouter::route(&d.key, 3);
                let home_primary = &table.assignments[&home].primary_node;
                assert!(
                    home == s || home_primary != "n0",
                    "{} left in c_s{s}",
                    d.key
                );
            }
        }
    }
    // Back to 2: every node is asked to empty the shard that goes.
    run(2).await.unwrap();
    assert_eq!(held_keys(&nodes, 3), all);
    assert!(!rebalancing.load(std::sync::atomic::Ordering::SeqCst));
}

/// What healing asks of a node that is to hold a copy of a shard
/// (`POST …/_copy_shard`): fill it from the node named. The handler read
/// the source with the cluster secret but without `X-Shard-Direct`, which
/// the source took for a user request without a token: 401, and the copy
/// stayed empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_told_to_copy_a_shard_fills_its_copy() {
    let nodes = mini_cluster::start(2).await;
    hand_placed(&nodes, &[("n0", "n1")], 5).await;
    nodes[1]
        .db("d")
        .get_collection("c_s0")
        .unwrap()
        .truncate()
        .unwrap();
    let url = format!(
        "http://{}/_api/database/d/collection/c_s0/_copy_shard",
        nodes[1].api
    );
    let r = reqwest::Client::new()
        .post(url)
        .header("X-Shard-Direct", "true")
        .header("X-Cluster-Secret", mini_cluster::SECRET)
        .json(&json!({"source_address": nodes[0].api}))
        .send()
        .await
        .unwrap();
    let status = r.status();
    let body = r.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(nodes[1].count("d", "c_s0"), Some(5));
}
