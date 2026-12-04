//! Counter fields and the replication log, in one place.
//!
//! Declaring a counter, setting its next number, handing it to another
//! node and dropping it are done here on every transport, and logged as
//! what a peer applies ([`apply`]). The numbers themselves travel in the
//! documents: a peer does not count, it stores what the numbering node
//! gave. What it keeps of the counter is the last record it was sent,
//! which is exact when the numbering node hands the counter over
//! ([`move_to`]), since that node stops numbering in the same write.

use serde_json::json;

use super::log::{LogEntry, SyncLog};
use super::protocol::Operation;
use crate::error::{DbError, DbResult};
use crate::storage::collection::counters::CounterSpec;
use crate::storage::counters::CounterRecord;
use crate::storage::Collection;

fn log_record(log: Option<&SyncLog>, database: &str, collection: &str, record: &CounterRecord) {
    if let Some(log) = log {
        let _ = log.append(LogEntry::new_op(
            database,
            collection,
            Operation::PutCounter,
            record.def.field.as_str(),
            serde_json::to_vec(record).ok(),
        ));
    }
}

/// Declare a counter on `collection`.
pub fn declare(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    spec: CounterSpec,
) -> DbResult<CounterRecord> {
    let record = collection.add_counter(spec)?;
    log_record(log, database, name, &record);
    Ok(record)
}

/// Make `next` the counter's next number.
pub fn set_next(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    field: &str,
    next: u64,
) -> DbResult<CounterRecord> {
    let record = collection.set_counter_next(field, next)?;
    log_record(log, database, name, &record);
    Ok(record)
}

/// Hand the numbering to `node`.
pub fn move_to(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    field: &str,
    node: Option<String>,
) -> DbResult<CounterRecord> {
    let record = collection.move_counter(field, node)?;
    log_record(log, database, name, &record);
    Ok(record)
}

/// Take the numbering for this node, without the node that numbers.
pub fn take_over(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    field: &str,
) -> DbResult<CounterRecord> {
    let record = collection.take_over_counter(field)?;
    log_record(log, database, name, &record);
    Ok(record)
}

/// Drop the counter on `field`.
pub fn drop(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    field: &str,
) -> DbResult<()> {
    let epoch = collection.drop_counter(field)?;
    if let Some(log) = log {
        let _ = log.append(LogEntry::new_op(
            database,
            name,
            Operation::DropCounter,
            field,
            serde_json::to_vec(&json!({ "epoch": epoch })).ok(),
        ));
    }
    Ok(())
}

/// Apply a peer's `PutCounter` or `DropCounter` to `collection`. Takes any
/// entry twice, and in any order: the later change of a counter wins.
pub fn apply(
    collection: &Collection,
    operation: Operation,
    field: &str,
    data: Option<&[u8]>,
) -> DbResult<()> {
    let data = data.unwrap_or_default();
    match operation {
        Operation::PutCounter => {
            let record: CounterRecord = serde_json::from_slice(data)
                .map_err(|e| DbError::BadRequest(format!("Invalid counter: {}", e)))?;
            collection.apply_counter(&record)
        }
        Operation::DropCounter => {
            let epoch = serde_json::from_slice::<serde_json::Value>(data)
                .ok()
                .and_then(|v| v.get("epoch").and_then(serde_json::Value::as_u64))
                .unwrap_or(u64::MAX);
            collection.apply_counter_drop(field, epoch)
        }
        _ => Ok(()),
    }
}

/// The counters of `collection` as a full sync sends them.
pub fn full_sync_records(collection: &Collection) -> Vec<Vec<u8>> {
    collection
        .counter_records()
        .unwrap_or_default()
        .iter()
        .filter_map(|record| serde_json::to_vec(record).ok())
        .collect()
}

/// Store the counters a full sync sent.
pub fn apply_full_sync(collection: &Collection, records: &[Vec<u8>]) {
    for record in records {
        match serde_json::from_slice::<CounterRecord>(record) {
            Ok(record) => {
                if let Err(e) = collection.apply_counter(&record) {
                    tracing::warn!(
                        "Full sync: counter '{}' not stored: {}",
                        record.def.field,
                        e
                    );
                }
            }
            Err(e) => tracing::warn!("Full sync: unreadable counter: {}", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageEngine;
    use tempfile::TempDir;

    struct Setup {
        _engine: StorageEngine,
        invoices: Collection,
        copy: Collection,
        log: SyncLog,
        _tmp: TempDir,
    }

    fn setup() -> Setup {
        let tmp = TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("app".to_string()).unwrap();
        let db = engine.get_database("app").unwrap();
        db.create_collection("invoices".to_string(), None).unwrap();
        db.create_collection("copy".to_string(), None).unwrap();
        engine.initialize_transactions().unwrap();
        let log = SyncLog::new("n1".to_string(), tmp.path().to_str().unwrap(), 100).unwrap();
        Setup {
            invoices: db.get_collection("invoices").unwrap(),
            copy: db.get_collection("copy").unwrap(),
            _engine: engine,
            log,
            _tmp: tmp,
        }
    }

    fn spec() -> CounterSpec {
        serde_json::from_value(json!({"field": "number"})).unwrap()
    }

    fn fields(c: &Collection) -> Vec<String> {
        c.counter_records()
            .unwrap()
            .into_iter()
            .map(|r| r.def.field)
            .collect()
    }

    /// What is logged here, a peer applies: the counter appears there, and
    /// goes when it is dropped.
    #[test]
    fn a_declared_then_dropped_counter_reaches_a_peer_through_the_log() {
        let s = setup();
        declare(&s.invoices, Some(&s.log), "app", "invoices", spec()).unwrap();
        let entries = s.log.get_entries_after(0, 10);
        assert_eq!(entries.len(), 1);
        let put = &entries[0];
        assert_eq!(
            (
                put.operation,
                put.database.as_str(),
                put.collection.as_str()
            ),
            (Operation::PutCounter, "app", "invoices")
        );
        assert_eq!(put.key, "number");
        apply(&s.copy, put.operation, &put.key, put.data.as_deref()).unwrap();
        assert_eq!(fields(&s.copy), vec!["number".to_string()]);

        drop(&s.invoices, Some(&s.log), "app", "invoices", "number").unwrap();
        let entries = s.log.get_entries_after(1, 10);
        let gone = &entries[0];
        assert_eq!(gone.operation, Operation::DropCounter);
        apply(&s.copy, gone.operation, &gone.key, gone.data.as_deref()).unwrap();
        assert!(fields(&s.copy).is_empty());
    }

    #[test]
    fn a_full_sync_carries_every_counter() {
        let s = setup();
        assert!(full_sync_records(&s.invoices).is_empty());
        declare(&s.invoices, None, "app", "invoices", spec()).unwrap();
        let records = full_sync_records(&s.invoices);
        assert_eq!(records.len(), 1);
        let record: CounterRecord = serde_json::from_slice(&records[0]).unwrap();
        assert_eq!(record.def.field, "number");

        apply_full_sync(&s.copy, &records);
        assert_eq!(fields(&s.copy), vec!["number".to_string()]);
    }
}
