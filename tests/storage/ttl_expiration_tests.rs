//! Key/Value TTL Expiration Tests
//!
//! Tests for:
//! - Creating TTL indexes
//! - Expiration of documents based on timestamp
//! - Cleanup mechanism
//! - Multiple TTL indexes

use serde_json::json;
use solidb::storage::StorageEngine;
use std::thread::sleep;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

fn create_test_env() -> (StorageEngine, TempDir) {
    let tmp_dir = TempDir::new().expect("Failed to create temp dir");
    let engine = StorageEngine::new(tmp_dir.path().to_str().unwrap())
        .expect("Failed to create storage engine");
    engine
        .create_collection("events".to_string(), None)
        .unwrap();
    (engine, tmp_dir)
}

fn current_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn test_create_ttl_index() {
    let (engine, _tmp) = create_test_env();
    let col = engine.get_collection("events").unwrap();

    // Create TTL index expiring 1 second after 'created_at'
    let stats = col
        .create_ttl_index("idx_ttl".to_string(), "created_at".to_string(), 1)
        .unwrap();

    assert_eq!(stats.name, "idx_ttl");
    assert_eq!(stats.field, "created_at");
    assert_eq!(stats.expire_after_seconds, 1);

    // Check list
    let indexes = col.list_ttl_indexes();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].name, "idx_ttl");
}

#[test]
fn test_ttl_expiration_manual_cleanup() {
    let (engine, _tmp) = create_test_env();
    let col = engine.get_collection("events").unwrap();

    // Expire 2 seconds after creation
    col.create_ttl_index("ttl".to_string(), "ts".to_string(), 2)
        .unwrap();

    let now = current_ts();

    // Doc 1: Just created (expires in 2s)
    col.insert(json!({
        "_key": "fresh",
        "ts": now
    }))
    .unwrap();

    // Doc 2: Created 5 seconds ago (expired)
    col.insert(json!({
        "_key": "expired",
        "ts": now - 5
    }))
    .unwrap();

    // Run cleanup immediately
    let deleted = col.cleanup_all_expired_documents().unwrap();

    // Should have deleted "expired" but not "fresh"
    assert_eq!(deleted, 1);
    assert!(col.get("fresh").is_ok());
    assert!(col.get("expired").is_err());

    // Wait 3 seconds (fresh should expire now)
    sleep(Duration::from_secs(3));

    let deleted_2 = col.cleanup_all_expired_documents().unwrap();
    assert_eq!(deleted_2, 1);
    assert!(col.get("fresh").is_err());
}

#[test]
fn test_ttl_multiple_indexes() {
    let (engine, _tmp) = create_test_env();
    let col = engine.get_collection("events").unwrap();

    // Index 1: 'short' expires in 1s
    col.create_ttl_index("idx1".to_string(), "short".to_string(), 1)
        .unwrap();

    // Index 2: 'long' expires in 10s
    col.create_ttl_index("idx2".to_string(), "long".to_string(), 10)
        .unwrap();

    let now = current_ts();

    // Doc A: short=now (expires in 1s), long=now (expires in 10s)
    col.insert(json!({
        "_key": "A",
        "short": now,
        "long": now
    }))
    .unwrap();

    // Doc B: short=future (safe), long=now-20 (expired via index 2)
    col.insert(json!({
        "_key": "B",
        "short": now + 100,
        "long": now - 20
    }))
    .unwrap();

    // Run cleanup
    let deleted = col.cleanup_all_expired_documents().unwrap();

    // B should be deleted due to 'long' index expiration
    // A should survive (only 0s elapsed)
    assert_eq!(deleted, 1);
    assert!(col.get("A").is_ok());
    assert!(col.get("B").is_err());

    // Wait 2s
    sleep(Duration::from_secs(2));

    // Run cleanup again
    let deleted_2 = col.cleanup_all_expired_documents().unwrap();

    // A should be deleted now due to 'short' index expiration
    assert_eq!(deleted_2, 1);
    assert!(col.get("A").is_err());
}

/// A timestamp written as a float expires like the integer it rounds down
/// to; what cannot be a timestamp keeps its document.
#[test]
fn test_ttl_takes_a_float_timestamp() {
    let (engine, _tmp) = create_test_env();
    let col = engine.get_collection("events").unwrap();
    col.create_ttl_index("ttl".to_string(), "ts".to_string(), 2)
        .unwrap();
    let now = current_ts() as f64;

    for (key, ts) in [
        ("whole", json!(now - 5.0)),
        ("fraction", json!(now - 5.75)),
        ("fresh", json!(now + 0.5)),
        ("negative", json!(-5.0)),
        ("negative_int", json!(-5)),
        ("text", json!("not a date")),
        ("flag", json!(true)),
    ] {
        col.insert(json!({"_key": key, "ts": ts})).unwrap();
    }

    assert_eq!(col.cleanup_all_expired_documents().unwrap(), 2);
    for gone in ["whole", "fraction"] {
        assert!(col.get(gone).is_err(), "{gone} should have expired");
    }
    for kept in ["fresh", "negative", "negative_int", "text", "flag"] {
        assert!(col.get(kept).is_ok(), "{kept} should be kept");
    }

    // An update to a float in the past expires the document too.
    col.update("fresh", json!({"ts": now - 10.0})).unwrap();
    assert_eq!(col.cleanup_all_expired_documents().unwrap(), 1);
    assert!(col.get("fresh").is_err());
}

/// Under writes, and after the engine is dropped without a clean shutdown,
/// a sweep removes exactly the documents whose time is past, and keeps the
/// others and every write made meanwhile (card #1186).
#[test]
fn a_sweep_under_writes_and_after_a_reopen_removes_exactly_the_expired() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    let now = current_ts();
    {
        let engine = StorageEngine::new(&path).unwrap();
        engine
            .create_collection("events".to_string(), None)
            .unwrap();
        let col = engine.get_collection("events").unwrap();
        col.create_ttl_index("ttl".to_string(), "ts".to_string(), 60)
            .unwrap();
        // Before the sweep: old ones (expired) and fresh ones.
        for i in 0..400u64 {
            let ts = if i % 2 == 0 { now - 3600 } else { now + 3600 };
            col.insert(json!({"_key": format!("a{i}"), "ts": ts}))
                .unwrap();
        }
        // A sweep while two writers add more of both kinds and move some
        // fresh documents into the past and back.
        std::thread::scope(|s| {
            for w in 0..2u64 {
                let col = &col;
                s.spawn(move || {
                    for i in 0..300u64 {
                        let ts = if i % 3 == 0 { now - 7200 } else { now + 7200 };
                        col.insert(json!({"_key": format!("w{w}_{i}"), "ts": ts}))
                            .unwrap();
                        if i % 10 == 1 {
                            // a1, a11, ...: fresh, made old, then fresh again.
                            let key = format!("a{}", (i * 2 + 1 + w * 200) % 400);
                            col.update(&key, json!({"ts": now - 10})).unwrap();
                            col.update(&key, json!({"ts": now + 10_000})).unwrap();
                        }
                    }
                });
            }
            s.spawn(|| {
                for _ in 0..5 {
                    col.cleanup_all_expired_documents().unwrap();
                }
            });
        });
        col.cleanup_all_expired_documents().unwrap();
        let want_fresh = |key: &str, ts: u64| ts + 60 > now || key.is_empty();
        for doc in col.scan(None) {
            let v = doc.to_value();
            let ts = v["ts"].as_u64().unwrap();
            assert!(
                want_fresh(&doc.key, ts),
                "{} expired at {ts} and is still there",
                doc.key
            );
        }
        // Every fresh one is there.
        let mut fresh = 200;
        fresh += 2 * (300 - 100);
        assert_eq!(col.count(), fresh, "documents left after the sweep");

        // Old documents written now, then the engine dropped before any
        // sweep, as a crash would.
        for i in 0..50u64 {
            col.insert(json!({"_key": format!("late{i}"), "ts": now - 600}))
                .unwrap();
        }
    }
    let engine = StorageEngine::new(&path).unwrap();
    engine.initialize().unwrap();
    let col = engine.get_collection("events").unwrap();
    assert_eq!(col.cleanup_all_expired_documents().unwrap(), 50);
    assert_eq!(col.count(), 600);
    assert!(col.get("late0").is_err());
}
