use super::counters::Numbering;
use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::blocks::Wrote;
use crate::storage::kv::KvBatch;
use crate::storage::kv::{Direction, IterMode, KvReadOptions, KvSnapshot};
use crate::storage::serializer::{
    deserialize_doc, deserialize_doc_as_value, deserialize_doc_projected, serialize_doc,
};
use crate::storage::unlogged;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

const DATA_RANGES: [(&[u8], &[u8]); 12] = [
    (b"doc:", b"doc;"),         // documents + legacy TTL expiry entries
    (b"ttl_exp:", b"ttl_exp;"), // TTL expiry entries
    (b"idx:", b"idx;"),         // persistent / hash index entries
    (b"geo:", b"geo;"),         // geo index entries
    (b"ft:", b"ft;"),           // fulltext n-gram entries
    (b"ft_term:", b"ft_term;"), // fulltext term -> doc entries
    (b"blo:", b"blo;"),         // blob chunks
    (b"blo_tmp:", b"blo_tmp;"), // resumable-upload temp chunks
    (b"blo_idx:", b"blo_idx;"), // blob bloom-filter index
    (b"cfo_idx:", b"cfo_idx;"), // cuckoo-filter index
    // History of documents that no longer exist has no subject, and
    // would let an `AS OF` read resurrect them. Kept when the
    // collection is versioned, with a tombstone for each document.
    (b"docv:", b"docv;"),
    // Markers for documents that are gone can never complete.
    (b"embed_pending:", b"embed_pending;"),
];

/// The error for an insert whose `_key` is already taken. Single-document and
/// batch inserts return the same conflict (audit D1: the single path used to
/// overwrite silently, leaving the old document's index entries behind).
pub(super) fn key_exists_error(key: &str) -> DbError {
    DbError::ConflictError(format!("Document with _key '{}' already exists", key))
}

/// Whether `key` is a UUID as the server writes one: 36 characters,
/// lowercase hexadecimal, hyphenated. Only those sort by their value.
fn is_canonical_uuid(key: &str) -> bool {
    key.len() == 36
        && key.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// Remove and return `_key` from `data`, or generate a UUIDv7 key.
fn take_key(data: &mut Value) -> DbResult<String> {
    // A document is an object. A number, a string or an array used to be
    // stored as a document with no attribute at all: the value was dropped
    // and the write reported as done (card #941).
    let Some(obj) = data.as_object_mut() else {
        return Err(DbError::InvalidDocument(format!(
            "the document must be an object, got {}",
            match data {
                Value::Null => "null",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Array(_) => "an array",
                Value::Object(_) => "an object",
            }
        )));
    };
    if let Some(key_value) = obj.remove("_key") {
        return match key_value.as_str() {
            Some(key_str) => Ok(key_str.to_string()),
            None => Err(DbError::InvalidDocument(
                "_key must be a string".to_string(),
            )),
        };
    }
    Ok(uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext)).to_string())
}

/// A document a batch update is about to write: as it is stored, as it
/// will be, and both as whole values when something reads more of a
/// document than its attributes.
struct PendingUpdate {
    key: String,
    old: Document,
    new: Document,
    old_full: Option<Value>,
    new_full: Option<Value>,
}

impl PendingUpdate {
    fn old_view(&self) -> &Value {
        self.old_full.as_ref().unwrap_or(&self.old.data)
    }

    fn new_view(&self) -> &Value {
        self.new_full.as_ref().unwrap_or(&self.new.data)
    }
}

/// What a single-document write hands back to its caller.
#[derive(Clone, Copy)]
enum Returning {
    Document,
    /// The API value (`Document::to_value`), built by moving the document's
    /// fields rather than copying them.
    Value,
}

enum Written {
    Document(Document),
    Value(Value),
}

impl Written {
    fn into_document(self) -> Document {
        match self {
            Written::Document(doc) => doc,
            Written::Value(_) => unreachable!("asked for the document"),
        }
    }

    fn into_value(self) -> Value {
        match self {
            Written::Value(value) => value,
            Written::Document(doc) => doc.into_value(),
        }
    }

    /// A copy of the value, for a change event.
    fn to_value(&self) -> Value {
        match self {
            Written::Document(doc) => doc.to_value(),
            Written::Value(value) => value.clone(),
        }
    }
}

/// The revision and timestamps a replicated document arrives with.
pub(super) struct OriginStamp {
    rev: String,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl OriginStamp {
    /// `None` when the payload carries no `_rev`: it is not a whole
    /// document as its origin stored it.
    pub(super) fn of(data: &Value) -> Option<Self> {
        let rev = data.get("_rev")?.as_str()?.to_string();
        let parse = |field: &str| {
            data.get(field)
                .and_then(Value::as_str)
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.with_timezone(&chrono::Utc))
        };
        Some(Self {
            rev,
            created_at: parse("_created_at"),
            updated_at: parse("_updated_at"),
        })
    }

    /// Whether this copy of a document is newer than `existing`: by
    /// `_updated_at`, then `_rev`. Every node keeps the newer one, whatever
    /// order the writes arrive in, and so ends with the same (card #1078).
    /// A stamp without a time is taken as newer, as before.
    pub(super) fn newer_than(&self, existing: &Document) -> bool {
        match self.updated_at {
            Some(at) => (at, self.rev.as_str()) > (existing.updated_at, existing.rev.as_str()),
            None => true,
        }
    }

    pub(super) fn stamp(self, doc: &mut Document) {
        doc.rev = self.rev;
        if let Some(at) = self.created_at {
            doc.created_at = at;
        }
        if let Some(at) = self.updated_at {
            doc.updated_at = at;
        }
    }
}

impl Collection {
    // ==================== Basic CRUD ====================

    pub fn live_cf(&self) -> DbResult<KsCf<'_>> {
        self.ks.live(&self.db, &self.name)
    }

    /// Get a document by key
    pub fn get(&self, key: &str) -> DbResult<Document> {
        // Lock-free: RocksDB is thread-safe for reads
        let db = &self.db;
        let cf = self.live_cf()?;

        let bytes = db
            .get_ks(&cf, Self::doc_key(key))
            .map_err(|e| DbError::InternalError(format!("Failed to get document: {}", e)))?
            .ok_or_else(|| DbError::DocumentNotFound(key.to_string()))?;

        let doc = deserialize_doc(&bytes)?;
        Ok(doc)
    }

    /// Whether a document is stored under `key`, without decoding it.
    pub fn holds(&self, key: &str) -> DbResult<bool> {
        let cf = self.live_cf()?;
        self.db
            .get_pinned_ks(&cf, Self::doc_key(key))
            .map(|bytes| bytes.is_some())
            .map_err(|e| DbError::InternalError(format!("Failed to get document: {}", e)))
    }

    /// [`Self::get`] as the API value (`Document::to_value`), decoded straight
    /// from the stored bytes: no `Document`, and no timestamp parse and
    /// re-format. For callers that only return the document.
    pub fn get_value(&self, key: &str) -> DbResult<Value> {
        let cf = self.live_cf()?;
        let bytes = self
            .db
            .get_pinned_ks(&cf, Self::doc_key(key))
            .map_err(|e| DbError::InternalError(format!("Failed to get document: {}", e)))?
            .ok_or_else(|| DbError::DocumentNotFound(key.to_string()))?;
        deserialize_doc_as_value(&bytes)
    }

    /// [`Self::get_value`] with only `fields` kept (data and system fields
    /// alike), the others stepped over in the stored bytes rather than
    /// decoded: the same values for the fields it keeps
    /// ([`deserialize_doc_projected`]).
    pub fn get_value_projected(&self, key: &str, fields: &[String]) -> DbResult<Value> {
        let cf = self.live_cf()?;
        let bytes = self
            .db
            .get_pinned_ks(&cf, Self::doc_key(key))
            .map_err(|e| DbError::InternalError(format!("Failed to get document: {}", e)))?
            .ok_or_else(|| DbError::DocumentNotFound(key.to_string()))?;
        deserialize_doc_projected(&bytes, fields)
    }

    /// [`Self::get_value_projected`] for several keys, read as one batch:
    /// each document's `fields`, or `None` where it is absent or cannot be
    /// read, in the order of `keys`.
    pub fn get_values_projected(
        &self,
        keys: &[&str],
        fields: &[String],
    ) -> DbResult<Vec<Option<Value>>> {
        let cf = self.live_cf()?;
        let doc_keys: Vec<Vec<u8>> = keys.iter().map(|key| Self::doc_key(key)).collect();
        Ok(self
            .db
            .multi_get_pinned_ks(&cf, &doc_keys)
            .into_iter()
            .map(|found| {
                let bytes = found.ok()??;
                deserialize_doc_projected(&bytes, fields).ok()
            })
            .collect())
    }

    /// Get multiple documents by keys
    /// [`Self::get_value`] for several keys, read as one batch: each
    /// document, or `None` where it is absent or cannot be read, in the
    /// order of `keys`.
    pub fn get_values(&self, keys: &[&str]) -> DbResult<Vec<Option<Value>>> {
        let cf = self.live_cf()?;
        let doc_keys: Vec<Vec<u8>> = keys.iter().map(|key| Self::doc_key(key)).collect();
        Ok(self
            .db
            .multi_get_pinned_ks(&cf, &doc_keys)
            .into_iter()
            .map(|found| deserialize_doc_as_value(&found.ok()??).ok())
            .collect())
    }

    /// Resolve document keys from an index scan at its own snapshot. A
    /// missing or unreadable document cannot silently shorten an ordered page.
    pub fn get_many_at(
        &self,
        snapshot: &KvSnapshot<'_>,
        keys: &[String],
    ) -> DbResult<Vec<Document>> {
        let cf = self.live_cf()?;
        let ids: Vec<_> = keys.iter().map(|k| Self::doc_key(k)).collect();
        cf.multi_get_at(snapshot, &ids)?
            .into_iter()
            .zip(keys)
            .map(|(hit, key)| {
                let bytes = hit.ok_or_else(|| DbError::DocumentNotFound(key.clone()))?;
                deserialize_doc(&bytes)
            })
            .collect()
    }

    pub fn get_many(&self, keys: &[String]) -> Vec<Document> {
        keys.iter().filter_map(|k| self.get(k).ok()).collect()
    }

    // ---------- per-document derived entries (idx / geo / ft / ttl) ----------

    pub(super) fn add_insert_entries(
        &self,
        batch: &mut KvBatch,
        cf: &KsCf,
        key: &str,
        doc_value: &Value,
    ) -> DbResult<()> {
        let meta = self.index_meta();
        self.add_insert_entries_with(meta.as_deref(), batch, cf, key, doc_value)
    }

    /// [`Self::add_insert_entries`] with the index definitions in hand
    /// (`None`: they could not be read).
    pub(super) fn add_insert_entries_with(
        &self,
        meta: Option<&super::index_meta::IndexMetaSnapshot>,
        batch: &mut KvBatch,
        cf: &KsCf,
        key: &str,
        doc_value: &Value,
    ) -> DbResult<()> {
        let (regular, geo) = match meta {
            Some(meta) => Self::index_entries_for_insert(meta, key, doc_value)?,
            None => self.compute_index_entries_for_insert(key, doc_value)?,
        };
        for (entry_key, entry_value) in regular.into_iter().chain(geo) {
            batch.put_ks(cf, entry_key, entry_value);
        }
        // Fulltext and TTL entries only where such an index exists: each
        // lookup copies its definitions.
        if meta.as_ref().is_none_or(|m| !m.fulltext.is_empty()) {
            for (entry_key, entry_value) in self.compute_fulltext_entries_for_insert(key, doc_value)
            {
                batch.put_ks(cf, entry_key, entry_value);
            }
        }
        if meta.as_ref().is_none_or(|m| !m.ttl.is_empty()) {
            for (entry_key, _) in self.compute_ttl_expiry_entries_for_insert(key, doc_value) {
                batch.put_ks(cf, entry_key, b"");
            }
        }
        Ok(())
    }

    pub(super) fn add_update_entries(
        &self,
        batch: &mut KvBatch,
        cf: &KsCf,
        key: &str,
        old_value: &Value,
        new_value: &Value,
    ) -> DbResult<()> {
        // Removals strictly before additions: an unchanged entry appears in
        // both lists and must end up present.
        let (entries_to_add, keys_to_remove, geo_entries_to_add, geo_keys_to_remove) =
            self.compute_index_entries_for_update(key, old_value, new_value)?;
        for key_to_remove in keys_to_remove.into_iter().chain(geo_keys_to_remove) {
            batch.delete_ks(cf, key_to_remove);
        }
        for (entry_key, entry_value) in entries_to_add.into_iter().chain(geo_entries_to_add) {
            batch.put_ks(cf, entry_key, entry_value);
        }

        let (ft_to_add, ft_to_remove) =
            self.compute_fulltext_entries_for_update(key, old_value, new_value);
        for key_to_remove in ft_to_remove {
            batch.delete_ks(cf, key_to_remove);
        }
        for (entry_key, entry_value) in ft_to_add {
            batch.put_ks(cf, entry_key, entry_value);
        }

        let (ttl_to_add, ttl_to_remove) =
            self.compute_ttl_expiry_entries_for_update(key, old_value, new_value);
        for key_to_remove in ttl_to_remove {
            batch.delete_ks(cf, key_to_remove);
        }
        for (entry_key, _) in ttl_to_add {
            batch.put_ks(cf, entry_key, b"");
        }
        Ok(())
    }

    pub(super) fn add_delete_entries(
        &self,
        batch: &mut KvBatch,
        cf: &KsCf,
        key: &str,
        doc_value: &Value,
    ) -> DbResult<()> {
        let (regular_keys, geo_keys) = self.compute_index_entries_for_delete(key, doc_value)?;
        for key_to_remove in regular_keys.into_iter().chain(geo_keys) {
            batch.delete_ks(cf, key_to_remove);
        }
        for key_to_remove in self.compute_fulltext_entries_for_delete(key, doc_value) {
            batch.delete_ks(cf, key_to_remove);
        }
        for key_to_remove in self.compute_ttl_expiry_entries_for_delete(key, doc_value) {
            batch.delete_ks(cf, key_to_remove);
        }
        Ok(())
    }

    /// Run a single-document write under its key stripe, then give the
    /// vector indexes their throttled persist once the stripe is released
    /// (audit D9: only the batch paths used to persist, so single-document
    /// vector changes waited for shutdown). The persist can serialize a whole
    /// index; holding the stripe through it would stall that key's writers.
    pub(super) fn with_key_locked<T>(
        &self,
        key: &str,
        f: impl FnOnce() -> DbResult<T>,
    ) -> DbResult<T> {
        let result = {
            // Before the key: a delete that cascades holds the gate
            // exclusively and takes no key lock of its own.
            let _gate = self.enter_gate(false)?;
            let _key_guard = self.lock_keys([key]);
            f()
        };
        if result.is_ok() {
            self.persist_vector_indexes_throttled();
        }
        result
    }

    // ---------- insert ----------

    /// Insert a new document. Fails with a conflict if `_key` exists; use
    /// [`Collection::insert_or_replace`] where overwriting is intended.
    pub fn insert(&self, data: Value) -> DbResult<Document> {
        self.insert_internal(data, true, Returning::Document)
            .map(|(_, written)| written.into_document())
    }

    /// [`Self::insert`], returning the document's key and the stored document
    /// as the API shows it (`Document::to_value`). The value is built from the
    /// document itself rather than copied from it, for a caller that only
    /// answers with it.
    pub fn insert_value(&self, data: Value) -> DbResult<(String, Value)> {
        self.insert_internal(data, true, Returning::Value)
            .map(|(key, written)| (key, written.into_value()))
    }

    /// Insert a new document without updating indexes (for bulk loads)
    pub fn insert_no_index(&self, data: Value) -> DbResult<Document> {
        self.insert_internal(data, false, Returning::Document)
            .map(|(_, written)| written.into_document())
    }

    /// Internal insert implementation with atomic document + index writes
    fn insert_internal(
        &self,
        mut data: Value,
        update_indexes: bool,
        returning: Returning,
    ) -> DbResult<(String, Written)> {
        self.ensure_writable_rows()?;
        // Validate edge documents
        if self.collection_type.read().as_str() == "edge" {
            self.validate_edge_document(&data)?;
        }
        let counters = self.counters();
        if let Some(defs) = &counters {
            self.expect_numbers(defs, &mut data)?;
        }

        // Validate against JSON schema if defined
        if let Some(validator) = self.get_cached_schema_validator()? {
            validator.validate(&data).map_err(|e| {
                DbError::InvalidDocument(format!("Schema validation failed: {}", e))
            })?;
        }

        let key = take_key(&mut data)?;
        let Some(defs) = counters else {
            let doc = Document::with_key(&self.name, key.clone(), data);
            let written = self.with_key_locked(&key, || {
                self.insert_locked(doc, update_indexes, returning, None)
            })?;
            return Ok((key, written));
        };

        // A numbered insert: the gate, then the counters' lock, then the
        // key. The number is in the document before its unique values are
        // read, and the lock is held until the batch is written.
        let _gate = self.enter_gate(false)?;
        let numbering = self.number(&defs, std::iter::once(&mut data))?;
        let doc = Document::with_key(&self.name, key.clone(), data);
        let written = self.with_key_locked(&key, || {
            self.insert_locked(doc, true, returning, Some(&numbering))
        })?;
        numbering.settle(self)?;
        Ok((key, written))
    }

    /// What index maintenance reads of `doc`: the whole value when the
    /// collection records versions (the record holds it), otherwise only
    /// the fields some definition reads.
    fn write_view(&self, doc: &Document, versioned: bool) -> Value {
        match self.index_meta() {
            Some(meta) if !versioned => Self::indexed_view(doc, &meta),
            _ => doc.to_value(),
        }
    }

    /// Drop the cached query results and tell the change subscribers, if
    /// there are any, after a committed write. The event's values are only
    /// built for a subscriber: one that subscribes after this check did so
    /// after the commit, and reads it.
    pub(super) fn publish_change(&self, key: &str, event: impl FnOnce() -> ChangeEvent) {
        self.publish_changes(Wrote::Key(key), true, || std::iter::once(event()));
    }

    /// [`Self::publish_change`] for the events of one batch: the cached
    /// results are dropped once for them all. `keys` says which documents
    /// were written, for what is kept by key range (`storage::blocks`);
    /// `seal` lets this thread seal a block of them, which a thread that
    /// others wait for must not.
    pub(super) fn publish_changes<I: IntoIterator<Item = ChangeEvent>>(
        &self,
        keys: Wrote<'_>,
        seal: bool,
        events: impl FnOnce() -> I,
    ) {
        self.column_blocks_wrote(keys, seal);
        self.invalidate_cached_queries();
        // The events are built for the changefeed's subscribers and for
        // the server's hook (its triggers, card #1215), only when one wants
        // them.
        let hook = crate::storage::change_hook::hook_for(&self.db, &self.name);
        let listening = self.change_sender.receiver_count() > 0;
        if listening || hook.is_some() {
            for event in events() {
                if let Some(hook) = &hook {
                    hook.changed(&self.name, &event);
                }
                if listening {
                    let _ = self.change_sender.send(event);
                }
            }
        }
    }

    /// Insert `doc`; the caller holds its key stripe (audit D4).
    /// `numbering` holds the numbers `doc` was given, whose states are
    /// written with it.
    fn insert_locked(
        &self,
        doc: Document,
        update_indexes: bool,
        returning: Returning,
        numbering: Option<&Numbering>,
    ) -> DbResult<Written> {
        let key = doc.key.clone();
        let versioned = self.is_versioned();
        let doc_value = self.write_view(&doc, versioned);

        let tokens = if update_indexes {
            self.unique_tokens(&doc_value)
        } else {
            Vec::new()
        };
        let _unique_guard = self.lock_unique_tokens(&tokens);

        let db = &self.db;
        let cf = self.live_cf()?;

        // Audit D1: an existing key is a conflict, never an overwrite.
        if db
            .get_pinned_ks(&cf, Self::doc_key(&key))
            .map_err(|e| DbError::InternalError(format!("Failed to check existing key: {}", e)))?
            .is_some()
        {
            return Err(key_exists_error(&key));
        }

        if !tokens.is_empty() {
            self.check_unique_constraints(&key, &doc_value)?;
        }
        self.check_references(&key, &doc.data, None, |_| false)?;

        let doc_bytes = serialize_doc(&doc)?;

        // Build KvBatch with document and all index entries atomically
        let mut batch = KvBatch::default();
        batch.put_ks(&cf, Self::doc_key(&key), &doc_bytes);

        // Record a version in the same atomic batch (if versioning is enabled).
        if versioned {
            self.append_version_to_batch(&mut batch, &cf, &key, Some(&doc_value));
        }

        if update_indexes {
            self.add_insert_entries(&mut batch, &cf, &key, &doc_value)?;
        }

        unlogged::note(
            db,
            &mut batch,
            &self.name,
            false,
            [key.as_str()].into_iter(),
        );
        // Atomic write: document + indexes together
        self.write_numbered(batch, &cf, numbering)
            .map_err(|e| DbError::InternalError(format!("Failed to insert document: {}", e)))?;

        // Update vector indexes in-memory (separate from KvBatch)
        if update_indexes {
            self.update_vector_indexes_on_upsert(&key, &doc_value);
        }

        // Enforce version retention (best-effort, off the atomic write).
        if versioned {
            self.prune_versions(&key);
        }

        self.increment_count();

        let written = match returning {
            Returning::Document => Written::Document(doc),
            Returning::Value => Written::Value(doc.into_value()),
        };
        let written_key = key.clone();
        self.publish_change(&written_key, || ChangeEvent {
            type_: ChangeType::Insert,
            key,
            data: Some(written.to_value()),
            old_data: None,
        });

        Ok(written)
    }

    /// Insert `data`, or replace the stored document wholesale if its `_key`
    /// already exists, with full index maintenance.
    ///
    /// For callers that relied on `insert` overwriting (audit D1). Unlike
    /// `update` / `upsert_batch`, which merge, fields absent from `data` are
    /// removed; `_created_at` is kept, `_rev` and `_updated_at` renewed.
    pub fn insert_or_replace(&self, mut data: Value) -> DbResult<Document> {
        self.ensure_writable_rows()?;
        if self.collection_type.read().as_str() == "edge" {
            self.validate_edge_document(&data)?;
        }
        // With a counter, a key that is not stored is a numbered insert:
        // like one, it is validated with a value of the number's shape in
        // the field, and takes the counters' lock before its key.
        let fresh = match self.counters() {
            Some(defs) => {
                let stored = data
                    .get("_key")
                    .and_then(Value::as_str)
                    .is_some_and(|key| self.get(key).is_ok());
                (!stored).then_some(defs)
            }
            None => None,
        };
        let mut validated = None;
        if let Some(defs) = &fresh {
            let mut numbered = data.clone();
            self.expect_numbers(defs, &mut numbered)?;
            validated = Some(numbered);
        }
        if let Some(validator) = self.get_cached_schema_validator()? {
            validator
                .validate(validated.as_ref().unwrap_or(&data))
                .map_err(|e| {
                    DbError::InvalidDocument(format!("Schema validation failed: {}", e))
                })?;
        }

        let key = take_key(&mut data)?;
        let _gate = self.enter_gate(false)?;
        let numbering = match (fresh, validated) {
            (Some(defs), Some(mut numbered)) => {
                take_key(&mut numbered)?;
                let numbering = self.number(&defs, std::iter::once(&mut numbered))?;
                Some((numbering, numbered))
            }
            _ => None,
        };
        let mut doc = Document::with_key(&self.name, key.clone(), data);

        let written = self.with_key_locked(&key, || {
            let old_doc = match self.get(&key) {
                Ok(old) => old,
                Err(DbError::DocumentNotFound(_)) => {
                    return match &numbering {
                        Some((numbering, numbered)) => {
                            let doc = Document::with_key(&self.name, key.clone(), numbered.clone());
                            self.insert_locked(doc, true, Returning::Document, Some(numbering))
                        }
                        None => {
                            self.refuse_unnumbered("it replaces")?;
                            self.insert_locked(doc, true, Returning::Document, None)
                        }
                    }
                    .map(Written::into_document)
                }
                Err(e) => return Err(e),
            };
            if self.collection_type.read().as_str() == "timeseries" {
                return Err(DbError::OperationNotSupported(
                    "Update operations are not allowed on timeseries collections".to_string(),
                ));
            }
            doc.created_at = old_doc.created_at;
            doc.updated_at = Document::after(old_doc.updated_at);
            self.keep_numbers(&old_doc.data, &mut doc.data)?;
            let old_value = old_doc.to_value();
            let new_value = doc.to_value();
            self.write_update_locked(&key, old_value, doc, new_value)
        })?;
        if let Some((numbering, _)) = numbering {
            numbering.settle(self)?;
        }
        Ok(written)
    }

    /// Replace an existing document wholesale, optionally only if its `_rev`
    /// is still `expected_rev` (checked and written under the key's lock, so
    /// it is a real compare-and-swap). `DocumentNotFound` if it does not exist,
    /// `ConflictError` if the revision moved. Keeps `_created_at`.
    pub fn replace_existing(
        &self,
        key: &str,
        expected_rev: Option<&str>,
        data: Value,
    ) -> DbResult<Document> {
        match self.replace_guarded(key, expected_rev, data)? {
            Guarded::Written(doc) => Ok(doc),
            Guarded::Moved(current) => Err(DbError::ConflictError(format!(
                "Document '{}' has been modified. Expected revision '{}', but current is '{}'",
                key,
                expected_rev.unwrap_or_default(),
                current
            ))),
        }
    }

    /// [`Self::replace_existing`] with the revision reported rather than
    /// raised: [`Guarded::Moved`] when the document's `_rev` is no longer
    /// `expected_rev`.
    pub fn replace_if_unchanged(
        &self,
        key: &str,
        expected_rev: &str,
        data: Value,
    ) -> DbResult<Guarded> {
        self.replace_guarded(key, Some(expected_rev), data)
    }

    fn replace_guarded(
        &self,
        key: &str,
        expected_rev: Option<&str>,
        mut data: Value,
    ) -> DbResult<Guarded> {
        self.ensure_writable_rows()?;
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("_key".to_string(), Value::String(key.to_string()));
        }
        if self.collection_type.read().as_str() == "edge" {
            self.validate_edge_document(&data)?;
        }
        if let Some(validator) = self.get_cached_schema_validator()? {
            validator.validate(&data).map_err(|e| {
                DbError::InvalidDocument(format!("Schema validation failed: {}", e))
            })?;
        }
        let key = take_key(&mut data)?;
        let doc = Document::with_key(&self.name, key.clone(), data);
        self.with_key_locked(&key, || self.replace_holding_lock(&key, doc, expected_rev))
    }

    /// [`Self::replace_existing`] (no revision check) for a caller inside
    /// [`Self::with_write_lock`] on `key`.
    pub fn replace_while_locked(&self, key: &str, mut data: Value) -> DbResult<Document> {
        self.ensure_writable_rows()?;
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("_key".to_string(), Value::String(key.to_string()));
        }
        if self.collection_type.read().as_str() == "edge" {
            self.validate_edge_document(&data)?;
        }
        if let Some(validator) = self.get_cached_schema_validator()? {
            validator.validate(&data).map_err(|e| {
                DbError::InvalidDocument(format!("Schema validation failed: {}", e))
            })?;
        }
        let key = take_key(&mut data)?;
        let doc = Document::with_key(&self.name, key.clone(), data);
        match self.replace_holding_lock(&key, doc, None)? {
            Guarded::Written(doc) => Ok(doc),
            Guarded::Moved(_) => unreachable!("an unguarded replace always writes"),
        }
    }

    fn replace_holding_lock(
        &self,
        key: &str,
        mut doc: Document,
        expected_rev: Option<&str>,
    ) -> DbResult<Guarded> {
        let old_doc = self.get(key)?;
        if let Some(rev) = expected_rev {
            if old_doc.revision() != rev {
                return Ok(Guarded::Moved(old_doc.revision().to_string()));
            }
        }
        doc.created_at = old_doc.created_at;
        doc.updated_at = Document::after(old_doc.updated_at);
        self.keep_numbers(&old_doc.data, &mut doc.data)?;
        let old_value = old_doc.to_value();
        let new_value = doc.to_value();
        self.write_update_locked(key, old_value, doc, new_value)
            .map(Guarded::Written)
    }

    /// Apply an RFC 6902 patch to the stored document and replace it with the
    /// result, read and written under the key's lock so two concurrent patches
    /// cannot lose one another's changes. The patch sees the document as a
    /// client does (system fields included); the write keeps `_created_at` and
    /// renews `_rev` and `_updated_at`. `DocumentNotFound` if there is no base.
    pub fn patch_document(&self, key: &str, patch: &solidb_types::JsonPatch) -> DbResult<Document> {
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }
        self.with_key_locked(key, || {
            let old_doc = self.get(key)?;
            let old_value = old_doc.to_value();

            let mut patched = old_value.clone();
            solidb_types::apply_patch(&mut patched, patch)
                .map_err(|e| DbError::BadRequest(format!("patch does not apply: {:?}", e)))?;

            let mut doc = Document::with_key(&self.name, key.to_string(), patched);
            doc.created_at = old_doc.created_at;
            doc.updated_at = Document::after(old_doc.updated_at);
            let new_value = doc.to_value();

            if self.collection_type.read().as_str() == "edge" {
                self.validate_edge_document(&new_value)?;
            }
            if let Some(validator) = self.get_cached_schema_validator()? {
                validator.validate(&new_value).map_err(|e| {
                    DbError::InvalidDocument(format!("Schema validation failed: {}", e))
                })?;
            }
            self.write_update_locked(key, old_value, doc, new_value)
        })
    }

    // ---------- update ----------

    /// Update a document with atomic document + index writes
    pub fn update(&self, key: &str, data: Value) -> DbResult<Document> {
        match self.update_guarded(key, data, None)? {
            Guarded::Written(doc) => Ok(doc),
            Guarded::Moved(_) => unreachable!("an unguarded update always writes"),
        }
    }

    /// [`Self::update`], only if the stored document's `_rev` is still
    /// `expected_rev`: compared and written under the key's lock.
    ///
    /// For a caller whose `data` was computed from a document it read
    /// earlier (`UPDATE d WITH {n: d.n + 1}`): a write that landed since is
    /// reported as [`Guarded::Moved`] instead of being overwritten by a value
    /// computed from the older version (card #796).
    pub fn update_if_unchanged(
        &self,
        key: &str,
        data: Value,
        expected_rev: &str,
    ) -> DbResult<Guarded> {
        self.update_guarded(key, data, Some(expected_rev))
    }

    fn update_guarded(
        &self,
        key: &str,
        data: Value,
        expected_rev: Option<&str>,
    ) -> DbResult<Guarded> {
        self.ensure_writable_rows()?;
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }

        // Audit D4: read, diff and write under the key's stripe, so two
        // concurrent updates cannot both remove the same old index entry
        // and leave one of their new ones orphaned.
        self.with_key_locked(key, || self.update_holding_lock(key, data, expected_rev))
    }

    /// Run `f` holding `key`'s write lock: no other writer of that key runs
    /// until it returns. For a read-modify-write that must not be overtaken
    /// (card #796): read the document, compute the change, and write it with
    /// [`Self::update_while_locked`] or [`Self::replace_while_locked`]. `f`
    /// must not write `key` any other way (the lock is not reentrant).
    pub fn with_write_lock<T>(&self, key: &str, f: impl FnOnce() -> DbResult<T>) -> DbResult<T> {
        self.with_key_locked(key, f)
    }

    /// [`Self::update`] for a caller inside [`Self::with_write_lock`] on
    /// `key`.
    pub fn update_while_locked(&self, key: &str, data: Value) -> DbResult<Document> {
        self.ensure_writable_rows()?;
        match self.update_holding_lock(key, data, None)? {
            Guarded::Written(doc) => Ok(doc),
            Guarded::Moved(_) => unreachable!("an unguarded update always writes"),
        }
    }

    fn update_holding_lock(
        &self,
        key: &str,
        data: Value,
        expected_rev: Option<&str>,
    ) -> DbResult<Guarded> {
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }
        // Get old document for index updates
        let old_doc = self.get(key)?;
        if let Some(rev) = expected_rev {
            if old_doc.revision() != rev {
                return Ok(Guarded::Moved(old_doc.revision().to_string()));
            }
        }
        let old_value = old_doc.to_value();

        // Create updated document
        let mut doc = old_doc;
        doc.update(data);
        let new_value = doc.to_value();

        // Validate edge documents after update
        if self.collection_type.read().as_str() == "edge" {
            self.validate_edge_document(&new_value)?;
        }

        // Validate against JSON schema if defined
        if let Some(validator) = self.get_cached_schema_validator()? {
            validator.validate(&new_value).map_err(|e| {
                DbError::InvalidDocument(format!("Schema validation failed: {}", e))
            })?;
        }

        self.write_update_locked(key, old_value, doc, new_value)
            .map(Guarded::Written)
    }

    /// Merge `changes`' top-level fields over the stored document's — the
    /// driver's `Update` with `merge: true` — and return the result as the
    /// API shows it (`Document::to_value`).
    ///
    /// The driver used to read the document, merge, and pass the result to
    /// [`Self::update`], which read it again under the key's lock: two reads,
    /// and a write to another field landing between them was overwritten
    /// with the first read's value. The result is otherwise the same,
    /// including when either side is not an object: then the stored data is
    /// kept as it is (only `_rev` and `_updated_at` move). Errors come in the
    /// same order: a missing document before a timeseries collection.
    ///
    /// The fields are moved into the document rather than copied, the index
    /// diff reads only the indexed fields of the old version, and the old
    /// version is rebuilt whole only for a change subscriber.
    pub fn merge_update(&self, key: &str, changes: Value) -> DbResult<Value> {
        self.ensure_writable_rows()?;
        self.with_key_locked(key, || {
            let mut doc = self.get(key)?;
            if self.collection_type.read().as_str() == "timeseries" {
                return Err(DbError::OperationNotSupported(
                    "Update operations are not allowed on timeseries collections".to_string(),
                ));
            }
            let old_view = match self.index_meta() {
                Some(meta) => Self::indexed_view(&doc, &meta),
                None => doc.to_value(),
            };
            let (old_rev, old_updated_at) = (doc.rev.clone(), doc.updated_at);

            // What `doc.update(changes)` does, keeping each replaced value.
            let mut replaced: Vec<(String, Option<Value>)> = Vec::new();
            match (doc.data.is_object(), changes) {
                (true, Value::Object(changes)) => {
                    doc.update(Value::Object(serde_json::Map::new()));
                    if let Value::Object(fields) = &mut doc.data {
                        for (field, value) in changes {
                            if !crate::storage::document::is_system_field(&field) {
                                let previous = fields.insert(field.clone(), value);
                                replaced.push((field, previous));
                            }
                        }
                    }
                }
                _ => {
                    let unchanged = doc.data.clone();
                    doc.update(unchanged);
                }
            }

            let doc_bytes = serialize_doc(&doc)?;
            let new_value = doc.into_value();

            if self.collection_type.read().as_str() == "edge" {
                self.validate_edge_document(&new_value)?;
            }
            if let Some(validator) = self.get_cached_schema_validator()? {
                validator.validate(&new_value).map_err(|e| {
                    DbError::InvalidDocument(format!("Schema validation failed: {}", e))
                })?;
            }

            self.write_update_core(key, &old_view, &doc_bytes, &new_value)?;

            self.publish_change(key, || {
                // The old version: the new one with the replaced fields and
                // the old `_rev` / `_updated_at` put back.
                let mut old_value = new_value.clone();
                if let Value::Object(fields) = &mut old_value {
                    fields.insert("_rev".to_string(), Value::String(old_rev));
                    fields.insert(
                        "_updated_at".to_string(),
                        Value::String(old_updated_at.to_rfc3339()),
                    );
                    for (field, previous) in replaced {
                        match previous {
                            Some(value) => fields.insert(field, value),
                            None => fields.remove(&field),
                        };
                    }
                }
                ChangeEvent {
                    type_: ChangeType::Update,
                    key: key.to_string(),
                    data: Some(new_value.clone()),
                    old_data: Some(old_value),
                }
            });
            Ok(new_value)
        })
    }

    /// Update a document with revision check (optimistic concurrency control)
    pub fn update_with_rev(
        &self,
        key: &str,
        expected_rev: &str,
        data: Value,
    ) -> DbResult<Document> {
        self.ensure_writable_rows()?;
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }

        // Held across the revision check too, so check-and-write is atomic.
        self.with_key_locked(key, || {
            // Get old document for index updates
            let old_doc = self.get(key)?;

            // Check revision matches
            if old_doc.revision() != expected_rev {
                return Err(DbError::ConflictError(format!(
                    "Document '{}' has been modified. Expected revision '{}', but current is '{}'",
                    key,
                    expected_rev,
                    old_doc.revision()
                )));
            }

            let old_value = old_doc.to_value();

            // Create updated document
            let mut doc = old_doc;
            doc.update(data);
            let new_value = doc.to_value();

            self.write_update_locked(key, old_value, doc, new_value)
        })
    }

    /// Write an updated document and its index diff; the caller holds the
    /// key stripe and has read `old_value` under it.
    fn write_update_locked(
        &self,
        key: &str,
        old_value: Value,
        doc: Document,
        new_value: Value,
    ) -> DbResult<Document> {
        let doc_bytes = serialize_doc(&doc)?;
        self.write_update_core(key, &old_value, &doc_bytes, &new_value)?;

        // Broadcast change event
        let _ = self.emit_change(ChangeEvent {
            type_: ChangeType::Update,
            key: key.to_string(),
            data: Some(new_value),
            old_data: Some(old_value),
        });

        Ok(doc)
    }

    /// The write of an update, up to (not including) its change event:
    /// unique checks, the stored document, its version record, the index
    /// diff, and the vector indexes. `old_value` and `new_value` need only
    /// hold what index maintenance reads, except that a versioned
    /// collection records `new_value` whole.
    pub(super) fn write_update_core(
        &self,
        key: &str,
        old_value: &Value,
        doc_bytes: &[u8],
        new_value: &Value,
    ) -> DbResult<()> {
        // A unique value the update claims is checked and written under that
        // value's stripe (audit D4; updates used not to check at all).
        self.numbers_unchanged(old_value, new_value)?;
        let tokens = self.unique_tokens(new_value);
        let _unique_guard = self.lock_unique_tokens(&tokens);
        if !tokens.is_empty() {
            self.check_unique_constraints(key, new_value)?;
        }
        self.check_references(key, new_value, Some(old_value), |_| false)?;

        let db = &self.db;
        let cf = self.live_cf()?;
        let mut batch = KvBatch::default();

        // Update document in batch
        batch.put_ks(&cf, Self::doc_key(key), doc_bytes);

        // Record a version in the same atomic batch (if versioning is enabled).
        let versioned = self.is_versioned();
        if versioned {
            self.append_version_to_batch(&mut batch, &cf, key, Some(new_value));
        }

        self.add_update_entries(&mut batch, &cf, key, old_value, new_value)?;

        unlogged::note(db, &mut batch, &self.name, false, [key].into_iter());
        // Atomic write: document + all index updates together
        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to update document: {}", e)))?;

        // Update vector indexes in-memory (separate from KvBatch). Skip the
        // delete+reinsert entirely when the embedding is unchanged — a document
        // rewritten for non-embedding fields must not pay HNSW churn or dirty
        // the index (which would trigger a full re-serialize on persist).
        if !self.vector_index_unchanged(old_value, new_value) {
            self.update_vector_indexes_on_delete(key);
            self.update_vector_indexes_on_upsert(key, new_value);
        }

        // Enforce version retention (best-effort, off the atomic write).
        if versioned {
            self.prune_versions(key);
        }
        Ok(())
    }

    // ---------- delete ----------

    /// Delete a document with atomic document + index removal
    pub fn delete(&self, key: &str) -> DbResult<()> {
        self.ensure_writable_rows()?;
        if let Some(links) = self.referenced() {
            return self
                .delete_referenced(&links, [key.to_string()], Vec::new(), true)
                .map(|_| ());
        }
        self.with_key_locked(key, || {
            let doc_value = self.get(key)?.to_value();
            self.delete_docs_locked(vec![(key.to_string(), doc_value)], Vec::new())?;
            Ok(())
        })
    }

    /// Delete documents already read under their key stripes, together with
    /// everything derived from them: index / geo / fulltext / TTL entries,
    /// a version tombstone, blob chunks, the vector-index entries, the
    /// document count and a change event. Every delete path goes through
    /// here — including the TTL reaper, which used to drop the bare `doc:`
    /// key and nothing else (audit H8). `extra_deletes` ride in the same
    /// batch (the reaper's consumed expiry entries).
    pub fn delete_docs_locked(
        &self,
        docs: Vec<(String, Value)>,
        extra_deletes: Vec<Vec<u8>>,
    ) -> DbResult<usize> {
        self.delete_docs_locked_as(docs, extra_deletes, true)
    }

    /// [`Self::delete_docs_locked`]; `whole` says whether each value is the
    /// whole document, or only the fields index maintenance reads
    /// (`indexed_view`), which is not what a change event may carry.
    fn delete_docs_locked_as(
        &self,
        docs: Vec<(String, Value)>,
        extra_deletes: Vec<Vec<u8>>,
        whole: bool,
    ) -> DbResult<usize> {
        self.ensure_writable_rows()?;
        self.commit_deletes(docs, extra_deletes, whole, KvBatch::default())
    }

    pub(crate) fn unpublish_view(&self, name: &str, id: u64, batch: KvBatch) -> DbResult<()> {
        self.with_key_locked(name, || {
            let row = self.get(name)?.to_value();
            if row["type"] != "materialized" || row["backing_id"].as_u64() != Some(id) {
                return Err(DbError::ConflictError("View definition has changed".into()));
            }
            self.commit_deletes(vec![(name.to_owned(), row)], vec![], true, batch)
                .map(|_| ())
        })
    }

    fn commit_deletes(
        &self,
        docs: Vec<(String, Value)>,
        extra_deletes: Vec<Vec<u8>>,
        whole: bool,
        mut batch: KvBatch,
    ) -> DbResult<usize> {
        if docs.is_empty() && extra_deletes.is_empty() {
            return Ok(0);
        }

        let db = &self.db;
        let cf = self.live_cf()?;
        let versioned = self.is_versioned();

        for (key, doc_value) in &docs {
            batch.delete_ks(&cf, Self::doc_key(key));
            if versioned {
                self.append_version_to_batch(&mut batch, &cf, key, None);
            }
            self.add_delete_entries(&mut batch, &cf, key, doc_value)?;
        }
        for extra in extra_deletes {
            batch.delete_ks(&cf, extra);
        }

        let keys = docs.iter().map(|(key, _)| key.as_str());
        unlogged::note(db, &mut batch, &self.name, true, keys);
        // Atomic write: document deletions + index removals together
        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to delete document: {}", e)))?;

        let deleted = docs.len();
        if deleted == 0 {
            return Ok(0);
        }

        // Blob chunks, vector entries and version pruning are separate from
        // the KvBatch, and only happen once the documents are really gone.
        let is_blob = self.collection_type.read().as_str() == "blob";
        // Asked once: looking through the vector indexes takes a lock per
        // shard of their map, for each document, to find none.
        let has_vectors = self.has_vector_indexes();
        if is_blob || has_vectors || versioned {
            for (key, _) in &docs {
                if is_blob {
                    if let Err(e) = self.delete_blob_data(key) {
                        tracing::warn!("Failed to delete blob chunks for {}: {}", key, e);
                    }
                }
                if has_vectors {
                    self.update_vector_indexes_on_delete(key);
                }
                if versioned {
                    self.prune_versions(key);
                }
            }
        }

        // Update count. Saturating: several Collection instances can exist
        // for the same CF (engine cache, Database cache, fresh handles), each
        // with its own counter — a plain fetch_sub on an instance that didn't
        // see the inserts wraps to u64::MAX and the UI shows
        // 18446744073709551615 documents.
        super::saturating_sub_usize(&self.doc_count, deleted);
        self.count_changed();

        if deleted == 1 {
            // One document: what traversals keep is forgotten for it alone.
            for (key, old_data) in docs {
                let _ = self.emit_change(ChangeEvent {
                    type_: ChangeType::Delete,
                    key,
                    data: None,
                    old_data: whole.then_some(old_data),
                });
            }
        } else {
            // A batch: caches are dropped once for them all, and the events
            // are built only for a subscriber.
            let span = key_span(docs.iter().map(|(key, _)| key.as_str()));
            self.publish_changes(span, false, || {
                docs.iter().map(|(key, old_data)| ChangeEvent {
                    type_: ChangeType::Delete,
                    key: key.clone(),
                    data: None,
                    old_data: whole.then(|| old_data.clone()),
                })
            });
        }

        Ok(deleted)
    }

    // ==================== Batch Operations ====================

    /// Batch upsert (insert or update) multiple documents - optimized for replication
    ///
    /// Existing documents are merged (`Document::update`), new ones created.
    /// Returns the number of documents written.
    pub fn upsert_batch(&self, documents: Vec<(String, Value)>) -> DbResult<usize> {
        self.ensure_writable_rows()?;
        self.upsert_batch_as(documents, false, None, false)
    }

    /// Idempotent batch write on a primary shard: allows timeseries
    /// collections while preserving primary-write semantics (triggers fire
    /// and client-supplied `_rev`/timestamps are not trusted as origin stamps).
    pub fn upsert_batch_primary(&self, documents: Vec<(String, Value)>) -> DbResult<usize> {
        self.ensure_writable_rows()?;
        self.upsert_batch_as(documents, false, None, true)
    }

    /// [`Self::upsert_batch`] for documents another node wrote: each keeps
    /// the `_rev`, `_created_at` and `_updated_at` it arrives with, where
    /// `upsert_batch` gives new ones. A replica then holds the document its
    /// origin holds, revision included, and what it stores says when the
    /// document was written rather than when it was applied (card #853).
    /// A payload without a `_rev` is stored as `upsert_batch` stores it.
    pub fn upsert_replicated(&self, documents: Vec<(String, Value)>) -> DbResult<usize> {
        // Written on another node, which fired its triggers (card #1215).
        crate::storage::change_hook::quietly(|| self.upsert_batch_as(documents, true, None, true))
    }

    /// Store `document` as the cluster has it over a version this node
    /// committed and the cluster set aside (card #1086), one of the
    /// revisions `set_aside`. That version is often the newer of the two by
    /// its time, and [`Self::upsert_replicated`] would keep it: this node
    /// then differed from the others for good. Any other version here is
    /// compared by time as usual.
    pub fn restore_replicated(
        &self,
        key: &str,
        document: Value,
        set_aside: &std::collections::HashSet<String>,
    ) -> DbResult<usize> {
        let documents = vec![(key.to_string(), document)];
        crate::storage::change_hook::quietly(|| {
            self.upsert_batch_as(documents, true, Some(set_aside), true)
        })
    }

    /// [`Self::restore_replicated`] for a document the cluster does not
    /// have: deleted here only while it is one of the revisions `set_aside`.
    /// A later write to the same key is nobody's to take back. Whether it
    /// was deleted.
    pub fn remove_set_aside(
        &self,
        key: &str,
        set_aside: &std::collections::HashSet<String>,
    ) -> DbResult<bool> {
        crate::storage::change_hook::quietly(|| {
            self.with_key_locked(key, || {
                let document = match self.get(key) {
                    Ok(d) if set_aside.contains(d.revision()) => d,
                    Ok(_) | Err(DbError::DocumentNotFound(_)) => return Ok(false),
                    Err(e) => return Err(e),
                };
                self.delete_docs_locked(vec![(key.to_string(), document.to_value())], Vec::new())
                    .map(|n| n > 0)
            })
        })
    }

    fn upsert_batch_as(
        &self,
        documents: Vec<(String, Value)>,
        replicated: bool,
        set_aside: Option<&std::collections::HashSet<String>>,
        allow_timeseries: bool,
    ) -> DbResult<usize> {
        if documents.is_empty() {
            return Ok(0);
        }

        if !allow_timeseries && self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Upsert (update) operations are not allowed on timeseries collections. Use insert_batch instead.".to_string(),
            ));
        }

        let _gate = self.enter_gate(false)?;
        // Before the keys, as every numbered insert takes it: which of the
        // documents are new, and so numbered, is known only under them.
        let counters = self.counters().map(|defs| (defs, self.hold_counters()));
        let _key_guard = self.lock_keys(documents.iter().map(|(k, _)| k.as_str()));

        let db = &self.db;
        let cf = self.live_cf()?;

        // (key, value on disk before this batch, merged document, existed)
        let mut pending: Vec<(String, Option<Value>, Document, bool)> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();

        for (key, mut data) in documents {
            // Ensure _key is set
            if let Some(obj) = data.as_object_mut() {
                obj.insert("_key".to_string(), Value::String(key.clone()));
            }

            // What the origin stamped the document with, read before the
            // merge below drops the system attributes.
            let origin = if replicated {
                OriginStamp::of(&data)
            } else {
                None
            };

            // The same key twice in one batch builds on the pending version,
            // so the index diff below is still taken against what is on disk.
            if let Some(&i) = positions.get(&key) {
                if origin
                    .as_ref()
                    .is_some_and(|o| !o.newer_than(&pending[i].2))
                {
                    continue;
                }
                match origin {
                    Some(origin) => {
                        pending[i].2.take_body(data);
                        origin.stamp(&mut pending[i].2);
                    }
                    None => pending[i].2.update(data),
                }
                continue;
            }

            // The bool is "the document already existed", which decides the
            // count and whether the change event is an Update or an Insert.
            let stored = db.get_ks(&cf, Self::doc_key(&key)).ok().flatten();
            let existed = stored.is_some();
            let (old_value, doc) = match stored.and_then(|bytes| deserialize_doc(&bytes).ok()) {
                // A peer's copy older than the one here: kept as it is, so
                // that every node ends with the newest (card #1078).
                Some(existing)
                    if origin.as_ref().is_some_and(|o| !o.newer_than(&existing))
                        && !set_aside.is_some_and(|revs| revs.contains(existing.revision())) =>
                {
                    continue;
                }
                Some(mut existing) => {
                    let old_value = existing.to_value();
                    // With its origin's revision it is the whole document;
                    // without one, fields to merge.
                    if origin.is_some() {
                        existing.take_body(data);
                    } else {
                        existing.update(data);
                    }
                    (Some(old_value), existing)
                }
                None => (None, Document::with_key(&self.name, key.clone(), data)),
            };
            let mut doc = doc;
            if let Some(origin) = origin {
                origin.stamp(&mut doc);
            }
            positions.insert(key.clone(), pending.len());
            pending.push((key, old_value, doc, existed));
        }
        if self.get_cached_schema_validator()?.is_some() {
            for (_, _, doc, _) in &pending {
                self.validate_written(&doc.to_value())?;
            }
        }

        // The documents this batch creates are numbered, in batch order;
        // those it merges into keep the number they have.
        let numbering = match counters {
            Some((defs, lock)) => {
                for (_, old_value, doc, _) in &pending {
                    match old_value {
                        Some(old) => self.numbers_unchanged(old, &doc.data)?,
                        None => self.refuse_given_numbers(&defs, &doc.data)?,
                    }
                }
                let created = || pending.iter().filter(|(_, old, _, _)| old.is_none());
                if created().next().is_none() {
                    None
                } else {
                    Some(
                        self.number_holding(
                            lock,
                            &[],
                            pending
                                .iter_mut()
                                .filter(|(_, old, _, _)| old.is_none())
                                .map(|(_, _, doc, _)| &mut doc.data),
                        )?,
                    )
                }
            }
            None => None,
        };

        let versioned = self.is_versioned();
        let mut batch = KvBatch::default();
        let mut insert_count = 0;
        let mut written: Vec<(String, Value, Option<Value>, bool)> =
            Vec::with_capacity(pending.len());

        for (key, old_value, doc, existed) in pending {
            let Ok(doc_bytes) = serialize_doc(&doc) else {
                continue;
            };
            let new_value = doc.to_value();
            self.check_references(&key, &new_value, old_value.as_ref(), |other| {
                positions.contains_key(other)
            })?;
            batch.put_ks(&cf, Self::doc_key(&key), &doc_bytes);
            if versioned {
                self.append_version_to_batch(&mut batch, &cf, &key, Some(&new_value));
            }
            // Index maintenance: this path used to write the document alone,
            // so every replicated or bulk-upserted write left the regular,
            // geo, fulltext and TTL entries stale.
            match &old_value {
                Some(old) => self.add_update_entries(&mut batch, &cf, &key, old, &new_value)?,
                None => self.add_insert_entries(&mut batch, &cf, &key, &new_value)?,
            }
            if !existed {
                insert_count += 1;
            }
            written.push((key, new_value, old_value, existed));
        }

        let count = written.len();

        let keys = written.iter().map(|(key, ..)| key.as_str());
        unlogged::note(&self.db, &mut batch, &self.name, false, keys);
        // Write all documents in one batch operation
        self.write_numbered(batch, &cf, numbering.as_ref())
            .map_err(|e| DbError::InternalError(format!("Failed to batch upsert: {}", e)))?;
        if let Some(numbering) = numbering {
            numbering.settle(self)?;
        }

        // Update document count (only for new inserts)
        if insert_count > 0 {
            self.doc_count.fetch_add(insert_count, Ordering::Relaxed);
            self.count_changed();
        }

        // Update vector indexes for all upserted documents
        for (key, new_value, old_value, _) in &written {
            match old_value {
                Some(old) if self.vector_index_unchanged(old, new_value) => {}
                Some(_) => {
                    self.update_vector_indexes_on_delete(key);
                    self.update_vector_indexes_on_upsert(key, new_value);
                }
                None => self.update_vector_indexes_on_upsert(key, new_value),
            }
            if versioned {
                self.prune_versions(key);
            }
        }
        // Persist vector indexes after batch, outside the key stripes.
        drop(_key_guard);
        self.persist_vector_indexes_throttled();

        // Broadcast change events. `insert`, `insert_batch` and `delete` all do
        // this; this path did not, and it is the one replication applies through
        // (`sync::worker`) and the one shard replicas receive on
        // (`insert_documents_replica`) — so a changefeed subscriber saw deletes
        // propagate but never the inserts that preceded them.
        for (key, new_value, old_value, existed) in written {
            let _ = self.emit_change(ChangeEvent {
                type_: if existed {
                    ChangeType::Update
                } else {
                    ChangeType::Insert
                },
                key,
                data: Some(new_value),
                old_data: old_value,
            });
        }

        Ok(count)
    }

    /// Batch delete documents with atomic document + index removal
    pub fn delete_batch(&self, keys: Vec<String>) -> DbResult<usize> {
        self.delete_batch_checked(keys, false)
    }

    /// [`Self::delete_batch`] for a statement that names its documents: a
    /// key that is not stored fails the batch, and nothing is deleted.
    pub fn delete_batch_strict(&self, keys: Vec<String>) -> DbResult<usize> {
        self.delete_batch_checked(keys, true)
    }

    fn delete_batch_checked(&self, keys: Vec<String>, must_exist: bool) -> DbResult<usize> {
        self.ensure_writable_rows()?;
        if keys.is_empty() {
            return Ok(0);
        }

        if let Some(links) = self.referenced() {
            return self.delete_referenced(&links, keys, Vec::new(), must_exist);
        }
        let _gate = self.enter_gate(false)?;
        let _key_guard = self.lock_keys(keys.iter().map(String::as_str));

        let db = &self.db;
        let cf = self.live_cf()?;

        // A repeated key would be counted and announced twice.
        let mut seen: HashSet<&str> = HashSet::with_capacity(keys.len());
        let keys: Vec<&String> = keys.iter().filter(|k| seen.insert(k.as_str())).collect();

        // What is read of each document: index cleanup needs the fields
        // some definition reads, a version record and a change subscriber
        // the whole value. A large batch with neither decodes only those
        // fields; were a subscriber to arrive before the batch is in, its
        // events would say which documents went, without their values.
        let meta = self.index_meta();
        let whole = keys.len() < SLIM_DELETE_FROM
            || self.is_versioned()
            || self.change_sender.receiver_count() > 0
            || meta.is_none();
        let decode = |bytes: &[u8]| match (&meta, whole) {
            (Some(meta), false) => deserialize_doc_projected(bytes, &meta.read_fields).ok(),
            _ => deserialize_doc(bytes).ok().map(|doc| doc.to_value()),
        };

        // Read the documents first (index cleanup and change events), a
        // batch of keys at a time.
        let mut docs = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(1024) {
            let doc_keys: Vec<Vec<u8>> = chunk.iter().map(|k| Self::doc_key(k)).collect();
            for (key, found) in chunk.iter().zip(db.multi_get_pinned_ks(&cf, &doc_keys)) {
                match found {
                    Ok(Some(bytes)) => {
                        if let Some(value) = decode(&bytes) {
                            docs.push(((*key).clone(), value));
                        }
                    }
                    _ if must_exist => return Err(DbError::DocumentNotFound((*key).clone())),
                    _ => {}
                }
            }
        }

        if docs.is_empty() {
            return Ok(0);
        }

        let deleted = self.delete_docs_locked_as(docs, Vec::new(), whole)?;
        drop(_key_guard);
        self.persist_vector_indexes_throttled();
        Ok(deleted)
    }

    /// Batch update multiple documents with atomic document + index writes
    pub fn update_batch(&self, updates: &[(String, Value)]) -> DbResult<Vec<Document>> {
        let guarded: Vec<(&str, &Value, Option<&str>)> =
            updates.iter().map(|(k, v)| (k.as_str(), v, None)).collect();
        self.update_batch_guarded(&guarded).map(|(docs, _)| docs)
    }

    /// [`Self::update_batch`] where an update may carry the `_rev` its
    /// changes were computed from. One whose document has moved on since is
    /// left out of the batch (see [`Self::update_if_unchanged`]); their
    /// positions in `updates` come back with the documents written.
    pub fn update_batch_guarded(
        &self,
        updates: &[(&str, &Value, Option<&str>)],
    ) -> DbResult<(Vec<Document>, Vec<usize>)> {
        self.write_existing_batch(updates, false)
    }

    /// Replaces stored documents wholesale, as one write: all of them or
    /// none. Each body takes the place of the document under its key, as
    /// [`Self::insert_or_replace`] does for a key that exists: attributes
    /// the body does not hold are removed, `_created_at` and the numbers of
    /// counter fields are kept, `_rev` and `_updated_at` renewed. A key that
    /// is not stored fails the batch with `DocumentNotFound`. The same
    /// schema, unique, foreign-key and counter checks as a batch update, the
    /// same index maintenance and change events.
    pub fn replace_batch(&self, bodies: &[(String, Value)]) -> DbResult<Vec<Document>> {
        let guarded: Vec<(&str, &Value, Option<&str>)> =
            bodies.iter().map(|(k, v)| (k.as_str(), v, None)).collect();
        self.write_existing_batch(&guarded, true)
            .map(|(docs, _)| docs)
    }

    /// Whether an index of any kind is on an attribute the server keeps
    /// (`_key`, `_id`, `_rev`, `_created_at`, `_updated_at`): those are not
    /// among a document's stored attributes, so its entries are computed
    /// from the whole value.
    fn indexes_read_system_fields(&self) -> bool {
        let kept = |field: &str| {
            let top = field.split('.').next().unwrap_or(field);
            crate::storage::document::SYSTEM_FIELDS.contains(&top)
        };
        self.get_all_indexes()
            .iter()
            .any(|index| index.fields.iter().any(|f| kept(f)))
            || self
                .get_all_geo_indexes()
                .iter()
                .any(|index| kept(&index.field))
            || self
                .get_all_fulltext_indexes()
                .iter()
                .any(|index| index.fields.iter().any(|f| kept(f)))
            || self
                .get_all_ttl_indexes()
                .iter()
                .any(|index| kept(&index.field))
            || self
                .get_all_vector_index_configs()
                .iter()
                .any(|index| kept(&index.field))
    }

    /// Whether a write to a stored document has nothing to maintain beside
    /// the document: no index of any kind, no counter, no foreign key, no
    /// history, no trigger, and nobody subscribed to the collection's
    /// changes. A batch of updates then writes the documents and nothing else.
    fn holds_documents_only(&self) -> bool {
        let (caps, _) = self.capabilities();
        !caps.intersects(super::caps::CollectionCaps::DOCUMENTS_ONLY_BLOCKERS)
            && crate::storage::change_hook::hook_for(&self.db, &self.name).is_none()
    }

    /// The end of [`Self::write_existing_batch`] for a collection that
    /// [`Self::holds_documents_only`]: the documents are serialized and
    /// written as one batch, and the collection's caches dropped once. The
    /// caller holds the gate and the keys' locks.
    fn write_documents_only(
        &self,
        cf: &KsCf,
        pending: Vec<PendingUpdate>,
        moved: Vec<usize>,
    ) -> DbResult<(Vec<Document>, Vec<usize>)> {
        let mut batch = KvBatch::default();
        let mut written = Vec::with_capacity(pending.len());
        for update in pending {
            let bytes = serialize_doc(&update.new)?;
            batch.put_ks(cf, Self::doc_key(&update.key), &bytes);
            written.push(update.new);
        }
        let keys = written.iter().map(|doc| doc.key.as_str());
        unlogged::note(&self.db, &mut batch, &self.name, false, keys);
        self.db
            .write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to batch update: {}", e)))?;
        let span = key_span(written.iter().map(|doc| doc.key.as_str()));
        self.publish_changes(span, false, std::iter::empty::<ChangeEvent>);
        Ok((written, moved))
    }

    /// The batch behind [`Self::update_batch_guarded`] (`replace` false:
    /// each value is merged into its document) and [`Self::replace_batch`]
    /// (`replace` true: each value is the document's new body).
    fn write_existing_batch(
        &self,
        updates: &[(&str, &Value, Option<&str>)],
        replace: bool,
    ) -> DbResult<(Vec<Document>, Vec<usize>)> {
        self.ensure_writable_rows()?;
        if updates.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Check timeseries restriction
        if self.collection_type.read().as_str() == "timeseries" {
            return Err(DbError::OperationNotSupported(
                "Update operations are not allowed on timeseries collections".to_string(),
            ));
        }

        let _gate = self.enter_gate(false)?;
        let _key_guard = self.lock_keys(updates.iter().map(|(k, _, _)| *k));

        let db = &self.db;
        let cf = self.live_cf()?;
        let is_edge = self.collection_type.read().as_str() == "edge";
        let schema_validator = self.get_cached_schema_validator()?;
        // Nothing reads the documents' values but the write itself: they
        // are not built (card #940). A replacement cost 4 µs a document
        // against 1.7 for an insert, most of it spent building the stored
        // and the new document as JSON values for checks that had nothing
        // to check.
        let bare = updates.len() > 1
            && !is_edge
            && schema_validator.is_none()
            && self.holds_documents_only();

        // What the checks and the index entries read of a document: its
        // attributes as they are stored, when nothing asks for more. The
        // whole value (with `_key`, `_rev` and the two dates, formatted) is
        // built only for a schema, for the history, or when an index is on
        // one of those attributes (card #944).
        let lean = !bare
            && schema_validator.is_none()
            && !self.is_versioned()
            && !self.indexes_read_system_fields();

        // Pass 1: merge every update. A key updated twice in the batch builds
        // on its pending version; its index diff is still against the disk.
        let mut pending: Vec<PendingUpdate> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut moved: Vec<usize> = Vec::new();

        for (position, &(key, changes, expected_rev)) in updates.iter().enumerate() {
            let existing = positions.get(key).copied();
            // A second row for a document the batch already updates, computed
            // like the first from the version on disk: the caller looks at
            // it again once the batch is in, on what the first row wrote.
            // Merged here, three rows of `n: d.n + 1` all wrote the same n.
            if expected_rev.is_some() && existing.is_some() {
                moved.push(position);
                continue;
            }
            // The batch is one write: a row that cannot be written fails it
            // whole. Such rows used to be skipped with a line in the log,
            // which is not what the same statement did with fewer rows.
            let stored = match existing {
                Some(_) => None,
                // A guard compares with the revision on disk, before this
                // batch. Changed, or gone, since the caller read it: for
                // the caller to look at again.
                None => match (self.get(key), expected_rev) {
                    (Ok(doc), Some(rev)) if doc.revision() != rev => {
                        moved.push(position);
                        continue;
                    }
                    (Err(_), Some(_)) => {
                        moved.push(position);
                        continue;
                    }
                    (found, _) => Some(found?),
                },
            };
            let mut doc = match (&stored, existing) {
                (Some(stored), _) => stored.clone(),
                (None, Some(i)) => pending[i].new.clone(),
                (None, None) => unreachable!("a document is read or pending"),
            };

            if replace {
                // A new document under the same key, as `insert_or_replace`
                // makes one: what the body does not hold is gone, the
                // creation date and the counters' numbers stay.
                let mut body = changes.clone();
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("_key");
                }
                let mut replacement = Document::with_key(&self.name, key.to_string(), body);
                replacement.created_at = doc.created_at;
                self.keep_numbers(&doc.data, &mut replacement.data)?;
                doc = replacement;
            } else {
                doc.update(changes.clone());
            }
            let new_full = (!bare && !lean).then(|| doc.to_value());
            {
                let new_view = new_full.as_ref().unwrap_or(&doc.data);
                // Validate edge documents after update
                if is_edge {
                    self.validate_edge_document(new_view)?;
                }
                // Validate against JSON schema if defined
                if let Some(ref validator) = schema_validator {
                    validator.validate(new_view).map_err(|e| {
                        DbError::InvalidDocument(format!("Schema validation failed: {}", e))
                    })?;
                }
            }

            match (existing, stored) {
                (Some(i), _) => {
                    pending[i].new = doc;
                    pending[i].new_full = new_full;
                }
                (None, Some(stored)) => {
                    positions.insert(key.to_string(), pending.len());
                    pending.push(PendingUpdate {
                        key: key.to_string(),
                        old_full: (!bare && !lean).then(|| stored.to_value()),
                        old: stored,
                        new: doc,
                        new_full,
                    });
                }
                (None, None) => unreachable!("a document is read or pending"),
            }
        }

        if pending.is_empty() {
            return Ok((Vec::new(), moved));
        }

        if bare {
            return self.write_documents_only(&cf, pending, moved);
        }

        // Pass 2: claim unique values under their stripes (audit D4).
        for update in &pending {
            self.numbers_unchanged(update.old_view(), update.new_view())?;
            self.check_references(
                &update.key,
                update.new_view(),
                Some(update.old_view()),
                |_| false,
            )?;
        }
        let tokens: Vec<String> = pending
            .iter()
            .flat_map(|update| self.unique_tokens(update.new_view()))
            .collect();
        let _unique_guard = self.lock_unique_tokens(&tokens);
        if !tokens.is_empty() {
            let mut claimed: HashMap<String, &str> = HashMap::new();
            for update in &pending {
                self.check_unique_constraints(&update.key, update.new_view())?;
                for token in self.unique_tokens(update.new_view()) {
                    if let Some(other) = claimed.insert(token, update.key.as_str()) {
                        return Err(DbError::InvalidDocument(format!(
                            "Unique constraint violated: documents '{}' and '{}' in the same batch share a unique value",
                            other, update.key
                        )));
                    }
                }
            }
        }

        let versioned = self.is_versioned();
        let mut batch = KvBatch::default();
        let mut written: Vec<PendingUpdate> = Vec::with_capacity(pending.len());

        for update in pending {
            let doc_bytes = match serialize_doc(&update.new) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::warn!("Failed to serialize {}: {}", update.key, e);
                    continue;
                }
            };
            batch.put_ks(&cf, Self::doc_key(&update.key), &doc_bytes);
            if versioned {
                self.append_version_to_batch(&mut batch, &cf, &update.key, Some(update.new_view()));
            }
            self.add_update_entries(
                &mut batch,
                &cf,
                &update.key,
                update.old_view(),
                update.new_view(),
            )?;
            written.push(update);
        }

        if written.is_empty() {
            return Ok((Vec::new(), moved));
        }

        let keys = written.iter().map(|update| update.key.as_str());
        unlogged::note(db, &mut batch, &self.name, false, keys);
        // Commit batch atomically: all document updates + index updates together
        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to batch update: {}", e)))?;

        // Update vector indexes in-memory (separate from KvBatch), after
        // the commit. Skip the delete+reinsert when the embedding is
        // unchanged so a bulk update that only rewrites metadata (e.g. an
        // incremental graph sync) pays no HNSW churn and doesn't dirty the
        // index into a full re-serialize.
        for update in &written {
            if !self.vector_index_unchanged(update.old_view(), update.new_view()) {
                self.update_vector_indexes_on_delete(&update.key);
                self.update_vector_indexes_on_upsert(&update.key, update.new_view());
            }
            if versioned {
                self.prune_versions(&update.key);
            }
        }
        // Persist vector indexes after batch update, outside the stripes.
        drop(_unique_guard);
        drop(_key_guard);
        self.persist_vector_indexes_throttled();

        // Send Change Events: with the whole documents, built here when the
        // batch did without them.
        let event = |update: &PendingUpdate| ChangeEvent {
            type_: ChangeType::Update,
            key: update.key.clone(),
            data: Some(
                update
                    .new_full
                    .clone()
                    .unwrap_or_else(|| update.new.to_value()),
            ),
            old_data: Some(
                update
                    .old_full
                    .clone()
                    .unwrap_or_else(|| update.old.to_value()),
            ),
        };
        if let [update] = written.as_slice() {
            // One document: what traversals keep is forgotten for it alone.
            let _ = self.emit_change(event(update));
        } else {
            // A batch: caches are dropped once for them all, as a batch of
            // deletes does, and the events are built only for a subscriber.
            // One announcement per document was a seventh of the batch.
            let span = key_span(written.iter().map(|update| update.key.as_str()));
            self.publish_changes(span, false, || written.iter().map(event));
        }

        Ok((
            written.into_iter().map(|update| update.new).collect(),
            moved,
        ))
    }

    /// Insert multiple documents with atomic batched write
    pub fn insert_batch(&self, documents: Vec<Value>) -> DbResult<Vec<Document>> {
        self.insert_batch_with(documents, false, false, None)
    }

    /// [`Self::insert_batch`], keeping each document's `_created_at` and
    /// `_updated_at` (RFC 3339) where it has them instead of stamping now:
    /// what a restore writes back (card #1185).
    pub fn insert_batch_keeping_times(&self, documents: Vec<Value>) -> DbResult<Vec<Document>> {
        self.insert_batch_with(documents, true, false, None)
    }

    /// Stage removal of the prior materialization and insertion of the new
    /// rows in one atomic KV batch. Never publish an intermediate truncate.
    pub fn replace_view_rows(&self, documents: Vec<Value>) -> DbResult<Vec<Document>> {
        self.insert_batch_with(documents, false, true, None)
    }

    /// Build the data for a fresh, unindexed collection before taking the catalog lock.
    pub(crate) fn prepare_view_data(
        name: &str,
        rows: Vec<Value>,
    ) -> DbResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut keys = HashSet::with_capacity(rows.len());
        rows.into_iter()
            .map(|mut row| {
                let key = take_key(&mut row)?;
                if !keys.insert(key.clone()) {
                    return Err(DbError::InvalidDocument(format!(
                        "Duplicate _key '{key}' within batch"
                    )));
                }
                Ok((
                    Self::doc_key(&key),
                    serialize_doc(&Document::with_key(name, key, row))?,
                ))
            })
            .collect()
    }

    pub(crate) fn publish_view(&self, metadata: Value, batch: KvBatch) -> DbResult<()> {
        self.insert_batch_with(vec![metadata], false, false, Some(batch))
            .map(|_| ())
    }

    fn insert_batch_with(
        &self,
        documents: Vec<Value>,
        keep_times: bool,
        refresh: bool,
        publication: Option<KvBatch>,
    ) -> DbResult<Vec<Document>> {
        if !refresh {
            self.ensure_writable_rows()?;
        }
        if documents.is_empty() && !refresh {
            return Ok(Vec::new());
        }

        let is_edge = self.collection_type.read().as_str() == "edge";
        let schema_validator = self.get_cached_schema_validator()?;
        let counters = self.counters();

        if refresh
            && (counters.is_some()
                || self.is_versioned()
                || self.is_sharded()
                || self.referenced().is_some()
                || !self.get_all_vector_index_configs().is_empty())
        {
            return Err(DbError::OperationNotSupported("Cannot atomically refresh a view with counters, history, shards, references or vector indexes".into()));
        }

        // Pass 1: validate and assign keys (all keys are needed up front to
        // take their stripes).
        let mut inserted_docs: Vec<Document> = Vec::with_capacity(documents.len());
        let mut batch_keys: HashSet<String> = HashSet::with_capacity(documents.len());
        for mut data in documents {
            // Validate edge documents
            if is_edge {
                self.validate_edge_document(&data)?;
            }
            if let Some(defs) = &counters {
                self.expect_numbers(defs, &mut data)?;
            }

            // Validate against JSON schema if defined
            if let Some(ref validator) = schema_validator {
                validator.validate(&data).map_err(|e| {
                    DbError::InvalidDocument(format!("Schema validation failed: {}", e))
                })?;
            }

            let key = take_key(&mut data)?;

            // Check for duplicate _key within the batch
            if !batch_keys.insert(key.clone()) {
                return Err(DbError::InvalidDocument(format!(
                    "Duplicate _key '{}' within batch",
                    key
                )));
            }

            let time = |field: &str| {
                data.get(field)
                    .and_then(|v| v.as_str())
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.to_utc())
            };
            let times = keep_times.then(|| (time("_created_at"), time("_updated_at")));
            let mut doc = Document::with_key(&self.name, key, data);
            if let Some((created, updated)) = times {
                if let Some(created) = created {
                    doc.created_at = created;
                }
                if let Some(updated) = updated {
                    doc.updated_at = updated;
                }
            }
            inserted_docs.push(doc);
        }

        // With a counter the documents are numbered first, in batch order,
        // under the gate and the counters' lock, both held until the write:
        // pass 2 then runs under them, since what it serializes holds the
        // numbers.
        let numbering = match &counters {
            Some(defs) => {
                let gate = self.enter_gate(false)?;
                let numbering =
                    self.number(defs, inserted_docs.iter_mut().map(|doc| &mut doc.data))?;
                Some((gate, numbering))
            }
            None => None,
        };

        // Pass 2, before any lock: a new document's entries depend on nothing
        // but the document, so it is serialized and its index, geo, fulltext
        // and TTL entries are added to the batch here, from what index
        // maintenance reads of it (see `write_view`). Under the keys' locks
        // remain only the checks against what is stored, the version records
        // and the write: concurrent batches into one collection overlap in
        // everything else.
        let versioned = self.is_versioned();
        let db = &self.db;
        let cf = self.live_cf()?;
        // Staged from the definitions read here, then checked under the
        // locks: an index published in between makes the batch stage again
        // (card #1230).
        let _refresh_gate = if refresh {
            Some(self.enter_gate(true)?)
        } else {
            None
        };
        let _all = refresh.then(|| self.lock_all_keys());
        let (doc_values, tokens, mut batch, doc_keys, _gate, _key_guard, _unique_guard) = loop {
            let meta = self.index_meta();
            let doc_values: Vec<Value> = inserted_docs
                .iter()
                .map(|doc| match &meta {
                    Some(meta) if !versioned => Self::indexed_view(doc, meta),
                    _ => doc.to_value(),
                })
                .collect();
            let tokens: Vec<String> = doc_values
                .iter()
                .flat_map(|v| self.unique_tokens(v))
                .collect();
            let mut batch = KvBatch::default();
            if refresh {
                // Point deletes precede puts, including when a key is reused.
                for (start, end) in DATA_RANGES {
                    for row in db.iterator_ks_bounded(
                        &cf,
                        IterMode::From(start, Direction::Forward),
                        Some(start),
                        Some(end),
                    ) {
                        let (key, _) = row.map_err(|e| DbError::InternalError(e.to_string()))?;
                        batch.delete_ks(&cf, key);
                    }
                }
            }
            let mut doc_keys: Vec<Vec<u8>> = Vec::with_capacity(inserted_docs.len());
            for (doc, doc_value) in inserted_docs.iter().zip(&doc_values) {
                let doc_key = Self::doc_key(&doc.key);
                batch.put_ks(&cf, &doc_key, serialize_doc(doc)?);
                self.add_insert_entries_with(
                    meta.as_deref(),
                    &mut batch,
                    &cf,
                    &doc.key,
                    doc_value,
                )?;
                doc_keys.push(doc_key);
            }
            let gate = if refresh {
                None
            } else {
                Some(self.enter_gate(false)?)
            };
            let key_guard =
                (!refresh).then(|| self.lock_keys(inserted_docs.iter().map(|d| d.key.as_str())));
            let unique_guard = self.lock_unique_tokens(&tokens);
            if self.index_meta_is(meta.as_deref()) {
                break (
                    doc_values,
                    tokens,
                    batch,
                    doc_keys,
                    gate,
                    key_guard,
                    unique_guard,
                );
            }
        };
        for doc in &inserted_docs {
            self.check_references(&doc.key, &doc.data, None, |other| {
                batch_keys.contains(other)
            })?;
        }

        // Every key's existence in one multi-get, then the checks in batch
        // order: the first conflict reported is the one a check per
        // document would have hit.
        let existing = db.multi_get_ks(&cf, &doc_keys);
        let mut claimed: HashSet<String> = HashSet::new();

        for ((doc, doc_value), found) in inserted_docs.iter().zip(&doc_values).zip(existing) {
            let key = &doc.key;

            // Check if document with this key already exists in the DB
            if !refresh
                && found
                    .map_err(|e| {
                        DbError::InternalError(format!("Failed to check existing key: {}", e))
                    })?
                    .is_some()
            {
                return Err(key_exists_error(key));
            }

            // Check unique constraints, against the DB and within the batch
            if !tokens.is_empty() {
                if !refresh {
                    self.check_unique_constraints(key, doc_value)?;
                }
                for token in self.unique_tokens(doc_value) {
                    if !claimed.insert(token) {
                        return Err(DbError::InvalidDocument(format!(
                            "Unique constraint violated: document '{}' repeats a unique value used earlier in the same batch",
                            key
                        )));
                    }
                }
            }

            if versioned {
                self.append_version_to_batch(&mut batch, &cf, key, Some(doc_value));
            }
        }

        // Atomic write: all documents + indexes together
        if let Some(extra) = publication {
            batch
                .append(extra)
                .map_err(|_| DbError::InternalError("Cannot combine view batches".into()))?;
        } else {
            let keys = inserted_docs.iter().map(|doc| doc.key.as_str());
            unlogged::note(&self.db, &mut batch, &self.name, false, keys);
        }
        self.write_numbered(batch, &cf, numbering.as_ref().map(|(_, n)| n))
            .map_err(|e| DbError::InternalError(format!("Failed to batch insert: {}", e)))?;

        // Update vector indexes in-memory (separate from KvBatch)
        for (doc, doc_value) in inserted_docs.iter().zip(&doc_values) {
            self.update_vector_indexes_on_upsert(&doc.key, doc_value);
        }
        // A key deleted and inserted again keeps its old history: cap it
        // like a single insert does (card #995).
        if versioned {
            for doc in &inserted_docs {
                self.prune_versions(&doc.key);
            }
        }
        // The count under the keys, so that a truncate never falls between
        // the write and it (card #1241).
        let count = inserted_docs.len();
        if refresh {
            self.recounts.1.fetch_add(1, Ordering::Relaxed);
            self.doc_count.store(count, Ordering::Relaxed);
            self.column_blocks_wrote(Wrote::All, false);
            self.invalidate_cached_queries();
            let _ = self.change_sender.send(ChangeEvent {
                type_: ChangeType::Truncate,
                key: String::new(),
                data: None,
                old_data: None,
            });
        } else {
            self.doc_count.fetch_add(count, Ordering::Relaxed);
        }
        self.count_changed();
        // Persist vector indexes after batch, outside the stripes.
        drop(_unique_guard);
        drop(_key_guard);
        if let Some((gate, numbering)) = numbering {
            drop(gate);
            numbering.settle(self)?;
        }
        self.persist_vector_indexes_throttled();

        // Broadcast change events, after one cache invalidation for them all
        let span = key_span(inserted_docs.iter().map(|doc| doc.key.as_str()));
        self.publish_changes(span, true, || {
            inserted_docs.iter().map(|doc| ChangeEvent {
                type_: ChangeType::Insert,
                key: doc.key.clone(),
                data: Some(doc.to_value()),
                old_data: None,
            })
        });

        Ok(inserted_docs)
    }

    // ==================== Scanning ====================

    /// Get all documents
    pub fn all(&self) -> Vec<Document> {
        self.scan(None)
    }

    /// Scan documents with an optional limit
    pub fn scan(&self, limit: Option<usize>) -> Vec<Document> {
        // Lock-free: RocksDB is thread-safe for reads
        let db = &self.db;
        let cf = match self.ks.handle(&self.db) {
            Some(cf) => cf,
            // CF dropped mid-operation (concurrent database delete): an
            // empty scan is the graceful answer.
            None => return Vec::new(),
        };
        let prefix = DOC_PREFIX.as_bytes();
        let iter = db.prefix_iterator_ks(&cf, prefix);

        let iter = iter.filter_map(|result| {
            result.ok().and_then(|(key, value)| {
                if key.starts_with(prefix) {
                    deserialize_doc(&value).ok()
                } else {
                    None
                }
            })
        });

        if let Some(n) = limit {
            iter.take(n).collect()
        } else {
            iter.collect()
        }
    }

    /// Scan documents and return directly as serde_json::Value, skipping intermediate Document.
    /// Faster for queries that just need the JSON value (e.g., FOR doc IN coll RETURN doc).
    pub fn scan_values(&self, limit: Option<usize>) -> Vec<Value> {
        self.scan_values_range(0, limit)
    }

    /// Scan a range of documents as serde_json::Value with offset + optional limit.
    /// Skips `offset` documents and then returns up to `limit` documents.
    pub fn scan_values_range(&self, offset: usize, limit: Option<usize>) -> Vec<Value> {
        if matches!(limit, Some(0)) {
            return Vec::new();
        }

        let db = &self.db;
        let cf = match self.ks.handle(&self.db) {
            Some(cf) => cf,
            // CF dropped mid-operation (concurrent database delete): an
            // empty scan is the graceful answer.
            None => return Vec::new(),
        };
        let prefix = DOC_PREFIX.as_bytes();

        // Scale readahead to what will actually be read: the limit, or the
        // collection's size when that is smaller (the limit is often the
        // 5M-row safety ceiling, which chose 256 KB for a 50-row collection).
        let requested = limit
            .map(|n| n.saturating_add(offset))
            .map(|n| n.min(self.count()));
        let mut read_opts = KvReadOptions::default();
        let readahead = match requested {
            Some(n) if n <= 10 => 0,          // Small reads: no readahead
            Some(n) if n <= 100 => 16 * 1024, // Medium: 16KB
            _ => 256 * 1024,                  // Large/unlimited: 256KB
        };
        if readahead > 0 {
            read_opts.set_readahead_size(readahead);
        }

        let iter = db.iterator_ks_opt(&cf, read_opts, IterMode::From(prefix, Direction::Forward));

        // `limit` is often a safety ceiling rather than an expected size: the
        // executor passes `SOLIDB_MAX_INTERMEDIATE_ROWS + 1` (5,000,001) on
        // every unbounded scan. Reserving that was 160 MB per query for a
        // 50-row collection — faulted in, zeroed and handed back each time,
        // which was most of the page-fault and TLB-shootdown cost of an
        // uncached query. Reserve modestly and let the Vec grow.
        let capacity = limit.map_or(128, |n| n.min(1024));
        let mut results = Vec::with_capacity(capacity);
        let mut skipped = 0usize;

        for (key, value) in iter.flatten() {
            if !key.starts_with(prefix) {
                break;
            }
            if let Ok(val) = deserialize_doc_as_value(&value) {
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                results.push(val);
                if let Some(n) = limit {
                    if results.len() >= n {
                        break;
                    }
                }
            }
        }

        results
    }

    /// [`Self::scan_values`], decoding only `fields` of each document (system
    /// fields included only when named). For a query that provably reads
    /// nothing else — see `sdbql::executor::projection`.
    pub fn scan_values_projected(&self, limit: Option<usize>, fields: &[String]) -> Vec<Value> {
        self.scan_decoded(limit, |bytes| deserialize_doc_projected(bytes, fields))
    }

    /// The same bounded scan with a query-specific row decoder.
    pub fn scan_decoded(
        &self,
        limit: Option<usize>,
        decode: impl Fn(&[u8]) -> DbResult<Value>,
    ) -> Vec<Value> {
        if matches!(limit, Some(0)) {
            return Vec::new();
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return Vec::new();
        };
        let prefix = DOC_PREFIX.as_bytes();
        let mut read_opts = KvReadOptions::default();
        let readahead = match limit.map(|n| n.min(self.count())) {
            Some(n) if n <= 10 => 0,
            Some(n) if n <= 100 => 16 * 1024,
            _ => 256 * 1024,
        };
        if readahead > 0 {
            read_opts.set_readahead_size(readahead);
        }
        let iter =
            self.db
                .iterator_ks_opt(&cf, read_opts, IterMode::From(prefix, Direction::Forward));
        let mut results = Vec::with_capacity(limit.map_or(128, |n| n.min(1024)));
        for (key, value) in iter.flatten() {
            if !key.starts_with(prefix) {
                break;
            }
            if let Ok(val) = decode(&value) {
                results.push(val);
                if limit.is_some_and(|n| results.len() >= n) {
                    break;
                }
            }
        }
        results
    }

    /// Every document in key order, decoded as [`Self::scan_values`] decodes
    /// it — or only `fields` of it, as [`Self::scan_values_projected`] does —
    /// and handed to `f` one at a time. Nothing is collected: a caller that
    /// folds the documents into something small (a streaming `COLLECT`)
    /// reads any number of them in constant memory. A document that does not
    /// decode is skipped, as those scans skip it. Returns how many documents
    /// were handed over, or the first error `f` returns, which stops the scan.
    pub fn for_each_value(
        &self,
        fields: Option<&[String]>,
        mut f: impl FnMut(Value) -> DbResult<()>,
    ) -> DbResult<usize> {
        let mut handed = 0usize;
        self.for_each_doc_bytes(|bytes| {
            let decoded = match fields {
                Some(fields) => deserialize_doc_projected(bytes, fields),
                None => deserialize_doc_as_value(bytes),
            };
            if let Ok(doc) = decoded {
                handed += 1;
                f(doc)?;
            }
            Ok(true)
        })?;
        Ok(handed)
    }

    /// Every stored document, in key order, as the bytes the engine holds,
    /// lent to `f` until it returns `Ok(false)` or an error (which stops the
    /// scan and is returned). Nothing is copied or allocated per document on
    /// RocksDB; on solistore the iterator copies the key. Returns how many
    /// documents `f` saw. Like the other scans, an engine error ends the
    /// scan where it happened (logged), and a dropped collection reads as
    /// empty.
    pub fn for_each_doc_bytes(&self, f: impl FnMut(&[u8]) -> DbResult<bool>) -> DbResult<usize> {
        let (lower, upper) = doc_key_range();
        self.for_each_doc_bytes_in(&lower, &upper, None, f)
    }

    /// [`Self::for_each_doc_bytes`] over the documents whose keys (logical,
    /// `doc:` included) are in `[lower, upper)` — one of
    /// [`Self::doc_partitions`] — read at `snapshot` when one is given.
    pub fn for_each_doc_bytes_in(
        &self,
        lower: &[u8],
        upper: &[u8],
        snapshot: Option<&KvSnapshot<'_>>,
        mut f: impl FnMut(&[u8]) -> DbResult<bool>,
    ) -> DbResult<usize> {
        self.for_each_doc_in(lower, upper, snapshot, |_, value| f(value))
    }

    /// [`Self::for_each_doc_bytes_in`], each document with its key (the
    /// `_key`, without the `doc:` prefix).
    pub fn for_each_doc_in(
        &self,
        lower: &[u8],
        upper: &[u8],
        snapshot: Option<&KvSnapshot<'_>>,
        mut f: impl FnMut(&[u8], &[u8]) -> DbResult<bool>,
    ) -> DbResult<usize> {
        let Some(cf) = self.ks.handle(&self.db) else {
            // Dropped mid-operation (concurrent database delete): nothing
            // to read, as the other scans answer.
            return Ok(0);
        };
        let readahead = match self.count() {
            n if n <= 10 => 0,
            n if n <= 100 => 16 * 1024,
            _ => 256 * 1024,
        };
        let mut seen = 0usize;
        let mut failed = None;
        let scanned = self
            .db
            .for_each_ks(&cf, lower, upper, readahead, snapshot, |key, value| {
                seen += 1;
                let key = key.strip_prefix(DOC_PREFIX.as_bytes()).unwrap_or(key);
                match f(key, value) {
                    Ok(go_on) => go_on,
                    Err(e) => {
                        failed = Some(e);
                        false
                    }
                }
            });
        if let Some(e) = failed {
            return Err(e);
        }
        if let Err(e) = scanned {
            tracing::warn!("scan of '{}' stopped early: {}", self.name, e);
        }
        Ok(seen)
    }

    /// A read view of this collection's database, which the ranges of
    /// [`Self::doc_partitions`] can be read at from several threads as one
    /// consistent scan; `None` when the engine has none.
    pub fn scan_snapshot(&self) -> Option<KvSnapshot<'_>> {
        self.db.snapshot()
    }

    /// Whether [`Self::scan_snapshot`] gives a view.
    pub fn supports_parallel_scan(&self) -> bool {
        self.db.supports_snapshot()
    }

    /// The documents' key range cut into at most `n` consecutive ranges of
    /// about the same size on disk, `[lower, upper)` each (logical keys),
    /// together covering every document key exactly once and in order.
    ///
    /// The cut points are not keys of documents: they are placed by
    /// interpolating between the first and the last key (the eight bytes
    /// after their common prefix, read as a number), and balanced with the
    /// engine's size estimates of `16 n` slices of that interval — a slice
    /// that holds too much is cut finer, up to three times, since keys made
    /// of a few byte values (hex, digits) crowd into few slices. Sizes are
    /// estimates, so the ranges are only roughly equal; with no estimate at
    /// all (an empty engine, or one that cannot say) the slices are equal in
    /// key space. Fewer ranges come back when there are fewer distinct cut
    /// points (a tiny collection gets one).
    pub fn doc_partitions(&self, n: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.doc_partitions_at(n, None)
    }

    /// [`Self::doc_partitions`] of what `snapshot` reads. Where the engine
    /// can cut a key range itself (solistore's split points, from its table
    /// indexes and memtables), its cuts are used; otherwise, or when it
    /// finds the range too small to cut, they are placed as described
    /// there.
    pub fn doc_partitions_at(
        &self,
        n: usize,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (lower, upper) = doc_key_range();
        let whole = vec![(lower.clone(), upper.clone())];
        if n < 2 {
            return whole;
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return whole;
        };
        if let Some(points) = self.db.split_points_ks(&cf, &lower, &upper, n, snapshot) {
            let mut out = Vec::with_capacity(points.len() + 1);
            let mut start = lower.clone();
            for point in points {
                if point > start && point < upper {
                    out.push((start, point.clone()));
                    start = point;
                }
            }
            if !out.is_empty() {
                out.push((start, upper));
                return out;
            }
        }
        let mut first = None;
        let _ = self.db.for_each_ks(&cf, &lower, &upper, 0, None, |k, _| {
            first = Some(k.to_vec());
            false
        });
        let last = self
            .db
            .iterator_ks_bounded(&cf, IterMode::End, Some(&lower), Some(&upper))
            .next()
            .and_then(|r| r.ok())
            .map(|(k, _)| k.to_vec());
        let (Some(first), Some(last)) = (first, last) else {
            return whole;
        };
        if first >= last {
            return whole;
        }
        let common = first.iter().zip(&last).take_while(|(a, b)| a == b).count();
        let window = |k: &[u8]| -> u128 {
            let mut w = [0u8; 8];
            let tail = &k[common.min(k.len())..];
            let take = tail.len().min(8);
            w[..take].copy_from_slice(&tail[..take]);
            u64::from_be_bytes(w) as u128
        };
        let (a, b) = (window(&first), window(&last) + 1);
        if b - a < n as u128 {
            return whole;
        }
        let key_at = |x: u128| -> Vec<u8> {
            let mut k = first[..common].to_vec();
            k.extend_from_slice(&(x as u64).to_be_bytes());
            k
        };
        // The key of a point of the interval; its ends are the range's.
        let key_of = |x: u128| -> Vec<u8> {
            if x <= a {
                lower.clone()
            } else if x >= b {
                upper.clone()
            } else {
                key_at(x)
            }
        };
        let sizes_of = |points: &[(u128, u128)]| -> Vec<u64> {
            let ranges: Vec<(Vec<u8>, Vec<u8>)> = points
                .iter()
                .map(|&(s, e)| (key_of(s), key_of(e)))
                .collect();
            self.db.approximate_sizes_ks(&cf, &ranges)
        };
        // 16 n slices of [a, b), with their estimated sizes. Keys made of a
        // few byte values (hex, digits) put the documents in few of them, so
        // a slice holding more than a quarter of a range's share is cut in
        // 16 again, up to three times.
        let split = |s: u128, e: u128, parts: u128| -> Vec<(u128, u128)> {
            let parts = parts.min(e - s).max(1);
            (0..parts)
                .map(|i| (s + (e - s) * i / parts, s + (e - s) * (i + 1) / parts))
                .collect()
        };
        let mut slices = split(a, b, 16 * n as u128);
        let mut sizes = sizes_of(&slices);
        for _ in 0..3 {
            let total: u64 = sizes.iter().sum();
            let heavy = |size: u64| size as u128 * 4 * n as u128 > total as u128;
            if total == 0 || !sizes.iter().any(|&z| heavy(z)) {
                break;
            }
            let mut next_slices = Vec::with_capacity(slices.len() + 64);
            let mut next_sizes = Vec::with_capacity(slices.len() + 64);
            for (&(s, e), &size) in slices.iter().zip(&sizes) {
                if heavy(size) && e - s > 1 {
                    let parts = split(s, e, 16);
                    next_sizes.extend(sizes_of(&parts));
                    next_slices.extend(parts);
                } else {
                    next_slices.push((s, e));
                    next_sizes.push(size);
                }
            }
            slices = next_slices;
            sizes = next_sizes;
        }
        let total: u64 = sizes.iter().sum();
        // The slice ends where the running size first reaches each k/n of
        // the total; equal slices when there is no estimate.
        let mut cuts: Vec<u128> = Vec::with_capacity(n - 1);
        if total == 0 {
            cuts.extend((1..n).map(|k| a + (b - a) * k as u128 / n as u128));
        } else {
            let mut running = 0u64;
            let mut k = 1;
            for (&(_, end), &size) in slices.iter().zip(&sizes) {
                running += size;
                while k < n && running as u128 * n as u128 >= total as u128 * k as u128 {
                    cuts.push(end);
                    k += 1;
                }
            }
        }
        let mut out = Vec::with_capacity(cuts.len() + 1);
        let mut start = lower.clone();
        for cut in cuts {
            let key = key_of(cut);
            if key > start && key < upper {
                out.push((start, key.clone()));
                start = key;
            }
        }
        out.push((start, upper));
        out
    }

    /// Rows for `shape`, written straight from the stored bytes (see
    /// [`crate::storage::raw_rows`]): documents `offset..offset + limit` in
    /// key order, as the concatenated MessagePack of each row. `check` runs
    /// every 4,096 rows with the count so far (the executor's row and time
    /// budget). `Ok(None)` when a document cannot be copied this way; the
    /// caller then runs the query the ordinary way.
    pub fn scan_raw(
        &self,
        offset: usize,
        limit: Option<usize>,
        shape: &crate::storage::raw_rows::RawShape,
        mut check: impl FnMut(usize) -> DbResult<()>,
    ) -> DbResult<Option<(usize, Vec<u8>)>> {
        let mut out = Vec::new();
        if matches!(limit, Some(0)) {
            return Ok(Some((0, out)));
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(Some((0, out)));
        };
        let prefix = DOC_PREFIX.as_bytes();
        let mut read_opts = KvReadOptions::default();
        let readahead = match limit.map(|n| n.saturating_add(offset).min(self.count())) {
            Some(n) if n <= 10 => 0,
            Some(n) if n <= 100 => 16 * 1024,
            _ => 256 * 1024,
        };
        if readahead > 0 {
            read_opts.set_readahead_size(readahead);
        }
        let iter =
            self.db
                .iterator_ks_opt(&cf, read_opts, IterMode::From(prefix, Direction::Forward));
        let mut skipped = 0usize;
        let mut rows = 0usize;
        for (key, value) in iter.flatten() {
            if !key.starts_with(prefix) {
                break;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if crate::storage::raw_rows::write_row(&value, shape, &mut out).is_none() {
                return Ok(None);
            }
            rows += 1;
            if rows.is_multiple_of(4096) {
                check(rows)?;
            }
            if limit.is_some_and(|n| rows >= n) {
                break;
            }
        }
        Ok(Some((rows, out)))
    }

    // ==================== Counters ====================

    /// Recalculate document count from storage
    pub fn recalculate_count(&self) -> usize {
        self.recount_documents()
    }

    /// Count documents in the collection
    pub fn count(&self) -> usize {
        self.doc_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Count blob chunks in the collection (0 for non-blob collections).
    ///
    /// Like [`Self::count`] this is a cached atomic, not a scan — cheap enough
    /// for background sweeps to poll on every pass.
    pub fn chunk_count(&self) -> usize {
        self.ensure_chunk_count();
        self.chunk_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Recount documents from actual RocksDB data (slow but accurate)
    pub fn recount_documents(&self) -> usize {
        if let Some(cf) = self.ks.handle(&self.db) {
            // The count and the documents at one instant: every write counts
            // under its keys' locks, held for the snapshot and not for the
            // scan. The writes that land during the scan move the count
            // themselves; storing the scan's result lost them for good.
            // One recount at a time: two would each add the correction.
            let _one = self.recounts.0.lock();
            let resets = &self.recounts.1;
            let (snapshot, before, epoch) = {
                let _all_keys = self.lock_all_keys();
                (
                    self.db.snapshot(),
                    self.doc_count.load(Ordering::Relaxed),
                    resets.load(Ordering::Relaxed),
                )
            };
            let actual = Self::count_doc_entries_at(&self.db, &cf, snapshot.as_ref());
            {
                let _all_keys = self.lock_all_keys();
                // Truncated or refreshed meanwhile: the count was set anew.
                if resets.load(Ordering::Relaxed) == epoch {
                    if actual >= before {
                        self.doc_count.fetch_add(actual - before, Ordering::Relaxed);
                    } else {
                        super::saturating_sub_usize(&self.doc_count, before - actual);
                    }
                }
            }
            self.count_changed();

            actual
        } else {
            0
        }
    }

    /// Increment document count (called on insert) - atomic, no disk I/O
    pub fn increment_count(&self) {
        self.doc_count.fetch_add(1, Ordering::Relaxed);
        self.count_changed();
    }

    /// Decrement document count (called on delete) - atomic, no disk I/O.
    /// Saturating: a counter that didn't observe the matching insert (another
    /// Collection instance did) must floor at 0, not wrap to u64::MAX.
    pub fn decrement_count(&self) {
        super::saturating_sub_usize(&self.doc_count, 1);
        self.count_changed();
    }

    // ==================== Maintenance ====================

    /// Truncate collection (delete all documents)
    /// Remove every document plus all of its per-document index / fulltext /
    /// TTL / blob entries, while preserving the collection's definitions
    /// (schema, index metadata, shard config, type).
    ///
    /// This is O(number of key prefixes), not O(number of documents). The old
    /// path read every document into memory (`all()`), then in `delete_batch`
    /// re-read each one, recomputed its index keys, queued a per-doc point
    /// delete, and emitted a change event per row — multi-second on large
    /// collections. Instead we write a handful of RocksDB range tombstones in a
    /// single atomic batch, which is effectively constant-time regardless of
    /// document count.
    pub fn truncate(&self) -> DbResult<usize> {
        self.ensure_writable_rows()?;
        // The children of a truncated collection would all be orphans, and
        // there is no walking them one parent at a time here.
        let _gate = self.enter_gate(self.referenced().is_some())?;
        // No write between the range delete and the count reset (card
        // #1241): a document written there stayed while the count went to
        // 0, one short for good (a shard copy truncated on adoption while
        // its writes were already passed on to it, `faults shards`).
        let _all_keys = self.lock_all_keys();
        if let Some(child) = self.referring_collection() {
            let holds_documents = crate::storage::foreign_keys::resolve(&self.db, &child)
                .map(|c| c.count() > 0)
                .unwrap_or(false);
            if holds_documents {
                return Err(crate::storage::foreign_keys::violation(format!(
                    "'{}' is referred to by the documents of '{}': truncate that collection first, or drop its foreign key",
                    self.name.split_once(':').map_or("", |(_, c)| c),
                    child.split_once(':').map_or("", |(_, c)| c),
                )));
            }
        }

        // Cached count is the maintained document count; report it as "deleted"
        // without paying for a full scan.
        let count = self.count();

        let db = &self.db;
        let cf = self.ks.handle(&self.db).ok_or_else(|| {
            DbError::CollectionNotFound(format!(
                "{} (column family dropped mid-operation)",
                self.name
            ))
        })?;

        // Range tombstones over every per-document DATA prefix. Each prefix ends
        // in ':' (0x3A), so the exclusive upper bound is the same prefix with
        // ':' bumped to ';' (0x3B). That bound stops before the matching
        // `*_meta:` definitions and the `_stats:*` config keys (whose next byte
        // '_' is 0x5F > 0x3B), so index definitions, schema, collection type and
        // shard config all survive the truncate. `doc:` additionally covers the
        // legacy nested `doc:ttl_exp:` expiry-index entries; `ttl_exp;` sorts
        // before `ttl_meta:`, so TTL index definitions survive too.
        let data_ranges = DATA_RANGES;

        // The pending-embed gauge is process-wide; the markers are about to be
        // range-deleted, so take them off it while they can still be counted.
        super::vector::release_pending_embed(self.count_embed_pending() as u64);

        // A collection with nothing in any data range gets no tombstones at
        // all. Each one is a cost every later read of the shared keyspace CF
        // pays until compaction retires it (solistore checks every read
        // against every unretired range tombstone), and test runners truncate
        // every collection, mostly empty ones, at each run: 101k tombstones in
        // 20 minutes on a dev box. All-or-nothing on purpose: skipping only
        // the empty ranges of a non-empty collection could split a concurrent
        // insert's batch (its `doc:` entry kept, its `idx:` entries deleted,
        // or the reverse). When everything was empty, a concurrent insert
        // simply lands after the truncate. A failed probe counts as data.
        let holds_data = data_ranges.iter().any(|(start, end)| {
            db.iterator_ks_bounded(
                &cf,
                IterMode::From(start, Direction::Forward),
                Some(start),
                Some(end),
            )
            .next()
            .is_some()
        });
        if holds_data {
            // A versioned collection keeps its history through a truncate
            // (card #1001): every document gets a delete tombstone, so `AS OF`
            // an earlier instant still finds it and a restore can bring it
            // back; only the documents themselves go.
            let versioned = self.is_versioned();
            if versioned {
                let mut keys = Vec::new();
                self.for_each_value(Some(&["_key".to_string()]), |doc| {
                    if let Some(k) = doc.get("_key").and_then(Value::as_str) {
                        keys.push(k.to_string());
                    }
                    Ok(())
                })?;
                for chunk in keys.chunks(1_000) {
                    let mut batch = KvBatch::default();
                    for key in chunk {
                        self.append_version_to_batch(&mut batch, &cf, key, None);
                    }
                    db.write(batch).map_err(|e| {
                        DbError::InternalError(format!("Failed to truncate: {}", e))
                    })?;
                }
            }
            let mut batch = KvBatch::default();
            for (start, end) in data_ranges {
                if versioned && start == b"docv:" {
                    continue;
                }
                batch.delete_range_ks(&cf, start, end);
            }
            db.write(batch)
                .map_err(|e| DbError::InternalError(format!("Failed to truncate: {}", e)))?;
        }

        // Vector indexes answer searches from their in-memory structure, not via
        // the `idx:` entries we just dropped — leaving stale vectors would keep
        // surfacing truncated documents. Empty each defined index in place
        // (loading it first if needed) and persist the empty state to
        // `vec_data:`.
        self.ks.state().note_vector_truncate();
        for config in self.get_all_vector_index_configs() {
            if let Ok(index) = self.get_vector_index(&config.name) {
                index.clear();
            }
        }
        if let Err(e) = self.persist_vector_indexes() {
            tracing::warn!("Failed to persist vector indexes after truncate: {}", e);
        }

        // Reset counters and flush the zeroed count to disk immediately.
        self.recounts.1.fetch_add(1, Ordering::Relaxed);
        self.doc_count.store(0, Ordering::Relaxed);
        // Every `blo:` key was just range-deleted, so the count is known
        // without a walk — publish it and mark it resolved.
        self.chunk_count.store(0, Ordering::Relaxed);
        self.chunk_count_ready.store(true, Ordering::Release);
        self.count_changed();
        self.flush_stats();

        // Unconditionally: `count` is the maintained counter, and a drifted
        // counter of 0 would otherwise leave cached results listing the
        // documents just removed. The event below goes straight to the
        // channel, since `emit_change` would invalidate a second time.
        self.invalidate_cached_queries();
        self.column_blocks_wrote(Wrote::All, false);

        // One broadcast event instead of one-per-document: subscribers
        // (LiveQuery, stream processors) learn the collection was cleared
        // without being flooded.
        if count > 0 {
            let _ = self.change_sender.send(ChangeEvent {
                type_: ChangeType::Truncate,
                key: String::new(),
                data: None,
                old_data: None,
            });
        }

        Ok(count)
    }

    /// Prune documents older than timestamp (for timeseries)
    /// The timestamp is in milliseconds since Unix epoch.
    ///
    /// A document's time is read from its key, a UUIDv7 (what the server
    /// generates): the first 48 bits are milliseconds. Such keys sort by
    /// time, so the documents to prune come first and the walk stops at the
    /// first canonical key at or after the cut-off: it used to read every
    /// key of the collection, however little there was to prune. Keys are
    /// deleted in batches, each with its index entries, events and count,
    /// rather than held in one list. A key that is not a UUID is never
    /// pruned.
    pub fn prune_older_than(&self, timestamp_ms: u64) -> DbResult<usize> {
        /// Documents deleted per batch: bounds the keys held and locked at once.
        const BATCH: usize = 10_000;

        if let Some(deleted) = self.prune_range_older_than(timestamp_ms)? {
            return Ok(deleted);
        }

        let db = &self.db;
        let cf = self.ks.handle(&self.db).ok_or_else(|| {
            DbError::CollectionNotFound(format!(
                "{} (column family dropped mid-operation)",
                self.name
            ))
        })?;
        let prefix = DOC_PREFIX.as_bytes();
        let mut deleted = 0;
        let mut batch: Vec<String> = Vec::new();
        for (key_bytes, _value) in db.prefix_iterator_ks(&cf, prefix).flatten() {
            if !key_bytes.starts_with(prefix) {
                break;
            }
            let Ok(doc_key) = std::str::from_utf8(&key_bytes[prefix.len()..]) else {
                continue;
            };
            let Ok(uuid) = uuid::Uuid::parse_str(doc_key) else {
                continue;
            };
            // UUIDv7: timestamp_ms (48 bits) | version | rand_a | variant | rand_b
            let key_ms = (uuid.as_u128() >> 80) as u64;
            if key_ms < timestamp_ms {
                batch.push(doc_key.to_string());
                if batch.len() >= BATCH {
                    deleted += self.delete_batch(std::mem::take(&mut batch))?;
                }
            } else if is_canonical_uuid(doc_key) {
                // Every canonical key after this one is at least as recent.
                break;
            }
        }
        if !batch.is_empty() {
            deleted += self.delete_batch(batch)?;
        }
        Ok(deleted)
    }

    /// [`Self::prune_older_than`] as one range delete, when the documents
    /// are all there is to remove: no index of any kind, no history, no
    /// collection referring to this one, nobody subscribed to its changes.
    /// The keys to prune are then a run at the front of the collection:
    /// they are counted (the keys are read, not the documents) and removed
    /// as one range, where each used to be deleted on its own (card #866).
    ///
    /// `None` when something else has to follow the documents out, or when
    /// a key that is not a generated one lies among them: the caller then
    /// deletes them in batches, and leaves such a key alone as it always
    /// has.
    fn prune_range_older_than(&self, timestamp_ms: u64) -> DbResult<Option<usize>> {
        if self.collection_type.read().as_str() == "blob"
            || !self.get_all_indexes().is_empty()
            || !self.get_all_geo_indexes().is_empty()
            || !self.get_all_fulltext_indexes().is_empty()
            || !self.get_all_ttl_indexes().is_empty()
            || self.has_vector_indexes()
            || self.is_versioned()
            || self.referenced().is_some()
            || self.change_sender.receiver_count() > 0
        {
            return Ok(None);
        }
        let _gate = self.enter_gate(false)?;
        let db = &self.db;
        let cf = self.live_cf()?;
        let prefix = DOC_PREFIX.as_bytes();

        let mut first: Option<Vec<u8>> = None;
        let mut last: Vec<u8> = Vec::new();
        let mut count = 0usize;
        for (key_bytes, _value) in db.prefix_iterator_ks(&cf, prefix).flatten() {
            if !key_bytes.starts_with(prefix) {
                break;
            }
            let Some(doc_key) = std::str::from_utf8(&key_bytes[prefix.len()..])
                .ok()
                .filter(|key| is_canonical_uuid(key))
            else {
                // A key the client chose: it is never pruned, so the old
                // documents are not one range.
                return Ok(None);
            };
            let Ok(uuid) = uuid::Uuid::parse_str(doc_key) else {
                return Ok(None);
            };
            if (uuid.as_u128() >> 80) as u64 >= timestamp_ms {
                // Every generated key after this one is at least as recent.
                break;
            }
            if first.is_none() {
                first = Some(key_bytes.to_vec());
            }
            last = key_bytes.to_vec();
            count += 1;
        }
        let Some(first) = first else {
            return Ok(Some(0));
        };
        // Up to and including the last key counted.
        let mut past = last.clone();
        past.push(0);
        let mut batch = KvBatch::default();
        batch.delete_range_ks(&cf, first.as_slice(), past.as_slice());
        db.write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to prune: {}", e)))?;

        super::saturating_sub_usize(&self.doc_count, count);
        self.count_changed();
        // What is kept by key range (column blocks) and every cached result
        // goes, once for the range.
        let key_of = |bytes: &[u8]| String::from_utf8_lossy(&bytes[prefix.len()..]).into_owned();
        let (lo, hi) = (key_of(&first), key_of(&last));
        self.publish_changes(
            Wrote::Span(&lo, &hi),
            false,
            std::iter::empty::<ChangeEvent>,
        );
        Ok(Some(count))
    }

    // ==================== Validation ====================

    /// Validate edge document has required _from and _to fields
    pub fn validate_edge_document(&self, data: &Value) -> DbResult<()> {
        let obj = data.as_object().ok_or_else(|| {
            DbError::InvalidDocument("Edge document must be a JSON object".to_string())
        })?;

        // Check _from field
        match obj.get("_from") {
            Some(Value::String(s)) if !s.is_empty() => {}
            Some(Value::String(_)) => {
                return Err(DbError::InvalidDocument(
                    "Edge document _from field must be a non-empty string".to_string(),
                ));
            }
            Some(_) => {
                return Err(DbError::InvalidDocument(
                    "Edge document _from field must be a string".to_string(),
                ));
            }
            None => {
                return Err(DbError::InvalidDocument(
                    "Edge document must have a _from field".to_string(),
                ));
            }
        }

        // Check _to field
        match obj.get("_to") {
            Some(Value::String(s)) if !s.is_empty() => {}
            Some(Value::String(_)) => {
                return Err(DbError::InvalidDocument(
                    "Edge document _to field must be a non-empty string".to_string(),
                ));
            }
            Some(_) => {
                return Err(DbError::InvalidDocument(
                    "Edge document _to field must be a string".to_string(),
                ));
            }
            None => {
                return Err(DbError::InvalidDocument(
                    "Edge document must have a _to field".to_string(),
                ));
            }
        }

        Ok(())
    }
}

/// From this many documents, a batch delete decodes only the fields index
/// maintenance reads of each (when nothing needs the whole document).
const SLIM_DELETE_FROM: usize = 64;

/// The smallest and largest of `keys`, as what a batch wrote.
pub(super) fn key_span<'a>(keys: impl Iterator<Item = &'a str>) -> Wrote<'a> {
    let mut span: Option<(&str, &str)> = None;
    for key in keys {
        span = Some(match span {
            None => (key, key),
            Some((lo, hi)) => (lo.min(key), hi.max(key)),
        });
    }
    match span {
        Some((lo, hi)) => Wrote::Span(lo, hi),
        // Nothing written: a span no key is in.
        None => Wrote::Span("\u{10ffff}", ""),
    }
}

/// The logical key range of a collection's documents: `doc:` up to `doc;`
/// (';' follows ':'), which bounds exactly the keys starting with `doc:`.
pub(super) fn doc_key_range() -> (Vec<u8>, Vec<u8>) {
    let lower = DOC_PREFIX.as_bytes().to_vec();
    let mut upper = lower.clone();
    *upper.last_mut().expect("non-empty prefix") += 1;
    (lower, upper)
}
