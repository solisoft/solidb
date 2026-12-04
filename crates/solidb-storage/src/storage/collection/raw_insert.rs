//! Inserts, bulk inserts and merge updates from the client's MessagePack.
//!
//! The same writes as [`Collection::insert_value`], [`Collection::insert_batch`]
//! and [`Collection::merge_update`], for documents that arrive as MessagePack
//! (`storage::raw_write`): the stored bytes are built from the client's bytes,
//! only the fields an index reads are decoded, and the reply is written from
//! the stored bytes (`raw_rows`). The keys, revisions, timestamps, stored
//! bytes, index entries, change events and errors are the decoded path's.
//!
//! Each returns `None`, before writing anything, where it does not apply —
//! a collection that is not a plain document collection, one with a schema,
//! versioning or a vector index, a document it cannot read this way — and
//! the caller then takes the decoded path.

use super::crud::key_exists_error;
use super::index_meta::IndexMetaSnapshot;
use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::kv::KvBatch;
use crate::storage::raw_rows::{write_row, RawShape};
use crate::storage::raw_write::{
    indexed_view, merge_fields, parse_stored_timestamp, write_api_value, CanonicalDoc, Header,
    KeyField,
};
use crate::storage::serializer::{
    deserialize_doc_as_value, serialize_doc_raw, stored_timestamp, write_msgpack, StoredDocRef,
};
use chrono::Utc;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// A UUID as its `to_string` writes it, without the formatting machinery.
fn uuid_text(id: uuid::Uuid) -> String {
    let mut buf = [0u8; uuid::fmt::Hyphenated::LENGTH];
    id.hyphenated().encode_lower(&mut buf).to_owned()
}

/// A new document's system fields, made as `Document::with_key` makes them.
struct NewHeader {
    key: String,
    id: String,
    rev: String,
    now: chrono::DateTime<Utc>,
    /// `now` as it is stored (created and updated alike).
    now_text: String,
}

impl NewHeader {
    fn new(collection: &str, key: String) -> Self {
        let mut id = String::with_capacity(collection.len() + 1 + key.len());
        id.push_str(collection);
        id.push('/');
        id.push_str(&key);
        let now = Utc::now();
        NewHeader {
            id,
            key,
            rev: uuid_text(uuid::Uuid::new_v4()),
            now_text: stored_timestamp(&now),
            now,
        }
    }

    fn view(&self) -> Header<'_> {
        Header {
            key: &self.key,
            id: &self.id,
            rev: &self.rev,
            created_at: self.now,
            updated_at: self.now,
        }
    }

    fn stored(&self, data: &[u8]) -> DbResult<Vec<u8>> {
        let t = &self.now_text;
        serialize_doc_raw(&self.key, &self.id, &self.rev, t, t, data)
    }

    /// The document's API value in MessagePack.
    fn reply(&self, stored: &[u8], data: &[u8]) -> DbResult<Vec<u8>> {
        let t = &self.now_text;
        api_bytes(stored, |out| {
            write_api_value(out, &self.key, &self.id, &self.rev, t, t, data)
        })
    }
}

/// A document's API value (`Document::to_value`) in MessagePack: written
/// from its parts by `write`, or failing that from its stored bytes.
fn api_bytes(stored: &[u8], write: impl FnOnce(&mut Vec<u8>) -> Option<()>) -> DbResult<Vec<u8>> {
    let mut out = Vec::with_capacity(stored.len() + 96);
    if write(&mut out).is_some() {
        return Ok(out);
    }
    out.clear();
    if write_row(stored, &RawShape::Whole, &mut out).is_some() {
        return Ok(out);
    }
    out.clear();
    write_msgpack(&mut out, &deserialize_doc_as_value(stored)?);
    Ok(out)
}

/// The value a change event carries for stored bytes.
fn event_value(stored: &[u8]) -> Value {
    deserialize_doc_as_value(stored).unwrap_or(Value::Null)
}

/// The key a document gets: the one given, else its `_key`, else a new one
/// (`take_key`), and whether it is a new one. `None` for a `_key` that is
/// not a string, which the decoded path reports.
///
/// A new key is a UUIDv7 made here: a millisecond and 74 random bits. No
/// stored document can hold it, so the write that follows does not look
/// for one — a read of the key through every level of the tree, per
/// document, which was 5% of a bulk load's processor.
fn document_key(given: Option<&str>, doc: &CanonicalDoc) -> Option<(String, bool)> {
    Some(match (given, &doc.key) {
        (Some(key), _) => (key.to_owned(), false),
        (None, KeyField::Str(key)) => (key.clone(), false),
        (None, KeyField::Absent) => (
            uuid_text(uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext))),
            true,
        ),
        (None, KeyField::Other) => return None,
    })
}

impl Collection {
    /// The index definitions, when writes to this collection can be built
    /// from the client's bytes: a document collection (an edge is
    /// validated), with no schema (it validates a decoded document), no
    /// versioning (its record holds one) and no vector index (it reads and
    /// writes beside the document).
    /// Whether this collection refuses every update of a document: a time
    /// series.
    pub fn refuses_updates(&self) -> bool {
        self.collection_type.read().as_str() == "timeseries"
    }

    pub fn raw_write_ready(&self) -> Option<Arc<IndexMetaSnapshot>> {
        // A time series collection stores what a document collection
        // stores; what it refuses is an update, which the caller sends the
        // decoded way for its error (`refuses_updates`).
        let (caps, meta) = self.capabilities();
        if caps.intersects(super::caps::CollectionCaps::RAW_WRITE_BLOCKERS) {
            return None;
        }
        let meta = meta?;
        // A foreign key is checked on the indexed view, which holds its
        // field as long as its index is there.
        if caps.contains(super::caps::CollectionCaps::FOREIGN_KEYS) {
            if let Some(links) = self.fk() {
                let read = |field: &String| meta.read_fields.contains(field);
                if !links.outgoing.iter().all(|link| read(&link.key.field)) {
                    return None;
                }
            }
        }
        Some(meta)
    }

    /// [`Self::insert_value`] for a document already in its stored form,
    /// `key` overriding its `_key` as the driver's key does. Returns the key
    /// and the document's API value in MessagePack.
    pub fn insert_raw(
        &self,
        meta: &IndexMetaSnapshot,
        key: Option<&str>,
        doc: &CanonicalDoc,
    ) -> Option<DbResult<(String, Vec<u8>)>> {
        let (key, fresh) = document_key(key, doc)?;
        let header = NewHeader::new(&self.name, key);
        let view = indexed_view(&header.view(), &doc.data, &meta.read_fields)?;
        if let Err(e) = self.check_field_rules(&view) {
            return Some(Err(e));
        }
        let stored = match header.stored(&doc.data) {
            Ok(stored) => stored,
            Err(e) => return Some(Err(e)),
        };
        let written = self.with_key_locked(&header.key, || {
            self.insert_raw_locked(meta, &header.key, &stored, &view, fresh)
        });
        match written {
            Ok(false) => None,
            written => Some(
                written
                    .and_then(|_| header.reply(&stored, &doc.data))
                    .map(|reply| (header.key, reply)),
            ),
        }
    }

    /// `insert_locked` for stored bytes; the caller holds the key's lock.
    /// `fresh`: the key was made for this document (see `document_key`).
    fn insert_raw_locked(
        &self,
        meta: &IndexMetaSnapshot,
        key: &str,
        stored: &[u8],
        view: &Value,
        fresh: bool,
    ) -> DbResult<bool> {
        // The caller holds the key: definitions changed since `meta` was
        // read send the document down the decoded path (card #1230).
        if !self.index_meta_is(Some(meta)) {
            return Ok(false);
        }
        let tokens = self.unique_tokens(view);
        let _unique_guard = self.lock_unique_tokens(&tokens);

        let db = &self.db;
        let cf = self.live_cf()?;

        // Audit D1: an existing key is a conflict, never an overwrite.
        if !fresh
            && db
                .get_pinned_ks(&cf, Self::doc_key(key))
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to check existing key: {}", e))
                })?
                .is_some()
        {
            return Err(key_exists_error(key));
        }
        if !tokens.is_empty() {
            self.check_unique_constraints(key, view)?;
        }
        self.check_references(key, view, None, |_| false)?;

        let mut batch = KvBatch::default();
        batch.put_ks(&cf, Self::doc_key(key), stored);
        self.add_insert_entries_with(Some(meta), &mut batch, &cf, key, view)?;
        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to insert document: {}", e)))?;

        self.increment_count();
        self.publish_change(key, || ChangeEvent {
            type_: ChangeType::Insert,
            key: key.to_string(),
            data: Some(event_value(stored)),
            old_data: None,
        });
        Ok(true)
    }

    /// [`Self::insert_batch`] for documents already in their stored form.
    /// Returns how many were written.
    pub fn insert_batch_raw(
        &self,
        meta: &IndexMetaSnapshot,
        docs: &[CanonicalDoc],
    ) -> Option<DbResult<usize>> {
        if docs.is_empty() {
            return Some(Ok(0));
        }

        // Pass 1: keys in batch order, the first problem reported.
        let mut headers: Vec<NewHeader> = Vec::with_capacity(docs.len());
        let mut batch_keys: HashSet<String> = HashSet::new();
        let mut all_fresh = true;
        for doc in docs {
            let (key, fresh) = document_key(None, doc)?;
            all_fresh &= fresh;
            // (A key made here repeats no other.)
            if !fresh && !batch_keys.insert(key.clone()) {
                return Some(Err(DbError::InvalidDocument(format!(
                    "Duplicate _key '{}' within batch",
                    key
                ))));
            }
            headers.push(NewHeader::new(&self.name, key));
        }
        let views: Vec<Value> = headers
            .iter()
            .zip(docs)
            .map(|(header, doc)| indexed_view(&header.view(), &doc.data, &meta.read_fields))
            .collect::<Option<_>>()?;
        if let Some(e) = views
            .iter()
            .find_map(|view| self.check_field_rules(view).err())
        {
            return Some(Err(e));
        }
        self.insert_batch_raw_checked(meta, docs, &headers, &views, all_fresh)
            .transpose()
    }

    fn insert_batch_raw_checked(
        &self,
        meta: &IndexMetaSnapshot,
        docs: &[CanonicalDoc],
        headers: &[NewHeader],
        views: &[Value],
        all_fresh: bool,
    ) -> DbResult<Option<usize>> {
        let tokens: Vec<String> = views.iter().flat_map(|v| self.unique_tokens(v)).collect();

        // Pass 2, before any lock, as in `insert_batch`.
        let db = &self.db;
        let cf = self.live_cf()?;
        let mut batch = KvBatch::default();
        let mut stored: Vec<Vec<u8>> = Vec::with_capacity(docs.len());
        let mut doc_keys: Vec<Vec<u8>> = Vec::with_capacity(docs.len());
        for ((header, doc), view) in headers.iter().zip(docs).zip(views) {
            let bytes = header.stored(&doc.data)?;
            let doc_key = Self::doc_key(&header.key);
            batch.put_ks(&cf, &doc_key, &bytes);
            self.add_insert_entries_with(Some(meta), &mut batch, &cf, &header.key, view)?;
            stored.push(bytes);
            doc_keys.push(doc_key);
        }

        let _gate = self.enter_gate(false)?;
        let key_guard = self.lock_keys(headers.iter().map(|h| h.key.as_str()));
        let unique_guard = self.lock_unique_tokens(&tokens);
        // Staged before the locks: definitions changed since send the batch
        // down the decoded path (card #1230).
        if !self.index_meta_is(Some(meta)) {
            return Ok(None);
        }
        if self.fk().is_some() {
            for (header, view) in headers.iter().zip(views) {
                self.check_references(&header.key, view, None, |other| {
                    headers.iter().any(|h| h.key == other)
                })?;
            }
        }

        // Keys made for this batch are in no stored document.
        let existing = if all_fresh {
            doc_keys.iter().map(|_| Ok(None)).collect()
        } else {
            db.multi_get_ks(&cf, &doc_keys)
        };
        let mut claimed: HashSet<String> = HashSet::new();
        for ((header, view), found) in headers.iter().zip(views).zip(existing) {
            let key = &header.key;
            if found
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to check existing key: {}", e))
                })?
                .is_some()
            {
                return Err(key_exists_error(key));
            }
            if !tokens.is_empty() {
                self.check_unique_constraints(key, view)?;
                for token in self.unique_tokens(view) {
                    if !claimed.insert(token) {
                        return Err(DbError::InvalidDocument(format!(
                            "Unique constraint violated: document '{}' repeats a unique value used earlier in the same batch",
                            key
                        )));
                    }
                }
            }
        }

        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to batch insert: {}", e)))?;
        // The count under the keys: see `insert_batch` (card #1241).
        let count = docs.len();
        self.doc_count.fetch_add(count, Ordering::Relaxed);
        self.count_changed();
        drop(unique_guard);
        drop(key_guard);
        self.persist_vector_indexes_throttled();

        let span = super::crud::key_span(headers.iter().map(|h| h.key.as_str()));
        self.publish_changes(span, true, || {
            headers
                .iter()
                .zip(&stored)
                .map(|(header, bytes)| ChangeEvent {
                    type_: ChangeType::Insert,
                    key: header.key.clone(),
                    data: Some(event_value(bytes)),
                    old_data: None,
                })
        });
        Ok(Some(count))
    }

    /// [`Self::merge_update`] with `changes` already in stored form (system
    /// fields left out): the stored fields are merged as MessagePack, and
    /// only the indexed fields of either version are decoded. Returns the
    /// new document's API value in MessagePack.
    pub fn merge_update_raw(
        &self,
        meta: &IndexMetaSnapshot,
        key: &str,
        changes: &CanonicalDoc,
    ) -> Option<DbResult<Vec<u8>>> {
        let written = self.with_key_locked(key, || {
            // What `get` reads and how it fails.
            let cf = self.live_cf()?;
            // Read in place: the stored bytes are only parsed and copied from.
            let old = self
                .db
                .get_pinned_ks(&cf, Self::doc_key(key))
                .map_err(|e| DbError::InternalError(format!("Failed to get document: {}", e)))?
                .ok_or_else(|| DbError::DocumentNotFound(key.to_string()))?;
            self.merge_raw_locked(meta, key, &old, &changes.data)
        });
        match written {
            Ok(Some(reply)) => Some(Ok(reply)),
            // Not readable this way: nothing was written.
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }

    fn merge_raw_locked(
        &self,
        meta: &IndexMetaSnapshot,
        key: &str,
        old: &[u8],
        changes: &[u8],
    ) -> DbResult<Option<Vec<u8>>> {
        let Some(doc) = StoredDocRef::parse(old) else {
            return Ok(None);
        };
        let text = |b| std::str::from_utf8(b).ok();
        let (Some(doc_key), Some(id), Some(old_rev)) = (text(doc.key), text(doc.id), text(doc.rev))
        else {
            return Ok(None);
        };
        let (Some(created_at), Some(old_updated_at)) = (
            parse_stored_timestamp(doc.created_at),
            parse_stored_timestamp(doc.updated_at),
        ) else {
            return Ok(None);
        };
        let Some(data) = merge_fields(doc.data, changes) else {
            return Ok(None);
        };
        let old_header = Header {
            key: doc_key,
            id,
            rev: old_rev,
            created_at,
            updated_at: old_updated_at,
        };
        // As `Document::update`: a new revision, and now (or just after the
        // version it replaces) as the update time.
        let rev = uuid_text(uuid::Uuid::new_v4());
        let updated_at = crate::storage::document::Document::after(old_updated_at);
        let new_header = Header {
            key: doc_key,
            id,
            rev: &rev,
            created_at,
            updated_at,
        };
        let (Some(old_view), Some(new_view)) = (
            indexed_view(&old_header, doc.data, &meta.read_fields),
            indexed_view(&new_header, &data, &meta.read_fields),
        ) else {
            return Ok(None);
        };
        self.check_field_rules(&new_view)?;
        let (created_text, updated_text) =
            (stored_timestamp(&created_at), stored_timestamp(&updated_at));
        let stored = serialize_doc_raw(doc_key, id, &rev, &created_text, &updated_text, &data)?;

        self.write_update_core(key, &old_view, &stored, &new_view)?;
        self.publish_change(key, || ChangeEvent {
            type_: ChangeType::Update,
            key: key.to_string(),
            data: Some(event_value(&stored)),
            old_data: Some(event_value(old)),
        });
        api_bytes(&stored, |out| {
            write_api_value(out, doc_key, id, &rev, &created_text, &updated_text, &data)
        })
        .map(Some)
    }
}
