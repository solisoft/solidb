//! Columnar collections and the replication log, in one place.
//!
//! Creating, dropping and filling a columnar collection used to be logged
//! by whichever handler remembered to: the HTTP insert did, the HTTP create
//! and drop did not, and the driver logged nothing. A peer therefore never
//! had the collection, and every insert it received failed to load it.
//!
//! Every transport goes through [`create`], [`drop`], [`insert`],
//! [`delete_rows`], [`delete_where`] and [`truncate`], which
//! do the work on this node and append what a peer needs; the replication
//! worker applies those entries with [`apply_create`], [`apply_insert`],
//! [`apply_drop`], [`apply_create_index`] and [`apply_drop_index`]. A full
//! sync sends a collection whole (the second half of this file).

use serde_json::Value;

use super::log::{LogEntry, SyncLog};
use super::protocol::Operation;
use crate::error::{DbError, DbResult};
use crate::storage::collection::{ChangeEvent, ChangeType};
use crate::storage::columnar::{ColumnDef, ColumnarCollection, ColumnarIndexType, CompressionType};
use crate::storage::Database;

/// Rows appended to the log in one batch: bounds what one insert holds
/// encoded in memory beside its rows.
const LOG_BATCH: usize = 4096;

/// The document collection whose keyspace holds a columnar collection.
fn backing(name: &str) -> String {
    format!("_columnar_{}", name)
}

/// What a peer needs to create the collection: the payload of a
/// `ColumnarCreateCollection`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Definition {
    columns: Vec<ColumnDef>,
    #[serde(default)]
    compression: CompressionType,
    /// How long rows are kept; an older node neither sends nor reads it.
    #[serde(default)]
    retention_secs: Option<u64>,
    /// How a sharded collection is split (card #899), so that every node
    /// knows where its shards are.
    #[serde(default)]
    sharding: Option<crate::storage::columnar::ColumnarShards>,
}

/// The payload of a `ColumnarSetRetention`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Retention {
    seconds: Option<u64>,
}

/// The log, if it takes entries (a deferred or disabled one does not, and
/// nothing should be encoded for it).
fn writing(log: Option<&SyncLog>) -> Option<&SyncLog> {
    log.filter(|l| l.is_active())
}

/// The log, if it takes the writes of the columnar collection `name`: a
/// branch's are not replicated (card #981), its peers have no branch.
fn writing_for<'a>(log: Option<&'a SyncLog>, db: &Database, name: &str) -> Option<&'a SyncLog> {
    let log = writing(log)?;
    match ColumnarCollection::load(name.to_string(), &db.name, db.db_arc()) {
        Ok(col) if col.is_branch() => None,
        _ => Some(log),
    }
}

/// Create a branch of the columnar collection `parent`, starting from its
/// tag `from`, or from a tag taken now for it. Local to this node: not
/// logged, and its writes are not either.
pub fn create_branch(
    db: &Database,
    parent: &str,
    branch: &str,
    from: Option<&str>,
) -> DbResult<ColumnarCollection> {
    refuse_if_sharded(db, parent, "a branch")?;
    let source = ColumnarCollection::load(parent.to_string(), &db.name, db.db_arc())?;
    if source.is_branch() {
        return Err(DbError::OperationNotSupported(format!(
            "'{parent}' is a branch: a branch starts from a collection that is not one"
        )));
    }
    if db.get_collection(branch).is_ok() {
        return Err(DbError::CollectionAlreadyExists(branch.to_string()));
    }
    let (tag, implicit) = match from {
        Some(tag) => (tag.to_string(), false),
        None => (source.take_branch_tag(branch)?, true),
    };
    let made = (|| {
        let (columns, compression, rows) = source.tag_start(&tag)?;
        let col = create(db, None, branch, columns, compression)?;
        col.attach_to(
            &source,
            crate::storage::columnar::BranchOf {
                collection: parent.to_string(),
                tag: tag.clone(),
                implicit,
            },
            rows,
        )?;
        ColumnarCollection::load(branch.to_string(), &db.name, db.db_arc())
    })();
    if made.is_err() && implicit {
        let _ = source.drop_tag(&tag);
    }
    made
}

/// Create the collection that stands for a sharded columnar collection
/// (card #899) and log it, with how it is split, for the peers. It holds no
/// rows: its shards are created by `sharding::columnar::create`.
pub fn create_sharded(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    columns: Vec<ColumnDef>,
    compression: CompressionType,
    sharding: crate::storage::columnar::ColumnarShards,
) -> DbResult<ColumnarCollection> {
    let col = create(db, None, name, columns.clone(), compression.clone())?;
    col.set_sharding(sharding.clone())?;
    if let Some(log) = writing(log) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarCreateCollection,
            "",
            serde_json::to_vec(&Definition {
                columns,
                compression,
                retention_secs: None,
                sharding: Some(sharding),
            })
            .ok(),
        ));
    }
    ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())
}

/// A write this version does not route to the shards of a sharded
/// collection is refused on it (card #899): it would change the empty
/// collection that stands for them.
pub fn refuse_if_sharded(db: &Database, name: &str, what: &str) -> DbResult<()> {
    let sharded = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())
        .is_ok_and(|col| col.sharding().is_some());
    if sharded {
        return Err(DbError::OperationNotSupported(format!(
            "'{name}' is sharded: {what} is not supported on it yet (inserts and SDBQL reads are)"
        )));
    }
    Ok(())
}

/// Create a columnar collection on this node and log it for the peers.
pub fn create(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    columns: Vec<ColumnDef>,
    compression: CompressionType,
) -> DbResult<ColumnarCollection> {
    // One name, one collection (see `Database::create_collection`).
    if db.get_collection(name).is_ok() {
        return Err(DbError::CollectionAlreadyExists(name.to_string()));
    }
    db.create_collection(backing(name), None)?;
    let col = ColumnarCollection::new(
        name.to_string(),
        &db.name,
        db.db_arc(),
        columns.clone(),
        compression.clone(),
    )?;
    if let Some(log) = writing(log) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarCreateCollection,
            "",
            serde_json::to_vec(&Definition {
                columns,
                compression,
                retention_secs: None,
                sharding: None,
            })
            .ok(),
        ));
    }
    Ok(col)
}

/// Create a local physical columnar shard with `recovering = true` persisted
/// in its initial metadata write (not logged).
pub fn create_recovering(
    db: &Database,
    name: &str,
    columns: Vec<ColumnDef>,
    compression: CompressionType,
) -> DbResult<ColumnarCollection> {
    if db.get_collection(name).is_ok() {
        return Err(DbError::CollectionAlreadyExists(name.to_string()));
    }
    db.create_collection(backing(name), None)?;
    ColumnarCollection::new_with_recovering(
        name.to_string(),
        &db.name,
        db.db_arc(),
        columns,
        compression,
        true,
    )
}

/// Drop a columnar collection on this node and log it for the peers. A
/// collection with branches is not dropped; a branch is, and its parent
/// forgets it.
pub fn drop(db: &Database, log: Option<&SyncLog>, name: &str) -> DbResult<()> {
    let loaded = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc()).ok();
    if let Some(col) = &loaded {
        let branches = col.branches()?;
        if !branches.is_empty() {
            return Err(DbError::ConflictError(format!(
                "'{name}' has branches ({}): drop them first",
                branches.join(", ")
            )));
        }
    }
    let log = match &loaded {
        Some(col) if col.is_branch() => None,
        _ => log,
    };
    db.delete_collection(&backing(name))?;
    if let Some(col) = &loaded {
        col.detach_from_parent()?;
    }
    if let Some(log) = writing(log) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarDropCollection,
            "",
            None,
        ));
    }
    Ok(())
}

/// Insert rows on this node and log each under its id. Returns the ids.
pub fn insert(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    rows: Vec<Value>,
) -> DbResult<Vec<String>> {
    insert_with_sequence(db, log, name, rows).map(|(ids, _)| ids)
}

/// Insert rows on this node and log each under its id. Returns the ids and
/// the last log sequence written (if replicated).
pub fn insert_with_sequence(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    rows: Vec<Value>,
) -> DbResult<(Vec<String>, Option<u64>)> {
    refuse_if_sharded(db, name, "direct columnar insert")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let Some(log) = writing_for(log, db, name) else {
        let ids = col.insert_rows(rows)?;
        col.refresh_stale_indexes();
        announce(db, name, ChangeType::Insert, ids.len(), &ids);
        return Ok((ids, None));
    };
    // Encoded before the insert, which takes the rows.
    let encoded: Vec<Option<Vec<u8>>> = rows.iter().map(|r| serde_json::to_vec(r).ok()).collect();
    let ids = col.insert_rows(rows)?;
    // An index that has fallen behind is built again, on this node (as
    // `?rebuild=true`, it is not logged: a peer rebuilds its own).
    col.refresh_stale_indexes();
    let mut entries = Vec::with_capacity(LOG_BATCH.min(ids.len()));
    let mut last_seq = None;
    for (id, data) in ids.iter().zip(encoded) {
        entries.push(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarInsert,
            id.as_str(),
            data,
        ));
        if entries.len() == LOG_BATCH {
            last_seq = Some(log.append_batch(std::mem::take(&mut entries)));
        }
    }
    if !entries.is_empty() {
        last_seq = Some(log.append_batch(entries));
    }
    announce(db, name, ChangeType::Insert, ids.len(), &ids);
    Ok((ids, last_seq))
}

/// Tell the subscribers of a columnar collection (a changefeed, a live
/// query) that it changed: one event per call, never one per row, since
/// an insert is often thousands of rows. It says how many rows and, when
/// they are known, the first and last of their ids, which are in insert
/// order; a subscriber that wants the rows reads that range. Sent on the
/// collection that backs it, on the node that took the write: rows a peer
/// applies are not announced there.
fn announce(db: &Database, name: &str, kind: ChangeType, rows: usize, ids: &[String]) {
    if rows == 0 && kind != ChangeType::Truncate {
        return;
    }
    let Ok(backing) = db.get_collection(&backing(name)) else {
        return;
    };
    if backing.change_sender.receiver_count() == 0 {
        return;
    }
    let _ = backing.change_sender.send(ChangeEvent {
        type_: kind,
        key: ids.first().cloned().unwrap_or_default(),
        data: Some(serde_json::json!({
            "rows": rows,
            "first": ids.first(),
            "last": ids.last(),
        })),
        old_data: None,
    });
}

/// Log the deletion of these rows, each under its id.
fn log_deleted(log: Option<&SyncLog>, db: &Database, name: &str, ids: &[String]) {
    let Some(log) = writing_for(log, db, name) else {
        return;
    };
    for chunk in ids.chunks(LOG_BATCH) {
        log.append_batch(
            chunk
                .iter()
                .map(|id| {
                    LogEntry::new_op(
                        db.name.as_str(),
                        name,
                        Operation::ColumnarDelete,
                        id.as_str(),
                        None,
                    )
                })
                .collect(),
        );
    }
}

/// Delete rows by id on this node and log each for the peers. Returns the
/// ids that were there.
pub fn delete_rows(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    ids: &[String],
) -> DbResult<Vec<String>> {
    refuse_if_sharded(db, name, "deleting rows")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let deleted = col.delete_rows(ids)?;
    log_deleted(log, db, name, &deleted);
    announce(db, name, ChangeType::Delete, deleted.len(), &deleted);
    Ok(deleted)
}

/// Delete the rows a filter keeps on this node, and log each for the
/// peers: by id, not as the filter, which a peer holding other rows would
/// answer differently. Returns how many went.
pub fn delete_where(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    filter: &crate::storage::columnar::ColumnFilter,
) -> DbResult<usize> {
    refuse_if_sharded(db, name, "deleting rows")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let deleted = col.delete_where(filter)?;
    log_deleted(log, db, name, &deleted);
    announce(db, name, ChangeType::Delete, deleted.len(), &deleted);
    Ok(deleted.len())
}

/// Empty a collection on this node, keeping its columns, and log it for
/// the peers.
pub fn truncate(db: &Database, log: Option<&SyncLog>, name: &str) -> DbResult<()> {
    refuse_if_sharded(db, name, "truncating")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.truncate()?;
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarTruncate,
            "",
            None,
        ));
    }
    announce(db, name, ChangeType::Truncate, 0, &[]);
    Ok(())
}

fn log_column(
    log: Option<&SyncLog>,
    db: &Database,
    name: &str,
    operation: Operation,
    column: &str,
    data: Option<Vec<u8>>,
) {
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            operation,
            column,
            data,
        ));
    }
}

/// Add a column to a collection, and log it for the peers.
pub fn add_column(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    column: ColumnDef,
) -> DbResult<()> {
    refuse_if_sharded(db, name, "changing the columns")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.add_column(column.clone())?;
    log_column(
        log,
        db,
        name,
        Operation::ColumnarAddColumn,
        &column.name,
        serde_json::to_vec(&column).ok(),
    );
    Ok(())
}

/// Drop a column of a collection, and log it for the peers.
pub fn drop_column(db: &Database, log: Option<&SyncLog>, name: &str, column: &str) -> DbResult<()> {
    refuse_if_sharded(db, name, "changing the columns")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.drop_column(column)?;
    log_column(log, db, name, Operation::ColumnarDropColumn, column, None);
    Ok(())
}

/// Rename a column of a collection, and log it for the peers.
pub fn rename_column(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    from: &str,
    to: &str,
) -> DbResult<()> {
    refuse_if_sharded(db, name, "changing the columns")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.rename_column(from, to)?;
    log_column(
        log,
        db,
        name,
        Operation::ColumnarRenameColumn,
        from,
        serde_json::to_vec(&serde_json::json!({ "name": to })).ok(),
    );
    Ok(())
}

/// Apply a peer's change of a collection's columns. A replayed entry
/// finds its work done and changes nothing: a column that is there is not
/// added, one that is gone is not dropped, one that has its new name is
/// not renamed.
pub fn apply_column_change(
    db: &Database,
    name: &str,
    operation: Operation,
    column: &str,
    data: Option<&[u8]>,
) -> DbResult<()> {
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let has = |column: &str| -> DbResult<bool> {
        Ok(col.metadata()?.columns.iter().any(|c| c.name == column))
    };
    match operation {
        Operation::ColumnarAddColumn => {
            let definition: ColumnDef = serde_json::from_slice(data.unwrap_or_default())?;
            if has(&definition.name)? {
                return Ok(());
            }
            col.add_column(definition)
        }
        Operation::ColumnarDropColumn => {
            if !has(column)? {
                return Ok(());
            }
            // The origin dropped the column's index before it; here the
            // index may still be on its way out.
            if col.has_index(column) {
                col.drop_index(column)?;
            }
            col.drop_column(column)
        }
        Operation::ColumnarRenameColumn => {
            let to = serde_json::from_slice::<Value>(data.unwrap_or_default())
                .ok()
                .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
                .ok_or_else(|| {
                    crate::error::DbError::BadRequest("a rename without a name".to_string())
                })?;
            if !has(column)? || has(&to)? {
                return Ok(());
            }
            if col.has_index(column) {
                col.drop_index(column)?;
            }
            col.rename_column(column, &to)
        }
        _ => Ok(()),
    }
}

/// Set how long a collection keeps its rows (`None`: until they are
/// deleted), and log it for the peers. Each node removes its own old rows
/// ([`prune`]): what a node removed is not logged, since every node would
/// remove the same rows by the same rule.
pub fn set_retention(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    seconds: Option<u64>,
) -> DbResult<()> {
    refuse_if_sharded(db, name, "a retention")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.set_retention(seconds)?;
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarSetRetention,
            "",
            serde_json::to_vec(&Retention { seconds }).ok(),
        ));
    }
    Ok(())
}

/// Apply a peer's `ColumnarSetRetention`.
pub fn apply_set_retention(db: &Database, name: &str, data: &[u8]) -> DbResult<()> {
    let retention: Retention = serde_json::from_slice(data)?;
    ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?
        .set_retention(retention.seconds)
}

/// Remove the rows a collection's retention no longer keeps, on this node.
/// Returns how many went.
pub fn prune(db: &Database, name: &str) -> DbResult<u64> {
    refuse_if_sharded(db, name, "pruning")?;
    let pruned =
        ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?.prune_expired()?;
    announce(db, name, ChangeType::Delete, pruned as usize, &[]);
    Ok(pruned)
}

/// Merge the small blocks of a collection, on this node: how many blocks
/// there were, and how many there are. Not logged: the rows are what they
/// were, and each node holds them in blocks of its own.
pub fn compact(db: &Database, name: &str) -> DbResult<(usize, usize)> {
    refuse_if_sharded(db, name, "compacting")?;
    ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?.compact()
}

/// Apply a peer's `ColumnarDelete`. A row that is not there is deleted.
pub fn apply_delete(db: &Database, name: &str, id: &str) -> DbResult<()> {
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.delete_row(id)?;
    Ok(())
}

/// Apply a peer's `ColumnarTruncate`.
pub fn apply_truncate(db: &Database, name: &str) -> DbResult<()> {
    ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?.truncate()
}

/// Apply a peer's `ColumnarCreateCollection`. `data` is what [`create`]
/// logged: the columns and the compression.
///
/// A collection that is already there is left alone: a log is replayed from
/// its start by a joining node, and creating it again would reset the row
/// count of one that has rows.
pub fn apply_create(db: &Database, name: &str, data: &[u8]) -> DbResult<()> {
    apply_create_inner(db, name, data, false)
}

/// Same as [`apply_create`], persisting `recovering = true` when a new
/// columnar collection is created so a mid-transfer disconnect during full
/// sync never exposes a partial collection as complete.
fn apply_create_inner(db: &Database, name: &str, data: &[u8], recovering: bool) -> DbResult<()> {
    let definition: Definition = serde_json::from_slice(data)?;
    if let Ok(col) = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc()) {
        // What a full sync says of the retention holds for a collection
        // that is already here; a replayed create says nothing of it.
        if definition.retention_secs.is_some() {
            col.set_retention(definition.retention_secs)?;
        }
        return Ok(());
    }
    // The backing collection may be left from a create that stopped half
    // way; `new` says so if it is really missing.
    let _ = db.create_collection(backing(name), None);
    let col = ColumnarCollection::new_with_recovering(
        name.to_string(),
        &db.name,
        db.db_arc(),
        definition.columns,
        definition.compression,
        recovering,
    )?;
    col.set_retention(definition.retention_secs)?;
    if let Some(sharding) = definition.sharding {
        col.set_sharding(sharding)?;
    }
    Ok(())
}

/// Apply a peer's `ColumnarInsert`: the row, under the id its origin gave
/// it. A row that is already there is left alone.
pub fn apply_insert(db: &Database, name: &str, id: &str, data: &[u8]) -> DbResult<()> {
    let row: Value = serde_json::from_slice(data)?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.insert_row_with_id(id, row)?;
    Ok(())
}

/// Apply a peer's `ColumnarDropCollection`. One that is not there is
/// already dropped.
pub fn apply_drop(db: &Database, name: &str) -> DbResult<()> {
    match db.delete_collection(&backing(name)) {
        Err(crate::error::DbError::CollectionNotFound(_)) => Ok(()),
        other => other,
    }
}

/// Index a column on this node and log it for the peers.
pub fn create_index(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    column: &str,
    index_type: ColumnarIndexType,
) -> DbResult<()> {
    refuse_if_sharded(db, name, "an index")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.create_index(column, index_type.clone())?;
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarCreateIndex,
            column,
            serde_json::to_vec(&index_type).ok(),
        ));
    }
    Ok(())
}

/// Start building an index in the background on this node, and log it
/// for the peers, which each build theirs from the rows they have. It is
/// logged when the build is accepted, not when it ends: a build a restart
/// interrupts is started again with no log at hand.
pub fn start_index_build(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    column: &str,
    index_type: ColumnarIndexType,
    replace: bool,
) -> DbResult<std::sync::Arc<crate::storage::columnar::IndexBuild>> {
    refuse_if_sharded(db, name, "an index")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let build = col.start_index_build(column, index_type.clone(), replace)?;
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarCreateIndex,
            column,
            serde_json::to_vec(&index_type).ok(),
        ));
    }
    Ok(build)
}

/// Build a column's index again on this node, from the rows as they are.
/// Local: a peer that has the index keeps its own.
pub fn rebuild_index(
    db: &Database,
    log: Option<&SyncLog>,
    name: &str,
    column: &str,
    index_type: ColumnarIndexType,
) -> DbResult<()> {
    refuse_if_sharded(db, name, "an index")?;
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    if !col.has_index(column) {
        return create_index(db, log, name, column, index_type);
    }
    col.rebuild_index(column, index_type)
}

/// Drop a column's index on this node and log it for the peers.
pub fn drop_index(db: &Database, log: Option<&SyncLog>, name: &str, column: &str) -> DbResult<()> {
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    col.drop_index(column)?;
    if let Some(log) = writing_for(log, db, name) {
        log.append(LogEntry::new_op(
            db.name.as_str(),
            name,
            Operation::ColumnarDropIndex,
            column,
            None,
        ));
    }
    Ok(())
}

/// The kind of index a peer names, `None` for `minmax`: a node older than
/// the removal of that kind may still log one, and it is not an error
/// here. Ranges are answered from the blocks' bounds, with no index.
fn index_kind(data: &[u8]) -> DbResult<Option<ColumnarIndexType>> {
    if serde_json::from_slice::<String>(data).is_ok_and(|kind| kind == "minmax") {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(data)?))
}

/// Apply a peer's `ColumnarCreateIndex`: the index is built here from the
/// rows this node has. A column that already has an index of that type is
/// left alone; one of another type is replaced, the origin's being the one
/// every node should end with.
pub fn apply_create_index(db: &Database, name: &str, column: &str, data: &[u8]) -> DbResult<()> {
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    let Some(index_type) = index_kind(data)? else {
        // The origin replaced whatever index the column had with one this
        // node has no use for: no index here.
        if col.has_index(column) {
            col.drop_index(column)?;
        }
        return Ok(());
    };
    if col.get_index_type(column).as_ref() == Some(&index_type) {
        return Ok(());
    }
    if col.has_index(column) {
        col.drop_index(column)?;
    }
    col.create_index(column, index_type)
}

/// Apply a peer's `ColumnarDropIndex`. A column with no index has already
/// dropped it.
pub fn apply_drop_index(db: &Database, name: &str, column: &str) -> DbResult<()> {
    let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
    if !col.has_index(column) {
        return Ok(());
    }
    col.drop_index(column)
}

// ---- Full sync -----------------------------------------------------------
//
// A node that joins is sent each columnar collection whole: its definition,
// its rows under their ids, then its indexes. The replication worker writes
// the parts with the functions below and applies them with
// [`apply_full_sync_part`].

/// The first part: the columns, none marked as indexed (the indexes come
/// after the rows), and the compression.
pub fn full_sync_definition(col: &ColumnarCollection) -> DbResult<Vec<u8>> {
    let meta = col.metadata()?;
    let columns = meta
        .columns
        .into_iter()
        .map(|c| ColumnDef {
            indexed: false,
            index_type: None,
            ..c
        })
        .collect();
    Ok(serde_json::to_vec(&Definition {
        columns,
        compression: meta.compression,
        retention_secs: meta.retention_secs,
        sharding: meta.sharding,
    })?)
}

/// The last part: the indexed columns and the type of each index.
pub fn full_sync_indexes(col: &ColumnarCollection) -> DbResult<Vec<(String, Vec<u8>)>> {
    let mut indexes = Vec::new();
    for index in col.list_indexes()? {
        indexes.push((index.column, serde_json::to_vec(&index.index_type)?));
    }
    Ok(indexes)
}

/// The rows of a collection in id order, in batches of at most about
/// `budget` encoded bytes: `(data, rows)` for a `ColumnarPart::Rows`, not
/// compressed. A batch is rows one after another, each the MessagePack of
/// `(id, row)`: what the tail stores, which gives a float back as it was.
pub struct RowBatches {
    rows: crate::storage::columnar_blocks::RowSet,
    names: Vec<String>,
    /// Rows already handed out.
    done: usize,
}

impl RowBatches {
    pub fn of(col: &ColumnarCollection) -> DbResult<Self> {
        let names = col
            .metadata()?
            .columns
            .into_iter()
            .map(|c| c.name)
            .collect();
        Ok(Self {
            rows: col.row_set()?,
            names,
            done: 0,
        })
    }

    pub fn next_batch(&mut self, budget: usize) -> DbResult<Option<(Vec<u8>, u32)>> {
        let mut data = Vec::new();
        let mut count = 0u32;
        for at in self.rows.positions().skip(self.done) {
            let row: serde_json::Map<String, Value> = self
                .names
                .iter()
                .map(|name| (name.clone(), self.rows.value(at, name)))
                .collect();
            rmp_serde::encode::write(&mut data, &(self.rows.uuid(at), row)).map_err(|e| {
                crate::error::DbError::InternalError(format!("columnar full sync: {e}"))
            })?;
            count += 1;
            if data.len() >= budget {
                break;
            }
        }
        self.done += count as usize;
        Ok((count > 0).then_some((data, count)))
    }
}

/// Read back what [`RowBatches::next_batch`] wrote.
fn decode_rows(data: &[u8]) -> DbResult<Vec<(String, serde_json::Map<String, Value>)>> {
    let mut rows = Vec::new();
    let mut cursor = std::io::Cursor::new(data);
    while (cursor.position() as usize) < data.len() {
        let row = rmp_serde::from_read(&mut cursor).map_err(|e| {
            crate::error::DbError::BadRequest(format!("columnar full sync: unreadable rows: {e}"))
        })?;
        rows.push(row);
    }
    Ok(rows)
}

/// Apply one part of a columnar collection received in a full sync. Every
/// part may arrive again (a node may ask for a full sync twice): the
/// definition leaves a collection that is there alone, rows are taken by
/// id, and an index is built again from the rows as they then are.
pub fn apply_full_sync_part(
    db: &Database,
    name: &str,
    part: super::protocol::ColumnarPart,
) -> DbResult<()> {
    use super::protocol::ColumnarPart;
    match part {
        ColumnarPart::Definition(data) => apply_create_inner(db, name, &data, true),
        ColumnarPart::Rows {
            data, compressed, ..
        } => {
            let data = if compressed {
                super::protocol::decompress_checked(&data)
                    .map_err(crate::error::DbError::BadRequest)?
            } else {
                data
            };
            let rows = decode_rows(&data)?;
            let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
            col.insert_rows_with_ids(rows)?;
            Ok(())
        }
        ColumnarPart::Indexes(indexes) => {
            let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
            for (column, index_type) in indexes {
                let index_type = index_kind(&index_type)?;
                if col.has_index(&column) {
                    col.drop_index(&column)?;
                }
                if let Some(index_type) = index_type {
                    col.create_index(&column, index_type)?;
                }
            }
            Ok(())
        }
    }
}

/// A peer's columnar operations as this node applies them, including those
/// that find their work already done or another index in the way.
#[cfg(test)]
mod apply_tests {
    use super::*;
    use crate::storage::columnar::ColumnarIndexType;
    use serde_json::json;

    fn db() -> (Database, crate::storage::StorageEngine, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        storage.create_database("m".to_string()).unwrap();
        (storage.get_database("m").unwrap(), storage, tmp)
    }

    fn columns() -> Vec<ColumnDef> {
        serde_json::from_value(json!([
            {"name": "sensor", "data_type": "string", "nullable": false},
            {"name": "v", "data_type": "float64", "nullable": true},
        ]))
        .unwrap()
    }

    fn load(db: &Database, name: &str) -> ColumnarCollection {
        ColumnarCollection::load(name.to_string(), &db.name, db.db_arc()).unwrap()
    }

    #[test]
    fn a_sharded_creation_is_logged_with_how_it_is_split_and_applied_so() {
        let (src, _s, _t) = db();
        let log = SyncLog::new(
            "src".to_string(),
            _t.path().join("log").to_str().unwrap(),
            16,
        )
        .unwrap();
        crate::sharding::columnar::create(
            None,
            &src,
            Some(&log),
            "sm",
            columns(),
            CompressionType::None,
            2,
            "sensor",
            1,
        )
        .unwrap();
        let entry = log
            .get_entries_after(0, 10)
            .into_iter()
            .find(|e| e.operation == Operation::ColumnarCreateCollection)
            .unwrap();
        assert_eq!(entry.collection, "sm");
        let (dst, _s2, _t2) = db();
        apply_create(&dst, "sm", entry.data.as_deref().unwrap()).unwrap();
        let shards = load(&dst, "sm").sharding().unwrap();
        assert_eq!(
            (shards.num_shards, shards.shard_key.as_str()),
            (2, "sensor")
        );
        // Branching a sharded collection, or onto a name taken: refused.
        assert!(create_branch(&src, "sm", "sm", None).is_err());
    }

    #[test]
    fn a_full_sync_definition_carries_the_retention_even_onto_a_collection_there() {
        let (src, _s, _t) = db();
        create(&src, None, "r", columns(), CompressionType::None).unwrap();
        set_retention(&src, None, "r", Some(600)).unwrap();
        let definition = full_sync_definition(&load(&src, "r")).unwrap();
        let (dst, _s2, _t2) = db();
        apply_create(&dst, "r", &definition).unwrap();
        assert_eq!(load(&dst, "r").metadata().unwrap().columns.len(), 2);
        // Already there, without a retention: the definition's applies.
        let (dst2, _s3, _t3) = db();
        create(&dst2, None, "r", columns(), CompressionType::None).unwrap();
        apply_create(&dst2, "r", &definition).unwrap();
        let def2 = full_sync_definition(&load(&dst2, "r")).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&def2).unwrap();
        assert_eq!(v["retention_secs"], 600, "{v}");
    }

    #[test]
    fn column_changes_drop_the_index_in_their_way() {
        let (db, _s, _t) = db();
        create(&db, None, "c", columns(), CompressionType::None).unwrap();
        let col = load(&db, "c");
        col.create_index("v", ColumnarIndexType::Sorted).unwrap();
        // A rename names its new name.
        let e =
            apply_column_change(&db, "c", Operation::ColumnarRenameColumn, "v", None).unwrap_err();
        assert!(e.to_string().contains("a rename without a name"), "{e}");
        apply_column_change(
            &db,
            "c",
            Operation::ColumnarRenameColumn,
            "v",
            Some(br#"{"name": "value"}"#),
        )
        .unwrap();
        let col = load(&db, "c");
        assert!(!col.has_index("v") && !col.has_index("value"));
        let names: Vec<String> = col
            .metadata()
            .unwrap()
            .columns
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["sensor", "value"]);

        col.create_index("value", ColumnarIndexType::Sorted)
            .unwrap();
        apply_column_change(&db, "c", Operation::ColumnarDropColumn, "value", None).unwrap();
        let col = load(&db, "c");
        assert_eq!(col.metadata().unwrap().columns.len(), 1);
        // Not a column change: nothing.
        apply_column_change(&db, "c", Operation::Insert, "sensor", None).unwrap();
    }

    #[test]
    fn an_index_of_another_type_is_replaced_and_minmax_drops_it() {
        let (db, _s, _t) = db();
        create(&db, None, "c", columns(), CompressionType::None).unwrap();
        let hash = serde_json::to_vec(&ColumnarIndexType::Hash).unwrap();
        let sorted = serde_json::to_vec(&ColumnarIndexType::Sorted).unwrap();
        apply_create_index(&db, "c", "sensor", &hash).unwrap();
        assert_eq!(
            load(&db, "c").get_index_type("sensor"),
            Some(ColumnarIndexType::Hash)
        );
        // The same again: left alone.
        apply_create_index(&db, "c", "sensor", &hash).unwrap();
        apply_create_index(&db, "c", "sensor", &sorted).unwrap();
        assert_eq!(
            load(&db, "c").get_index_type("sensor"),
            Some(ColumnarIndexType::Sorted)
        );
        // An older node's `minmax`: no index here.
        apply_create_index(&db, "c", "sensor", br#""minmax""#).unwrap();
        assert!(!load(&db, "c").has_index("sensor"));
        apply_drop_index(&db, "c", "sensor").unwrap();
    }
}

#[cfg(test)]
mod branch_and_index_tests {
    use super::*;
    use crate::storage::columnar::{BuildState, ColumnarIndexType};
    use serde_json::json;

    struct Fixture {
        db: Database,
        log: SyncLog,
        _storage: crate::storage::StorageEngine,
        _tmp: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            crate::storage::StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
        storage.create_database("m".to_string()).unwrap();
        let log = SyncLog::new(
            "n".to_string(),
            tmp.path().join("log").to_str().unwrap(),
            64,
        )
        .unwrap();
        Fixture {
            db: storage.get_database("m").unwrap(),
            log,
            _storage: storage,
            _tmp: tmp,
        }
    }

    fn columns() -> Vec<ColumnDef> {
        serde_json::from_value(json!([
            {"name": "sensor", "data_type": "string", "nullable": false},
            {"name": "v", "data_type": "float64", "nullable": true},
        ]))
        .unwrap()
    }

    fn rows(n: usize, sensor: &str) -> Vec<serde_json::Value> {
        (0..n)
            .map(|i| json!({"sensor": sensor, "v": i as f64}))
            .collect()
    }

    fn logged(log: &SyncLog, op: Operation, collection: &str) -> usize {
        log.get_entries_after(0, 10_000)
            .into_iter()
            .filter(|e| e.operation == op && e.collection == collection)
            .count()
    }

    #[test]
    fn a_branch_starts_from_a_tag_and_its_writes_stay_local() {
        let f = fixture();
        create(&f.db, Some(&f.log), "m1", columns(), CompressionType::None).unwrap();
        insert(&f.db, Some(&f.log), "m1", rows(3, "a")).unwrap();
        let parent = ColumnarCollection::load("m1".to_string(), "m", f.db.db_arc()).unwrap();
        parent.create_tag("v1").unwrap();
        insert(&f.db, Some(&f.log), "m1", rows(2, "b")).unwrap();

        // From the tag: the rows it saw, not those written since.
        let at_v1 = create_branch(&f.db, "m1", "m1_v1", Some("v1")).unwrap();
        assert!(at_v1.is_branch());
        assert_eq!(at_v1.count(), 3);
        // From now: a tag is taken for it.
        let now = create_branch(&f.db, "m1", "m1_now", None).unwrap();
        assert_eq!(now.count(), 5);

        // A branch's writes are not logged: its peers have no branch.
        let before = logged(&f.log, Operation::ColumnarInsert, "m1_v1");
        insert(&f.db, Some(&f.log), "m1_v1", rows(4, "c")).unwrap();
        assert_eq!(logged(&f.log, Operation::ColumnarInsert, "m1_v1"), before);
        assert_eq!(
            ColumnarCollection::load("m1_v1".to_string(), "m", f.db.db_arc())
                .unwrap()
                .count(),
            7
        );
        // The parent is untouched (read through a fresh handle: one loaded
        // earlier keeps the metadata it was loaded with).
        let parent = ColumnarCollection::load("m1".to_string(), "m", f.db.db_arc()).unwrap();
        assert_eq!(parent.count(), 5);

        // A branch of a branch, a name taken, an unknown tag: refused.
        let e = create_branch(&f.db, "m1_v1", "deeper", None).unwrap_err();
        assert!(e.to_string().contains("is a branch"), "{e}");
        assert!(create_branch(&f.db, "m1", "m1_now", None).is_err());
        f.db.create_collection("docs".to_string(), None).unwrap();
        assert!(matches!(
            create_branch(&f.db, "m1", "docs", None),
            Err(DbError::CollectionAlreadyExists(_))
        ));
        assert!(create_branch(&f.db, "m1", "m1_x", Some("no-such-tag")).is_err());
        assert!(f.db.get_collection("m1_x").is_err());
        assert!(create_branch(&f.db, "missing", "b", None).is_err());
    }

    #[test]
    fn a_retention_prunes_rows_older_than_it() {
        let f = fixture();
        create(&f.db, Some(&f.log), "r", columns(), CompressionType::None).unwrap();
        insert(&f.db, Some(&f.log), "r", rows(6, "a")).unwrap();
        // Without a retention nothing goes.
        assert_eq!(prune(&f.db, "r").unwrap(), 0);
        set_retention(&f.db, Some(&f.log), "r", Some(1)).unwrap();
        // Once the rows are more than a second old they go, all of them.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut pruned = 0;
        while pruned < 6 {
            assert!(std::time::Instant::now() < deadline, "pruned {pruned} of 6");
            std::thread::sleep(std::time::Duration::from_millis(100));
            pruned += prune(&f.db, "r").unwrap();
        }
        assert_eq!(pruned, 6);
        assert_eq!(
            ColumnarCollection::load("r".to_string(), "m", f.db.db_arc())
                .unwrap()
                .count(),
            0
        );
        assert!(prune(&f.db, "missing").is_err());
    }

    #[test]
    fn an_index_built_in_the_background_is_logged_and_rebuilt_on_demand() {
        let f = fixture();
        create(&f.db, Some(&f.log), "i", columns(), CompressionType::None).unwrap();
        insert(&f.db, Some(&f.log), "i", rows(50, "s")).unwrap();

        let build = start_index_build(
            &f.db,
            Some(&f.log),
            "i",
            "sensor",
            ColumnarIndexType::Hash,
            false,
        )
        .unwrap();
        assert_eq!(build.column, "sensor");
        assert_eq!(logged(&f.log, Operation::ColumnarCreateIndex, "i"), 1);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while build.state() == BuildState::Building {
            assert!(
                std::time::Instant::now() < deadline,
                "the build never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(build.state(), BuildState::Done);
        let col = ColumnarCollection::load("i".to_string(), "m", f.db.db_arc()).unwrap();
        assert!(col.has_index("sensor"));

        // Rebuilt in place: local, not logged again.
        rebuild_index(&f.db, Some(&f.log), "i", "sensor", ColumnarIndexType::Hash).unwrap();
        assert_eq!(logged(&f.log, Operation::ColumnarCreateIndex, "i"), 1);
        assert!(col.has_index("sensor"));
        // A column without an index gets one, and that is logged.
        rebuild_index(&f.db, Some(&f.log), "i", "v", ColumnarIndexType::Sorted).unwrap();
        let col = ColumnarCollection::load("i".to_string(), "m", f.db.db_arc()).unwrap();
        assert!(col.has_index("v"));
        assert_eq!(logged(&f.log, Operation::ColumnarCreateIndex, "i"), 2);

        for e in [
            start_index_build(
                &f.db,
                Some(&f.log),
                "missing",
                "sensor",
                ColumnarIndexType::Hash,
                false,
            )
            .err()
            .unwrap(),
            rebuild_index(&f.db, None, "missing", "sensor", ColumnarIndexType::Hash).unwrap_err(),
        ] {
            assert!(e.to_string().contains("missing"), "{e}");
        }
    }
}
