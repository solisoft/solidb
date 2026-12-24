//! What a replica holds after a peer's writes: the documents of their
//! origin, whole. A merge kept the fields the origin had removed.

use serde_json::{json, Value};
use solidb::storage::collection::replicated::{apply_replicated_group, ReplicatedWrites};
use solidb::storage::{Collection, StorageEngine};
use std::collections::HashMap;
use tempfile::TempDir;

fn node(dir: &TempDir, name: &str) -> (StorageEngine, Collection) {
    let engine = StorageEngine::new(dir.path().join(name).to_str().unwrap()).unwrap();
    engine.create_collection("c".to_string(), None).unwrap();
    let c = engine.get_collection("c").unwrap();
    (engine, c)
}

fn stored(c: &Collection, key: &str) -> Value {
    c.get(key).unwrap().to_value()
}

/// The origin replaces a document by one with fewer fields; the replica
/// gets the whole document and must not keep the field that is gone.
#[test]
fn a_field_the_origin_removed_is_gone_on_the_replica() {
    let dir = TempDir::new().unwrap();
    let (_a, origin) = node(&dir, "a");
    let (_b, replica) = node(&dir, "b");
    origin
        .insert(json!({"_key": "k", "keep": 1, "gone": 2}))
        .unwrap();
    replica
        .upsert_replicated(vec![("k".into(), stored(&origin, "k"))])
        .unwrap();
    origin
        .replace_existing("k", None, json!({"keep": 3}))
        .unwrap();
    replica
        .upsert_replicated(vec![("k".into(), stored(&origin, "k"))])
        .unwrap();
    assert_eq!(stored(&replica, "k"), stored(&origin, "k"));
}

/// The same within one batch, where the second write builds on the first.
#[test]
fn a_removed_field_stays_removed_within_one_batch() {
    let dir = TempDir::new().unwrap();
    let (_a, origin) = node(&dir, "a");
    let (_b, replica) = node(&dir, "b");
    origin
        .insert(json!({"_key": "k", "keep": 1, "gone": 2}))
        .unwrap();
    let first = stored(&origin, "k");
    origin
        .replace_existing("k", None, json!({"keep": 3}))
        .unwrap();
    replica
        .upsert_replicated(vec![
            ("k".into(), first),
            ("k".into(), stored(&origin, "k")),
        ])
        .unwrap();
    assert_eq!(stored(&replica, "k"), stored(&origin, "k"));
}

/// And through the path a replicated transaction takes.
#[test]
fn a_replicated_transaction_removes_the_field_too() {
    let dir = TempDir::new().unwrap();
    let (_a, origin) = node(&dir, "a");
    let (_b, replica) = node(&dir, "b");
    origin
        .insert(json!({"_key": "k", "keep": 1, "gone": 2}))
        .unwrap();
    let first = stored(&origin, "k");
    replica
        .upsert_replicated(vec![("k".into(), first)])
        .unwrap();
    origin
        .replace_existing("k", None, json!({"keep": 3}))
        .unwrap();
    let applied = apply_replicated_group(vec![ReplicatedWrites {
        collection: replica.clone(),
        writes: vec![("k".into(), Some(stored(&origin, "k")))],
        stamps: HashMap::new(),
    }])
    .unwrap();
    assert!(applied);
    assert_eq!(stored(&replica, "k"), stored(&origin, "k"));
}

/// A version this node committed and the cluster set aside gives way to the
/// cluster's, though it is the newer of the two; any other newer version
/// here is kept.
#[test]
fn a_set_aside_version_gives_way_to_the_clusters_older_one() {
    let dir = TempDir::new().unwrap();
    let (_a, cluster) = node(&dir, "a");
    let (_b, former_writer) = node(&dir, "b");
    cluster.insert(json!({"_key": "k", "n": 1})).unwrap();
    let kept = stored(&cluster, "k");
    former_writer
        .upsert_replicated(vec![("k".into(), kept.clone())])
        .unwrap();
    former_writer
        .update("k", json!({"n": 2, "extra": true}))
        .unwrap();
    let set_aside = stored(&former_writer, "k");

    let none = std::collections::HashSet::new();
    former_writer
        .restore_replicated("k", kept.clone(), &none)
        .unwrap();
    assert_eq!(stored(&former_writer, "k"), set_aside, "a newer version");

    let revs = [set_aside["_rev"].as_str().unwrap().to_string()].into();
    former_writer
        .restore_replicated("k", kept.clone(), &revs)
        .unwrap();
    assert_eq!(stored(&former_writer, "k"), kept);
}

/// A document the cluster does not have is deleted only while it is the
/// version set aside: one written since under the same key was acknowledged.
#[test]
fn only_the_set_aside_version_is_removed() {
    let dir = TempDir::new().unwrap();
    let (_a, c) = node(&dir, "a");
    c.insert(json!({"_key": "k", "n": 1})).unwrap();
    let revs = [stored(&c, "k")["_rev"].as_str().unwrap().to_string()].into();
    assert!(c.remove_set_aside("k", &revs).unwrap());
    assert!(!c.remove_set_aside("k", &revs).unwrap(), "already gone");
    c.insert(json!({"_key": "k", "n": 2})).unwrap();
    assert!(!c.remove_set_aside("k", &revs).unwrap());
    assert_eq!(stored(&c, "k")["n"], 2);
    assert_eq!(c.count(), 1);
}

/// Recounts of a drifted count correct it once, however many run at once,
/// and never over a truncate.
#[test]
fn recounts_at_once_correct_a_drift_once() {
    use std::sync::atomic::Ordering;
    let dir = TempDir::new().unwrap();
    let (_a, c) = node(&dir, "a");
    let seed = |c: &Collection| {
        let docs = (0..20_000).map(|i| json!({"_key": format!("s{i}")}));
        c.insert_batch(docs.collect()).unwrap();
    };
    seed(&c);
    for _ in 0..5 {
        c.doc_count.store(5, Ordering::Relaxed);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| c.recount_documents());
            }
        });
        assert_eq!(c.count(), 20_000);
    }
    for _ in 0..5 {
        c.doc_count.store(5, Ordering::Relaxed);
        std::thread::scope(|s| {
            s.spawn(|| c.recount_documents());
            s.spawn(|| c.truncate().unwrap());
        });
        assert_eq!(c.count(), 0);
        seed(&c);
        c.recount_documents();
    }
}

/// A write that lands while a recount scans must stay counted. The writers
/// go on after the last recount, so that a later one hides nothing.
#[test]
fn a_recount_during_writes_leaves_the_count_exact() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = TempDir::new().unwrap();
    let (_a, c) = node(&dir, "a");
    let seed = (0..20_000)
        .map(|i| json!({"_key": format!("s{i}")}))
        .collect();
    c.insert_batch(seed).unwrap();
    let recounting = AtomicBool::new(true);
    let written = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for w in 0..4 {
            let (c, recounting, written) = (c.clone(), &recounting, &written);
            s.spawn(move || {
                let mut i = 0;
                while recounting.load(Ordering::Relaxed) || i < 50 {
                    c.insert(json!({"_key": format!("w{w}-{i}")})).unwrap();
                    written.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                }
            });
        }
        for _ in 0..5 {
            c.recount_documents();
            c.recalculate_count();
        }
        recounting.store(false, Ordering::Relaxed);
    });
    assert_eq!(c.count(), 20_000 + written.load(Ordering::Relaxed));
}

/// A transaction's commit tells whoever logs it the term it was checked
/// under, in place and grouped: read later, the term could be gone.
#[tokio::test]
async fn a_commit_reports_the_term_it_was_checked_under() {
    use solidb::transaction::IsolationLevel;
    use std::sync::{Arc, Mutex};
    let dir = TempDir::new().unwrap();
    let (engine, _) = node(&dir, "a");
    engine.create_database("app".to_string()).unwrap();
    let app = engine.get_database("app").unwrap();
    app.create_collection("c".to_string(), None).unwrap();
    let c = app.get_collection("c").unwrap();
    engine.initialize_transactions().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    engine.observe_cascades(move |writes, commit| {
        sink.lock()
            .unwrap()
            .push((writes.len(), commit.map(|c| c.term)));
    });
    let manager = engine.transaction_manager().unwrap();
    let begin = |key: &str| {
        let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx = manager.get(id).unwrap();
        c.insert_tx(
            &mut tx.write().unwrap(),
            manager.wal(),
            manager.lock_manager(),
            json!({"_key": key}),
        )
        .unwrap();
        id
    };
    engine
        .commit_transaction_under(begin("a"), Some(7))
        .unwrap();
    engine
        .commit_transaction_grouped_under(begin("b"), Some(8))
        .await
        .unwrap();
    engine.commit_transaction(begin("c")).unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(1, Some(7)), (1, Some(8)), (1, None)]
    );
}
