//! What the storage reads when a collection's keyspace holds keys the
//! current version no longer writes, or keys that are damaged: entries of
//! the pre-H8 TTL layout, version records that are not, vector indexes with
//! missing or unreadable pieces. Such keys are planted with the raw keyspace
//! calls a collection exposes (`db`, `ks`), the way an older version or a
//! damaged disk would have left them. Also: what a columnar handle answers
//! once its collection is dropped, and what the maintenance passes log.

use crate::log_capture::logged;
use serde_json::{json, Value};
use solidb::storage::columnar::{ColumnDef, ColumnType, ColumnarCollection, CompressionType};
use solidb::storage::keyspace::KsDbExt;
use solidb::storage::{Collection, IndexType, StorageEngine, TtlIndex, VectorIndexConfig};
use tempfile::TempDir;

fn engine() -> (StorageEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path().join("data")).unwrap();
    engine.initialize().unwrap();
    (engine, dir)
}

fn collection(engine: &StorageEngine, name: &str) -> Collection {
    engine
        .create_collection(format!("_system:{name}"), None)
        .unwrap();
    engine.get_collection(name).unwrap()
}

fn put(c: &Collection, key: &[u8], value: &[u8]) {
    let cf = c.ks.handle(&c.db).unwrap();
    c.db.put_ks(&cf, key, value).unwrap();
}

fn has(c: &Collection, key: &[u8]) -> bool {
    let cf = c.ks.handle(&c.db).unwrap();
    c.db.get_ks(&cf, key).unwrap().is_some()
}

fn now_micros() -> u64 {
    chrono::Utc::now().timestamp_micros() as u64
}

// ==================== TTL ====================

/// A reaper pass over current entries, legacy (`doc:ttl_exp::`) entries and
/// entries that are neither, then the drop of the index.
#[test]
fn the_ttl_reaper_reads_legacy_entries_and_skips_what_is_not_one() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "ttl");
    c.create_ttl_index("exp".into(), "at".into(), 0).unwrap();
    // A second index, whose metadata sorts after the first one's entries.
    c.create_ttl_index("zz".into(), "never".into(), 0).unwrap();

    // An RFC 3339 date long past, a number long past, and the future.
    c.insert(json!({"_key": "old", "at": "2000-01-01T00:00:00Z"}))
        .unwrap();
    c.insert(json!({"_key": "dup", "at": 1000})).unwrap();
    c.insert(json!({"_key": "keep", "at": 99_999_999_999u64}))
        .unwrap();

    let legacy = |rest: &str| {
        let mut k = Collection::legacy_ttl_expiry_prefix("exp");
        k.extend_from_slice(rest.as_bytes());
        k
    };
    // A legacy entry for a document that also has a current one: deleted
    // once, not twice.
    put(&c, &legacy("1000:dup"), b"");
    // A legacy entry still in the future: moved to the current layout.
    put(&c, &legacy("99999999999:fut"), b"");
    // A document whose `_key` looks like a legacy entry (the H8 forgery):
    // never acted on.
    put(&c, &legacy("5:forged"), b"{\"not\": \"an entry\"}");
    // A legacy key that does not parse.
    put(&c, &legacy("abc"), b"");
    // A current entry for a document that is gone, and one that does not
    // parse.
    put(&c, &Collection::ttl_expiry_key("exp", 10, "gone"), b"");
    let mut garbage = Collection::ttl_expiry_prefix("exp");
    garbage.extend_from_slice(b"garbage");
    put(&c, &garbage, b"");

    let index = c
        .get_all_ttl_indexes()
        .into_iter()
        .find(|i| i.name == "exp")
        .unwrap();
    let deleted = c.cleanup_expired_documents_for_ttl_index(&index).unwrap();
    assert_eq!(deleted, 2, "old and dup");
    assert!(c.get("old").is_err());
    assert!(c.get("dup").is_err());
    assert!(c.get("keep").is_ok());
    assert!(!has(&c, &legacy("99999999999:fut")));
    assert!(has(
        &c,
        &Collection::ttl_expiry_key("exp", 99_999_999_999, "fut")
    ));
    assert!(has(&c, &legacy("5:forged")), "a forged entry is left alone");
    assert!(!has(&c, &Collection::ttl_expiry_key("exp", 10, "gone")));

    // Dropping the index takes its entries, current and legacy, and leaves
    // what is not one.
    c.drop_ttl_index("exp").unwrap();
    assert!(!has(
        &c,
        &Collection::ttl_expiry_key("exp", 99_999_999_999, "fut")
    ));
    assert!(!has(&c, &legacy("abc")));
    assert!(has(&c, &legacy("5:forged")));
    assert!(has(&c, &garbage));
    assert_eq!(c.get_all_ttl_indexes().len(), 1);

    // A TTL index of an unknown name has nothing to reap.
    let none = TtlIndex::new("nope".into(), "at".into(), 0);
    assert_eq!(c.cleanup_expired_documents_for_ttl_index(&none).unwrap(), 0);
}

// ==================== versioning ====================

fn version_key(key: &str, ts: u64) -> Vec<u8> {
    format!("docv:{key}:{:016x}", u64::MAX - ts).into_bytes()
}

#[test]
fn version_reads_skip_records_that_are_not_versions_of_the_key() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "hist");
    c.enable_versioning().unwrap();
    c.insert(json!({"_key": "a", "v": 1})).unwrap();
    c.update("a", json!({"v": 2})).unwrap();
    c.insert(json!({"_key": "b", "v": 1})).unwrap();
    c.delete("b").unwrap();
    c.disable_versioning().unwrap();
    // Deleted while versioning is off: its history still shows it alive.
    c.delete("a").unwrap();

    // Keys under `docv:` that are no version record.
    put(&c, b"docv:weird", b"{}");
    put(&c, b"docv:x:nothex", b"{}");
    put(&c, &version_key("y", 5), b"not json");
    // A version of `a:00`, which sorts among the versions of `a`.
    let foreign = json!({"ts": 7, "deleted": false, "value": {"_key": "a:00"}});
    put(
        &c,
        &version_key("a:00", 7),
        serde_json::to_vec(&foreign).unwrap().as_slice(),
    );
    // An unreadable version of `c`, old enough to be read as of now.
    put(&c, &version_key("c", 1), b"not json");

    // Enabling again records the baseline: `a` gets a tombstone, `b`'s
    // newest record already is one.
    c.enable_versioning().unwrap();
    let now = now_micros() + 1;
    assert_eq!(c.get_as_of("a", now).unwrap(), None);
    let history = c.doc_history("a");
    assert_eq!(history.len(), 3, "{history:?}");
    assert_eq!(history[0]["deleted"], true);
    assert_eq!(history[1]["value"]["v"], 2);
    assert_eq!(c.doc_history("b").len(), 2);
    assert_eq!(c.get_as_of("c", now).unwrap(), None);
    assert!(c.doc_history("c").is_empty());

    // As of the update, `a` read its second version; the planted records
    // are not documents.
    let at_update = history[1]["ts_micros"].as_u64().unwrap();
    assert_eq!(c.get_as_of("a", at_update).unwrap().unwrap()["v"], 2);
    let scan: Vec<Value> = c.scan_as_of(at_update).unwrap();
    let keys: Vec<&str> = scan.iter().filter_map(|v| v["_key"].as_str()).collect();
    assert!(keys.contains(&"a"), "{keys:?}");
    assert!(!keys.contains(&"b"));
    assert!(c.scan_as_of(now).unwrap().iter().all(|v| v["_key"] != "a"));
}

// ==================== vector indexes ====================

#[test]
fn a_vector_index_with_missing_or_unreadable_pieces_is_refused() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "vec");
    c.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
        .unwrap();
    for i in 0..5 {
        c.insert(json!({"_key": format!("k{i}"), "emb": [i as f32, 1.0]}))
            .unwrap();
    }
    c.persist_vector_indexes().unwrap();
    assert!(c.load_vector_index("v").is_ok());

    let data_key = Collection::vec_data_key("v");
    let cf = c.ks.handle(&c.db).unwrap();
    let header = c.db.get_ks(&cf, &data_key).unwrap().unwrap();
    assert!(header.starts_with(b"\xffSVCHUNK"), "saved in pieces");

    // The header names a generation none of whose pieces exist.
    let mut moved = header.clone();
    moved[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    c.db.put_ks(&cf, &data_key, &moved).unwrap();
    let err = c.load_vector_index("v").err().unwrap();
    assert!(
        err.to_string()
            .contains("Failed to deserialize vector index"),
        "{err}"
    );

    // Saved whole, but not an index.
    c.db.put_ks(&cf, &data_key, b"garbage").unwrap();
    let err = c.load_vector_index("v").err().unwrap();
    assert!(
        err.to_string()
            .contains("Failed to deserialize vector index"),
        "{err}"
    );

    // Its data gone, its definition left.
    c.db.delete_ks(&cf, &data_key).unwrap();
    let err = c.load_vector_index("v").err().unwrap();
    assert!(
        err.to_string().contains("Vector index data missing"),
        "{err}"
    );

    let err = c.load_vector_index("nope").err().unwrap();
    assert!(
        err.to_string().contains("Vector Index 'nope' not found"),
        "{err}"
    );
}

// ==================== a dropped columnar collection ====================

#[test]
fn a_dropped_columnar_handle_answers_not_found() {
    use solidb::storage::columnar::{ColumnFilter, ColumnarIndexType};
    let (engine, _dir) = engine();
    engine.create_database("app".into()).unwrap();
    let db = engine.get_database("app").unwrap();
    let def = |name: &str, index: Option<ColumnarIndexType>| ColumnDef {
        name: name.into(),
        data_type: ColumnType::Int64,
        nullable: true,
        indexed: index.is_some(),
        index_type: index,
    };
    let cols = vec![
        def("x", None),
        def("s", Some(ColumnarIndexType::Sorted)),
        def("b", Some(ColumnarIndexType::Bitmap)),
        def("f", Some(ColumnarIndexType::Bloom)),
    ];
    let col =
        solidb::sync::columnar::create(&db, None, "gone", cols, CompressionType::Lz4).unwrap();
    col.insert_rows(vec![
        json!({"x": 1, "s": 1, "b": 1, "f": 1}),
        json!({"x": 2, "s": 2, "b": 2, "f": 2}),
    ])
    .unwrap();
    assert_eq!(col.count(), 2);
    // Answered by each index while the collection is there.
    for column in ["s", "b", "f"] {
        let filter = ColumnFilter::Eq(column.into(), json!(2));
        assert_eq!(
            col.scan_filtered(&filter, &["x"]).unwrap(),
            [json!({"x": 2})]
        );
    }
    col.drop().unwrap();

    // A filter an index answers fails like the rest, whatever the index.
    for column in ["s", "b", "f"] {
        let filter = ColumnFilter::Eq(column.into(), json!(2));
        assert!(col.scan_filtered(&filter, &["x"]).is_err(), "{column}");
    }
    let range = ColumnFilter::Gte("s".into(), json!("a"));
    assert!(col.scan_filtered(&range, &["x"]).is_err());
    for (what, result) in [
        ("stats", col.stats().map(|_| ())),
        ("truncate", col.truncate()),
        ("list_indexes", col.list_indexes().map(|_| ())),
        ("drop_index", col.drop_index("x")),
    ] {
        let err = result.err().unwrap_or_else(|| panic!("{what} succeeded"));
        assert!(err.to_string().contains("not found"), "{what}: {err}");
    }
    let err = ColumnarCollection::load("gone".into(), "app", db.db_arc())
        .err()
        .unwrap();
    assert!(
        err.to_string()
            .contains("Columnar collection 'gone' not found"),
        "{err}"
    );
}

// ==================== what maintenance logs ====================

#[test]
fn rebuilding_indexes_reports_what_it_rebuilt() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "rebuild");
    c.create_index(
        "by_n".into(),
        vec!["n".into()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    c.create_geo_index("by_loc".into(), "loc".into()).unwrap();
    c.create_fulltext_index("by_text".into(), vec!["text".into()], None)
        .unwrap();
    c.create_vector_index(VectorIndexConfig::new("by_emb".into(), "emb".into(), 2))
        .unwrap();
    for i in 0..20 {
        c.insert(json!({
            "_key": format!("d{i}"),
            "n": i % 4,
            "loc": [i as f64 / 10.0, 1.0],
            "text": format!("word{} common", i % 3),
            "emb": [i as f32, 1.0],
        }))
        .unwrap();
    }

    let (rebuilt, log) = logged(|| c.rebuild_all_indexes());
    rebuilt.unwrap();
    assert!(
        log.contains("rebuild_all_indexes: 1 regular, 1 geo, 1 fulltext indexes"),
        "{log}"
    );
    assert_eq!(
        c.index_lookup_eq("n", &json!(1)).unwrap().len(),
        5,
        "the rebuilt index answers"
    );

    let (n, log) = logged(|| c.rebuild_vector_indexes());
    assert_eq!(n, 1);
    assert!(log.contains("vector indexes (1) rebuilt"), "{log}");

    // A collection with no index of either kind has nothing to rebuild.
    let bare = collection(&engine, "bare");
    bare.insert(json!({"_key": "x"})).unwrap();
    let (n, log) = logged(|| bare.rebuild_all_indexes());
    assert_eq!(n.unwrap(), 0);
    assert!(log.contains("0 regular, 0 geo, 0 fulltext"), "{log}");
    assert_eq!(bare.rebuild_vector_indexes(), 0);
}

/// After an unclean shutdown a start recounts every collection and
/// rebuilds the vector indexes from the documents, and says so.
#[test]
fn a_start_after_an_unclean_shutdown_recounts_and_rebuilds() {
    let dir = TempDir::new().unwrap();
    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        engine.initialize().unwrap();
        let c = collection(&engine, "crash");
        c.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
            .unwrap();
        for i in 0..3 {
            c.insert(json!({"_key": format!("k{i}"), "emb": [i as f32, 0.5]}))
                .unwrap();
        }
        // No `flush_all_stats`: the clean-shutdown marker is never written.
    }
    let engine = StorageEngine::new(dir.path()).unwrap();
    let (started, log) = logged(|| engine.initialize());
    started.unwrap();
    assert!(log.contains("Recalculated document counts"), "{log}");
    assert!(
        log.contains("unclean shutdown: 1 vector indexes rebuilt"),
        "{log}"
    );
    let c = engine.get_collection("crash").unwrap();
    assert_eq!(c.count(), 3);
    let hits = c.vector_search("v", &[2.0, 0.5], 1, None).unwrap();
    assert_eq!(hits[0].doc_key, "k2");

    // A clean shutdown, and the next start trusts the counts.
    engine.flush_all_stats();
    drop(c);
    drop(engine);
    let engine = StorageEngine::new(dir.path()).unwrap();
    let (started, log) = logged(|| engine.initialize());
    started.unwrap();
    assert!(log.contains("Clean shutdown detected"), "{log}");
    assert!(!log.contains("Recalculated document counts"), "{log}");
}

// ==================== index reads at their edges ====================

#[test]
fn index_reads_at_their_edges() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "edges");
    c.create_index_with(
        "sparse_s".into(),
        vec!["s".into()],
        IndexType::Persistent,
        false,
        true,
    )
    .unwrap();
    c.create_index(
        "by_n".into(),
        vec!["n".into()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for i in 0..6 {
        let s = if i % 2 == 0 { json!(null) } else { json!(i) };
        c.insert(json!({"_key": format!("k{i}"), "s": s, "n": i}))
            .unwrap();
    }

    // A sparse index holds no null: it cannot answer for null.
    assert!(c.index_lookup_eq("s", &json!(null)).is_none());
    assert!(c.index_lookup_eq_limit("s", &json!(null), 3).is_none());
    assert_eq!(c.index_lookup_eq("s", &json!(3)).unwrap().len(), 1);

    let by_n = c
        .get_all_indexes()
        .into_iter()
        .find(|i| i.name == "by_n")
        .unwrap();
    // A trigram index has no entry for a null value.
    let tri = solidb::storage::Index::new("t".into(), vec!["s".into()], IndexType::Trigram, false);
    assert!(Collection::index_entry_keys(&tri, &[json!(null)], "k1").is_empty());
    assert!(!Collection::index_entry_keys(&tri, &[json!("hello")], "k1").is_empty());
    assert!(!Collection::index_entry_keys(&by_n, &[json!(1)], "k1").is_empty());

    // Sorted ranges refuse a bound that is an array or an object.
    let mut all = |_: &solidb::storage::Document| true;
    assert!(c
        .index_sorted_range(
            &by_n,
            &[],
            Some((&json!([1]), true)),
            None,
            true,
            10,
            100,
            &mut all
        )
        .is_none());
    let (docs, _) = c
        .index_sorted_range(
            &by_n,
            &[],
            Some((&json!(2), true)),
            Some((&json!(4), false)),
            true,
            10,
            100,
            &mut all,
        )
        .unwrap();
    let keys: Vec<&str> = docs.iter().map(|d| d.key.as_str()).collect();
    assert_eq!(keys, ["k2", "k3"]);

    // A document the index points at that cannot be read is left out.
    // (The doc comment of `index_sorted_range_by` says such a read gives
    // up; `index_sorted_range` rejects the document instead.)
    put(&c, b"doc:k3", b"\x02 damaged");
    let (docs, _) = c
        .index_sorted_range(
            &by_n,
            &[],
            Some((&json!(3), true)),
            None,
            true,
            10,
            100,
            &mut all,
        )
        .unwrap();
    let keys: Vec<&str> = docs.iter().map(|d| d.key.as_str()).collect();
    assert_eq!(keys, ["k4", "k5"]);

    // Empty and degenerate key ranges.
    assert_eq!(
        c.key_range_slices(b"a", b"b", 1),
        vec![(b"a".to_vec(), b"b".to_vec())]
    );
    assert_eq!(c.key_range_slices(b"b", b"a", 4).len(), 1);
    assert_eq!(c.count_key_range(b"idx:", b"b", b"a", 10), 0);
    let (keys, resume) = c.index_entry_doc_keys(b"idx:", b"b", b"a", 10);
    assert!(keys.is_empty() && resume.is_none());

    // Sorting on an indexed field with no entries is an empty answer, not
    // a scan.
    let empty = collection(&engine, "edges_empty");
    empty
        .create_index(
            "by_n".into(),
            vec!["n".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    assert_eq!(empty.index_sorted("n", true, None).unwrap().len(), 0);
}

// ==================== a damaged columnar block ====================

/// A columnar block that no longer decodes is reported, by name, by every
/// read that meets it, rather than read as empty.
#[test]
fn a_damaged_columnar_block_is_reported_by_every_read() {
    let dir = TempDir::new().unwrap();
    let def = |name: &str| ColumnDef {
        name: name.into(),
        data_type: ColumnType::Int64,
        nullable: true,
        indexed: false,
        index_type: None,
    };
    let cols = vec![def("v"), def("w")];
    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("app".into()).unwrap();
        let db = engine.get_database("app").unwrap();
        let col =
            solidb::sync::columnar::create(&db, None, "wide", cols, CompressionType::Lz4).unwrap();
        col.insert_rows((0..4096).map(|i| json!({"v": i})).collect())
            .unwrap();
        col.insert_rows(vec![json!({"v": -1})]).unwrap();
        col.create_tag("t1").unwrap();
        engine.flush_all_stats();
    }

    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let backing = engine.system_collection("app:_columnar_wide").unwrap();
    let cf = backing.ks.handle(&backing.db).unwrap();
    let block_keys: Vec<Vec<u8>> = backing
        .db
        .prefix_iterator_ks(&cf, b"col_blk:")
        .flatten()
        .map(|(k, _)| k.to_vec())
        .take_while(|k| k.starts_with(b"col_blk:"))
        .collect();
    assert_eq!(block_keys.len(), 1, "4096 rows make one block");
    backing
        .db
        .put_ks(&cf, &block_keys[0], b"not a block")
        .unwrap();

    let db = engine.get_database("app").unwrap();
    let col = ColumnarCollection::load("wide".into(), "app", db.db_arc()).unwrap();
    let damaged = |e: solidb::DbError| {
        let msg = e.to_string();
        assert!(msg.contains("cannot be read"), "{msg}");
        assert!(msg.contains("wide"), "{msg}");
    };
    damaged(col.for_each_blocks(1, None, |_| Ok(())).unwrap_err());
    damaged(col.row_set().err().unwrap());
    damaged(col.drop_column("v").unwrap_err());
    // The tail is apart from the blocks and still reads.
    assert_eq!(col.tail_rows().unwrap().len(), 1);
    // A tag holding that block reads it too.
    damaged(col.at_tag("t1").err().unwrap());

    // Gone altogether: the tag says which block it lacks.
    backing.db.delete_ks(&cf, &block_keys[0]).unwrap();
    for err in [
        col.at_tag("t1").err().unwrap(),
        col.restore_tag("t1").unwrap_err(),
    ] {
        let msg = err.to_string();
        assert!(
            msg.contains("of tag 't1'") && msg.contains("is missing"),
            "{msg}"
        );
    }
}

// ==================== the dirty vector-index drain ====================

/// A vector index changed and then left alone is persisted by the periodic
/// drain once its throttle window has passed; a collection dropped
/// meanwhile is skipped.
#[test]
fn the_dirty_vector_index_drain_persists_and_skips_the_dropped() {
    use solidb::storage::collection::core::flush_dirty_vector_indexes;
    use std::sync::atomic::Ordering;
    let (engine, _dir) = engine();
    let c = collection(&engine, "drain");
    c.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
        .unwrap();
    c.insert(json!({"_key": "a", "emb": [1.0, 0.0]})).unwrap();
    c.mark_vec_dirty();
    c.insert(json!({"_key": "b", "emb": [0.0, 1.0]})).unwrap();
    assert!(c.vec_dirty.load(Ordering::Relaxed));
    // As if the last persist were long ago.
    c.vec_last_persist.store(0, Ordering::Relaxed);
    assert!(flush_dirty_vector_indexes() >= 1);
    assert!(!c.vec_dirty.load(Ordering::Relaxed), "persisted");
    assert!(c.vec_last_persist.load(Ordering::Relaxed) > 0);
    // What is on disk now holds both vectors.
    let loaded = c.load_vector_index("v").unwrap();
    assert_eq!(loaded.len(), 2);

    let gone = collection(&engine, "drain_gone");
    gone.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
        .unwrap();
    gone.insert(json!({"_key": "a", "emb": [1.0, 0.0]}))
        .unwrap();
    gone.vec_dirty.store(false, Ordering::Relaxed);
    gone.mark_vec_dirty();
    gone.vec_last_persist.store(0, Ordering::Relaxed);
    engine.delete_collection("_system:drain_gone").unwrap();
    flush_dirty_vector_indexes();
    assert!(
        gone.vec_dirty.load(Ordering::Relaxed),
        "a dropped collection is not persisted into"
    );
}

// ==================== a transaction over a vector index ====================

/// A commit carries its inserts, updates and deletes into the collection's
/// vector index; a key-less insert gets a generated key; an edge collection
/// checks an update's ends inside the transaction too.
#[test]
fn a_commit_updates_the_vector_index_of_its_documents() {
    use solidb::transaction::IsolationLevel;
    let (engine, _dir) = engine();
    engine.initialize_transactions().unwrap();
    let c = collection(&engine, "txvec");
    c.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
        .unwrap();
    c.insert(json!({"_key": "moved", "emb": [1.0, 0.0]}))
        .unwrap();
    c.insert(json!({"_key": "dropped", "emb": [0.0, 1.0]}))
        .unwrap();
    let manager = engine.transaction_manager().unwrap();
    let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
    let generated = {
        let tx = manager.get(id).unwrap();
        let mut tx = tx.write().unwrap();
        let (wal, locks) = (manager.wal(), manager.lock_manager());
        let doc = c
            .insert_tx(&mut tx, wal, locks, json!({"emb": [0.7, 0.7]}))
            .unwrap();
        c.update_tx(&mut tx, wal, locks, "moved", json!({"emb": [-1.0, 0.0]}))
            .unwrap();
        c.delete_tx(&mut tx, wal, locks, "dropped").unwrap();
        doc.key
    };
    assert!(!generated.is_empty(), "a key is generated");
    engine.commit_transaction(id).unwrap();

    assert_eq!(c.count(), 2);
    let near = |q: [f32; 2]| {
        c.vector_search("v", &q, 1, None).unwrap()[0]
            .doc_key
            .clone()
    };
    assert_eq!(near([-1.0, 0.0]), "moved", "the update moved its vector");
    assert_eq!(near([0.7, 0.7]), generated);
    assert_eq!(c.get_vector_index("v").unwrap().len(), 2, "dropped is out");

    // An edge's update must keep its ends.
    engine
        .create_collection("_system:links".into(), Some("edge".into()))
        .unwrap();
    let links = engine.get_collection("links").unwrap();
    links
        .insert(json!({"_key": "l", "_from": "a/1", "_to": "b/2"}))
        .unwrap();
    let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
    {
        let tx = manager.get(id).unwrap();
        let mut tx = tx.write().unwrap();
        let err = links
            .update_tx(
                &mut tx,
                manager.wal(),
                manager.lock_manager(),
                "l",
                json!({"_from": 5}),
            )
            .unwrap_err();
        assert!(err.to_string().contains("_from"), "{err}");
    }
    engine.rollback_transaction(id).unwrap();
    assert_eq!(links.get("l").unwrap().data["_from"], "a/1");
}

// ==================== a foreign key on a system collection ====================

#[test]
fn a_system_collection_takes_no_part_in_a_foreign_key() {
    use solidb::storage::collection::references::ForeignKeySpec;
    use solidb::storage::foreign_keys::OnDelete;
    let (engine, _dir) = engine();
    let _parent = collection(&engine, "orders_fk");
    let audit = collection(&engine, "_audit");
    let err = audit
        .add_foreign_key(ForeignKeySpec::new(
            "order",
            "orders_fk",
            OnDelete::Restrict,
        ))
        .unwrap_err();
    assert!(
        err.to_string().contains("A system collection ('_audit')"),
        "{err}"
    );
}

// ==================== geo entries that are not points ====================

/// A geo index scan steps over entries it cannot read: a key that is not
/// text, an empty document key, a value that is not JSON.
#[test]
fn a_geo_scan_skips_entries_it_cannot_read() {
    let (engine, _dir) = engine();
    let c = collection(&engine, "places");
    c.create_geo_index("g".into(), "loc".into()).unwrap();
    c.insert(json!({"_key": "paris", "loc": [48.85, 2.35]}))
        .unwrap();
    c.insert(json!({"_key": "berlin", "loc": [52.52, 13.40]}))
        .unwrap();
    c.insert(json!({"_key": "rome", "loc": [41.90, 12.50]}))
        .unwrap();
    put(&c, b"geo:g:\xff\xfe", b"[0.0, 0.0]");
    put(&c, b"geo:g:", b"[0.0, 0.0]");
    put(&c, b"geo:g:broken", b"not json");

    let mut seen = Vec::new();
    let name = c.geo_index_scan("loc", |key, _| {
        seen.push(key.to_string());
        true
    });
    assert_eq!(name.as_deref(), Some("g"));
    seen.sort();
    assert_eq!(seen, ["berlin", "paris", "rome"]);
    assert!(c.geo_index_scan("elsewhere", |_, _| true).is_none());

    // The nearest two to Paris, nearest first.
    let near = c.geo_near("loc", 48.0, 2.0, 2).unwrap();
    let keys: Vec<&str> = near.iter().map(|(d, _)| d.key.as_str()).collect();
    assert_eq!(keys, ["paris", "berlin"]);
    assert!(c.geo_near("loc", 48.0, 2.0, 0).unwrap().is_empty());
}

// ==================== write and scan paths at their edges ====================

#[test]
fn merges_scans_and_prunes_at_their_edges() {
    let (engine, _dir) = engine();

    // A merge on a collection with no index, which also adds a field: the
    // old version of the change event lacks it.
    let plain = collection(&engine, "plain");
    plain.insert(json!({"_key": "k", "a": 1})).unwrap();
    let mut events = plain.change_sender.subscribe();
    let merged = plain.merge_update("k", json!({"a": 2, "b": 3})).unwrap();
    assert_eq!(
        (merged["a"].clone(), merged["b"].clone()),
        (json!(2), json!(3))
    );
    let event = events.try_recv().unwrap();
    let old = event.old_data.unwrap();
    assert_eq!(old["a"], 1);
    assert!(old.get("b").is_none(), "{old}");

    // An edge's merge keeps it an edge.
    engine
        .create_collection("_system:edges_m".into(), Some("edge".into()))
        .unwrap();
    let edges = engine.get_collection("edges_m").unwrap();
    edges
        .insert(json!({"_key": "e", "_from": "a/1", "_to": "b/1"}))
        .unwrap();
    assert!(edges.merge_update("e", json!({"_to": 7})).is_err());
    assert_eq!(edges.merge_update("e", json!({"w": 1})).unwrap()["w"], 1);

    // A time series refuses an update by revision.
    engine
        .create_collection("_system:series".into(), Some("timeseries".into()))
        .unwrap();
    let series = engine.get_collection("series").unwrap();
    let doc = series.insert(json!({"v": 1})).unwrap();
    let err = series
        .update_with_rev(&doc.key, &doc.rev, json!({"v": 2}))
        .unwrap_err();
    assert!(err.to_string().contains("timeseries"), "{err}");

    // Projected scans: nothing asked, or fewer than there are.
    for i in 0..5 {
        plain
            .insert(json!({"_key": format!("p{i}"), "a": i}))
            .unwrap();
    }
    assert!(plain
        .scan_values_projected(Some(0), &["a".into()])
        .is_empty());
    assert_eq!(plain.scan_values_projected(Some(2), &["a".into()]).len(), 2);

    // Empty batches write nothing.
    assert_eq!(plain.delete_batch(Vec::new()).unwrap(), 0);
    assert_eq!(plain.delete_batch(vec!["absent".into()]).unwrap(), 0);

    // Pruning by generated key: keys that are not generated ones, or not
    // text, are left alone, and the documents go one batch at a time.
    let logs = collection(&engine, "logs");
    let old_doc = logs.insert(json!({"m": "old"})).unwrap();
    logs.insert(json!({"_key": "named", "m": "kept"})).unwrap();
    put(&logs, b"doc:\xff\xfe", b"");
    let cutoff = (uuid::Uuid::parse_str(&old_doc.key).unwrap().as_u128() >> 80) as u64 + 1;
    let pruned = logs.prune_older_than(cutoff).unwrap();
    assert_eq!(pruned, 1);
    assert!(logs.get(&old_doc.key).is_err());
    assert!(logs.get("named").is_ok());

    // An upsert that moves a vector updates the index.
    let vecs = collection(&engine, "vecs_up");
    vecs.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 2))
        .unwrap();
    vecs.insert(json!({"_key": "x", "emb": [1.0, 0.0]}))
        .unwrap();
    vecs.insert(json!({"_key": "y", "emb": [0.0, 1.0]}))
        .unwrap();
    assert_eq!(
        vecs.upsert_batch(vec![
            ("x".into(), json!({"emb": [0.0, -1.0]})),
            ("y".into(), json!({"note": "same vector"})),
        ])
        .unwrap(),
        2
    );
    let hit = vecs.vector_search("v", &[0.0, -1.0], 1, None).unwrap();
    assert_eq!(hit[0].doc_key, "x");
}
