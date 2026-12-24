//! A transaction another node committed, applied here as one storage write
//! (card #1076).
//!
//! Its writes arrive as log entries, one per document. Applied collection by
//! collection, as the replication worker does with other entries, a reader on
//! this node could see a transfer's accounts debited before its ledger line
//! arrived (observed on a three-node cluster: 2 reads in 8 745). Here every
//! collection's part is staged into one `KvBatch` under the keys' locks,
//! taken in collection-name order as a commit takes them, and written once.

use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::kv::KvBatch;
use crate::storage::serializer::{deserialize_doc, serialize_doc};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

/// One collection's share of a replicated transaction: each key's writes in
/// order, a document as its origin stored it (`Some`) or a delete (`None`),
/// and the instants its origin made them (`versioning::at_origin`).
pub struct ReplicatedWrites {
    pub collection: Collection,
    pub writes: Vec<(String, Option<Value>)>,
    pub stamps: HashMap<String, u64>,
}

/// What a staged write leaves to do once the batch is written.
enum Staged {
    Upsert {
        key: String,
        new: Value,
        old: Option<Value>,
    },
    Delete {
        key: String,
        old: Value,
    },
}

impl Collection {
    /// Whether this collection's writes can join a replicated group: not
    /// when they have a write path of their own (foreign keys, counter
    /// fields, blob chunks, time series).
    fn joins_replicated_group(&self) -> bool {
        self.fk().is_none()
            && self.counters().is_none()
            && !matches!(self.collection_type.read().as_str(), "blob" | "timeseries")
    }

    /// Stage `writes` into `batch`, as `upsert_replicated` and `delete_batch`
    /// would write them. The caller holds the keys' locks.
    fn stage_replicated(
        &self,
        writes: Vec<(String, Option<Value>)>,
        batch: &mut KvBatch,
    ) -> DbResult<Vec<Staged>> {
        let cf = self.live_cf()?;
        let versioned = self.is_versioned();
        let validates = self.get_cached_schema_validator()?.is_some();
        // What the earlier writes of this group left under a key: a second
        // write to it builds on that, not on what is stored.
        let mut current: HashMap<String, Option<Document>> = HashMap::new();
        let mut first_old: HashMap<String, Option<Value>> = HashMap::new();
        for (key, write) in writes {
            let before = match current.get(&key) {
                Some(doc) => doc.clone(),
                None => {
                    let stored = self
                        .db
                        .get_ks(&cf, Self::doc_key(&key))
                        .ok()
                        .flatten()
                        .and_then(|bytes| deserialize_doc(&bytes).ok());
                    first_old.insert(key.clone(), stored.as_ref().map(Document::to_value));
                    stored
                }
            };
            let after = match write {
                Some(mut data) => {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("_key".to_string(), Value::String(key.clone()));
                    }
                    let origin = super::crud::OriginStamp::of(&data);
                    let mut doc = match before.clone() {
                        // Older than the copy here: kept (card #1078).
                        Some(existing)
                            if origin.as_ref().is_some_and(|o| !o.newer_than(&existing)) =>
                        {
                            current.insert(key, Some(existing));
                            continue;
                        }
                        Some(mut existing) => {
                            // With its origin's revision, the whole
                            // document: what it lacks was removed.
                            if origin.is_some() {
                                existing.take_body(data);
                            } else {
                                existing.update(data);
                            }
                            existing
                        }
                        None => Document::with_key(&self.name, key.clone(), data),
                    };
                    if let Some(origin) = origin {
                        origin.stamp(&mut doc);
                    }
                    Some(doc)
                }
                None => None,
            };
            current.insert(key, after);
        }

        let mut staged = Vec::with_capacity(current.len());
        for (key, old) in first_old {
            let after = current.remove(&key).flatten();
            match (after, old) {
                (Some(doc), old) => {
                    let new = doc.to_value();
                    // Every write to it skipped as older (card #1078):
                    // nothing to write, version or announce.
                    if old.as_ref() == Some(&new) {
                        continue;
                    }
                    if validates {
                        self.validate_written(&new)?;
                    }
                    batch.put_ks(&cf, Self::doc_key(&key), &serialize_doc(&doc)?);
                    if versioned {
                        self.append_version_to_batch(batch, &cf, &key, Some(&new));
                    }
                    match &old {
                        Some(old) => self.add_update_entries(batch, &cf, &key, old, &new)?,
                        None => self.add_insert_entries(batch, &cf, &key, &new)?,
                    }
                    staged.push(Staged::Upsert { key, new, old });
                }
                (None, Some(old)) => {
                    batch.delete_ks(&cf, Self::doc_key(&key));
                    if versioned {
                        self.append_version_to_batch(batch, &cf, &key, None);
                    }
                    self.add_delete_entries(batch, &cf, &key, &old)?;
                    staged.push(Staged::Delete { key, old });
                }
                // Created and deleted within the transaction, or a delete
                // of a document this node does not have.
                (None, None) => {}
            }
        }
        Ok(staged)
    }

    /// What follows the write of [`Self::stage_replicated`]'s batch: the
    /// count, vector indexes, versions kept, and the change events.
    /// The count of [`Self::stage_replicated`]'s writes, taken while their
    /// keys are still held, so that a truncate never falls between the write
    /// and it (card #1241).
    fn count_replicated(&self, staged: &[Staged]) {
        let (mut inserted, mut deleted) = (0usize, 0usize);
        for write in staged {
            match write {
                Staged::Upsert { old: None, .. } => inserted += 1,
                Staged::Upsert { .. } => {}
                Staged::Delete { .. } => deleted += 1,
            }
        }
        if inserted > 0 {
            self.doc_count.fetch_add(inserted, Ordering::Relaxed);
        }
        if deleted > 0 {
            super::saturating_sub_usize(&self.doc_count, deleted);
        }
        if inserted + deleted > 0 {
            self.count_changed();
        }
    }

    fn finish_replicated(&self, staged: Vec<Staged>) {
        let versioned = self.is_versioned();
        let has_vectors = self.has_vector_indexes();
        for write in &staged {
            match write {
                Staged::Upsert { key, new, old } => {
                    if has_vectors {
                        match old {
                            Some(old) if self.vector_index_unchanged(old, new) => {}
                            Some(_) => {
                                self.update_vector_indexes_on_delete(key);
                                self.update_vector_indexes_on_upsert(key, new);
                            }
                            None => self.update_vector_indexes_on_upsert(key, new),
                        }
                    }
                    if versioned {
                        self.prune_versions(key);
                    }
                }
                Staged::Delete { key, .. } => {
                    if has_vectors {
                        self.update_vector_indexes_on_delete(key);
                    }
                    if versioned {
                        self.prune_versions(key);
                    }
                }
            }
        }
        if has_vectors {
            self.persist_vector_indexes_throttled();
        }
        for write in staged {
            let event = match write {
                Staged::Upsert { key, new, old } => ChangeEvent {
                    type_: if old.is_some() {
                        ChangeType::Update
                    } else {
                        ChangeType::Insert
                    },
                    key,
                    data: Some(new),
                    old_data: old,
                },
                Staged::Delete { key, old } => ChangeEvent {
                    type_: ChangeType::Delete,
                    key,
                    data: None,
                    old_data: Some(old),
                },
            };
            // Applied from another node, which fired its triggers already.
            let _ = crate::storage::change_hook::quietly(|| self.emit_change(event));
        }
    }
}

/// Apply the parts of a transaction another node committed as one storage
/// write: a reader on this node sees all of them or none. `Ok(false)`, with
/// nothing written, when a collection cannot join the group (see
/// `Collection::joins_replicated_group`): the caller then applies the parts
/// one by one, as it applies other entries. Each collection appears in one
/// part.
pub fn apply_replicated_group(mut parts: Vec<ReplicatedWrites>) -> DbResult<bool> {
    parts.retain(|part| !part.writes.is_empty());
    let Some(first) = parts.first() else {
        return Ok(true);
    };
    if !parts.iter().all(|p| p.collection.joins_replicated_group()) {
        return Ok(false);
    }
    let db = first.collection.db.clone();
    // Locked in collection-name order, as a commit locks them.
    parts.sort_by(|a, b| a.collection.name.cmp(&b.collection.name));
    let guards: Vec<_> = parts
        .iter()
        .map(|p| {
            p.collection
                .lock_keys(p.writes.iter().map(|(key, _)| key.as_str()))
        })
        .collect();

    let mut batch = KvBatch::default();
    let mut staged = Vec::with_capacity(parts.len());
    for part in &mut parts {
        let writes = std::mem::take(&mut part.writes);
        let stamps = std::mem::take(&mut part.stamps);
        let collection = &part.collection;
        staged.push(super::versioning::at_origin(stamps, || {
            collection.stage_replicated(writes, &mut batch)
        })?);
    }
    db.write(batch).map_err(|e| {
        DbError::InternalError(format!("Failed to write a replicated transaction: {}", e))
    })?;
    for (part, staged) in parts.iter().zip(&staged) {
        part.collection.count_replicated(staged);
    }
    drop(guards);
    for (part, staged) in parts.iter().zip(staged) {
        part.collection.finish_replicated(staged);
    }
    Ok(true)
}
