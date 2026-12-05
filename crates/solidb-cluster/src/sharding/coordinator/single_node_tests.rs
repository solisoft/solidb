//! The coordinator on a node without a cluster: every shard is local, so
//! what is checked here is where each document ends up, shard by shard.

use super::*;
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    storage: Arc<StorageEngine>,
    coord: ShardCoordinator,
    _tmp: TempDir,
}

fn config(num_shards: u16, shard_key: &str) -> CollectionShardConfig {
    CollectionShardConfig {
        num_shards,
        shard_key: shard_key.to_string(),
        replication_factor: 1,
        zones: None,
    }
}

/// `d.<name>` sharded `num_shards` ways, its shards created.
async fn sharded(f: &Fixture, name: &str, cfg: &CollectionShardConfig, kind: Option<&str>) {
    let db = f.storage.get_database("d").unwrap();
    db.create_collection(name.to_string(), kind.map(str::to_string))
        .unwrap();
    db.get_collection(name)
        .unwrap()
        .set_shard_config(cfg)
        .unwrap();
    f.coord.init_collection("d", name, cfg).unwrap();
    f.coord.create_shards("d", name).await.unwrap();
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    storage.create_database("d".to_string()).unwrap();
    let coord = ShardCoordinator::new(storage.clone(), None, None);
    Fixture {
        storage,
        coord,
        _tmp: tmp,
    }
}

fn shard_of(key: &str, n: u16) -> u16 {
    crate::sharding::router::ShardRouter::route(key, n)
}

/// Keys held by each physical shard `0..n` of `d.<name>`.
fn placement(f: &Fixture, name: &str, n: u16) -> Vec<Vec<String>> {
    let db = f.storage.get_database("d").unwrap();
    (0..n)
        .map(|s| {
            let mut keys: Vec<String> = db
                .get_collection(&format!("{name}_s{s}"))
                .map(|c| c.scan(None).into_iter().map(|d| d.key).collect())
                .unwrap_or_default();
            keys.sort();
            keys
        })
        .collect()
}

/// Every document sits in the shard its key routes to.
fn assert_well_placed(f: &Fixture, name: &str, n: u16) {
    for (s, keys) in placement(f, name, n).iter().enumerate() {
        for k in keys {
            assert_eq!(shard_of(k, n) as usize, s, "{k} is in {name}_s{s}");
        }
    }
}

fn total(f: &Fixture, name: &str, n: u16) -> usize {
    placement(f, name, n).iter().map(Vec::len).sum()
}

/// A key that routes to shard `want` of `n`, and one that does not.
fn key_on(want: u16, n: u16, prefix: &str) -> String {
    (0..)
        .map(|i| format!("{prefix}{i}"))
        .find(|k| shard_of(k, n) == want)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_moves_a_misplaced_document_and_drops_a_duplicate() {
    let f = fixture();
    let cfg = config(3, "_key");
    sharded(&f, "c", &cfg, None).await;
    for i in 0..12 {
        f.coord
            .insert("d", "c", &cfg, json!({"_key": format!("k{i}"), "i": i}))
            .await
            .unwrap();
    }
    assert_well_placed(&f, "c", 3);

    let db = f.storage.get_database("d").unwrap();
    // A document left in the wrong shard, missing from its own.
    let stray = key_on(0, 3, "stray");
    db.get_collection("c_s1")
        .unwrap()
        .insert(json!({"_key": stray, "lost": true}))
        .unwrap();
    // A copy of a document that is also where it belongs.
    let dup = (0..12)
        .map(|i| format!("k{i}"))
        .find(|k| shard_of(k, 3) != 2)
        .unwrap();
    db.get_collection("c_s2")
        .unwrap()
        .insert(json!({"_key": dup, "copy": true}))
        .unwrap();

    let report = f.coord.repair_collection("d", "c").await.unwrap();
    assert!(report.contains("Repairing d.c (Num Shards: 3)"), "{report}");
    assert!(
        report.contains("Total: 1 duplicates removed, 1 docs moved, 0 errors."),
        "{report}"
    );
    assert_well_placed(&f, "c", 3);
    assert_eq!(total(&f, "c", 3), 13);
    let moved = f.coord.get("d", "c", &stray).await.unwrap();
    assert_eq!(moved["lost"], true);
    // The copy is gone, the original kept.
    assert!(f
        .coord
        .get("d", "c", &dup)
        .await
        .unwrap()
        .get("copy")
        .is_none());

    // A clean collection: nothing to do.
    let again = f.coord.repair_collection("d", "c").await.unwrap();
    assert!(again.contains("Total: 0 duplicates removed, 0 docs moved, 0 errors."));

    // Not sharded, or not there.
    db.create_collection("plain".to_string(), None).unwrap();
    assert_eq!(
        f.coord.repair_collection("d", "plain").await.unwrap_err(),
        "Missing shard config"
    );
    assert!(f.coord.repair_collection("d", "none").await.is_err());
    assert!(f.coord.repair_collection("nodb", "c").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebalance_alone_reshards_on_a_new_shard_count() {
    let f = fixture();
    let cfg = config(3, "_key");
    sharded(&f, "c", &cfg, None).await;
    let docs: Vec<serde_json::Value> = (0..40)
        .map(|i| json!({"_key": format!("d{i}"), "i": i}))
        .collect();
    let (ok, failed) = f.coord.insert_batch("d", "c", &cfg, docs).await.unwrap();
    assert_eq!((ok, failed), (40, 0));
    assert_eq!(total(&f, "c", 3), 40);

    // Same shard count: the table is recomputed, nothing moves.
    f.coord.rebalance().await.unwrap();
    assert_well_placed(&f, "c", 3);
    assert!(!f.coord.is_rebalancing());
    // Just resharded: healing waits.
    assert!(f.coord.check_recent_resharding());
    assert_eq!(f.coord.heal_shards().await.unwrap(), 0);

    // Grown to 5 shards.
    let grown = config(5, "_key");
    let db = f.storage.get_database("d").unwrap();
    db.get_collection("c")
        .unwrap()
        .set_shard_config(&grown)
        .unwrap();
    f.coord.rebalance().await.unwrap();
    assert_eq!(f.coord.get_shard_table("d", "c").unwrap().num_shards, 5);
    assert_well_placed(&f, "c", 5);
    assert_eq!(total(&f, "c", 5), 40);
    for i in 0..40 {
        let doc = f.coord.get("d", "c", &format!("d{i}")).await.unwrap();
        assert_eq!(doc["i"], i);
    }

    // Shrunk to 2: the documents of the shards gone are placed again.
    let shrunk = config(2, "_key");
    db.get_collection("c")
        .unwrap()
        .set_shard_config(&shrunk)
        .unwrap();
    f.coord.rebalance().await.unwrap();
    assert_eq!(f.coord.get_shard_table("d", "c").unwrap().num_shards, 2);
    assert_well_placed(&f, "c", 2);
    assert_eq!(total(&f, "c", 2), 40);
    for i in 0..40 {
        assert!(
            f.coord.get("d", "c", &format!("d{i}")).await.is_ok(),
            "d{i}"
        );
    }

    // A rebalance already running: this one does nothing.
    f.coord.is_rebalancing.store(true, Ordering::SeqCst);
    f.coord.rebalance().await.unwrap();
    assert_eq!(f.coord.heal_shards().await.unwrap(), 0);
    f.coord.is_rebalancing.store(false, Ordering::SeqCst);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_module_rebalance_reshards_with_the_tables_it_is_given() {
    let f = fixture();
    let cfg = config(2, "_key");
    sharded(&f, "c", &cfg, None).await;
    for i in 0..20 {
        f.coord
            .insert("d", "c", &cfg, json!({"_key": format!("m{i}")}))
            .await
            .unwrap();
    }
    let db = f.storage.get_database("d").unwrap();
    db.get_collection("c")
        .unwrap()
        .set_shard_config(&config(4, "_key"))
        .unwrap();
    let tables = RwLock::new(f.coord.shard_tables.read().unwrap().clone());
    let rebalancing = AtomicBool::new(false);
    let last = RwLock::new(None);
    crate::sharding::rebalance::rebalance(
        &f.storage,
        &None,
        &tables,
        &rebalancing,
        &last,
        "local",
        "",
    )
    .await
    .unwrap();
    assert!(!rebalancing.load(Ordering::SeqCst));
    assert!(last.read().unwrap().is_some());
    assert_eq!(tables.read().unwrap()["d.c"].num_shards, 4);
    assert_well_placed(&f, "c", 4);
    assert_eq!(total(&f, "c", 4), 20);

    // Back down to 3: the shards removed are emptied into the others.
    db.get_collection("c")
        .unwrap()
        .set_shard_config(&config(3, "_key"))
        .unwrap();
    crate::sharding::rebalance::rebalance(
        &f.storage,
        &None,
        &tables,
        &rebalancing,
        &last,
        "local",
        "",
    )
    .await
    .unwrap();
    assert_well_placed(&f, "c", 3);
    assert_eq!(total(&f, "c", 3), 20);

    // Already running: nothing done.
    rebalancing.store(true, Ordering::SeqCst);
    db.get_collection("c")
        .unwrap()
        .set_shard_config(&config(5, "_key"))
        .unwrap();
    crate::sharding::rebalance::rebalance(
        &f.storage,
        &None,
        &tables,
        &rebalancing,
        &last,
        "local",
        "",
    )
    .await
    .unwrap();
    assert_eq!(tables.read().unwrap()["d.c"].num_shards, 3);

    // Alone, nobody to tell about removed shards.
    crate::sharding::rebalance::broadcast_reshard_removed_shards(&None, "", "d", "c", 4, 3)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upsert_batch_goes_to_each_documents_shard() {
    let f = fixture();
    let cfg = config(3, "_key");
    sharded(&f, "c", &cfg, None).await;
    let batch: Vec<(String, serde_json::Value)> = (0..9)
        .map(|i| (format!("u{i}"), json!({"_key": format!("u{i}"), "v": i})))
        .collect();
    let mut done = f
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, batch)
        .await
        .unwrap();
    done.sort();
    assert_eq!(done.len(), 9);
    assert_well_placed(&f, "c", 3);

    // Again with new values: replaced, not added.
    let batch: Vec<(String, serde_json::Value)> = (0..9)
        .map(|i| {
            (
                format!("u{i}"),
                json!({"_key": format!("u{i}"), "v": i * 10}),
            )
        })
        .collect();
    f.coord
        .upsert_batch_to_shards("d", "c", &cfg, batch)
        .await
        .unwrap();
    assert_eq!(total(&f, "c", 3), 9);
    assert_eq!(f.coord.get("d", "c", "u4").await.unwrap()["v"], 40);

    // No table: refused.
    assert!(f
        .coord
        .upsert_batch_to_shards("d", "none", &cfg, vec![("a".into(), json!({}))])
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_sharded_by_a_field_is_read_from_every_shard() {
    let f = fixture();
    let cfg = config(3, "tenant");
    sharded(&f, "t", &cfg, None).await;
    for (k, tenant) in [
        ("a", "acme"),
        ("b", "globex"),
        ("c", "initech"),
        ("d", "acme"),
    ] {
        f.coord
            .insert("d", "t", &cfg, json!({"_key": k, "tenant": tenant}))
            .await
            .unwrap();
    }
    // Each in its tenant's shard.
    let db = f.storage.get_database("d").unwrap();
    for (k, tenant) in [("a", "acme"), ("b", "globex"), ("c", "initech")] {
        let s = shard_of(tenant, 3);
        assert!(db
            .get_collection(&format!("t_s{s}"))
            .unwrap()
            .get(k)
            .is_ok());
    }
    assert_eq!(
        f.coord.get("d", "t", "b").await.unwrap()["tenant"],
        "globex"
    );
    assert!(matches!(
        f.coord.get("d", "t", "zzz").await,
        Err(DbError::DocumentNotFound(_))
    ));
    // Moving it to another tenant would move it to another shard.
    let refused = f
        .coord
        .update("d", "t", &cfg, "a", json!({"tenant": "globex"}))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("shard key"), "{refused}");
    // A replace that leaves the field out keeps it.
    let replaced = f
        .coord
        .replace("d", "t", &cfg, "a", json!({"x": 1}))
        .await
        .unwrap();
    assert_eq!(replaced["tenant"], "acme");
    assert_eq!(f.coord.get("d", "t", "a").await.unwrap()["x"], 1);
    f.coord.delete("d", "t", &cfg, "d").await.unwrap();
    assert!(f.coord.get("d", "t", "d").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blob_is_stored_and_served_from_its_shard() {
    let f = fixture();
    let cfg = config(2, "_key");
    sharded(&f, "files", &cfg, Some("blob")).await;
    let stored = f
        .coord
        .upload_blob(
            "d",
            "files",
            &cfg,
            json!({"_key": "doc1", "name": "a.txt", "type": "text/plain"}),
            vec![(0, b"hello ".to_vec()), (1, b"world".to_vec())],
        )
        .await
        .unwrap();
    assert_eq!(stored["_key"], "doc1");
    // Without a key, one is made.
    let anon = f
        .coord
        .upload_blob("d", "files", &cfg, json!({}), vec![(0, b"x".to_vec())])
        .await
        .unwrap();
    let anon_key = anon["_key"].as_str().unwrap().to_string();

    let response = f
        .coord
        .download_blob("d", "files", &cfg, "doc1")
        .await
        .unwrap();
    assert_eq!(response.headers()["Content-Type"], "text/plain");
    assert_eq!(
        response.headers()["Content-Disposition"],
        "attachment; filename=\"a.txt\""
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"hello world");

    let response = f
        .coord
        .download_blob("d", "files", &cfg, &anon_key)
        .await
        .unwrap();
    assert_eq!(
        response.headers()["Content-Type"],
        "application/octet-stream"
    );
    assert!(response.headers().get("Content-Disposition").is_none());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"x");

    assert!(matches!(
        f.coord.download_blob("d", "files", &cfg, "missing").await,
        Err(DbError::DocumentNotFound(_))
    ));
    assert!(f
        .coord
        .download_blob("d", "nofiles", &cfg, "doc1")
        .await
        .is_err());
    assert!(f
        .coord
        .upload_blob("d", "nofiles", &cfg, json!({}), vec![])
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tables_reload_from_storage_and_a_removed_node_triggers_a_rebalance() {
    let f = fixture();
    let cfg = config(2, "_key");
    sharded(&f, "c", &cfg, None).await;
    f.coord.shard_tables.write().unwrap().clear();
    f.coord.reload_shard_tables_from_storage().await;
    let table = f.coord.shard_tables.read().unwrap().get("d.c").cloned();
    assert_eq!(table.unwrap().num_shards, 2);

    // A plain collection's documents are its own.
    let db = f.storage.get_database("d").unwrap();
    db.create_collection("plain".to_string(), None).unwrap();
    db.get_collection("plain")
        .unwrap()
        .insert(json!({"_key": "p"}))
        .unwrap();
    let scanned = f.coord.scan_all_shards("d", "plain", &cfg).await.unwrap();
    assert_eq!(scanned.len(), 1);

    // Alone, every shard is "local": removing another node changes nothing.
    f.coord.remove_node("elsewhere").await.unwrap();
    let table = f.coord.get_shard_table("d", "c").unwrap();
    assert!(table
        .assignments
        .values()
        .all(|a| a.primary_node == "local"));
    assert_eq!(
        f.coord.get_collection_nodes(&cfg),
        vec!["local".to_string()]
    );
    assert!(f.coord.get_replicas("k", &cfg).is_empty());
    // Alone, there is no replica to promote.
    assert!(f.coord.promote_replica("d", "c", 0).is_none());
    assert_eq!(
        f.coord
            .insert_batch_sharded("d", "c", vec![json!(1)])
            .await
            .unwrap(),
        vec![json!(1)]
    );
    // A table worked out here (version 0) never makes an orphan.
    assert_eq!(f.coord.cleanup_orphaned_shards().await.unwrap(), 0);
    // A published one that gives shard 1 to another node does.
    let mut published = f.coord.get_shard_table("d", "c").unwrap();
    published.version = 3;
    published.assignments.get_mut(&1).unwrap().primary_node = "other".to_string();
    f.coord.update_shard_table_cache(published);
    f.coord.broadcast_cleanup_orphaned_shards().await.unwrap();
    assert!(db.get_collection("c_s1").is_err());
    assert!(db.get_collection("c_s0").is_ok());
    assert_eq!(f.coord.cleanup_orphaned_shards().await.unwrap(), 0);
}
