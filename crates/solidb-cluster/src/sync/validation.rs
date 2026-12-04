//! What a collection asks of its documents, set on this node and logged
//! for the others: its field rules (`storage::field_rules`) and its JSON
//! schema; and whether it keeps document history (`set_versioning`). Every transport sets them through here, so that none forgets
//! the log. A peer applies them with `Collection::apply_field_rules` and
//! `Collection::apply_schema`.

use std::sync::Arc;

use super::log::{LogEntry, SyncLog};
use super::protocol::Operation;
use crate::error::DbResult;
use crate::storage::field_rules::FieldRule;
use crate::storage::schema::CollectionSchema;
use crate::storage::Collection;

fn append(
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    operation: Operation,
    data: Option<Vec<u8>>,
) {
    if let Some(log) = log {
        let _ = log.append(LogEntry::new_op(database, name, operation, "", data));
    }
}

/// Declare `collection`'s field rules, in place of those it had; an empty
/// list removes them. Returns the rules as stored.
pub fn set_field_rules(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    rules: Vec<FieldRule>,
) -> DbResult<Arc<Vec<FieldRule>>> {
    collection.set_field_rules(rules)?;
    let stored = collection.field_rules();
    append(
        log,
        database,
        name,
        Operation::SetFieldRules,
        serde_json::to_vec(stored.as_ref()).ok(),
    );
    Ok(stored)
}

/// Log the schema `collection` holds, for one set where nothing logged it:
/// a collection created with a schema, after its creation is logged.
pub fn log_schema(collection: &Collection, log: Option<&SyncLog>, database: &str, name: &str) {
    if let Some(schema) = collection.get_json_schema() {
        append(
            log,
            database,
            name,
            Operation::SetSchema,
            serde_json::to_vec(&schema).ok(),
        );
    }
}

/// Set `collection`'s JSON schema, or remove it.
pub fn set_schema(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    schema: Option<CollectionSchema>,
) -> DbResult<()> {
    let logged = schema.as_ref().and_then(|s| serde_json::to_vec(s).ok());
    match schema {
        Some(schema) => collection.set_json_schema(schema)?,
        None => collection.remove_json_schema()?,
    }
    append(log, database, name, Operation::SetSchema, logged);
    Ok(())
}

/// Turn `collection`'s document versioning on or off, and log it for the
/// other nodes (card #998): a replica that kept no history answered
/// `AS OF` differently from the node that did.
pub fn set_versioning(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    enabled: bool,
) -> DbResult<()> {
    if enabled {
        collection.enable_versioning()?;
    } else {
        collection.disable_versioning()?;
    }
    append(
        log,
        database,
        name,
        Operation::SetVersioning,
        serde_json::to_vec(&serde_json::json!({ "enabled": enabled })).ok(),
    );
    Ok(())
}

/// Name an instant of `collection` (now when `micros` is `None`) and log
/// it for the other nodes (card #1001). Returns the instant, in epoch
/// microseconds.
pub fn set_version_tag(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    tag: &str,
    micros: Option<u64>,
) -> DbResult<u64> {
    let ts = collection.create_version_tag(tag, micros)?;
    append(
        log,
        database,
        name,
        Operation::SetVersionTag,
        serde_json::to_vec(&serde_json::json!({ "name": tag.trim(), "micros": ts })).ok(),
    );
    Ok(ts)
}

/// Remove a named instant of `collection`, and log it. `false` when there
/// was none (nothing is logged).
pub fn delete_version_tag(
    collection: &Collection,
    log: Option<&SyncLog>,
    database: &str,
    name: &str,
    tag: &str,
) -> DbResult<bool> {
    let removed = collection.delete_version_tag(tag)?;
    if removed {
        append(
            log,
            database,
            name,
            Operation::SetVersionTag,
            serde_json::to_vec(&serde_json::json!({ "name": tag, "deleted": true })).ok(),
        );
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::schema::SchemaValidationMode;
    use crate::storage::StorageEngine;
    use serde_json::json;
    use tempfile::TempDir;

    fn setup() -> (StorageEngine, Collection, SyncLog, TempDir) {
        let tmp = TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("app".to_string()).unwrap();
        let db = engine.get_database("app").unwrap();
        db.create_collection("people".to_string(), None).unwrap();
        let people = db.get_collection("people").unwrap();
        let log = SyncLog::new("n1".to_string(), tmp.path().to_str().unwrap(), 100).unwrap();
        (engine, people, log, tmp)
    }

    #[test]
    fn field_rules_are_logged_as_stored() {
        let (_e, people, log, _t) = setup();
        let rules: Vec<FieldRule> =
            serde_json::from_value(json!([{"field": "name", "required": true}])).unwrap();
        let stored = set_field_rules(&people, Some(&log), "app", "people", rules).unwrap();
        let entries = log.get_entries_after(0, 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, Operation::SetFieldRules);
        assert_eq!(
            (entries[0].database.as_str(), entries[0].collection.as_str()),
            ("app", "people")
        );
        assert_eq!(
            entries[0].data.as_deref(),
            Some(serde_json::to_vec(stored.as_ref()).unwrap().as_slice())
        );
    }

    /// A collection's schema is logged when it has one, and nothing is
    /// logged when it has none.
    #[test]
    fn log_schema_logs_the_schema_held() {
        let (_e, people, log, _t) = setup();
        log_schema(&people, Some(&log), "app", "people");
        assert!(log.get_entries_after(0, 10).is_empty());

        let schema = CollectionSchema::new(
            "people".to_string(),
            json!({"type": "object", "required": ["name"]}),
            SchemaValidationMode::Strict,
        );
        people.set_json_schema(schema).unwrap();
        log_schema(&people, Some(&log), "app", "people");
        let entries = log.get_entries_after(0, 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, Operation::SetSchema);
        let logged: CollectionSchema =
            serde_json::from_slice(entries[0].data.as_deref().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&logged).unwrap(),
            serde_json::to_value(people.get_json_schema().unwrap()).unwrap()
        );
    }
}
