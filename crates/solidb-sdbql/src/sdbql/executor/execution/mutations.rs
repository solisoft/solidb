//! Per-row mutation writes: UPDATE / REPLACE / INSERT with `OPTIONS`, and the
//! `OLD` / `NEW` pseudo-variables.
//!
//! `clauses.rs` keeps its bulk fast paths for plain mutations. As soon as a
//! statement needs something those paths cannot give — a pre-image (`OLD`),
//! a per-row `NEW` on UPDATE, `REPLACE`, or any OPTIONS — it writes row by
//! row through the helpers here.

use serde_json::{Map, Value};

use super::super::QueryExecutor;
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::{Expression, MutationOptions, OverwriteMode};
use crate::storage::{Collection, Guarded};
use crate::sync::protocol::Operation;

/// One staged write, borrowed from the row being processed.
enum TxOp<'a> {
    Insert(Value),
    Update {
        key: &'a str,
        changes: Value,
        want_old: bool,
        /// The revision `changes` were computed from (see `update_guard`).
        expected_rev: Option<&'a str>,
    },
    Remove {
        key: &'a str,
        want_old: bool,
    },
}

/// A sharded collection as the per-row writes see it: every call goes through
/// the coordinator, which routes to the owning node and does its own
/// replication logging.
pub(super) struct ShardedTarget {
    pub coord: std::sync::Arc<crate::sharding::coordinator::ShardCoordinator>,
    pub config: crate::sharding::coordinator::CollectionShardConfig,
    pub database: String,
    pub collection: String,
}

/// How an `UPDATE` row's write is guarded (card #796).
#[derive(Clone, Copy)]
pub(super) enum RowGuard<'a> {
    /// Written as computed.
    None,
    /// Only over this revision, the one the changes were computed from;
    /// otherwise nothing is written.
    IfUnchanged(&'a str),
    /// The caller holds the key's write lock (`Collection::with_write_lock`)
    /// and computed the changes from the document under it.
    Locked,
}

/// What one row's write produced: the stored document before and after.
/// `None` where there is no such document (`OLD` of an insert, `NEW` of a
/// remove or of an ignored insert).
pub(super) struct RowWrite {
    pub old: Option<Value>,
    pub new: Option<Value>,
    /// Counted as an update (`true`) or an insert (`false`) in the stats.
    pub updated: bool,
    /// Nothing was written (`overwriteMode: "ignore"` on an existing key).
    pub skipped: bool,
}

/// Document-level failures that `OPTIONS { ignoreErrors: true }` skips.
/// Anything else — an expression error, a timeout, storage trouble — still
/// fails the query.
pub(super) fn is_document_error(err: &DbError) -> bool {
    matches!(
        err,
        DbError::DocumentNotFound(_)
            | DbError::InvalidDocument(_)
            | DbError::ConflictError(_)
            | DbError::SchemaValidationError(_)
    )
}

/// Whether a row's expression may read stored data, and so what an earlier
/// row of the same statement wrote: a subquery, or a function that is not
/// pure and is not merely the clock, a random number or a new identifier.
/// Such a statement is written row by row (up to [`BATCH_ALWAYS`] rows), so
/// that `FOR i IN 1..3 INSERT {n: LENGTH(FOR d IN log RETURN 1)} INTO log`
/// still counts 0, 1, 2: evaluated ahead of one batch, every row read 0.
pub(super) fn reads_stored_data(expr: &Expression) -> bool {
    crate::sdbql::ast::expression_any(expr, &mut |e| match e {
        Expression::Subquery(_) => true,
        Expression::FunctionCall { name, args } => {
            let upper = name.to_ascii_uppercase();
            let reads_nothing = ["DATE_", "RAND", "UUID", "ULID", "NANOID"]
                .iter()
                .any(|prefix| upper.starts_with(prefix));
            !reads_nothing
                && !crate::sdbql::executor::const_fold::is_pure_function(name, args.len())
        }
        _ => false,
    })
}

/// Rows from which a statement is one batch whatever it reads, as it has
/// long been: evaluating a hundred thousand rows one write at a time is not
/// an option, and such a statement never saw its own writes.
pub(super) const BATCH_ALWAYS: usize = 100;

/// Times an UPSERT looks again when another writer of the same document got
/// in between its read and its write.
pub(super) const UPSERT_ATTEMPTS: usize = 16;

/// An insert refused because another document holds its unique value.
pub(super) fn is_unique_violation(err: &DbError) -> bool {
    matches!(err, DbError::InvalidDocument(m) if m.starts_with("Unique constraint violated"))
}

/// An insert refused because its `_key` is taken.
pub(super) fn is_key_conflict(err: &DbError) -> bool {
    matches!(err, DbError::ConflictError(m) if m.contains("already exists"))
}

/// The `_key` a mutation selector names: a key string, or a document with a
/// string `_key`. Errors are `InvalidDocument`, which `ignoreErrors` skips.
pub(super) fn selector_key(value: &Value, statement: &str) -> DbResult<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Object(obj) => obj
            .get("_key")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                DbError::InvalidDocument(format!(
                    "{}: selector object must have a _key field",
                    statement
                ))
            }),
        _ => Err(DbError::InvalidDocument(format!(
            "{}: selector must be a string key or an object with _key field",
            statement
        ))),
    }
}

/// Merge `patch` into `target` with AQL's `keepNull` / `mergeObjects`.
///
/// Top-level system attributes (`_key`, `_rev`, ...) in the patch are
/// skipped, as the storage layer's own merge skips them. Other `_`-prefixed
/// attributes — an edge's `_from` / `_to` — are data and are merged.
pub(super) fn merge_patch(
    target: &mut Map<String, Value>,
    patch: &Map<String, Value>,
    keep_null: bool,
    merge_objects: bool,
    top_level: bool,
) {
    for (key, value) in patch {
        if top_level && crate::storage::document::is_system_field(key) {
            continue;
        }
        if value.is_null() && !keep_null {
            target.remove(key);
            continue;
        }
        match (value, target.get_mut(key)) {
            (Value::Object(sub_patch), Some(Value::Object(existing))) if merge_objects => {
                merge_patch(existing, sub_patch, keep_null, merge_objects, false);
            }
            (Value::Object(_), _) if !keep_null => {
                target.insert(key.clone(), strip_nulls(value.clone()));
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Remove `null`-valued attributes from objects, recursively (arrays are left
/// alone, as in AQL).
fn strip_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        other => other,
    }
}

/// The body handed to `insert_or_replace` for a REPLACE of `key`: the new
/// document minus the attributes the server owns, with `_key` pinned.
fn replacement_body(document: Value, key: &str, statement: &str) -> DbResult<Value> {
    let Value::Object(mut map) = document else {
        return Err(DbError::InvalidDocument(format!(
            "{}: the replacement must be an object",
            statement
        )));
    };
    for system in ["_id", "_rev", "_created_at", "_updated_at"] {
        map.remove(system);
    }
    map.insert("_key".to_string(), Value::String(key.to_string()));
    Ok(Value::Object(map))
}

/// The stored form of `existing` as a body to write back: `_key` kept, the
/// server-managed attributes dropped.
fn body_of(existing: &Value) -> Map<String, Value> {
    let mut data = existing.as_object().cloned().unwrap_or_default();
    for system in ["_id", "_rev", "_created_at", "_updated_at"] {
        data.remove(system);
    }
    data
}

/// OPTIONS, REPLACE and overwrite modes need a read-modify-write that a
/// transaction's staged operations cannot express yet.
fn tx_unsupported(what: &str) -> DbError {
    DbError::OperationNotSupported(format!("{} is not supported inside a transaction", what))
}

/// A staged write that cannot come back empty (only a guarded update can).
fn written_in_transaction(write: Option<RowWrite>) -> DbResult<RowWrite> {
    write.ok_or_else(|| DbError::InternalError("a staged write was not staged".to_string()))
}

impl<'a> QueryExecutor<'a> {
    /// Stage one row's write on the transaction instead of applying it.
    /// `None` for an update guarded by a revision the document has left.
    /// Nothing is logged for replication: the commit does that.
    fn write_row_tx(
        &self,
        tw: &super::super::TxWriter,
        collection: &Collection,
        op: TxOp,
    ) -> DbResult<Option<RowWrite>> {
        let mut tx = tw
            .tx
            .write()
            .map_err(|_| DbError::InternalError("Transaction lock poisoned".to_string()))?;
        match op {
            TxOp::Insert(document) => {
                let doc = collection.insert_tx(&mut tx, &tw.wal, &tw.locks, document)?;
                Ok(Some(RowWrite {
                    old: None,
                    new: Some(doc.into_value()),
                    updated: false,
                    skipped: false,
                }))
            }
            TxOp::Update {
                key,
                changes,
                want_old,
                expected_rev,
            } => {
                let old = if want_old {
                    Some(collection.get(key)?.into_value())
                } else {
                    None
                };
                let new = match expected_rev {
                    // `None`: the document moved on since the query read it.
                    // Nothing is staged; the caller decides (the key's lock
                    // is this transaction's now).
                    Some(rev) => match collection
                        .update_tx_if_unchanged(&mut tx, &tw.wal, &tw.locks, key, changes, rev)?
                    {
                        Some(new) => new,
                        None => return Ok(None),
                    },
                    None => collection.update_tx(&mut tx, &tw.wal, &tw.locks, key, changes)?,
                };
                Ok(Some(RowWrite {
                    old,
                    new: Some(new),
                    updated: true,
                    skipped: false,
                }))
            }
            TxOp::Remove { key, want_old } => {
                let old = if want_old {
                    Some(collection.get(key)?.into_value())
                } else {
                    None
                };
                collection.delete_tx(&mut tx, &tw.wal, &tw.locks, key)?;
                Ok(Some(RowWrite {
                    old,
                    new: None,
                    updated: false,
                    skipped: false,
                }))
            }
        }
    }

    /// Run a coordinator call from the synchronous executor thread.
    pub(crate) fn on_shards<T: Send + 'static>(
        &self,
        op: &str,
        fut: impl std::future::Future<Output = Result<T, DbError>> + Send + 'static,
    ) -> DbResult<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tokio::runtime::Handle::current().spawn(async move {
            let _ = tx.send(fut.await);
        });
        super::clauses::recv_sharded(rx, op)
    }

    // OLD, NEW and documents read again after a conflict must agree with FOR.
    fn logical_shard_document(t: &ShardedTarget, mut doc: Value) -> Value {
        Self::logical_ids(&t.collection, &t.database, std::slice::from_mut(&mut doc));
        doc
    }

    fn shard_get(&self, t: &ShardedTarget, key: &str) -> DbResult<Value> {
        let (coord, db, coll, key) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            key.to_string(),
        );
        self.on_shards("get", async move { coord.get(&db, &coll, &key).await })
            .map(|doc| Self::logical_shard_document(t, doc))
    }

    fn shard_replace(&self, t: &ShardedTarget, key: &str, body: Value) -> DbResult<Value> {
        let (coord, db, coll, config, key) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            t.config.clone(),
            key.to_string(),
        );
        self.on_shards("replace", async move {
            coord.replace(&db, &coll, &config, &key, body).await
        })
        .map(|doc| Self::logical_shard_document(t, doc))
    }

    fn shard_update(&self, t: &ShardedTarget, key: &str, patch: Value) -> DbResult<Value> {
        let (coord, db, coll, config, key) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            t.config.clone(),
            key.to_string(),
        );
        self.on_shards("update", async move {
            coord.update(&db, &coll, &config, &key, patch).await
        })
        .map(|doc| Self::logical_shard_document(t, doc))
    }

    /// [`Self::shard_update`] carrying the revision the changes were
    /// computed from; `None` when the document has moved on since.
    pub(super) fn shard_update_guarded(
        &self,
        t: &ShardedTarget,
        key: &str,
        patch: Value,
        expected_rev: Option<String>,
    ) -> DbResult<Option<Value>> {
        let (coord, db, coll, config, key) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            t.config.clone(),
            key.to_string(),
        );
        self.on_shards("update", async move {
            coord
                .update_guarded(&db, &coll, &config, &key, patch, expected_rev.as_deref())
                .await
        })
        .map(|doc| doc.map(|v| Self::logical_shard_document(t, v)))
    }

    /// The current version of a sharded document, or `None` when it is gone.
    pub(super) fn shard_current(&self, t: &ShardedTarget, key: &str) -> DbResult<Option<Value>> {
        match self.shard_get(t, key) {
            Ok(doc) => Ok(Some(doc)),
            Err(DbError::DocumentNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn shard_insert(&self, t: &ShardedTarget, document: Value) -> DbResult<Value> {
        let (coord, db, coll, config) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            t.config.clone(),
        );
        self.on_shards("insert", async move {
            coord.insert(&db, &coll, &config, document).await
        })
        .map(|doc| Self::logical_shard_document(t, doc))
    }

    /// [`Self::write_update_row`] on a sharded collection. The pre-image (for
    /// `OLD`, REPLACE and custom merges) is read first, so a concurrent writer
    /// of the same document between the read and the write can be lost — the
    /// same caveat the single-node path documents.
    pub(super) fn write_update_row_sharded(
        &self,
        t: &ShardedTarget,
        key: &str,
        changes: Value,
        replace: bool,
        options: &MutationOptions,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        let statement = if replace { "REPLACE" } else { "UPDATE" };
        if !changes.is_object() {
            return Err(DbError::InvalidDocument(format!(
                "{}: changes must be an object",
                statement
            )));
        }

        let need_old = want_old || replace || options.needs_custom_merge();
        let existing = if need_old {
            Some(self.shard_get(t, key)?)
        } else {
            None
        };

        let new_value = if replace {
            let body = replacement_body(changes, key, statement)?;
            self.shard_replace(t, key, body)?
        } else if options.needs_custom_merge() {
            let mut data = body_of(existing.as_ref().unwrap_or(&Value::Null));
            if let Value::Object(patch) = &changes {
                merge_patch(
                    &mut data,
                    patch,
                    options.keep_null.unwrap_or(true),
                    options.merge_objects.unwrap_or(false),
                    true,
                );
            }
            data.insert("_key".to_string(), Value::String(key.to_string()));
            self.shard_replace(t, key, Value::Object(data))?
        } else {
            self.shard_update(t, key, changes)?
        };

        Ok(RowWrite {
            old: if want_old { existing } else { None },
            new: Some(new_value),
            updated: true,
            skipped: false,
        })
    }

    /// [`Self::write_remove_row`] on a sharded collection.
    pub(super) fn write_remove_row_sharded(
        &self,
        t: &ShardedTarget,
        key: &str,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        let old = if want_old {
            Some(self.shard_get(t, key)?)
        } else {
            None
        };
        let (coord, db, coll, config, k) = (
            t.coord.clone(),
            t.database.clone(),
            t.collection.clone(),
            t.config.clone(),
            key.to_string(),
        );
        self.on_shards("remove", async move {
            coord.delete(&db, &coll, &config, &k).await
        })?;
        Ok(RowWrite {
            old,
            new: None,
            updated: false,
            skipped: false,
        })
    }

    /// [`Self::write_insert_row`] on a sharded collection.
    pub(super) fn write_insert_row_sharded(
        &self,
        t: &ShardedTarget,
        document: Value,
        options: &MutationOptions,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        let mode = options.overwrite_mode.unwrap_or(OverwriteMode::Conflict);
        let key = document
            .get("_key")
            .and_then(|k| k.as_str())
            .map(str::to_string);
        let plain = |this: &Self, document: Value| -> DbResult<RowWrite> {
            Ok(RowWrite {
                old: None,
                new: Some(this.shard_insert(t, document)?),
                updated: false,
                skipped: false,
            })
        };

        let key = match (mode, key) {
            (OverwriteMode::Conflict, _) | (_, None) => return plain(self, document),
            (_, Some(key)) => key,
        };

        let existing = match self.shard_get(t, &key) {
            Ok(doc) => doc,
            Err(DbError::DocumentNotFound(_)) => {
                // Absent now; a concurrent insert of the same key between the
                // lookup and the write is treated as the key having existed.
                match plain(self, document.clone()) {
                    Err(DbError::ConflictError(_)) => self.shard_get(t, &key)?,
                    other => return other,
                }
            }
            Err(e) => return Err(e),
        };

        match mode {
            OverwriteMode::Ignore => Ok(RowWrite {
                old: want_old.then_some(existing),
                new: None,
                updated: false,
                skipped: true,
            }),
            OverwriteMode::Replace => {
                let body = replacement_body(document, &key, "INSERT")?;
                Ok(RowWrite {
                    old: want_old.then_some(existing),
                    new: Some(self.shard_replace(t, &key, body)?),
                    updated: true,
                    skipped: false,
                })
            }
            OverwriteMode::Update => {
                let mut write =
                    self.write_update_row_sharded(t, &key, document, false, options, false)?;
                write.old = want_old.then_some(existing);
                Ok(write)
            }
            OverwriteMode::Conflict => Err(DbError::ConflictError(format!(
                "Document with _key '{}' already exists",
                key
            ))),
        }
    }

    /// UPDATE (merge) or REPLACE the document `key` with `changes`.
    ///
    /// The storage merge is shallow and keeps nulls; when OPTIONS ask for
    /// something else the merged document is computed here and written with
    /// `insert_or_replace`. That path, like REPLACE, reads then writes, so a
    /// concurrent writer of the same document between the two can be lost.
    ///
    /// Write one row of an `UPDATE` / `REPLACE`, guarded as `guard` says.
    /// `None` when an [`RowGuard::IfUnchanged`] document has moved on:
    /// nothing is written, and the caller evaluates the row again
    /// (`update_guard.rs`). In a transaction a moved document fails the
    /// statement instead.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_update_row(
        &self,
        collection: &Collection,
        collection_name: &str,
        key: &str,
        changes: Value,
        replace: bool,
        options: &MutationOptions,
        want_old: bool,
        guard: RowGuard<'_>,
    ) -> DbResult<Option<RowWrite>> {
        let expected_rev = match guard {
            RowGuard::IfUnchanged(rev) => Some(rev),
            RowGuard::None | RowGuard::Locked => None,
        };
        let locked = matches!(guard, RowGuard::Locked);
        let statement = if replace { "REPLACE" } else { "UPDATE" };
        if !changes.is_object() {
            return Err(DbError::InvalidDocument(format!(
                "{}: changes must be an object",
                statement
            )));
        }

        if let Some(tw) = &self.tx_writer {
            if replace || *options != MutationOptions::default() {
                return Err(tx_unsupported(&format!(
                    "{} with REPLACE or OPTIONS",
                    statement
                )));
            }
            return self.write_row_tx(
                tw,
                collection,
                TxOp::Update {
                    key,
                    changes,
                    want_old,
                    expected_rev,
                },
            );
        }

        let written = |guarded: Guarded| match guarded {
            Guarded::Written(doc) => Some(doc),
            Guarded::Moved(_) => None,
        };
        let (old, doc) = if replace {
            // REPLACE requires the document to exist.
            let existing = collection.get(key)?;
            let body = replacement_body(changes, key, statement)?;
            let doc = match expected_rev {
                Some(rev) => match written(collection.replace_if_unchanged(key, rev, body)?) {
                    Some(doc) => doc,
                    None => return Ok(None),
                },
                None if locked => collection.replace_while_locked(key, body)?,
                None => collection.insert_or_replace(body)?,
            };
            (Some(existing.into_value()), doc)
        } else if options.needs_custom_merge() && expected_rev.is_none() && !locked {
            // The merge is computed here, from the document as it is read:
            // read and write it under the key's lock, or a write that lands
            // in between is replaced by one that never saw it (card #799).
            return collection.with_write_lock(key, || {
                self.write_update_row(
                    collection,
                    collection_name,
                    key,
                    changes,
                    replace,
                    options,
                    want_old,
                    RowGuard::Locked,
                )
            });
        } else if options.needs_custom_merge() {
            let existing = collection.get(key)?;
            if expected_rev.is_some_and(|rev| existing.revision() != rev) {
                return Ok(None);
            }
            let read_rev = existing.revision().to_string();
            let mut data = existing.data.as_object().cloned().unwrap_or_default();
            if let Value::Object(patch) = &changes {
                merge_patch(
                    &mut data,
                    patch,
                    options.keep_null.unwrap_or(true),
                    options.merge_objects.unwrap_or(false),
                    true,
                );
            }
            data.insert("_key".to_string(), Value::String(key.to_string()));
            let doc = match expected_rev {
                // The merge was made on `existing`: write it only over that.
                Some(_) => {
                    match written(collection.replace_if_unchanged(
                        key,
                        &read_rev,
                        Value::Object(data),
                    )?) {
                        Some(doc) => doc,
                        None => return Ok(None),
                    }
                }
                None if locked => collection.replace_while_locked(key, Value::Object(data))?,
                None => collection.insert_or_replace(Value::Object(data))?,
            };
            (Some(existing.into_value()), doc)
        } else {
            let old = if want_old {
                Some(collection.get(key)?.into_value())
            } else {
                None
            };
            let doc = match expected_rev {
                Some(rev) => match written(collection.update_if_unchanged(key, changes, rev)?) {
                    Some(doc) => doc,
                    None => return Ok(None),
                },
                None if locked => collection.update_while_locked(key, changes)?,
                None => collection.update(key, changes)?,
            };
            (old, doc)
        };

        let new_value = doc.into_value();
        self.log_mutation(collection_name, Operation::Update, key, Some(&new_value));
        Ok(Some(RowWrite {
            old: if want_old { old } else { None },
            new: Some(new_value),
            updated: true,
            skipped: false,
        }))
    }

    /// REMOVE the document `key`, reading its pre-image first when `OLD` is
    /// wanted.
    pub(super) fn write_remove_row(
        &self,
        collection: &Collection,
        collection_name: &str,
        key: &str,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        if let Some(tw) = &self.tx_writer {
            return self
                .write_row_tx(tw, collection, TxOp::Remove { key, want_old })
                .and_then(written_in_transaction);
        }
        let old = if want_old {
            Some(collection.get(key)?.into_value())
        } else {
            None
        };
        collection.delete(key)?;
        self.log_mutation(collection_name, Operation::Delete, key, None);
        Ok(RowWrite {
            old,
            new: None,
            updated: false,
            skipped: false,
        })
    }

    /// INSERT `document`, honouring `overwriteMode` when its `_key` exists.
    pub(super) fn write_insert_row(
        &self,
        collection: &Collection,
        collection_name: &str,
        document: Value,
        options: &MutationOptions,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        if let Some(tw) = &self.tx_writer {
            if *options != MutationOptions::default() {
                return Err(tx_unsupported("INSERT with OPTIONS"));
            }
            return self
                .write_row_tx(tw, collection, TxOp::Insert(document))
                .and_then(written_in_transaction);
        }
        let mode = options.overwrite_mode.unwrap_or(OverwriteMode::Conflict);
        let key = document
            .get("_key")
            .and_then(|k| k.as_str())
            .map(str::to_string);

        let key = match (mode, key) {
            (OverwriteMode::Conflict, _) | (_, None) => {
                return self.plain_insert(collection, collection_name, document);
            }
            (_, Some(key)) => key,
        };

        let existing = match collection.get(&key) {
            Ok(doc) => Some(doc),
            Err(DbError::DocumentNotFound(_)) => None,
            Err(e) => return Err(e),
        };

        let Some(existing) = existing else {
            // Absent now; a concurrent insert of the same key between the
            // lookup and the write surfaces as a conflict. Treat that like
            // the key having existed all along.
            match self.plain_insert(collection, collection_name, document.clone()) {
                Err(DbError::ConflictError(_)) => {}
                other => return other,
            }
            let raced = collection.get(&key)?;
            return self.overwrite_existing(
                collection,
                collection_name,
                &key,
                raced.into_value(),
                document,
                mode,
                options,
                want_old,
            );
        };

        self.overwrite_existing(
            collection,
            collection_name,
            &key,
            existing.into_value(),
            document,
            mode,
            options,
            want_old,
        )
    }

    /// `INSERT … OPTIONS {overwrite: true}` over several rows, written as
    /// batches instead of row by row (card #932): the documents whose key
    /// is not stored as one insert, then those whose key is stored as one
    /// replacement. Each row used to read the stored document whole, make
    /// its own write and its own entry in the replication log.
    ///
    /// `None` when the statement is not one this takes, and for a race it
    /// leaves to the row path, which the caller then runs: nothing has been
    /// written. Otherwise the documents inserted and replaced.
    pub(super) fn insert_replacing_in_batches(
        &self,
        collection: &Collection,
        collection_name: &str,
        document: &Expression,
        options: &MutationOptions,
        rows: &[super::super::Context],
    ) -> DbResult<Option<(usize, usize)>> {
        let replaces = MutationOptions {
            overwrite_mode: Some(OverwriteMode::Replace),
            ..MutationOptions::default()
        };
        // Rows that may read each other's writes go one at a time, as for a
        // plain INSERT.
        let batched = rows.len() > BATCH_ALWAYS || (rows.len() > 1 && !reads_stored_data(document));
        if self.tx_writer.is_some() || *options != replaces || !batched {
            return Ok(None);
        }

        let mut fresh: Vec<Value> = Vec::new();
        let mut bodies: Vec<(String, Value)> = Vec::new();
        let mut keys = std::collections::HashSet::new();
        for ctx in rows {
            let value = self.evaluate_expr_with_context(document, ctx)?;
            let Some(key) = value
                .get("_key")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                fresh.push(value);
                continue;
            };
            // The same key twice: the second replaces what the first wrote,
            // which only one row after the other does.
            if !keys.insert(key.clone()) {
                return Ok(None);
            }
            if collection.holds(&key)? {
                bodies.push((key.clone(), replacement_body(value, &key, "INSERT")?));
            } else {
                fresh.push(value);
            }
        }

        // The inserts first: a key taken since it was looked up refuses the
        // whole batch, and the statement goes row by row with nothing
        // written.
        let inserted = match collection.insert_batch(fresh) {
            Ok(docs) => docs,
            Err(e) if is_key_conflict(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        self.log_mutations_async(collection_name, Operation::Insert, &inserted);

        let mut replaced = 0;
        match collection.replace_batch(&bodies) {
            Ok(docs) => {
                replaced += docs.len();
                self.log_mutations_async(collection_name, Operation::Update, &docs);
            }
            // One was removed since it was looked up, and the batch wrote
            // nothing: each body goes the way a row does, which inserts it.
            Err(DbError::DocumentNotFound(_)) => {
                for (_, body) in bodies {
                    let write =
                        self.write_insert_row(collection, collection_name, body, options, false)?;
                    replaced += usize::from(write.updated);
                }
            }
            Err(e) => return Err(e),
        }
        let inserted = rows.len() - replaced;
        Ok(Some((inserted, replaced)))
    }

    fn plain_insert(
        &self,
        collection: &Collection,
        collection_name: &str,
        document: Value,
    ) -> DbResult<RowWrite> {
        let doc = collection.insert(document)?;
        let key = doc.key.clone();
        let new_value = doc.into_value();
        self.log_mutation(collection_name, Operation::Insert, &key, Some(&new_value));
        Ok(RowWrite {
            old: None,
            new: Some(new_value),
            updated: false,
            skipped: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn overwrite_existing(
        &self,
        collection: &Collection,
        collection_name: &str,
        key: &str,
        existing: Value,
        document: Value,
        mode: OverwriteMode,
        options: &MutationOptions,
        want_old: bool,
    ) -> DbResult<RowWrite> {
        match mode {
            OverwriteMode::Ignore => Ok(RowWrite {
                old: want_old.then_some(existing),
                new: None,
                updated: false,
                skipped: true,
            }),
            OverwriteMode::Replace => {
                let body = replacement_body(document, key, "INSERT")?;
                let new_value = collection.insert_or_replace(body)?.into_value();
                self.log_mutation(collection_name, Operation::Update, key, Some(&new_value));
                Ok(RowWrite {
                    old: want_old.then_some(existing),
                    new: Some(new_value),
                    updated: true,
                    skipped: false,
                })
            }
            OverwriteMode::Update => {
                let mut write = self
                    .write_update_row(
                        collection,
                        collection_name,
                        key,
                        document,
                        false,
                        options,
                        false,
                        RowGuard::None,
                    )?
                    .ok_or_else(|| {
                        DbError::InternalError("an unguarded update reported a conflict".into())
                    })?;
                write.old = want_old.then_some(existing);
                Ok(write)
            }
            OverwriteMode::Conflict => Err(DbError::ConflictError(format!(
                "Document with _key '{}' already exists",
                key
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn shallow_merge_replaces_nested_objects() {
        let mut t = obj(json!({"a": {"x": 1, "y": 2}, "b": 1}));
        merge_patch(&mut t, &obj(json!({"a": {"x": 9}})), true, false, true);
        assert_eq!(Value::Object(t), json!({"a": {"x": 9}, "b": 1}));
    }

    #[test]
    fn deep_merge_keeps_sibling_attributes() {
        let mut t = obj(json!({"a": {"x": 1, "y": 2}}));
        merge_patch(&mut t, &obj(json!({"a": {"x": 9}})), true, true, true);
        assert_eq!(Value::Object(t), json!({"a": {"x": 9, "y": 2}}));
    }

    #[test]
    fn keep_null_false_removes_attributes_at_every_level() {
        let mut t = obj(json!({"a": 1, "b": {"c": 1, "d": 2}}));
        merge_patch(
            &mut t,
            &obj(json!({"a": null, "b": {"c": null}})),
            false,
            true,
            true,
        );
        assert_eq!(Value::Object(t), json!({"b": {"d": 2}}));
    }

    #[test]
    fn keep_null_true_stores_null() {
        let mut t = obj(json!({"a": 1}));
        merge_patch(&mut t, &obj(json!({"a": null})), true, false, true);
        assert_eq!(Value::Object(t), json!({"a": null}));
    }

    #[test]
    fn system_attributes_in_patch_are_ignored() {
        let mut t = obj(json!({"a": 1}));
        merge_patch(
            &mut t,
            &obj(json!({"_key": "x", "_rev": "r"})),
            true,
            false,
            true,
        );
        assert_eq!(Value::Object(t), json!({"a": 1}));
    }

    #[test]
    fn edge_endpoints_in_patch_are_merged() {
        let mut t = obj(json!({"_from": "p/a", "_to": "p/b"}));
        merge_patch(
            &mut t,
            &obj(json!({"_from": "p/c", "_created_at": "x"})),
            true,
            false,
            true,
        );
        assert_eq!(Value::Object(t), json!({"_from": "p/c", "_to": "p/b"}));
    }

    #[test]
    fn replacement_body_pins_key_and_drops_server_attributes() {
        let body = replacement_body(
            json!({"_key": "other", "_rev": "r", "v": 1}),
            "k",
            "REPLACE",
        )
        .unwrap();
        assert_eq!(body, json!({"_key": "k", "v": 1}));
        assert!(replacement_body(json!(1), "k", "REPLACE").is_err());
    }

    #[test]
    fn selector_key_forms() {
        assert_eq!(selector_key(&json!("k"), "UPDATE").unwrap(), "k");
        assert_eq!(selector_key(&json!({"_key": "k"}), "UPDATE").unwrap(), "k");
        assert!(is_document_error(
            &selector_key(&json!(1), "UPDATE").unwrap_err()
        ));
    }
}
