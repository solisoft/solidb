//! Conflict detection and storage for offline-sync pushes.
//!
//! Documents carry no version vector, so the server keeps a small side record
//! per document it has synced (`_sync_versions`): the sync-log sequence and
//! `_rev` of the last write it made, and the device that made it.
//!
//! A pulled change arrives with a vector `{server_node: log_sequence}`, so a
//! client's vector says how far into this node's log it has seen. A pushed
//! change therefore conflicts when the document changed **after** the client's
//! last-seen sequence:
//!
//! * by another device's sync write (`seen < recorded sequence`), or
//! * by an ordinary write (the document's `_rev` no longer matches the
//!   record), unless the client has since pulled it (`seen > recorded
//!   sequence`).
//!
//! A device never conflicts with its own earlier push, and a change without a
//! vector, or for a document the server has never synced, keeps the old
//! last-write-wins behaviour. A conflicting change is *not* applied: it is
//! stored in `_sync_conflicts` until it is resolved.

use crate::error::{DbError, DbResult};
use crate::storage::{Collection, Database};
use crate::sync::session::{ChangeOperation, SyncChange};
use crate::sync::version_vector::{ConflictInfo, VersionVector};
use serde_json::{json, Value};

pub const VERSIONS_COLLECTION: &str = "_sync_versions";
pub const CONFLICTS_COLLECTION: &str = "_sync_conflicts";

/// What the server knows about the last sync write to one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRecord {
    /// Sync-log sequence assigned to that write (0 if the log was off).
    pub seq: u64,
    /// The document's `_rev` right after it.
    pub rev: String,
    /// The device that made it.
    pub device: String,
}

fn ensure(db: &Database, name: &str) -> DbResult<Collection> {
    match db.system_collection(name) {
        Ok(c) => Ok(c),
        Err(DbError::CollectionNotFound(_)) => {
            match db.create_collection(name.to_string(), None) {
                Ok(_) | Err(DbError::CollectionAlreadyExists(_)) => {}
                Err(e) => return Err(e),
            }
            db.system_collection(name)
        }
        Err(e) => Err(e),
    }
}

fn record_key(collection: &str, key: &str) -> String {
    format!("{}/{}", collection, key)
}

pub fn get_record(db: &Database, collection: &str, key: &str) -> Option<SyncRecord> {
    let versions = db.system_collection(VERSIONS_COLLECTION).ok()?;
    let doc = versions.get(&record_key(collection, key)).ok()?.to_value();
    Some(SyncRecord {
        seq: doc.get("seq")?.as_u64()?,
        rev: doc.get("rev")?.as_str()?.to_string(),
        device: doc.get("device")?.as_str()?.to_string(),
    })
}

/// Remember the write the server just made for `change`. A delete forgets the
/// document.
pub fn record_write(db: &Database, change: &SyncChange, seq: u64, device: &str) -> DbResult<()> {
    let versions = ensure(db, VERSIONS_COLLECTION)?;
    let id = record_key(&change.collection, &change.document_key);
    if change.operation == ChangeOperation::Delete {
        return match versions.delete(&id) {
            Ok(()) | Err(DbError::DocumentNotFound(_)) => Ok(()),
            Err(e) => Err(e),
        };
    }
    let rev = db
        .get_collection(&change.collection)?
        .get(&change.document_key)?
        .revision()
        .to_string();
    versions.insert_or_replace(json!({
        "_key": id,
        "seq": seq,
        "rev": rev,
        "device": device,
    }))?;
    Ok(())
}

/// Is `change` a concurrent edit? `None` means apply it.
pub fn detect(
    db: &Database,
    server_node: &str,
    device: &str,
    change: &SyncChange,
) -> DbResult<Option<ConflictInfo>> {
    if change.vector.is_empty() {
        return Ok(None);
    }
    let Some(rec) = get_record(db, &change.collection, &change.document_key) else {
        return Ok(None);
    };
    let current = match db
        .get_collection(&change.collection)
        .and_then(|c| c.get(&change.document_key))
    {
        Ok(doc) => Some(doc),
        Err(DbError::DocumentNotFound(_)) | Err(DbError::CollectionNotFound(_)) => None,
        Err(e) => return Err(e),
    };
    // Deleting what is already gone is the end state the client wants.
    if current.is_none() && change.operation == ChangeOperation::Delete {
        return Ok(None);
    }

    let rev_changed = current.as_ref().is_none_or(|d| d.revision() != rec.rev);
    let seen = change.vector.get(server_node);
    let conflict = if rev_changed {
        seen <= rec.seq
    } else if rec.device == device {
        false
    } else {
        seen < rec.seq
    };
    if !conflict {
        return Ok(None);
    }

    Ok(Some(ConflictInfo {
        document_key: change.document_key.clone(),
        collection: change.collection.clone(),
        local_vector: VersionVector::with_node(server_node, rec.seq),
        remote_vector: change.vector.clone(),
        local_data: current.map(|d| d.to_value()),
        remote_data: change.document_data.clone(),
        detected_at: chrono::Utc::now().timestamp_millis() as u64,
    }))
}

/// Keep a conflicting change until it is resolved. Returns the stored row
/// (its `_key` is the conflict id).
pub fn store_conflict(
    db: &Database,
    session_id: &str,
    user: &str,
    device: &str,
    change: &SyncChange,
    info: &ConflictInfo,
) -> DbResult<Value> {
    let conflicts = ensure(db, CONFLICTS_COLLECTION)?;
    let id = uuid::Uuid::now_v7().to_string();
    let row = json!({
        "_key": id,
        "session_id": session_id,
        "user": user,
        "device": device,
        "database": change.database,
        "collection": change.collection,
        "document_key": change.document_key,
        "change": serde_json::to_value(change)
            .map_err(|e| DbError::InternalError(e.to_string()))?,
        "local_vector": info.local_vector,
        "remote_vector": info.remote_vector,
        "local_data": info.local_data,
        "remote_data": info.remote_data,
        "detected_at": info.detected_at,
    });
    conflicts.insert(row.clone())?;
    Ok(row)
}

/// A stored conflict as a client sees it: the internals (`change`, session,
/// user) are dropped, and the server's copy of the document is shown only to a
/// caller who could read it anyway — pushing needs Write, not Read.
pub fn client_view(row: &Value, can_read: bool) -> Value {
    let field = |name: &str| row.get(name).cloned().unwrap_or(Value::Null);
    json!({
        "id": field("_key"),
        "database": field("database"),
        "collection": field("collection"),
        "document_key": field("document_key"),
        "operation": row.pointer("/change/operation").cloned().unwrap_or(Value::Null),
        "local_vector": field("local_vector"),
        "remote_vector": field("remote_vector"),
        "local_data": if can_read { field("local_data") } else { Value::Null },
        "remote_data": field("remote_data"),
        "detected_at": field("detected_at"),
    })
}

/// Open conflicts of one session in one database, oldest first.
pub fn open_conflicts(db: &Database, session_id: &str) -> Vec<Value> {
    let Ok(conflicts) = db.system_collection(CONFLICTS_COLLECTION) else {
        return Vec::new();
    };
    let mut rows: Vec<Value> = conflicts
        .scan_values(None)
        .into_iter()
        .filter(|r| r.get("session_id").and_then(Value::as_str) == Some(session_id))
        .collect();
    rows.sort_by_key(|r| r.get("detected_at").and_then(Value::as_u64).unwrap_or(0));
    rows
}

pub fn remove_conflict(db: &Database, id: &str) -> DbResult<()> {
    let conflicts = db.system_collection(CONFLICTS_COLLECTION)?;
    match conflicts.delete(id) {
        Ok(()) | Err(DbError::DocumentNotFound(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageEngine;
    use tempfile::TempDir;

    const NODE: &str = "server";

    fn app() -> (StorageEngine, Database, TempDir) {
        let tmp = TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("app".to_string()).unwrap();
        let db = engine.get_database("app").unwrap();
        db.create_collection("notes".to_string(), None).unwrap();
        (engine, db, tmp)
    }

    /// A change to `notes/key` from a client that has seen this node's log
    /// up to `seen` (no vector at all when `None`).
    fn change(key: &str, operation: ChangeOperation, seen: Option<u64>) -> SyncChange {
        SyncChange {
            database: "app".to_string(),
            collection: "notes".to_string(),
            document_key: key.to_string(),
            operation,
            document_data: Some(json!({"_key": key, "text": "client"})),
            parent_vectors: Vec::new(),
            vector: seen
                .map(|s| VersionVector::with_node(NODE, s))
                .unwrap_or_default(),
            timestamp: 0,
            is_delta: false,
            delta_patch: None,
        }
    }

    /// `key` stored, and recorded as synced by `device` at log sequence
    /// `seq`.
    fn synced(db: &Database, key: &str, seq: u64, device: &str) {
        db.get_collection("notes")
            .unwrap()
            .insert(json!({"_key": key, "text": "server"}))
            .unwrap();
        record_write(db, &change(key, ChangeOperation::Insert, None), seq, device).unwrap();
    }

    fn conflicts(db: &Database, device: &str, change: &SyncChange) -> bool {
        detect(db, NODE, device, change).unwrap().is_some()
    }

    #[test]
    fn a_write_is_recorded_per_document_and_a_delete_forgets_it() {
        let (_e, db, _t) = app();
        assert_eq!(get_record(&db, "notes", "a"), None);
        synced(&db, "a", 1, "phone");
        synced(&db, "b", 2, "laptop");
        let rev = db.get_collection("notes").unwrap().get("a").unwrap();
        assert_eq!(
            get_record(&db, "notes", "a"),
            Some(SyncRecord {
                seq: 1,
                rev: rev.revision().to_string(),
                device: "phone".to_string(),
            })
        );
        assert_eq!(get_record(&db, "notes", "b").unwrap().seq, 2);
        assert_eq!(get_record(&db, "other", "a"), None);
        // Stored under `collection/key`.
        let versions = db.system_collection(VERSIONS_COLLECTION).unwrap();
        assert!(versions.get("notes/a").is_ok());

        record_write(&db, &change("a", ChangeOperation::Delete, None), 3, "phone").unwrap();
        assert_eq!(get_record(&db, "notes", "a"), None);
        assert_eq!(get_record(&db, "notes", "b").unwrap().seq, 2);
    }

    /// The document is as the last sync left it: only another device's
    /// sync write the client had not seen conflicts.
    #[test]
    fn an_unchanged_document_conflicts_only_with_an_unseen_sync_write() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "laptop");
        let update = |seen| change("a", ChangeOperation::Update, Some(seen));
        assert!(conflicts(&db, "phone", &update(4)));
        assert!(!conflicts(&db, "phone", &update(5)));
        assert!(!conflicts(&db, "phone", &update(6)));
        // A device never conflicts with its own push.
        assert!(!conflicts(&db, "laptop", &update(4)));
    }

    /// Written since outside sync: a conflict unless the client has pulled
    /// past the last sync write.
    #[test]
    fn a_document_written_since_conflicts_unless_pulled() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "phone");
        db.get_collection("notes")
            .unwrap()
            .update("a", json!({"text": "web"}))
            .unwrap();
        let update = |seen| change("a", ChangeOperation::Update, Some(seen));
        assert!(conflicts(&db, "phone", &update(4)));
        assert!(conflicts(&db, "phone", &update(5)));
        assert!(!conflicts(&db, "phone", &update(6)));
    }

    #[test]
    fn a_document_deleted_since_conflicts_with_an_update_not_a_delete() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "phone");
        db.get_collection("notes").unwrap().delete("a").unwrap();
        assert!(conflicts(
            &db,
            "phone",
            &change("a", ChangeOperation::Update, Some(5))
        ));
        assert!(!conflicts(
            &db,
            "phone",
            &change("a", ChangeOperation::Delete, Some(5))
        ));
    }

    #[test]
    fn a_delete_of_a_changed_document_conflicts() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "laptop");
        let info = detect(
            &db,
            NODE,
            "phone",
            &change("a", ChangeOperation::Delete, Some(4)),
        )
        .unwrap()
        .expect("a conflict");
        assert_eq!(info.document_key, "a");
        assert_eq!(info.local_vector, VersionVector::with_node(NODE, 5));
        assert_eq!(info.local_data.unwrap()["text"], "server");
    }

    #[test]
    fn without_a_vector_or_a_record_the_last_write_wins() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "laptop");
        assert!(!conflicts(
            &db,
            "phone",
            &change("a", ChangeOperation::Update, None)
        ));
        assert!(!conflicts(
            &db,
            "phone",
            &change("never-synced", ChangeOperation::Update, Some(0))
        ));
    }

    #[test]
    fn open_conflicts_are_a_sessions_own_oldest_first() {
        let (_e, db, _t) = app();
        synced(&db, "a", 5, "laptop");
        let push = change("a", ChangeOperation::Update, Some(1));
        let mut info = detect(&db, NODE, "phone", &push).unwrap().unwrap();
        for (session, at) in [("s1", 30), ("s2", 10), ("s1", 20)] {
            info.detected_at = at;
            store_conflict(&db, session, "ana", "phone", &push, &info).unwrap();
        }
        let at: Vec<u64> = open_conflicts(&db, "s1")
            .iter()
            .map(|r| r["detected_at"].as_u64().unwrap())
            .collect();
        assert_eq!(at, vec![20, 30]);
        assert_eq!(open_conflicts(&db, "s2").len(), 1);
        assert!(open_conflicts(&db, "s3").is_empty());

        let id = open_conflicts(&db, "s2")[0]["_key"]
            .as_str()
            .unwrap()
            .to_string();
        remove_conflict(&db, &id).unwrap();
        assert!(open_conflicts(&db, "s2").is_empty());
    }

    /// A client sees no internals, and the server's copy only when it may
    /// read it.
    #[test]
    fn the_client_view_hides_internals_and_unreadable_data() {
        let row = json!({
            "_key": "c1",
            "session_id": "s1",
            "user": "ana",
            "device": "phone",
            "database": "app",
            "collection": "notes",
            "document_key": "a",
            "change": {"operation": "Update"},
            "local_vector": {"versions": {}},
            "remote_vector": {"versions": {}},
            "local_data": {"text": "server"},
            "remote_data": {"text": "client"},
            "detected_at": 7,
        });
        let view = client_view(&row, true);
        assert_eq!(
            view,
            json!({
                "id": "c1",
                "database": "app",
                "collection": "notes",
                "document_key": "a",
                "operation": "Update",
                "local_vector": {"versions": {}},
                "remote_vector": {"versions": {}},
                "local_data": {"text": "server"},
                "remote_data": {"text": "client"},
                "detected_at": 7,
            })
        );
        assert_eq!(client_view(&row, false)["local_data"], Value::Null);
        assert_eq!(client_view(&row, false)["remote_data"]["text"], "client");
    }
}
