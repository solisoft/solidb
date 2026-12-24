//! One collection, one handle: the document count, the change feed and the
//! filters live in it. Threads that opened a collection at the same time
//! each got their own, and what was written through the one the cache did
//! not keep was missing from the count for good (`faults shards`,
//! shard-scale-out and shard-scale-in).

use serde_json::json;
use solidb::storage::StorageEngine;
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

const THREADS: usize = 8;

fn insert_from_every_thread(
    rounds: usize,
    open: impl Fn(&StorageEngine, usize, usize) -> Option<solidb::storage::Collection> + Sync,
    prepare: impl Fn(&StorageEngine, usize),
) {
    let dir = TempDir::new().unwrap();
    let engine = Arc::new(StorageEngine::new(dir.path().to_str().unwrap()).unwrap());
    let mut wrong = Vec::new();
    for round in 0..rounds {
        prepare(&engine, round);
        let start = Barrier::new(THREADS);
        std::thread::scope(|s| {
            for thread in 0..THREADS {
                let (engine, start, open) = (&engine, &start, &open);
                s.spawn(move || {
                    start.wait();
                    let coll = open(engine, round, thread).expect("the collection");
                    coll.insert(json!({"_key": format!("k{thread}")})).unwrap();
                });
            }
        });
        let coll = engine
            .get_database(&database(round))
            .unwrap()
            .get_collection("items")
            .unwrap();
        let stored = coll.all().len();
        assert_eq!(stored, THREADS);
        if coll.count() != stored {
            wrong.push((round, coll.count()));
        }
    }
    assert!(wrong.is_empty(), "(round, count) not {THREADS}: {wrong:?}");
}

fn database(round: usize) -> String {
    format!("d{round}")
}

/// The database and the collection exist and nobody opened them yet.
#[test]
fn threads_that_open_a_collection_together_share_its_count() {
    insert_from_every_thread(
        300,
        |engine, round, _| {
            let db = engine.get_database(&database(round)).ok()?;
            db.get_collection("items").ok()
        },
        |engine, round| {
            engine.create_database(database(round)).unwrap();
            // Through the engine, which caches no database handle.
            engine
                .create_collection(format!("{}:items", database(round)), None)
                .unwrap();
        },
    );
}

/// One thread creates the collection while the others wait for it: the
/// creation used to forget the handle they had just opened.
#[test]
fn a_collection_opened_while_it_is_created_keeps_its_count() {
    insert_from_every_thread(
        300,
        |engine, round, thread| {
            let db = engine.get_database(&database(round)).ok()?;
            if thread == 0 {
                db.create_collection("items".to_string(), None).ok()?;
            }
            loop {
                if let Ok(coll) = db.get_collection("items") {
                    return Some(coll);
                }
                std::hint::spin_loop();
            }
        },
        |engine, round| {
            engine.create_database(database(round)).unwrap();
            engine.get_database(&database(round)).unwrap();
        },
    );
}

/// Dropped and created again under the same name, as a shard copy that
/// comes back to a node: the new collection starts from nothing.
#[test]
fn a_collection_created_again_does_not_keep_the_old_handle() {
    insert_from_every_thread(
        300,
        |engine, round, thread| {
            let db = engine.get_database(&database(round)).ok()?;
            if thread == 0 {
                db.create_collection("items".to_string(), None).ok()?;
            }
            loop {
                if let Ok(coll) = db.get_collection("items") {
                    return Some(coll);
                }
                std::hint::spin_loop();
            }
        },
        |engine, round| {
            engine.create_database(database(round)).unwrap();
            let db = engine.get_database(&database(round)).unwrap();
            db.create_collection("items".to_string(), None).unwrap();
            let old = db.get_collection("items").unwrap();
            old.insert(json!({"_key": "old"})).unwrap();
            db.delete_collection("items").unwrap();
        },
    );
}
