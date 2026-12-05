//! Engine-level paths: the 1.x → shared-keyspace migration, legacy
//! (column-family-per-collection) databases, the pending column-family drop
//! registry, and the collection registry.
//!
//! A legacy instance is built the way 1.x left it: a `Database` over an
//! engine handle that has `_meta` but no shared keyspace column family, so
//! every collection gets its own column family. Opening that directory with
//! `StorageEngine` then runs the migration.

use serde_json::json;
use solidb::storage::collection_registry::{self, CollectionRecord};
use solidb::storage::engine::META_CF;
use solidb::storage::keyspace::{ks_num, SHARED_CF};
use solidb::storage::kv::{self, Kv};
use solidb::storage::pending_drops::{Claim, PendingCfDrops, MARKER_PREFIX};
use solidb::storage::{Database, IndexType, StorageEngine};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn open_kv(dir: &std::path::Path, cfs: &[&str]) -> Arc<Kv> {
    Arc::new(kv::open(dir, cfs).expect("open kv"))
}

fn meta_get(db: &Kv, key: &str) -> Option<Vec<u8>> {
    let meta = db.cf_handle(META_CF)?;
    db.get_cf(&meta, key.as_bytes()).unwrap()
}

fn meta_put(db: &Kv, key: &str, value: &[u8]) {
    let meta = db.cf_handle(META_CF).unwrap();
    db.put_cf(&meta, key.as_bytes(), value).unwrap();
}

fn wait_for(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ==================== legacy databases ====================

/// A `Database` over a handle without the shared keyspace keeps each
/// collection in its own column family, registered in `_meta`.
#[test]
fn a_legacy_database_creates_deletes_and_reuses_column_families() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    let pending = PendingCfDrops::new();
    let db = Database::new("leg".into(), kv.clone(), pending.clone());

    db.create_collection("users".into(), None).unwrap();
    assert!(kv.cf_names().contains(&"leg:users".to_string()));
    let rec = collection_registry::get(&kv, "leg:users").expect("registered");
    assert_eq!(rec.type_, "document");
    assert_eq!(rec.ks, None, "a legacy collection has no shared keyspace");
    assert!(!collection_registry::is_shared(&kv, "leg:users"));

    // The name is taken.
    let err = db.create_collection("users".into(), None).unwrap_err();
    assert!(err.to_string().contains("users"), "{err}");

    let users = db.get_collection("users").unwrap();
    users.insert(json!({"_key": "a", "n": 1})).unwrap();
    users.insert(json!({"_key": "b", "n": 2})).unwrap();
    assert_eq!(users.count(), 2);
    assert_eq!(db.list_collections(), vec!["users".to_string()]);

    // Deleting wipes the data and schedules the drop; the collection is gone
    // at once even though its column family is still there.
    db.delete_collection("users").unwrap();
    assert!(pending.contains("leg:users"));
    assert!(kv.cf_names().contains(&"leg:users".to_string()));
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}leg:users")).is_some());
    assert!(collection_registry::get(&kv, "leg:users").is_none());
    assert!(db.list_collections().is_empty());
    assert!(db.get_collection("users").is_err());
    let err = db.delete_collection("users").unwrap_err();
    assert!(err.to_string().contains("users"), "{err}");

    // Recreating claims the doomed column family and reuses it, empty.
    db.create_collection("users".into(), Some("edge".into()))
        .unwrap();
    assert!(!pending.contains("leg:users"));
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}leg:users")).is_none());
    let users = db.get_collection("users").unwrap();
    assert_eq!(users.count(), 0, "the reused column family starts empty");
    assert!(users.get("a").is_err());
    assert_eq!(
        collection_registry::get(&kv, "leg:users").unwrap().type_,
        "edge"
    );
    // An edge collection is indexed on both ends from the start.
    let names: Vec<String> = users.list_indexes().into_iter().map(|i| i.name).collect();
    for want in ["_edge_from_idx", "_edge_to_idx"] {
        assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
    }

    // A collection that was never there.
    let err = db.delete_collection("ghost").unwrap_err();
    assert!(err.to_string().contains("ghost"), "{err}");
}

/// Without `_meta` there is no registry and nowhere to persist a drop marker:
/// listing reads the column-family map and deleting drops at once.
#[test]
fn a_bare_database_lists_column_families_and_drops_synchronously() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[]);
    assert!(!collection_registry::available(&kv));
    assert_eq!(collection_registry::backfill(&kv, |_| false), 0);
    assert!(collection_registry::list_all(&kv).is_empty());
    assert!(collection_registry::get(&kv, "bare:x").is_none());
    assert!(collection_registry::record(&kv, "bare:x", "document").is_err());
    assert!(collection_registry::forget(&kv, "bare:x").is_err());
    assert!(collection_registry::dead_ranges(&kv).is_empty());
    assert_eq!(collection_registry::existing_database_id(&kv, "bare"), None);

    let pending = PendingCfDrops::new();
    assert!(pending.schedule_one(&kv, "bare:x").is_err());
    assert!(pending
        .schedule(&kv, "db:bare", &["bare:x".into()])
        .is_err());
    assert!(pending.resume_from_meta(&kv).is_empty());

    let db = Database::new("bare".into(), kv.clone(), pending.clone());
    db.create_collection("one".into(), None).unwrap();
    db.create_collection("two".into(), None).unwrap();
    let mut listed = db.list_collections();
    listed.sort();
    assert_eq!(listed, vec!["one".to_string(), "two".to_string()]);
    db.get_collection("one")
        .unwrap()
        .insert(json!({"_key": "k"}))
        .unwrap();

    db.delete_collection("one").unwrap();
    assert!(!kv.cf_names().contains(&"bare:one".to_string()));
    assert!(!pending.contains("bare:one"));
    assert_eq!(db.list_collections(), vec!["two".to_string()]);
}

// ==================== pending drops ====================

#[test]
fn pending_drops_schedule_claim_and_resume() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    for cf in ["d:a", "d:b", "d:c"] {
        kv.create_cf(cf).unwrap();
        collection_registry::record(&kv, cf, "document").unwrap();
    }
    meta_put(&kv, "db:d", b"1");

    let pending = PendingCfDrops::new();
    let cfs: Vec<String> = ["d:a", "d:b", "d:c"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    pending.schedule(&kv, "db:d", &cfs).unwrap();
    // One batch: the database key and the registry entries are gone, every
    // column family has a marker.
    assert!(meta_get(&kv, "db:d").is_none());
    for cf in &cfs {
        assert!(pending.contains(cf));
        assert!(collection_registry::get(&kv, cf).is_none());
        assert_eq!(
            meta_get(&kv, &format!("{MARKER_PREFIX}{cf}")).as_deref(),
            Some(&b"1"[..])
        );
    }

    // Claiming: once, then it is in progress, then handed back.
    assert!(matches!(pending.claim_for_recreate("d:a"), Claim::Claimed));
    assert!(matches!(
        pending.claim_for_recreate("d:a"),
        Claim::InProgress
    ));
    assert!(matches!(
        pending.claim_for_recreate("d:zzz"),
        Claim::NotPending
    ));
    pending.release_claim("d:a");
    assert!(matches!(pending.claim_for_recreate("d:a"), Claim::Claimed));

    // Waiting on a drop nobody finishes times out with the name.
    let err = pending
        .wait_until_dropped("d:a", Duration::from_millis(30))
        .unwrap_err();
    assert!(err.to_string().contains("d:a"), "{err}");
    pending.complete(&kv, "d:a");
    assert!(!pending.contains("d:a"));
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}d:a")).is_none());
    pending
        .wait_until_dropped("d:a", Duration::from_millis(30))
        .unwrap();

    // A fresh registry (a restart) picks up the markers left.
    let resumed_registry = PendingCfDrops::new();
    let mut resumed = resumed_registry.resume_from_meta(&kv);
    resumed.sort();
    assert_eq!(resumed, vec!["d:b".to_string(), "d:c".to_string()]);
    assert!(resumed_registry.contains("d:b"));

    // The dropper drops them, skipping one a recreate claimed meanwhile, and
    // treats a column family that is already gone as done.
    kv.drop_cf("d:c").unwrap();
    assert!(matches!(
        resumed_registry.claim_for_recreate("d:b"),
        Claim::Claimed
    ));
    PendingCfDrops::spawn_dropper(kv.clone(), resumed_registry.clone(), resumed.clone());
    PendingCfDrops::spawn_dropper(kv.clone(), resumed_registry.clone(), Vec::new());
    wait_for("the dropper to finish d:c", Duration::from_secs(10), || {
        !resumed_registry.contains("d:c")
    });
    resumed_registry.join_droppers();
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}d:c")).is_none());
    assert!(
        resumed_registry.contains("d:b"),
        "a claimed column family is the claimant's to finish"
    );
    assert!(kv.cf_names().contains(&"d:b".to_string()));

    // The claimant drops it.
    kv.drop_cf("d:b").unwrap();
    resumed_registry.complete(&kv, "d:b");
    assert!(resumed_registry.resume_from_meta(&kv).is_empty());
}

#[test]
fn the_dropper_drops_a_resumed_column_family() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    kv.create_cf("x:doomed").unwrap();
    let pending = PendingCfDrops::new();
    pending.schedule_one(&kv, "x:doomed").unwrap();
    let cfs = PendingCfDrops::new().resume_from_meta(&kv);
    assert_eq!(cfs, vec!["x:doomed".to_string()]);

    let registry = PendingCfDrops::new();
    registry.resume_from_meta(&kv);
    PendingCfDrops::spawn_dropper(kv.clone(), registry.clone(), cfs);
    wait_for("the background drop", Duration::from_secs(10), || {
        !registry.contains("x:doomed")
    });
    registry.join_droppers();
    assert!(!kv.cf_names().contains(&"x:doomed".to_string()));
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}x:doomed")).is_none());
}

/// A dropper told to shut down leaves the marker for the next start.
#[test]
fn a_shut_down_registry_leaves_its_markers() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    kv.create_cf("s:kept").unwrap();
    let registry = PendingCfDrops::new();
    registry.schedule_one(&kv, "s:kept").unwrap();
    registry.join_droppers(); // sets the shutdown flag
    PendingCfDrops::spawn_dropper(kv.clone(), registry.clone(), vec!["s:kept".into()]);
    // The reaper started after shutdown exits on its first nap.
    PendingCfDrops::ensure_reaper(kv.clone(), registry.clone());
    PendingCfDrops::ensure_reaper(kv.clone(), registry.clone());
    registry.join_droppers();
    assert!(registry.contains("s:kept"));
    assert!(kv.cf_names().contains(&"s:kept".to_string()));
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}s:kept")).is_some());
}

// ==================== collection registry ====================

#[test]
fn the_registry_records_backfills_and_forgets() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    assert!(collection_registry::available(&kv));
    assert!(
        !collection_registry::shared_layout_enabled(&kv),
        "no shared column family: legacy layout"
    );

    // Column families nobody registered: adopted, with the type they carry.
    kv.create_cf("r:docs").unwrap();
    kv.create_cf("r:links").unwrap();
    kv.create_cf("r:pending").unwrap();
    kv.create_cf("not_a_collection").unwrap();
    let links = kv.cf_handle("r:links").unwrap();
    kv.put_cf(&links, b"_stats:type", b"edge").unwrap();
    let adopted = collection_registry::backfill(&kv, |cf| cf == "r:pending");
    assert_eq!(adopted, 2);
    assert_eq!(collection_registry::backfill(&kv, |_| false), 1);
    assert_eq!(
        collection_registry::backfill(&kv, |_| false),
        0,
        "idempotent"
    );
    let docs = collection_registry::get(&kv, "r:docs").unwrap();
    assert_eq!((docs.type_.as_str(), docs.created_ms), ("document", 0));
    assert_eq!(
        collection_registry::get(&kv, "r:links").unwrap().type_,
        "edge"
    );
    let mut listed = collection_registry::list(&kv, "r");
    listed.sort();
    assert_eq!(listed, vec!["docs", "links", "pending"]);
    assert!(collection_registry::get(&kv, "not_a_collection").is_none());

    // An explicit record carries a creation time.
    collection_registry::record(&kv, "r:blobs", "blob").unwrap();
    let blobs = collection_registry::get(&kv, "r:blobs").unwrap();
    assert_eq!(blobs.type_, "blob");
    assert!(blobs.created_ms > 0);

    // A record written by 1.x has no type: it reads as a document.
    meta_put(
        &kv,
        &collection_registry::entry_key("r:old"),
        br#"{"created_ms": 5}"#,
    );
    assert_eq!(
        collection_registry::get(&kv, "r:old").unwrap().type_,
        "document"
    );

    collection_registry::forget(&kv, "r:blobs").unwrap();
    assert!(collection_registry::get(&kv, "r:blobs").is_none());
    assert_eq!(collection_registry::database_prefix("r"), "coll:r:");
    assert_eq!(collection_registry::entry_key("r:x"), "coll:r:x");
}

#[test]
fn shared_keyspaces_are_allocated_per_database_and_dropped_by_range() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF, SHARED_CF]);
    assert!(collection_registry::shared_layout_enabled(&kv));

    let (a, b, c) = {
        let _g = collection_registry::catalog_lock();
        let a = collection_registry::create_shared(&kv, "one:a", "document").unwrap();
        let b = collection_registry::create_shared(&kv, "one:b", "edge").unwrap();
        let c = collection_registry::create_shared(&kv, "two:c", "document").unwrap();
        (a, b, c)
    };
    let _ = (a, b, c);
    let ra = collection_registry::get(&kv, "one:a").unwrap();
    let rb = collection_registry::get(&kv, "one:b").unwrap();
    let rc = collection_registry::get(&kv, "two:c").unwrap();
    let one = collection_registry::existing_database_id(&kv, "one").unwrap();
    let two = collection_registry::existing_database_id(&kv, "two").unwrap();
    assert_ne!(one, two);
    assert_eq!(ra.ks, Some(ks_num(one, 0)));
    assert_eq!(rb.ks, Some(ks_num(one, 1)));
    assert_eq!(rc.ks, Some(ks_num(two, 0)));
    assert!(collection_registry::is_shared(&kv, "one:b"));
    assert_eq!(rb.type_, "edge");

    // A bare engine-level name lives in the reserved bare database id.
    {
        let _g = collection_registry::catalog_lock();
        collection_registry::create_shared(&kv, "bare_name", "document").unwrap();
    }
    assert!(collection_registry::is_shared(&kv, "bare_name"));

    {
        let _g = collection_registry::catalog_lock();
        collection_registry::drop_shared(&kv, "one:a", ra.ks.unwrap()).unwrap();
    }
    assert!(collection_registry::get(&kv, "one:a").is_none());
    assert_eq!(collection_registry::dead_ranges(&kv).len(), 1);

    // Dropping database `one` takes its remaining collection and its id.
    assert_eq!(
        collection_registry::drop_database_keyspaces(&kv, "one").unwrap(),
        Some(one)
    );
    assert!(collection_registry::get(&kv, "one:b").is_none());
    assert_eq!(collection_registry::existing_database_id(&kv, "one"), None);
    // The database's range replaces the marker of its first collection,
    // which starts at the same key, and covers it.
    let dead = collection_registry::dead_ranges(&kv);
    assert_eq!(dead.len(), 1, "{dead:?}");
    assert_eq!(dead[0].1, ks_num(one, 0).to_be_bytes().to_vec());
    assert_eq!(dead[0].2, ks_num(one + 1, 0).to_be_bytes().to_vec());
    assert_eq!(
        collection_registry::drop_database_keyspaces(&kv, "one").unwrap(),
        None,
        "a database with no id has nothing to drop"
    );
    assert!(collection_registry::get(&kv, "two:c").is_some());

    // The same database allocates its next id afresh.
    {
        let _g = collection_registry::catalog_lock();
        collection_registry::create_shared(&kv, "one:again", "document").unwrap();
    }
    let again = collection_registry::existing_database_id(&kv, "one").unwrap();
    assert!(again != one && again != two);
}

// ==================== migration ====================

fn record(kv: &Kv, name: &str, rec: &CollectionRecord) {
    meta_put(
        kv,
        &collection_registry::entry_key(name),
        &serde_json::to_vec(rec).unwrap(),
    );
}

/// Build a 1.x instance in `dir`: database `legacy` with a few collections in
/// their own column families, plus the leftovers a crash can leave.
fn build_legacy_instance(dir: &std::path::Path) {
    let kv = open_kv(dir, &[META_CF]);
    meta_put(&kv, "db:legacy", b"1");
    let pending = PendingCfDrops::new();
    let db = Database::new("legacy".into(), kv.clone(), pending.clone());

    db.create_collection("users".into(), None).unwrap();
    let users = db.get_collection("users").unwrap();
    users
        .create_index(
            "by_name".into(),
            vec!["name".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    for (k, name) in [("alice", "Alice"), ("bob", "Bob"), ("carol", "Carol")] {
        users.insert(json!({"_key": k, "name": name})).unwrap();
    }

    db.create_collection("links".into(), Some("edge".into()))
        .unwrap();
    db.get_collection("links")
        .unwrap()
        .insert(json!({"_key": "l1", "_from": "users/alice", "_to": "users/bob"}))
        .unwrap();

    // More keys than one copy batch holds.
    db.create_collection("big".into(), None).unwrap();
    let big = db.get_collection("big").unwrap();
    let docs: Vec<_> = (0..10_050)
        .map(|i| json!({"_key": format!("k{i:05}"), "i": i}))
        .collect();
    big.insert_batch(docs).unwrap();
    assert_eq!(big.count(), 10_050);

    // A copy a crash interrupted: its record names the target keyspace.
    db.create_collection("halfway".into(), None).unwrap();
    db.get_collection("halfway")
        .unwrap()
        .insert(json!({"_key": "h", "v": true}))
        .unwrap();
    record(
        &kv,
        "legacy:halfway",
        &CollectionRecord {
            type_: "document".into(),
            created_ms: 42,
            ks: None,
            migrating_to: Some(ks_num(900, 0)),
        },
    );

    // A deleted collection whose drop never ran.
    db.create_collection("doomed".into(), None).unwrap();
    db.delete_collection("doomed").unwrap();
    assert!(meta_get(&kv, &format!("{MARKER_PREFIX}legacy:doomed")).is_some());

    // The remains of a 1.x database drop: its `db:` key is gone.
    kv.create_cf("gone:orphan").unwrap();

    // Flipped to the shared keyspace by a run that crashed before it
    // scheduled the old column family's drop.
    db.create_collection("flipped".into(), None).unwrap();
    record(
        &kv,
        "legacy:flipped",
        &CollectionRecord {
            type_: "document".into(),
            created_ms: 7,
            ks: Some(ks_num(901, 0)),
            migrating_to: None,
        },
    );
    drop(db);
    drop(users);
    drop(big);
    drop(kv);
}

#[test]
fn opening_a_legacy_instance_migrates_it_to_the_shared_keyspace() {
    let dir = TempDir::new().unwrap();
    build_legacy_instance(dir.path());

    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        let (started, log) = crate::log_capture::logged(|| engine.initialize());
        started.unwrap();
        // The run says what it does, as it does it.
        for line in [
            "Storage migration to the shared keyspace: 5 collections",
            "Storage migration: 5/5 collections",
            "Storage migration done: 5 migrated, 1 skipped, 0 failed",
            "Resuming",
        ] {
            assert!(log.contains(line), "{line:?} not in:\n{log}");
        }
        let db = engine.get_database("legacy").unwrap();
        let raw = db.db_arc();

        // Every collection moved, data and indexes with it.
        for name in ["users", "links", "big", "halfway"] {
            let rec = collection_registry::get(&raw, &format!("legacy:{name}")).unwrap();
            assert!(rec.ks.is_some(), "{name} moved: {rec:?}");
            assert_eq!(rec.migrating_to, None, "{name}");
        }
        assert_eq!(
            collection_registry::get(&raw, "legacy:links")
                .unwrap()
                .type_,
            "edge"
        );
        assert_eq!(
            collection_registry::get(&raw, "legacy:halfway")
                .unwrap()
                .created_ms,
            42
        );
        let users = db.get_collection("users").unwrap();
        assert_eq!(users.count(), 3);
        assert_eq!(users.get("bob").unwrap().data["name"], "Bob");
        let hits = users
            .index_lookup_eq("name", &json!("Carol"))
            .expect("the index moved with the data");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "carol");
        let big = db.get_collection("big").unwrap();
        assert_eq!(big.count(), 10_050);
        assert_eq!(big.get("k10049").unwrap().data["i"], 10_049);
        assert!(db.get_collection("halfway").unwrap().get("h").is_ok());
        // Deleted before the upgrade, its drop still pending: it stays
        // deleted, neither adopted by the registry nor migrated.
        assert!(db.get_collection("doomed").is_err());
        assert!(collection_registry::get(&raw, "legacy:doomed").is_none());

        let mut listed = db.list_collections();
        listed.sort();
        assert_eq!(listed, vec!["big", "flipped", "halfway", "links", "users"]);

        // The instance is marked done, with a report of the run.
        assert_eq!(meta_get(&raw, "storage_format").as_deref(), Some(&b"2"[..]));
        let report: serde_json::Value =
            serde_json::from_slice(&meta_get(&raw, "migration:v2:report").unwrap()).unwrap();
        assert_eq!(report["migrated"], 5, "{report}");
        assert_eq!(report["skipped"], json!(["gone:orphan"]), "{report}");
        assert_eq!(report["failed"], json!([]), "{report}");
        assert!(report["keys_copied"].as_u64().unwrap() > 10_050, "{report}");
        assert!(report["bytes_copied"].as_u64().unwrap() > 0, "{report}");

        // The old column family is scheduled; the doomed one is dropped by
        // the resumed dropper.
        assert!(meta_get(&raw, &format!("{MARKER_PREFIX}legacy:users")).is_some());
        assert!(meta_get(&raw, &format!("{MARKER_PREFIX}legacy:flipped")).is_some());
        assert_eq!(
            collection_registry::get(&raw, "legacy:flipped").unwrap().ks,
            Some(ks_num(901, 0)),
            "a flipped record is kept as it is"
        );
        wait_for(
            "the resumed drop of legacy:doomed",
            Duration::from_secs(20),
            || !raw.cf_names().contains(&"legacy:doomed".to_string()),
        );

        // Writes after the move land in the shared keyspace.
        users
            .insert(json!({"_key": "dave", "name": "Dave"}))
            .unwrap();
        engine.flush_all_stats();
    }

    // Second start: nothing to migrate, the old column families are dropped
    // (their markers come back with no grace), and the data is all there.
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let db = engine.get_database("legacy").unwrap();
    let raw = db.db_arc();
    wait_for(
        "the old column families to go",
        Duration::from_secs(30),
        || {
            let names = raw.cf_names();
            !names.iter().any(|n| n.starts_with("legacy:"))
        },
    );
    let users = db.get_collection("users").unwrap();
    assert_eq!(users.count(), 4);
    assert_eq!(users.get("dave").unwrap().data["name"], "Dave");
    assert_eq!(db.get_collection("big").unwrap().count(), 10_050);
    assert!(raw.cf_names().contains(&"gone:orphan".to_string()));
}

// ==================== legacy collection operations ====================

/// Reads, writes, scans and maintenance on a collection that lives in its
/// own column family go through the legacy branch of every keyspace call.
#[test]
fn a_legacy_collection_serves_every_kind_of_access() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    let db = Database::new("leg".into(), kv.clone(), PendingCfDrops::new());
    db.create_collection("items".into(), None).unwrap();
    let items = db.get_collection("items").unwrap();
    items
        .create_index(
            "by_g".into(),
            vec!["g".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    let docs: Vec<_> = (0..50)
        .map(|i| json!({"_key": format!("i{i:02}"), "g": i % 5, "v": i}))
        .collect();
    items.insert_batch(docs).unwrap();
    assert_eq!(items.count(), 50);

    let got = items.get_values(&["i03", "nope", "i49"]).unwrap();
    assert_eq!(got[0].as_ref().unwrap()["v"], 3);
    assert!(got[1].is_none());
    assert_eq!(got[2].as_ref().unwrap()["v"], 49);
    let many = items.get_many(&["i10".to_string(), "i11".to_string(), "x".to_string()]);
    assert_eq!(many.len(), 2);

    items.update("i03", json!({"v": 300})).unwrap();
    assert_eq!(items.get("i03").unwrap().data["v"], 300);
    items.delete("i04").unwrap();
    assert!(items.get("i04").is_err());
    assert_eq!(items.count(), 49);
    assert_eq!(items.scan(Some(10)).len(), 10);
    assert_eq!(
        items.index_lookup_eq("g", &json!(4)).unwrap().len(),
        9,
        "i04 left the index with its document"
    );

    items.compact();
    let stats = items.stats();
    assert_eq!(stats.name, "leg:items");
    assert_eq!(stats.document_count, 49);

    assert_eq!(items.truncate().unwrap(), 49);
    assert_eq!(items.count(), 0);
    assert!(items.index_lookup_eq("g", &json!(1)).unwrap().is_empty());
}

// ==================== engine-level operations ====================

#[test]
fn engine_database_names_are_checked_and_system_is_kept() {
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    for bad in ["", "a:b"] {
        let err = engine.create_database(bad.to_string()).unwrap_err();
        assert!(err.to_string().contains("Invalid database name"), "{err}");
    }
    let err = engine.delete_database("_system").unwrap_err();
    assert!(
        err.to_string().contains("Cannot delete _system database"),
        "{err}"
    );
    assert!(engine.delete_database("never_made").is_err());

    // Engine-level collections: a bare name is listed but belongs to no
    // database; a qualified one is grouped under its database.
    engine.create_collection("bare_one".into(), None).unwrap();
    engine
        .create_collection("_system:grouped".into(), None)
        .unwrap();
    assert!(engine.create_collection("bare_one".into(), None).is_err());
    let all = engine.list_collections();
    assert!(all.contains(&"bare_one".to_string()), "{all:?}");
    let grouped = engine.collections_grouped();
    assert!(grouped["_system"].contains(&"grouped".to_string()));
    assert!(grouped
        .values()
        .all(|v| !v.contains(&"bare_one".to_string())));

    // Shared collections compact by their keyspace range.
    let c = engine.get_collection("bare_one").unwrap();
    c.insert(json!({"_key": "a"})).unwrap();
    c.delete("a").unwrap();
    c.compact();
    assert_eq!(c.count(), 0);

    engine.delete_collection("bare_one").unwrap();
    assert!(engine.get_collection("bare_one").is_err());
    assert!(engine.delete_collection("bare_one").is_err());
    assert!(format!("{engine:?}").contains("StorageEngine"));
}

#[tokio::test]
async fn a_grouped_commit_that_conflicts_is_aborted() {
    use solidb::transaction::{IsolationLevel, TransactionId};
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let err = engine
        .commit_transaction_grouped(TransactionId::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Transaction manager not initialized"),
        "{err}"
    );
    engine.initialize_transactions().unwrap();
    engine.create_collection("_system:gc".into(), None).unwrap();
    let coll = engine.get_collection("gc").unwrap();
    let manager = engine.transaction_manager().unwrap();
    let stage = |key: &str| {
        let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx = manager.get(id).unwrap();
        let mut tx = tx.write().unwrap();
        coll.insert_tx(
            &mut tx,
            manager.wal(),
            manager.lock_manager(),
            json!({"_key": key, "v": 1}),
        )
        .unwrap();
        id
    };

    let ok = stage("fine");
    engine.commit_transaction_grouped(ok).await.unwrap();
    assert_eq!(coll.get("fine").unwrap().data["v"], 1);

    let refused = stage("taken");
    coll.insert(json!({"_key": "taken", "v": 2})).unwrap();
    assert!(engine.commit_transaction_grouped(refused).await.is_err());
    assert!(
        !manager.is_active(refused),
        "the refused commit was aborted"
    );
    assert_eq!(coll.get("taken").unwrap().data["v"], 2);
}

// ==================== database handles ====================

#[test]
fn database_write_getters_apply_the_protection_tiers() {
    use solidb::storage::WriteActor;
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("tiers".into()).unwrap();
    let db = engine.get_database("tiers").unwrap();
    assert_eq!(format!("{db:?}"), "Database { name: \"tiers\" }");

    // Auto-created on first write, then the same collection.
    let c = db
        .get_or_create_collection_for_write("auto", WriteActor::client(false))
        .unwrap();
    c.insert(json!({"_key": "a"})).unwrap();
    let again = db
        .get_or_create_collection_for_write("auto", WriteActor::Server)
        .unwrap();
    assert_eq!(again.count(), 1);

    // `_jobs` is for admins and the server; `_env` for nobody through here.
    assert!(db
        .get_or_create_collection_for_write("_jobs", WriteActor::client(false))
        .is_err());
    assert!(db
        .get_or_create_collection_for_write("_jobs", WriteActor::client(true))
        .is_ok());
    assert!(db
        .get_or_create_collection_for_write("_env", WriteActor::client(true))
        .is_err());
    let err = db.get_or_create_collection("_env").unwrap_err();
    assert!(err.to_string().contains("_env"), "{err}");
    assert!(db.get_or_create_system_collection("_env").is_ok());
}

// ==================== the legacy layout, forced ====================

/// `SOLIDB_LEGACY_COLLECTION_CFS=1` makes the engine create one column family
/// per collection. The variable is process-wide, so the work runs in a child
/// process: this test re-runs the test binary on the ignored test below.
#[test]
fn the_forced_legacy_layout_runs_in_a_child_process() {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "engine_coverage_tests::legacy_layout_child",
            "--ignored",
            "--test-threads=1",
        ])
        .env("SOLIDB_LEGACY_COLLECTION_CFS", "1")
        // No reuse grace: the reaper drops a deleted collection's column
        // family at its next tick.
        .env("SOLIDB_CF_REUSE_GRACE_SECS", "0")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "child failed:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains("1 passed"),
        "the child test did not run:\n{stdout}"
    );
}

#[test]
#[ignore = "run by the_forced_legacy_layout_runs_in_a_child_process"]
fn legacy_layout_child() {
    if std::env::var("SOLIDB_LEGACY_COLLECTION_CFS").as_deref() != Ok("1") {
        return;
    }
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let raw = engine.get_database("_system").unwrap().db_arc();
    assert!(!collection_registry::shared_layout_enabled(&raw));
    assert_eq!(meta_get(&raw, "storage_format"), None, "no migration ran");

    // Engine-level create: a column family, its type, a registry entry.
    engine
        .create_collection("_system:lc".into(), Some("edge".into()))
        .unwrap();
    assert!(raw.cf_names().contains(&"_system:lc".to_string()));
    assert_eq!(
        collection_registry::get(&raw, "_system:lc").unwrap().type_,
        "edge"
    );
    assert!(engine.create_collection("_system:lc".into(), None).is_err());
    let lc = engine.get_collection("lc").unwrap();
    lc.insert(json!({"_key": "e1", "_from": "a/1", "_to": "b/2"}))
        .unwrap();
    let grouped = engine.collections_grouped();
    assert!(grouped["_system"].contains(&"lc".to_string()));

    // Engine-level delete drops the column family at once.
    engine.delete_collection("_system:lc").unwrap();
    assert!(!raw.cf_names().contains(&"_system:lc".to_string()));
    assert!(collection_registry::get(&raw, "_system:lc").is_none());
    assert!(engine.get_collection("lc").is_err());
    assert!(engine.delete_collection("_system:lc").is_err());

    // Deleted through the database, the column family waits for its drop;
    // the engine reads it as gone, and recreating it reuses it, empty.
    let sys = engine.get_database("_system").unwrap();
    sys.create_collection("wait".into(), None).unwrap();
    sys.get_collection("wait")
        .unwrap()
        .insert(json!({"_key": "w"}))
        .unwrap();
    let _ = engine.get_collection("wait").unwrap();
    sys.delete_collection("wait").unwrap();
    assert!(engine.get_collection("_system:wait").is_err());
    assert!(!engine
        .list_collections()
        .contains(&"_system:wait".to_string()));
    assert!(!engine.collections_grouped()["_system"].contains(&"wait".to_string()));
    engine
        .create_collection("_system:wait".into(), None)
        .unwrap();
    let wait = engine.get_collection("wait").unwrap();
    assert_eq!(wait.count(), 0);
    assert!(wait.get("w").is_err());
    assert!(engine
        .list_collections()
        .contains(&"_system:wait".to_string()));

    // A restart: no migration, the pending markers resume.
    sys.delete_collection("wait").unwrap();
    drop(wait);
    drop(sys);
    drop(lc);
    drop(raw);
    drop(engine);
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let raw = engine.get_database("_system").unwrap().db_arc();
    wait_for("the resumed drop", Duration::from_secs(20), || {
        !raw.cf_names().contains(&"_system:wait".to_string())
    });
    assert!(
        collection_registry::get(&raw, "_system:wait").is_none(),
        "a deleted collection is not adopted back"
    );
    assert!(!engine
        .get_database("_system")
        .unwrap()
        .list_collections()
        .contains(&"wait".to_string()));

    // Deleted now, with no grace: the reaper reclaims it within a tick.
    let sys = engine.get_database("_system").unwrap();
    sys.create_collection("reaped".into(), None).unwrap();
    sys.delete_collection("reaped").unwrap();
    wait_for("the reaper", Duration::from_secs(30), || {
        !raw.cf_names().contains(&"_system:reaped".to_string())
            && meta_get(&raw, &format!("{MARKER_PREFIX}_system:reaped")).is_none()
    });
}

#[test]
fn a_checkpoint_needs_a_fresh_writable_target() {
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path().join("data")).unwrap();
    engine.initialize().unwrap();
    engine.create_collection("_system:cp".into(), None).unwrap();
    let cp = engine.get_collection("cp").unwrap();
    cp.insert(json!({"_key": "x", "v": 1})).unwrap();
    assert_eq!(format!("{cp:?}"), "Collection { name: \"_system:cp\" }");

    // Under a regular file: the snapshot cannot be written.
    let file = dir.path().join("plain_file");
    std::fs::write(&file, b"x").unwrap();
    let err = engine.create_checkpoint(file.join("snap")).unwrap_err();
    assert!(
        err.to_string().contains("Failed to create checkpoint at"),
        "{err}"
    );
    // An existing target is refused before anything is written.
    let err = engine.create_checkpoint(&file).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");

    // A good one opens as an engine holding the data.
    let snap = dir.path().join("snap");
    engine.create_checkpoint(&snap).unwrap();
    let copy = StorageEngine::new(&snap).unwrap();
    copy.initialize().unwrap();
    assert_eq!(
        copy.get_collection("cp").unwrap().get("x").unwrap().data["v"],
        1
    );
}

/// A recreate that finds the background dropper mid-drop on the same column
/// family waits for it, then creates the collection afresh.
#[test]
fn a_legacy_recreate_waits_for_an_in_flight_drop() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF]);
    let pending = PendingCfDrops::new();
    let db = Database::new("leg".into(), kv.clone(), pending.clone());
    db.create_collection("busy".into(), None).unwrap();
    db.get_collection("busy")
        .unwrap()
        .insert(json!({"_key": "old"}))
        .unwrap();
    db.delete_collection("busy").unwrap();

    // Play the dropper: take the column family, drop it a little later.
    assert!(matches!(
        pending.claim_for_recreate("leg:busy"),
        Claim::Claimed
    ));
    let (kv2, pending2) = (kv.clone(), pending.clone());
    let dropper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        kv2.drop_cf("leg:busy").unwrap();
        pending2.complete(&kv2, "leg:busy");
    });
    db.create_collection("busy".into(), None).unwrap();
    dropper.join().unwrap();
    assert!(!pending.contains("leg:busy"));
    let busy = db.get_collection("busy").unwrap();
    assert_eq!(busy.count(), 0);
    assert!(busy.get("old").is_err());
    assert!(kv.cf_names().contains(&"leg:busy".to_string()));
}

/// Database and collection ids are finite: running out is an error, not a
/// wrap-around onto someone else's keyspace.
#[test]
fn exhausted_keyspace_ids_are_refused() {
    let dir = TempDir::new().unwrap();
    let kv = open_kv(dir.path(), &[META_CF, SHARED_CF]);
    {
        let _g = collection_registry::catalog_lock();
        collection_registry::create_shared(&kv, "full:a", "document").unwrap();
    }
    let id = collection_registry::existing_database_id(&kv, "full").unwrap();

    meta_put(
        &kv,
        &format!("ks:next_coll:{id}"),
        u32::MAX.to_string().as_bytes(),
    );
    let err = {
        let _g = collection_registry::catalog_lock();
        collection_registry::create_shared(&kv, "full:b", "document").unwrap_err()
    };
    assert!(
        err.to_string()
            .contains("collection ids exhausted for database id"),
        "{err}"
    );

    meta_put(
        &kv,
        "ks:next_db_id",
        solidb::storage::keyspace::RESERVED_DB_ID
            .to_string()
            .as_bytes(),
    );
    let err = {
        let _g = collection_registry::catalog_lock();
        collection_registry::create_shared(&kv, "newdb:a", "document").unwrap_err()
    };
    assert!(err.to_string().contains("database ids exhausted"), "{err}");
    assert!(collection_registry::get(&kv, "newdb:a").is_none());
    assert!(collection_registry::get(&kv, "full:b").is_none());
}

/// A grouped commit whose collection was dropped since it was staged is
/// refused before anything is written, and the transaction is aborted.
#[tokio::test]
async fn a_grouped_commit_into_a_dropped_collection_is_aborted() {
    use solidb::transaction::IsolationLevel;
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    engine.initialize_transactions().unwrap();
    engine
        .create_collection("_system:gone".into(), None)
        .unwrap();
    let coll = engine.get_collection("gone").unwrap();
    let manager = engine.transaction_manager().unwrap();
    let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
    {
        let tx = manager.get(id).unwrap();
        let mut tx = tx.write().unwrap();
        coll.insert_tx(
            &mut tx,
            manager.wal(),
            manager.lock_manager(),
            json!({"_key": "k"}),
        )
        .unwrap();
    }
    engine.delete_collection("_system:gone").unwrap();
    let err = engine.commit_transaction_grouped(id).await.unwrap_err();
    assert!(err.to_string().contains("gone"), "{err}");
    assert!(!manager.is_active(id));
}
