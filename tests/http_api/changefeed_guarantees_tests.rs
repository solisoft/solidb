//! What a changefeed promises (card #1186): every committed write is
//! delivered once, each key's writes in the order they were made; a
//! transaction rolled back or refused delivers nothing, a committed one
//! delivers all of its writes; a subscriber that does not read is left
//! behind with a bounded backlog and told how much it missed, without
//! holding up the writers. Changefeeds are live streams (the docs say there
//! is no replay), so nothing is promised across a reconnect.

use serde_json::json;
use solidb::storage::collection::{ChangeEvent, ChangeType};
use solidb::storage::StorageEngine;
use solidb::transaction::IsolationLevel;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::sync::broadcast::error::TryRecvError;

fn setup() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("app".to_string()).unwrap();
    let db = engine.get_database("app").unwrap();
    db.create_collection("notes".to_string(), None).unwrap();
    engine.initialize_transactions().unwrap();
    (engine, tmp)
}

fn kind(e: &ChangeEvent) -> &'static str {
    match e.type_ {
        ChangeType::Insert => "insert",
        ChangeType::Update => "update",
        ChangeType::Delete => "delete",
        #[allow(unreachable_patterns)]
        _ => "other",
    }
}

/// Four writers, each with its own keys: insert, three updates, a delete,
/// again and again. A reader drains as they go. Every write arrives once,
/// and per key in the order it was written.
#[test]
fn every_write_arrives_once_in_order_per_key() {
    // A busy process starves the reader into a lag: run with no other
    // HTTP test (`cov_harness::App`) at the same time.
    let _quiet = crate::cov_harness::quiet();
    let (engine, _tmp) = setup();
    let coll = engine
        .get_database("app")
        .unwrap()
        .get_collection("notes")
        .unwrap();
    let mut rx = coll.change_sender.subscribe();
    const WRITERS: usize = 4;
    const KEYS: usize = 25;

    let (events, expected) = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let mut got: Vec<ChangeEvent> = Vec::new();
            let mut idle = Instant::now();
            loop {
                match rx.try_recv() {
                    Ok(e) => {
                        got.push(e);
                        idle = Instant::now();
                    }
                    Err(TryRecvError::Lagged(n)) => panic!("the reader lagged by {n}"),
                    Err(_) => {
                        if idle.elapsed() > Duration::from_millis(1500) {
                            return got;
                        }
                        std::thread::yield_now();
                    }
                }
            }
        });
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let coll = &coll;
                s.spawn(move || {
                    let mut written: Vec<(String, &'static str, i64)> = Vec::new();
                    for round in 0..2 {
                        for k in 0..KEYS {
                            let key = format!("w{w}k{k}r{round}");
                            coll.insert(json!({"_key": key, "v": 0})).unwrap();
                            written.push((key.clone(), "insert", 0));
                            for v in 1..=3 {
                                coll.update(&key, json!({"v": v})).unwrap();
                                written.push((key.clone(), "update", v));
                            }
                            if k % 2 == 0 {
                                coll.delete(&key).unwrap();
                                written.push((key, "delete", -1));
                            }
                            // Bound outstanding events instead of relying on the OS
                            // scheduling the reader within a fixed sleep. The lag
                            // contract has its own deliberately stalled reader test.
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while coll.change_sender.len() > 64 {
                                assert!(Instant::now() < deadline, "reader stalled");
                                std::thread::yield_now();
                            }
                        }
                    }
                    written
                })
            })
            .collect();
        let expected: Vec<_> = writers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        (reader.join().unwrap(), expected)
    });

    assert_eq!(
        events.len(),
        expected.len(),
        "events delivered vs writes made"
    );
    let mut by_key: HashMap<&str, Vec<(&'static str, i64)>> = HashMap::new();
    for e in &events {
        let v = match e.type_ {
            ChangeType::Delete => -1,
            _ => e
                .data
                .as_ref()
                .and_then(|d| d["v"].as_i64())
                .unwrap_or(i64::MIN),
        };
        by_key.entry(e.key.as_str()).or_default().push((kind(e), v));
    }
    let mut want: HashMap<&str, Vec<(&'static str, i64)>> = HashMap::new();
    for (k, t, v) in &expected {
        want.entry(k.as_str()).or_default().push((t, *v));
    }
    assert_eq!(by_key.len(), want.len());
    for (k, w) in &want {
        assert_eq!(by_key.get(k), Some(w), "key {k}");
    }
}

/// A rolled-back transaction delivers nothing; a committed one delivers
/// each of its writes; one refused at commit delivers nothing either.
#[test]
fn only_committed_transactions_are_delivered() {
    let (engine, _tmp) = setup();
    let manager = engine.transaction_manager().unwrap();
    let coll = engine.get_collection("app:notes").unwrap();
    let mut rx = coll.change_sender.subscribe();
    let drain = |rx: &mut tokio::sync::broadcast::Receiver<ChangeEvent>| {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.push(e.key);
        }
        out.sort();
        out
    };
    let stage = |keys: &[&str]| {
        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx_arc = manager.get(tx_id).unwrap();
        let mut tx = tx_arc.write().unwrap();
        let (wal, locks) = (manager.wal().clone(), manager.lock_manager().clone());
        for k in keys {
            coll.insert_tx(&mut tx, &wal, &locks, json!({"_key": k}))
                .unwrap();
        }
        tx_id
    };

    let rolled = stage(&["r1", "r2"]);
    engine.rollback_transaction(rolled).unwrap();
    assert!(drain(&mut rx).is_empty(), "a rollback delivered events");

    let committed = stage(&["c1", "c2", "c3"]);
    assert!(
        drain(&mut rx).is_empty(),
        "staged writes delivered before the commit"
    );
    engine.commit_transaction(committed).unwrap();
    assert_eq!(drain(&mut rx), vec!["c1", "c2", "c3"]);

    // A key taken outside before the commit: the commit is refused.
    let refused = stage(&["x1", "y1"]);
    coll.insert(json!({"_key": "y1", "v": "outside"})).unwrap();
    assert_eq!(drain(&mut rx), vec!["y1"]);
    assert!(engine.commit_transaction(refused).is_err());
    assert!(
        drain(&mut rx).is_empty(),
        "a refused commit delivered events"
    );
}

/// A subscriber that never reads does not slow the writers or grow: it is
/// told how many events it missed and then reads the newest ones.
#[test]
fn a_subscriber_that_does_not_read_is_left_behind_bounded() {
    let (engine, _tmp) = setup();
    let coll = engine
        .get_database("app")
        .unwrap()
        .get_collection("notes")
        .unwrap();
    let mut slow = coll.change_sender.subscribe();
    let started = Instant::now();
    for i in 0..5_000 {
        coll.insert(json!({"_key": format!("k{i}")})).unwrap();
    }
    assert!(started.elapsed() < Duration::from_secs(30));
    // The channel holds 100 events (128, the next power of two) whatever
    // the subscriber does; `len()`
    // counts the missed ones too, so the bound shows in what it can read.
    match slow.try_recv() {
        Err(TryRecvError::Lagged(missed)) => assert!(missed >= 4_800, "missed {missed}"),
        other => panic!("expected to be told it lagged, got {other:?}"),
    }
    // What is left is the newest writes, in order.
    let mut rest = Vec::new();
    while let Ok(e) = slow.try_recv() {
        rest.push(e.key);
    }
    assert!(!rest.is_empty() && rest.len() <= 128, "{} kept", rest.len());
    assert_eq!(rest.last().map(String::as_str), Some("k4999"));
}
