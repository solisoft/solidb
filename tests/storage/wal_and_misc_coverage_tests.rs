//! The transaction WAL (writer, reader, replay, truncation, and the engine's
//! startup recovery from it), plus the small public helpers of the storage
//! crate: trace propagation, request metrics, schema validators and the
//! shared HTTP clients.

use serde_json::json;
use solidb::observability::metrics::RequestMetrics;
use solidb::observability::propagation::{
    extract_trace_context, inject_trace_context, TraceContext, TRACEPARENT_HEADER,
};
use solidb::storage::schema::{
    CollectionSchema, SchemaValidationError, SchemaValidationMode, SchemaValidator,
    ValidationResult, ValidationViolation,
};
use solidb::storage::StorageEngine;
use solidb::transaction::wal::{truncate_wal, WalEntry, WalReader, WalWriter};
use solidb::transaction::{Operation, TransactionId};
use tempfile::TempDir;

fn insert_op(coll: &str, key: &str, v: i64) -> Operation {
    Operation::Insert {
        database: "_system".into(),
        collection: coll.into(),
        key: key.into(),
        data: json!({"_key": key, "v": v}),
    }
}

// ==================== WAL ====================

#[test]
fn wal_entries_carry_their_transaction() {
    let id = TransactionId::from_u64(7);
    let entries = [
        WalEntry::Begin {
            tx_id: id,
            timestamp: 1,
        },
        WalEntry::Operation {
            tx_id: id,
            operation: insert_op("c", "k", 1),
        },
        WalEntry::Commit {
            tx_id: id,
            timestamp: 2,
        },
        WalEntry::Abort {
            tx_id: id,
            timestamp: 3,
        },
    ];
    for e in &entries {
        assert_eq!(e.tx_id(), Some(id), "{e:?}");
    }
    assert_eq!(WalEntry::Checkpoint { timestamp: 4 }.tx_id(), None);
}

#[test]
fn a_batched_writer_holds_entries_until_the_batch_fills_or_a_commit() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tx.wal");
    let w = WalWriter::with_batch_size(&path, 3).unwrap();
    assert_eq!(w.path(), path.as_path());
    let reader = WalReader::new(&path);

    let t1 = TransactionId::from_u64(100);
    w.write_begin(t1).unwrap();
    w.write_operation(t1, insert_op("c", "a", 1)).unwrap();
    assert!(
        reader.read_all().unwrap().is_empty(),
        "two of three buffered"
    );
    w.write_operation(t1, insert_op("c", "b", 2)).unwrap();
    assert_eq!(
        reader.read_all().unwrap().len(),
        3,
        "the third flushed them"
    );

    // An abort is buffered; a forced sync writes it; an empty flush is free.
    let t2 = TransactionId::from_u64(200);
    w.write_begin(t2).unwrap();
    w.write_abort(t2).unwrap();
    assert_eq!(reader.read_all().unwrap().len(), 3);
    w.force_sync().unwrap();
    assert_eq!(reader.read_all().unwrap().len(), 5);
    w.flush().unwrap();
    assert_eq!(reader.read_all().unwrap().len(), 5);

    // A commit is always synced, with whatever was buffered before it.
    w.write_operation(TransactionId::from_u64(999), insert_op("c", "orphan", 0))
        .unwrap();
    w.write_commit(t1).unwrap();
    let entries = reader.read_all().unwrap();
    assert_eq!(entries.len(), 7);
    assert!(matches!(entries.last(), Some(WalEntry::Commit { tx_id, .. }) if *tx_id == t1));

    // Replay: t1 committed with its two operations, t2 aborted, the
    // operation of a transaction never begun is ignored.
    let committed = reader.replay().unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].id, t1);
    assert_eq!(committed[0].operations.len(), 2);
    assert_eq!(committed[0].operations[1].key(), "b");

    // Truncating empties the file; the writer appends afresh after it.
    w.truncate().unwrap();
    assert!(reader.read_all().unwrap().is_empty());
    w.write_checkpoint().unwrap();
    assert!(matches!(
        reader.read_all().unwrap().as_slice(),
        [WalEntry::Checkpoint { .. }]
    ));
}

#[test]
fn the_reader_skips_blank_lines_and_reports_bad_ones() {
    let dir = TempDir::new().unwrap();
    let missing = WalReader::new(dir.path().join("none.wal"));
    assert!(missing.read_all().unwrap().is_empty());
    assert!(missing.replay().unwrap().is_empty());

    let path = dir.path().join("tx.wal");
    let line = serde_json::to_string(&WalEntry::Checkpoint { timestamp: 9 }).unwrap();
    std::fs::write(&path, format!("\n{line}\n   \n{line}\n")).unwrap();
    assert_eq!(WalReader::new(&path).read_all().unwrap().len(), 2);

    std::fs::write(&path, format!("{line}\n{{broken\n")).unwrap();
    let err = WalReader::new(&path).read_all().unwrap_err();
    assert!(
        err.to_string()
            .contains("Failed to parse WAL entry at line 1"),
        "{err}"
    );
    assert!(WalReader::new(&path).replay().is_err());

    // Not text at all.
    std::fs::write(&path, [0xff, 0xfe, b'\n']).unwrap();
    let err = WalReader::new(&path).read_all().unwrap_err();
    assert!(
        err.to_string().contains("Failed to read WAL line 0"),
        "{err}"
    );

    // A directory cannot be opened as a log.
    let err = WalWriter::new(dir.path()).err().unwrap();
    assert!(err.to_string().contains("Failed to open WAL"), "{err}");
}

#[test]
fn truncate_wal_keeps_only_what_follows_the_last_checkpoint() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tx.wal");
    let w = WalWriter::new(&path).unwrap();
    let t1 = TransactionId::from_u64(1);
    let t2 = TransactionId::from_u64(2);
    w.write_begin(t1).unwrap();
    w.write_commit(t1).unwrap();
    w.write_checkpoint().unwrap();
    w.write_begin(t2).unwrap();
    w.write_checkpoint().unwrap();
    w.write_begin(t2).unwrap();
    w.write_operation(t2, insert_op("c", "z", 3)).unwrap();
    drop(w);

    truncate_wal(&path).unwrap();
    let entries = WalReader::new(&path).read_all().unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(matches!(entries[0], WalEntry::Begin { tx_id, .. } if tx_id == t2));
    assert!(!dir.path().join("tx.wal.tmp").exists());

    // No checkpoint left: nothing to cut.
    truncate_wal(&path).unwrap();
    assert_eq!(WalReader::new(&path).read_all().unwrap().len(), 2);
    // A log that does not exist has nothing to cut either.
    truncate_wal(dir.path().join("absent.wal")).unwrap();
}

/// A log left by an older version, holding committed operations, is applied
/// at startup and then emptied.
#[test]
fn the_engine_replays_committed_wal_transactions_at_startup() {
    let dir = TempDir::new().unwrap();
    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        engine.initialize().unwrap();
        engine
            .create_collection("_system:recov".into(), None)
            .unwrap();
    }
    let wal = dir.path().join("transaction.wal");
    {
        let w = WalWriter::new(&wal).unwrap();
        let done = TransactionId::from_u64(10);
        w.write_begin(done).unwrap();
        w.write_operation(done, insert_op("recov", "r1", 1))
            .unwrap();
        w.write_operation(done, insert_op("recov", "r2", 2))
            .unwrap();
        w.write_commit(done).unwrap();
        // Never committed: not applied.
        let lost = TransactionId::from_u64(11);
        w.write_begin(lost).unwrap();
        w.write_operation(lost, insert_op("recov", "r3", 3))
            .unwrap();
        w.flush().unwrap();
    }

    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    let (recovered, log) = crate::log_capture::logged(|| engine.initialize_transactions());
    recovered.unwrap();
    assert!(
        log.contains("Recovering 1 committed transactions from WAL"),
        "{log}"
    );
    assert!(log.contains("Transaction recovery complete"), "{log}");
    let coll = engine.get_collection("recov").unwrap();
    assert_eq!(coll.get("r1").unwrap().data["v"], 1);
    assert_eq!(coll.get("r2").unwrap().data["v"], 2);
    assert!(coll.get("r3").is_err());
    assert!(
        WalReader::new(&wal).read_all().unwrap().is_empty(),
        "a fully applied log is emptied"
    );
    // Initialising again is a no-op; the manager is there.
    engine.initialize_transactions().unwrap();
    assert!(engine.transaction_manager().is_ok());
}

/// A committed transaction that cannot be applied (here: into a collection
/// that does not exist) is skipped, and the log is kept for inspection.
#[test]
fn a_wal_transaction_that_cannot_be_applied_is_skipped_and_the_log_kept() {
    let dir = TempDir::new().unwrap();
    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        engine.initialize().unwrap();
    }
    let wal = dir.path().join("transaction.wal");
    {
        let w = WalWriter::new(&wal).unwrap();
        let t = TransactionId::from_u64(20);
        w.write_begin(t).unwrap();
        w.write_operation(t, insert_op("nowhere", "x", 1)).unwrap();
        w.write_commit(t).unwrap();
        // Committed with no operations: nothing to apply.
        let empty = TransactionId::from_u64(21);
        w.write_begin(empty).unwrap();
        w.write_commit(empty).unwrap();
    }
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    // `transaction_manager` initialises on first use.
    engine.transaction_manager().unwrap();
    assert!(engine.get_collection("nowhere").is_err());
    assert_eq!(
        WalReader::new(&wal).read_all().unwrap().len(),
        5,
        "the log stays when recovery skipped something"
    );
}

/// Without a WAL file there is nothing to recover.
#[test]
fn a_fresh_engine_initialises_transactions_without_a_log() {
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    engine.initialize_transactions().unwrap();
    assert!(dir.path().join("transaction.wal").exists());
    assert!(WalReader::new(dir.path().join("transaction.wal"))
        .read_all()
        .unwrap()
        .is_empty());
}

// ==================== observability ====================

#[test]
fn trace_context_round_trips_through_a_traceparent_header() {
    let ctx = TraceContext::new(
        "4bf92f3577b34da6a3ce929d0e0e4736".into(),
        "00f067aa0ba902b7".into(),
    );
    assert_eq!(
        ctx.to_header(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );

    let req = axum::http::Request::builder().body(()).unwrap();
    assert!(extract_trace_context(&req).is_none());
    let req = inject_trace_context(req, &ctx);
    assert_eq!(
        req.headers().get(TRACEPARENT_HEADER).unwrap(),
        ctx.to_header().as_str()
    );
    let back = extract_trace_context(&req).unwrap();
    assert_eq!(
        (
            back.version.as_str(),
            back.trace_id.as_str(),
            back.span_id.as_str(),
            back.trace_flags.as_str()
        ),
        ("00", ctx.trace_id.as_str(), ctx.span_id.as_str(), "01")
    );

    // A header value that cannot be one is not injected.
    let bad = TraceContext::new("a\nb".into(), "c".into());
    let req = inject_trace_context(axum::http::Request::builder().body(()).unwrap(), &bad);
    assert!(req.headers().get(TRACEPARENT_HEADER).is_none());

    // Fewer than four parts is no context.
    assert!(TraceContext::from_header("00-abc-def").is_none());
    assert!(TraceContext::from_header("").is_none());

    // Outside any OpenTelemetry span there is no current context.
    assert!(solidb::observability::get_current_trace_context().is_none());
}

#[test]
fn request_metrics_count_requests_in_flight_and_latency() {
    let m = RequestMetrics::default();
    assert_eq!(m.get_stats(), (0, 0, 0, 0));
    m.record_request();
    m.record_request();
    assert_eq!(m.get_stats(), (2, 2, 0, 0));
    m.end_request(30);
    assert_eq!(m.get_stats(), (2, 1, 30, 1));
    // Clones share the counters.
    let c = m.clone();
    c.end_request(12);
    assert_eq!(RequestMetrics::new().get_stats(), (0, 0, 0, 0));
    assert_eq!(m.get_stats(), (2, 0, 42, 2));
}

// ==================== schema validators ====================

#[test]
fn schema_validators_by_mode() {
    let schema = json!({
        "type": "object",
        "required": ["name"],
        "properties": {"name": {"type": "string"}, "age": {"type": "integer"}}
    });
    let bad = json!({"age": "old"});
    let good = json!({"name": "x", "age": 3});

    let strict = CollectionSchema::new("s".into(), schema.clone(), SchemaValidationMode::Strict);
    assert_eq!(strict.validation_mode(), SchemaValidationMode::Strict);
    let v = SchemaValidator::new(strict).unwrap();
    assert_eq!(v.schema().name, "s");
    v.validate(&good).unwrap();
    match v.validate(&bad).unwrap_err() {
        SchemaValidationError::SchemaViolations(vs) => {
            assert_eq!(vs.len(), 2, "{vs:?}");
            assert!(vs.iter().any(|x| x.instance_path == "/age"), "{vs:?}");
        }
        other => panic!("{other:?}"),
    }

    // Lenient accepts what strict refuses (and logs it).
    let lenient = CollectionSchema::new("l".into(), schema.clone(), SchemaValidationMode::Lenient);
    let v = SchemaValidator::new(lenient).unwrap();
    let (checked, log) = crate::log_capture::logged(|| v.validate(&bad));
    checked.unwrap();
    assert!(
        log.contains("Schema validation warning (lenient mode)"),
        "{log}"
    );
    assert!(log.contains("/age"), "the warning names the path: {log}");
    assert_eq!(v.schema().validation_mode(), SchemaValidationMode::Lenient);

    // Off compiles nothing, so even an invalid schema is accepted.
    let off = CollectionSchema::new("o".into(), json!({"type": 12}), SchemaValidationMode::Off);
    assert!(!off.is_enabled());
    let v = SchemaValidator::new(off).unwrap();
    v.validate(&bad).unwrap();

    // Enabled, an invalid schema is refused at compile time.
    let broken = CollectionSchema::new(
        "b".into(),
        json!({"type": 12}),
        SchemaValidationMode::Strict,
    );
    let err = SchemaValidator::new(broken).err().unwrap();
    assert!(err.to_string().starts_with("Invalid JSON Schema"), "{err}");
}

#[test]
fn validation_results_say_whether_they_passed() {
    let ok = ValidationResult::valid();
    assert!(ok.is_valid && ok.violations.is_empty());
    let v = ValidationViolation {
        instance_path: "/a".into(),
        schema_path: "/properties/a/type".into(),
        error: "wrong".into(),
    };
    let bad = ValidationResult::invalid(vec![v.clone()]);
    assert!(!bad.is_valid);
    assert_eq!(bad.violations[0].instance_path, "/a");
    assert_eq!(
        SchemaValidationError::SchemaViolations(vec![v]).to_string(),
        "Schema validation failed with violations"
    );
}

// ==================== shared HTTP clients ====================

#[tokio::test]
async fn the_shared_http_clients_are_usable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    let url = format!("http://{addr}/");
    let a = solidb::storage::http_client::get_http_client_arc();
    let b = solidb::storage::http_client::get_http_client();
    for c in [a, b] {
        let body = c.get(&url).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "ok");
    }
    let blocking = tokio::task::spawn_blocking(move || {
        solidb::storage::http_client::get_blocking_http_client()
            .get(&url)
            .send()
            .unwrap()
            .text()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(blocking, "ok");
}

// ==================== per-thread counters ====================

struct Hits(std::sync::atomic::AtomicU64);

impl solidb::observability::per_thread::Slot for Hits {
    fn retire_into(&self, retired: &Self) {
        use std::sync::atomic::Ordering::Relaxed;
        retired.0.fetch_add(self.0.load(Relaxed), Relaxed);
    }
}

static HITS: solidb::observability::per_thread::PerThread<Hits> =
    solidb::observability::per_thread::PerThread::new(Hits(std::sync::atomic::AtomicU64::new(0)));

/// Live slots and the totals of exited threads both count, and a thread
/// that exits leaves its count behind rather than taking it with it.
#[test]
fn per_thread_counters_sum_live_and_retired_slots() {
    use std::sync::atomic::Ordering::Relaxed;
    let total = || {
        let (mut sum, mut slots) = (0, 0);
        HITS.for_each(|h| {
            sum += h.0.load(Relaxed);
            slots += 1;
        });
        (sum, slots)
    };
    let mine = HITS.register(Hits(std::sync::atomic::AtomicU64::new(0)));
    mine.0.fetch_add(5, Relaxed);
    assert_eq!(total(), (5, 2), "the retired totals and one live slot");

    std::thread::spawn(|| {
        let r = HITS.register(Hits(std::sync::atomic::AtomicU64::new(0)));
        r.0.fetch_add(7, Relaxed);
        assert_eq!(total_of(&HITS), 12);
    })
    .join()
    .unwrap();
    assert_eq!(total(), (12, 2), "the exited thread's slot was folded in");
    drop(mine);
    assert_eq!(total(), (12, 1));
}

fn total_of(p: &solidb::observability::per_thread::PerThread<Hits>) -> u64 {
    let mut sum = 0;
    p.for_each(|h| sum += h.0.load(std::sync::atomic::Ordering::Relaxed));
    sum
}

#[test]
fn wiping_a_missing_column_family_is_an_error() {
    let dir = TempDir::new().unwrap();
    let kv = solidb::storage::kv::open(dir.path(), &[]).unwrap();
    let err = solidb::storage::cf_ops::wipe_cf(&kv, "no:such").unwrap_err();
    assert!(
        err.to_string().contains("column family 'no:such' missing"),
        "{err}"
    );
    // An empty column family wipes to nothing, without error.
    kv.create_cf("x:empty").unwrap();
    solidb::storage::cf_ops::wipe_cf(&kv, "x:empty").unwrap();
}
