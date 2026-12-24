use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::index::extract_field_value;
use crate::storage::kv::KvBatch;
use crate::storage::kv::{Direction, IterMode};
use crate::storage::serializer::deserialize_doc;
use serde_json::Value;

use hex;

type IndexEntry = (Vec<u8>, Vec<u8>);
type IndexEntries = Vec<IndexEntry>;
type IndexKeys = Vec<Vec<u8>>;

/// Every index family reports a duplicate as `DbError::InvalidDocument` with a
/// "... already exists" message, and there is no distinct variant to match on.
/// These two helpers keep that string dependency in one place; they are only
/// used to make index creation and dropping idempotent, so a false negative
/// degrades to a propagated error rather than silent corruption.
fn is_already_exists(e: &DbError) -> bool {
    matches!(e, DbError::InvalidDocument(msg) if msg.contains("already exists"))
}

fn is_not_found(e: &DbError) -> bool {
    matches!(e, DbError::InvalidDocument(msg) if msg.contains("not found"))
}

impl Collection {
    // ==================== Index Operations ====================

    /// Create an index from a serialised [`IndexSpec`].
    ///
    /// Strict: a duplicate name is an error, matching what a client issuing
    /// `POST .../index` expects. Replication and the shard fan-out want the
    /// opposite — use [`Collection::apply_index_spec`] there.
    pub fn create_index_from_spec(&self, spec: &crate::storage::index::IndexSpec) -> DbResult<()> {
        use crate::storage::index::IndexSpec;

        match spec {
            IndexSpec::Regular {
                name,
                fields,
                index_type,
                unique,
                sparse,
            } => self
                .create_index_with(
                    name.clone(),
                    fields.clone(),
                    index_type.clone(),
                    *unique,
                    *sparse,
                )
                .map(|_| ()),
            IndexSpec::Fulltext {
                name,
                fields,
                min_length,
                fold_accents,
            } => self
                .create_fulltext_index_with(
                    name.clone(),
                    fields.clone(),
                    *min_length,
                    *fold_accents,
                )
                .map(|_| ()),
            IndexSpec::Geo { name, field } => self
                .create_geo_index(name.clone(), field.clone())
                .map(|_| ()),
            IndexSpec::Ttl {
                name,
                field,
                expire_after_seconds,
            } => self
                .create_ttl_index(name.clone(), field.clone(), *expire_after_seconds)
                .map(|_| ()),
            IndexSpec::Vector(config) => self.create_vector_index(config.clone()).map(|_| ()),
        }
    }

    /// The unique index whose fields are exactly the keys of `search`, with
    /// the values in the index's order: what lets `UPSERT {email: @e}` find
    /// its document. `None` when no unique hash or persistent index has
    /// those fields, or when every value is null (a unique index does not
    /// constrain a missing value).
    pub fn unique_index_for(
        &self,
        search: &serde_json::Map<String, Value>,
    ) -> Option<(Index, Vec<Value>)> {
        let meta = self.index_meta()?;
        let index = meta.indexes.iter().find(|index| {
            index.unique
                && matches!(index.index_type, IndexType::Hash | IndexType::Persistent)
                && index.fields.len() == search.len()
                && index.fields.iter().all(|field| search.contains_key(field))
        })?;
        let values: Vec<Value> = index
            .fields
            .iter()
            .map(|field| search[field].clone())
            .collect();
        (!values.iter().all(Value::is_null)).then(|| (index.clone(), values))
    }

    /// The key of the document that holds `values` in the unique `index`,
    /// read from the index alone.
    pub fn unique_value_holder(&self, index: &Index, values: &[Value]) -> DbResult<Option<String>> {
        let cf = self.live_cf()?;
        let prefix = Self::idx_entry_key(&index.name, values, "");
        let mut holder = None;
        self.for_each_index_entry(&cf, &prefix, |doc_key| {
            holder = Some(String::from_utf8_lossy(doc_key).into_owned());
            Ok(false)
        })?;
        Ok(holder)
    }

    /// Every index declared on the collection, of every family, as the
    /// specs [`Self::apply_index_spec`] takes: what a full sync sends.
    pub fn index_specs(&self) -> Vec<crate::storage::index::IndexSpec> {
        use crate::storage::index::IndexSpec;

        let mut specs: Vec<IndexSpec> = self
            .get_all_indexes()
            .into_iter()
            .map(|index| IndexSpec::Regular {
                name: index.name,
                fields: index.fields,
                index_type: index.index_type,
                unique: index.unique,
                sparse: index.sparse,
            })
            .collect();
        specs.extend(self.get_all_fulltext_indexes().into_iter().map(|index| {
            IndexSpec::Fulltext {
                name: index.name,
                fields: index.fields,
                min_length: Some(index.min_length),
                fold_accents: index.fold_accents,
            }
        }));
        specs.extend(
            self.get_all_geo_indexes()
                .into_iter()
                .map(|index| IndexSpec::Geo {
                    name: index.name,
                    field: index.field,
                }),
        );
        specs.extend(
            self.get_all_ttl_indexes()
                .into_iter()
                .map(|index| IndexSpec::Ttl {
                    name: index.name,
                    field: index.field,
                    expire_after_seconds: index.expire_after_seconds,
                }),
        );
        specs.extend(
            self.get_all_vector_index_configs()
                .into_iter()
                .map(IndexSpec::Vector),
        );
        specs
    }

    /// Idempotent [`Collection::create_index_from_spec`], for replication and
    /// the shard fan-out.
    ///
    /// Log entries are replayed at least once and the fan-out can overlap with
    /// an entry a node already applied, so an existing index is the expected
    /// outcome rather than a failure. Kept separate from the strict version so
    /// that tolerance never reaches a client's own create request.
    pub fn apply_index_spec(&self, spec: &crate::storage::index::IndexSpec) -> DbResult<()> {
        match self.create_index_from_spec(spec) {
            Ok(()) => Ok(()),
            Err(e) if is_already_exists(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Drop an index, routing to the right family.
    ///
    /// Strict: a missing index is an error. Replication should use
    /// [`Collection::apply_index_drop`].
    pub fn drop_index_of_kind(
        &self,
        kind: crate::storage::index::IndexKind,
        name: &str,
    ) -> DbResult<()> {
        use crate::storage::index::IndexKind;

        match kind {
            // Fulltext indexes travel as `Regular` (`IndexSpec::kind`), but
            // live under their own `ft_meta:` key, not in `idx_meta`. Without
            // this fallback a replicated or shard-fanned fulltext drop found
            // nothing, was treated as already done, and left the index on
            // every peer.
            IndexKind::Regular => match self.drop_index(name) {
                Err(e) if is_not_found(&e) && self.get_fulltext_index(name).is_some() => {
                    self.drop_fulltext_index(name)
                }
                other => other,
            },
            IndexKind::Geo => self.drop_geo_index(name),
            IndexKind::Ttl => self.drop_ttl_index(name),
            IndexKind::Vector => self.drop_vector_index(name),
        }
    }

    /// Idempotent [`Collection::drop_index_of_kind`], for replication and the
    /// shard fan-out: a replayed drop may arrive after the index is gone.
    pub fn apply_index_drop(
        &self,
        kind: crate::storage::index::IndexKind,
        name: &str,
    ) -> DbResult<()> {
        match self.drop_index_of_kind(kind, name) {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Get all index metadata
    pub fn get_all_indexes(&self) -> Vec<Index> {
        // Empty when the column family is gone (dropped mid-operation): a
        // background caller such as the TTL worker must not panic (audit P11).
        self.index_meta()
            .map(|m| m.indexes.clone())
            .unwrap_or_default()
    }

    /// Get an index by name
    pub fn get_index(&self, name: &str) -> Option<Index> {
        self.index_meta()?
            .indexes
            .iter()
            .find(|i| i.name == name)
            .cloned()
    }

    /// Encoded bytes spent by automatic builds in this keyspace. Kept
    /// across restarts. Dropping an index does not refund this allowance.
    pub fn advised_bytes(&self) -> DbResult<usize> {
        let cf = self.live_cf()?;
        let bytes = self
            .db
            .get_ks(&cf, b"_stats:advisor_bytes")
            .map_err(|e| DbError::InternalError(e.to_string()))?;
        match bytes {
            None => Ok(0),
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
        }
    }

    /// One bounded batch for a small background build. Readers see either
    /// the old definitions or all entries and metadata together. Never
    /// publish a partial index, even on a budget or decoding error.
    pub fn build_advised_index(
        &self,
        fields: Vec<String>,
        budget: usize,
    ) -> DbResult<(String, usize)> {
        let _gate = self.enter_gate(false)?;
        let _keys = self.lock_all_keys();
        let cf = self.live_cf()?;
        let setting = self
            .db
            .get_ks(&cf, AUTO_INDEX_META_KEY.as_bytes())
            .map_err(|e| DbError::InternalError(e.to_string()))?;
        if setting.as_deref() == Some(b"0") {
            return Err(DbError::BadRequest(
                "Automatic indexing disabled on collection".into(),
            ));
        }
        let existing = self.get_all_indexes();
        if self.is_sharded()
            || self.get_type() != "document"
            || fields.is_empty()
            || fields.len() > 4
            || self.count() > 100_000
            || existing.iter().any(|i| i.fields == fields)
            || existing
                .iter()
                .filter(|i| i.name.starts_with("_advisor_"))
                .count()
                >= 8
        {
            return Err(DbError::BadRequest(
                "Index redundant or outside automatic build limits".into(),
            ));
        }
        let name = format!("_advisor_{}", uuid::Uuid::new_v4().simple());
        let index =
            Index::new(name.clone(), fields, IndexType::Persistent, false).with_sparse(false);
        let mut batch = KvBatch::default();
        batch.put_ks(&cf, Self::idx_meta_key(&name), serde_json::to_vec(&index)?);
        let mut populated = false;
        for row in self.db.prefix_iterator_ks(&cf, DOC_PREFIX.as_bytes()) {
            let (key, value) = row.map_err(|e| DbError::InternalError(e.to_string()))?;
            if !key.starts_with(DOC_PREFIX.as_bytes()) {
                break;
            }
            if value.is_empty() {
                continue;
            }
            let doc = deserialize_doc(&value).map_err(|e| DbError::InternalError(e.to_string()))?;
            let body = doc.to_value();
            populated |= index
                .fields
                .iter()
                .any(|f| !extract_field_value(&body, f).is_null());
            self.stage_backfill(&index, &cf, &mut batch, &doc);
            if batch.size_in_bytes() > budget.min(16 * 1024 * 1024) {
                return Err(DbError::BadRequest("Index byte budget exceeded".into()));
            }
        }
        if !populated {
            return Err(DbError::BadRequest("No values for proposed index".into()));
        }
        let bytes = batch.size_in_bytes().saturating_add(128);
        if bytes > budget.min(16 * 1024 * 1024) {
            return Err(DbError::BadRequest("Index byte budget exceeded".into()));
        }
        let spent = self.advised_bytes()?.saturating_add(bytes);
        batch.put_ks(&cf, b"_stats:advisor_bytes", serde_json::to_vec(&spent)?);
        self.db
            .write(batch)
            .map_err(|e| DbError::InternalError(e.to_string()))?;
        self.ks.state().reset_index_activity(&name);
        self.invalidate_index_meta();
        self.invalidate_cached_queries();
        Ok((name, bytes))
    }

    /// Create a (sparse) index on a field.
    pub fn create_index(
        &self,
        name: String,
        fields: Vec<String>,
        index_type: IndexType,
        unique: bool,
    ) -> DbResult<IndexStats> {
        self.create_index_with(name, fields, index_type, unique, true)
    }

    /// [`Self::create_index`] choosing whether the index is sparse (leaves
    /// out documents whose index fields are all null) — see [`Index::sparse`].
    pub fn create_index_with(
        &self,
        name: String,
        fields: Vec<String>,
        index_type: IndexType,
        unique: bool,
        sparse: bool,
    ) -> DbResult<IndexStats> {
        if matches!(index_type, IndexType::Multikey | IndexType::NonEmpty)
            && (!(1..=2).contains(&fields.len())
                || unique
                || !sparse
                || fields.iter().any(String::is_empty))
        {
            return Err(DbError::BadRequest(
                "multikey and nonempty require one or two fields, sparse and non-unique".into(),
            ));
        }
        if index_type == IndexType::Trigram && (fields.len() != 1 || unique) {
            return Err(DbError::BadRequest(
                "A trigram index covers exactly one field and cannot be unique".to_string(),
            ));
        }
        // Serialize publication with Database::configure_shards. Physical
        // indexes cannot arbitrate values held by another primary.
        let catalog = unique.then(crate::storage::collection_registry::catalog_lock);
        if unique && self.get_shard_config().is_some_and(|c| c.num_shards > 1) {
            return Err(DbError::OperationNotSupported(
                "Unique secondary indexes require a single shard".into(),
            ));
        }
        // Check if index already exists
        if self.get_index(&name).is_some() {
            return Err(DbError::InvalidDocument(format!(
                "Index '{}' already exists",
                name
            )));
        }

        // Whatever the outcome below, from here on cached results may have
        // been computed against a half-built or half-removed index.
        let _invalidate = self.invalidate_cached_queries_on_exit();

        // Create index metadata
        let index = Index::new(name.clone(), fields.clone(), index_type.clone(), unique)
            .with_sparse(sparse);
        let index_bytes = serde_json::to_vec(&index)?;

        // Store index metadata, and that its entries are to come
        let build = {
            let cf = self
                .ks
                .handle(&self.db)
                .expect("Column family should exist");
            let mut batch = KvBatch::default();
            batch.put_ks(&cf, Self::idx_meta_key(&name), &index_bytes);
            let build = self.begin_index_build(&[&name], &mut batch)?;
            self.publish_index(batch)?;
            build
        };
        self.invalidate_index_meta();
        drop(catalog);
        // A write that read the definitions before this one was published
        // may still be under way: it lands before the backfill starts
        // (card #1230).
        self.wait_for_held_keys();

        // The metadata above is already visible to readers, so a backfill that
        // fails must not leave it behind: the index would be half-built,
        // `get_index` would report it as ready, and every later lookup would
        // silently return fewer documents than the collection holds.
        let indexed_count = match self.backfill_index(&index) {
            Ok(count) => count,
            Err(e) => {
                if let Err(cleanup) = self.drop_index(&name) {
                    tracing::error!(
                        collection = %self.name,
                        index = %name,
                        error = %cleanup,
                        "index backfill failed and the partial index could not be dropped; \
                         drop it by hand before querying the field"
                    );
                } else {
                    build.finish();
                }
                return Err(e);
            }
        };

        // Save bloom/cuckoo filter if applicable
        self.save_index_filter(&name, &index_type)?;
        build.finish();

        self.ks.state().reset_index_activity(&name);
        Ok(IndexStats {
            name,
            field: fields.first().cloned().unwrap_or_default(),
            fields,
            index_type,
            unique,
            unique_values: indexed_count, // Approximation
            indexed_documents: indexed_count,
            min_length: None,
            fold_accents: None,
            sparse: Some(sparse),
        })
    }

    /// Write the index entries for the documents already in the collection.
    ///
    /// Streams the column family rather than collecting `self.all()` first: a
    /// backfill on a large collection would otherwise hold every decoded
    /// document in memory at once, inside whatever request triggered it.
    ///
    /// Returns the number of documents given an entry: for a sparse index,
    /// those with a non-null value for its fields — 0 means no document
    /// carries them, so the index cannot match anything as it stands.
    /// The entries of `index` for every document (card #1230). Called once
    /// its definition is published and the keys held then are released
    /// (`wait_for_held_keys`): every write from then on keeps the index
    /// itself. The keys are listed from a snapshot, a chunk at a time, and
    /// each chunk is indexed under its keys' locks from the documents as
    /// they are now: a document written meanwhile is indexed as its writer
    /// left it, one removed is not indexed again, and one inserted after
    /// the snapshot was indexed by its writer. Read from the snapshot
    /// instead, an entry for a value updated or removed in between would
    /// stay behind.
    pub(super) fn backfill_index(&self, index: &Index) -> DbResult<usize> {
        const CHUNK: usize = 1_000;
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .ok_or_else(|| DbError::CollectionNotFound(self.name.clone()))?;
        let prefix = DOC_PREFIX.as_bytes();
        let mut indexed_count = 0;
        let mut keys: Vec<String> = Vec::with_capacity(CHUNK);
        let mut listed = db.prefix_iterator_ks(&cf, prefix);
        loop {
            keys.clear();
            for item in listed.by_ref() {
                let (key, _) = item.map_err(|e| {
                    DbError::InternalError(format!("Failed to read documents for index: {}", e))
                })?;
                if !key.starts_with(prefix) {
                    break;
                }
                keys.push(String::from_utf8_lossy(&key[prefix.len()..]).into_owned());
                if keys.len() == CHUNK {
                    break;
                }
            }
            if keys.is_empty() {
                break;
            }
            let _held = self.lock_keys(keys.iter().map(String::as_str));
            let doc_keys: Vec<Vec<u8>> = keys.iter().map(|k| Self::doc_key(k)).collect();
            let mut batch = KvBatch::default();
            for found in db.multi_get_ks(&cf, &doc_keys) {
                let found = found.map_err(|e| {
                    DbError::InternalError(format!("Failed to read documents for index: {}", e))
                })?;
                let Some(value) = found else {
                    continue;
                };
                let Ok(doc) = deserialize_doc(&value) else {
                    continue;
                };
                if self.stage_backfill(index, &cf, &mut batch, &doc) {
                    indexed_count += 1;
                }
            }
            if !batch.is_empty() {
                db.write(batch).map_err(|e| {
                    DbError::InternalError(format!("Failed to write index batch: {}", e))
                })?;
            }
            if keys.len() < CHUNK {
                break;
            }
        }
        Ok(indexed_count)
    }

    /// Stage the entries of `index` for `doc`; whether it holds any.
    fn stage_backfill(
        &self,
        index: &Index,
        cf: &KsCf,
        batch: &mut KvBatch,
        doc: &Document,
    ) -> bool {
        let doc_value = doc.to_value();
        let field_values: Vec<Value> = index
            .fields
            .iter()
            .map(|f| extract_field_value(&doc_value, f))
            .collect();
        if !index.holds(&field_values) {
            return false;
        }
        for entry_key in Self::index_entry_keys(index, &field_values, &doc.key) {
            batch.put_ks(cf, entry_key, doc.key.as_bytes());
        }
        if index.index_type == IndexType::Bloom {
            for value in &field_values {
                self.bloom_insert(&index.name, &value.to_string());
            }
        } else if index.index_type == IndexType::Cuckoo {
            for value in &field_values {
                self.cuckoo_insert(&index.name, &value.to_string());
            }
        }
        true
    }

    /// Drop an index
    pub fn drop_index(&self, name: &str) -> DbResult<()> {
        if self.get_index(name).is_none() {
            return Err(DbError::InvalidDocument(format!(
                "Index '{}' not found",
                name
            )));
        }
        if let Some(key) = self.foreign_key_using_index(name) {
            return Err(DbError::ConflictError(format!(
                "Index '{}' serves the foreign key '{}': drop the foreign key first",
                name, key.name
            )));
        }
        if let Some(field) = self.counter_using_index(name) {
            return Err(DbError::ConflictError(format!(
                "Index '{}' serves the counter on '{}': drop the counter first",
                name, field
            )));
        }

        let _invalidate = self.invalidate_cached_queries_on_exit();

        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        // Use KvBatch for atomic, high-performance index deletion
        let mut batch = KvBatch::default();
        let mut deleted_count = 0;
        const BATCH_SIZE_LIMIT: usize = 10000; // Flush every 10k entries

        // Delete index metadata
        batch.delete_ks(&cf, Self::idx_meta_key(name));

        // Delete all index entries
        let prefix = format!("{}{}:", IDX_PREFIX, name);
        let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());

        for result in iter.flatten() {
            let (key, _) = result;
            if key.starts_with(prefix.as_bytes()) {
                batch.delete_ks(&cf, &key);
                deleted_count += 1;

                // Flush batch periodically to avoid excessive memory usage
                if deleted_count % BATCH_SIZE_LIMIT == 0 {
                    db.write(batch).map_err(|e| {
                        DbError::InternalError(format!("Failed to write drop batch: {}", e))
                    })?;
                    batch = KvBatch::default();
                }
            } else {
                break;
            }
        }

        // Write any remaining entries in the batch
        if deleted_count > 0 || !batch.is_empty() {
            db.write(batch).map_err(|e| {
                DbError::InternalError(format!("Failed to write final drop batch: {}", e))
            })?;
        }
        self.ks.state().forget_index_activity(name);
        self.invalidate_index_meta();

        Ok(())
    }

    /// Bring every regular index to the current key codec
    /// (`codec::CODEC_VERSION`, card #1190). An index whose entries all have
    /// the same key under both versions only has its version raised; one
    /// holding a value whose key changed (`codec::v1_key_differs`) has its
    /// entries written again. Returns how many indexes were rebuilt.
    ///
    /// Meant for startup, before any query or write reaches the collection.
    pub fn upgrade_index_codec(&self) -> DbResult<usize> {
        use crate::storage::codec::{v1_key_differs, CODEC_VERSION};
        let stale: Vec<Index> = self
            .get_all_indexes()
            .into_iter()
            .filter(|index| index.codec < CODEC_VERSION)
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        let _invalidate = self.invalidate_cached_queries_on_exit();
        let cf = self
            .ks
            .handle(&self.db)
            .ok_or_else(|| DbError::CollectionNotFound(self.name.clone()))?;
        let mut rebuilt = 0;
        for index in stale {
            let keyed = matches!(
                index.index_type,
                IndexType::Hash | IndexType::Persistent | IndexType::Bloom | IndexType::Cuckoo
            );
            let prefix = format!("{}{}:", IDX_PREFIX, index.name).into_bytes();
            // Whether one entry holds a value whose key changed.
            let differs = keyed
                && self
                    .db
                    .prefix_iterator_ks(&cf, &prefix)
                    .flatten()
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .any(|(key, _)| {
                        let rest = &key[prefix.len()..];
                        let values =
                            &rest[..rest.iter().position(|b| *b == b':').unwrap_or(rest.len())];
                        values.split(|b| *b == b'_').any(|hex_value| {
                            hex::decode(hex_value).map_or(true, |bytes| v1_key_differs(&bytes))
                        })
                    });
            let mut upgraded = index.clone();
            upgraded.codec = CODEC_VERSION;
            if differs {
                // Every entry goes, then the documents write them again.
                let mut batch = KvBatch::default();
                for (key, _) in self
                    .db
                    .prefix_iterator_ks(&cf, &prefix)
                    .flatten()
                    .take_while(|(key, _)| key.starts_with(&prefix))
                {
                    batch.delete_ks(&cf, &key);
                    if batch.len() >= 10_000 {
                        self.db
                            .write(std::mem::take(&mut batch))
                            .map_err(|e| DbError::InternalError(e.to_string()))?;
                    }
                }
                self.db
                    .write(batch)
                    .map_err(|e| DbError::InternalError(e.to_string()))?;
                self.backfill_index(&upgraded)?;
                rebuilt += 1;
                tracing::info!(
                    collection = %self.name,
                    index = %index.name,
                    "index entries written again with key codec {CODEC_VERSION}"
                );
            }
            self.db
                .put_ks(
                    &cf,
                    Self::idx_meta_key(&index.name),
                    serde_json::to_vec(&upgraded)?,
                )
                .map_err(|e| DbError::InternalError(e.to_string()))?;
        }
        self.invalidate_index_meta();
        Ok(rebuilt)
    }

    /// Write every vector index again from the documents, and persist it.
    /// What a start after an unclean shutdown runs (card #1200): a vector
    /// index is persisted on a throttle, so after a crash the copy on disk
    /// lacks the inserts, deletes and updates of its last window, and nothing
    /// else would ever bring them in. Returns how many indexes were rebuilt.
    pub fn rebuild_vector_indexes(&self) -> usize {
        let vector_configs = self.get_all_vector_index_configs();
        if vector_configs.is_empty() {
            return 0;
        }
        let started = crate::storage::Instant::now();
        // Load each one first: after a restart none is in memory yet, and
        // the documents below are written into the loaded ones.
        for config in &vector_configs {
            if let Err(e) = self.get_vector_index(&config.name) {
                tracing::warn!(
                    collection = %self.name,
                    index = %config.name,
                    error = %e,
                    "vector index could not be loaded for its rebuild"
                );
            }
        }
        for entry in self.vector_indexes.iter() {
            entry.clear();
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return 0;
        };
        let prefix = DOC_PREFIX.as_bytes();
        for (key, value) in self.db.prefix_iterator_ks(&cf, prefix).flatten() {
            if !key.starts_with(prefix) {
                break;
            }
            if let Ok(doc) = deserialize_doc(&value) {
                self.update_vector_indexes_on_upsert(&doc.key, &doc.to_value());
            }
        }
        if let Err(e) = self.persist_vector_indexes() {
            tracing::warn!("Failed to persist rebuilt vector indexes: {}", e);
        }
        tracing::info!(
            collection = %self.name,
            "vector indexes ({}) rebuilt from the documents in {:?}",
            vector_configs.len(),
            started.elapsed()
        );
        vector_configs.len()
    }

    /// List all indexes
    pub fn list_indexes(&self) -> Vec<IndexStats> {
        let mut stats: Vec<IndexStats> = self
            .get_all_indexes()
            .iter()
            .filter_map(|idx| self.get_index_stats(&idx.name))
            .collect();

        // Include fulltext indexes
        for idx in self.get_all_fulltext_indexes() {
            stats.push(IndexStats {
                name: idx.name,
                fields: idx.fields.clone(),
                field: idx.fields.first().cloned().unwrap_or_default(),
                index_type: IndexType::Fulltext,
                unique: false,
                unique_values: 0,     // Not calculated for fulltext
                indexed_documents: 0, // Not calculated for fulltext
                min_length: Some(idx.min_length),
                fold_accents: Some(idx.fold_accents),
                sparse: None,
            });
        }

        stats
    }

    /// Rebuild all indexes from existing documents
    /// Call this after bulk imports using insert_no_index()
    pub fn rebuild_all_indexes(&self) -> DbResult<usize> {
        let total_start = crate::storage::Instant::now();
        // Entries are cleared and rewritten: results cached against them, and
        // completeness answers, must not outlive the rebuild.
        let _invalidate = self.invalidate_cached_queries_on_exit();

        let indexes = self.get_all_indexes();
        let geo_indexes = self.get_all_geo_indexes();
        let ft_indexes = self.get_all_fulltext_indexes();

        tracing::info!(
            "rebuild_all_indexes: {} regular, {} geo, {} fulltext indexes",
            indexes.len(),
            geo_indexes.len(),
            ft_indexes.len()
        );

        if indexes.is_empty() && geo_indexes.is_empty() && ft_indexes.is_empty() {
            return Ok(0);
        }

        // The entries go before they are written again: a server killed in
        // between must not take what is left for whole indexes.
        let build = {
            let names: Vec<&str> = (indexes.iter().map(|i| i.name.as_str()))
                .chain(geo_indexes.iter().map(|i| i.name.as_str()))
                .chain(ft_indexes.iter().map(|i| i.name.as_str()))
                .collect();
            let mut batch = KvBatch::default();
            let build = self.begin_index_build(&names, &mut batch)?;
            self.db
                .write(batch)
                .map_err(|e| DbError::InternalError(format!("Failed to rebuild indexes: {e}")))?;
            build
        };

        // Clear existing index entries using KvBatch
        let clear_start = crate::storage::Instant::now();
        {
            let db = &self.db;
            let cf = self
                .ks
                .handle(&self.db)
                .expect("Column family should exist");
            let mut batch = KvBatch::default();

            // Clear regular indexes
            for index in &indexes {
                let prefix = format!("{}{}:", IDX_PREFIX, index.name);
                let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());
                for result in iter.flatten() {
                    let (key, _) = result;
                    if key.starts_with(prefix.as_bytes()) {
                        batch.delete_ks(&cf, &key);
                    } else {
                        break;
                    }
                }
            }

            // Clear geo indexes
            for geo_index in &geo_indexes {
                let prefix = format!("{}{}:", GEO_PREFIX, geo_index.name);
                let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());
                for result in iter.flatten() {
                    let (key, _) = result;
                    if key.starts_with(prefix.as_bytes()) {
                        batch.delete_ks(&cf, &key);
                    } else {
                        break;
                    }
                }
            }

            // Clear fulltext indexes. `ft:` n-gram entries are no longer
            // written (audit P5: nothing read them); clearing them here drops
            // what older versions left behind.
            for ft_index in &ft_indexes {
                let ngram_prefix = format!("{}{}:", FT_PREFIX, ft_index.name);
                let iter = db.prefix_iterator_ks(&cf, ngram_prefix.as_bytes());
                for result in iter.flatten() {
                    let (key, _) = result;
                    if key.starts_with(ngram_prefix.as_bytes()) {
                        batch.delete_ks(&cf, &key);
                    } else {
                        break;
                    }
                }

                let term_prefix = format!("{}{}:", FT_TERM_PREFIX, ft_index.name);
                let iter = db.prefix_iterator_ks(&cf, term_prefix.as_bytes());
                for result in iter.flatten() {
                    let (key, _) = result;
                    if key.starts_with(term_prefix.as_bytes()) {
                        batch.delete_ks(&cf, &key);
                    } else {
                        break;
                    }
                }
            }

            let _ = db.write(batch);
        }
        tracing::info!(
            "rebuild_all_indexes: Clear phase took {:?}",
            clear_start.elapsed()
        );

        // Stream documents from storage instead of loading all into memory
        // This allows handling collections with millions of documents without OOM
        let stream_start = crate::storage::Instant::now();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        let prefix = DOC_PREFIX.as_bytes();
        let iter = db.prefix_iterator_ks(&cf, prefix);

        // Build all index types in a single pass with periodic batch flushing
        // This reduces memory usage and I/O compared to loading all docs then multiple passes
        const BATCH_SIZE_LIMIT: usize = 10000; // Flush every 10k entries per index type
        let mut doc_count = 0;

        // Initialize batches for each index type
        let mut regular_batch = if !indexes.is_empty() {
            Some(KvBatch::default())
        } else {
            None
        };
        let mut geo_batch = if !geo_indexes.is_empty() {
            Some(KvBatch::default())
        } else {
            None
        };
        let mut ft_batch = if !ft_indexes.is_empty() {
            Some(KvBatch::default())
        } else {
            None
        };

        // Counters for batch flushing
        let mut regular_count = 0;
        let mut geo_count = 0;
        let mut ft_count = 0;

        for result in iter.flatten() {
            let (key, value) = result;
            if !key.starts_with(prefix) {
                break;
            }

            if let Ok(doc) = deserialize_doc(&value) {
                doc_count += 1;
                let doc_value = doc.to_value();

                // Build regular indexes
                if let Some(ref mut batch) = regular_batch {
                    for index in &indexes {
                        let field_values: Vec<Value> = index
                            .fields
                            .iter()
                            .map(|f| extract_field_value(&doc_value, f))
                            .collect();

                        if index.holds(&field_values) {
                            for entry_key in Self::index_entry_keys(index, &field_values, &doc.key)
                            {
                                batch.put_ks(&cf, entry_key, doc.key.as_bytes());
                            }
                            regular_count += 1;

                            // Flush batch periodically
                            if regular_count % BATCH_SIZE_LIMIT == 0 {
                                let _ = db.write(std::mem::take(batch));
                            }
                        }
                    }
                }

                // Build geo indexes
                if let Some(ref mut batch) = geo_batch {
                    for geo_index in &geo_indexes {
                        let field_value = extract_field_value(&doc_value, &geo_index.field);
                        if !field_value.is_null() {
                            let entry_key = Self::geo_entry_key(&geo_index.name, &doc.key);
                            if let Ok(geo_data) = serde_json::to_vec(&field_value) {
                                batch.put_ks(&cf, entry_key, &geo_data);
                                geo_count += 1;

                                // Flush batch periodically
                                if geo_count % BATCH_SIZE_LIMIT == 0 {
                                    let _ = db.write(std::mem::take(batch));
                                }
                            }
                        }
                    }
                }

                // Build fulltext indexes
                if let Some(ref mut batch) = ft_batch {
                    for ft_index in &ft_indexes {
                        for field in &ft_index.fields {
                            let field_value = extract_field_value(&doc_value, field);
                            if let Some(text) = field_value.as_str() {
                                for term in &Self::ft_terms(ft_index, text) {
                                    let term_key =
                                        Self::ft_term_key(&ft_index.name, term, &doc.key);
                                    batch.put_ks(&cf, term_key, doc.key.as_bytes());
                                    ft_count += 1;
                                }

                                // Flush batch periodically (check after each field)
                                if ft_count >= BATCH_SIZE_LIMIT {
                                    let _ = db.write(std::mem::take(batch));
                                    ft_count = 0;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Write any remaining entries in batches
        if let Some(batch) = regular_batch {
            if regular_count > 0 && regular_count % BATCH_SIZE_LIMIT != 0 {
                let _ = db.write(batch);
            }
        }
        if let Some(batch) = geo_batch {
            if geo_count > 0 && geo_count % BATCH_SIZE_LIMIT != 0 {
                let _ = db.write(batch);
            }
        }
        if let Some(batch) = ft_batch {
            if ft_count > 0 {
                let _ = db.write(batch);
            }
        }

        tracing::info!(
            "rebuild_all_indexes: Streamed {} docs in {:?}",
            doc_count,
            stream_start.elapsed()
        );

        build.finish();

        // Rebuild vector indexes
        self.rebuild_vector_indexes();

        tracing::info!(
            "rebuild_all_indexes: Total time {:?}",
            total_start.elapsed()
        );
        Ok(doc_count)
    }

    /// Index only the provided documents (for incremental indexing)
    pub fn index_documents(&self, docs: &[Document]) -> DbResult<usize> {
        let total_start = crate::storage::Instant::now();

        let indexes = self.get_all_indexes();
        let geo_indexes = self.get_all_geo_indexes();
        let ft_indexes = self.get_all_fulltext_indexes();

        if indexes.is_empty() && geo_indexes.is_empty() && ft_indexes.is_empty() {
            return Ok(0);
        }

        // Preload bloom/cuckoo filters
        for index in &indexes {
            if index.index_type == IndexType::Bloom {
                let _ = self.get_or_create_bloom_filter(&index.name);
            } else if index.index_type == IndexType::Cuckoo {
                self.preload_cuckoo_filter(&index.name);
            }
        }

        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        // Build regular indexes
        if !indexes.is_empty() {
            let mut batch = KvBatch::default();
            for doc in docs {
                let doc_value = doc.to_value();
                for index in &indexes {
                    let field_values: Vec<Value> = index
                        .fields
                        .iter()
                        .map(|f| extract_field_value(&doc_value, f))
                        .collect();

                    if index.holds(&field_values) {
                        for entry_key in Self::index_entry_keys(index, &field_values, &doc.key) {
                            batch.put_ks(&cf, entry_key, doc.key.as_bytes());
                        }

                        if index.index_type == IndexType::Bloom {
                            for value in &field_values {
                                self.bloom_insert(&index.name, &value.to_string());
                            }
                        } else if index.index_type == IndexType::Cuckoo {
                            for value in &field_values {
                                self.cuckoo_insert(&index.name, &value.to_string());
                            }
                        }
                    }
                }
            }
            let _ = db.write(batch);
        }

        // Build geo indexes
        if !geo_indexes.is_empty() {
            let mut batch = KvBatch::default();
            for doc in docs {
                let doc_value = doc.to_value();
                for geo_index in &geo_indexes {
                    let field_value = extract_field_value(&doc_value, &geo_index.field);
                    if !field_value.is_null() {
                        let entry_key = Self::geo_entry_key(&geo_index.name, &doc.key);
                        if let Ok(geo_data) = serde_json::to_vec(&field_value) {
                            batch.put_ks(&cf, entry_key, &geo_data);
                        }
                    }
                }
            }
            let _ = db.write(batch);
        }

        // Build fulltext indexes
        if !ft_indexes.is_empty() {
            let mut batch = KvBatch::default();
            for doc in docs {
                let doc_value = doc.to_value();
                for ft_index in &ft_indexes {
                    for field in &ft_index.fields {
                        let field_value = extract_field_value(&doc_value, field);
                        if let Some(text) = field_value.as_str() {
                            for term in &Self::ft_terms(ft_index, text) {
                                let term_key = Self::ft_term_key(&ft_index.name, term, &doc.key);
                                batch.put_ks(&cf, term_key, doc.key.as_bytes());
                            }
                        }
                    }
                }
            }
            let _ = db.write(batch);
        }

        tracing::info!("index_documents: Total time {:?}", total_start.elapsed());
        Ok(docs.len())
    }

    /// Get index statistics
    pub fn get_index_stats(&self, name: &str) -> Option<IndexStats> {
        let index = self.get_index(name)?;

        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;

        // Count entries
        let prefix = format!("{}{}:", IDX_PREFIX, name);
        let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());
        let count = iter
            .filter(|r| {
                r.as_ref()
                    .map(|(k, _)| k.starts_with(prefix.as_bytes()))
                    .unwrap_or(false)
            })
            .count();

        Some(IndexStats {
            name: index.name,
            fields: index.fields.clone(),
            field: index.fields.first().cloned().unwrap_or_default(),
            index_type: index.index_type,
            unique: index.unique,
            unique_values: count,
            indexed_documents: count,
            min_length: None,
            fold_accents: None,
            sparse: Some(index.sparse),
        })
    }

    /// The entries a document with these index field values gets in `index`:
    /// one for ordinary indexes, zero or more for postings. Trigram gets one per
    /// distinct trigram of the field's text, `idx:<name>:<hex(trigram)>:<key>`.
    /// The text is what `LIKE(…)` matches against (`text_of`: a string as it
    /// is, anything else stringified), so a document LIKE can match always
    /// has the pattern's trigrams; null has none.
    pub fn index_entry_keys(index: &Index, values: &[Value], doc_key: &str) -> Vec<Vec<u8>> {
        if matches!(index.index_type, IndexType::Multikey | IndexType::NonEmpty) {
            let Some((last, prefix)) = values.split_last() else {
                return Vec::new();
            };
            if !prefix.iter().all(IndexType::posting_prefix_supported) {
                return Vec::new();
            }
            let mut fields = prefix.to_vec();
            if index.index_type == IndexType::NonEmpty {
                // LENGTH for every JSON type, including false and numbers.
                let nonempty = match last {
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                    Value::String(s) => !s.is_empty(),
                    Value::Bool(b) => *b,
                    Value::Number(_) => true,
                    Value::Null => false,
                };
                if !nonempty {
                    return Vec::new();
                }
                fields.push(Value::Bool(true));
                return vec![Self::idx_entry_key(&index.name, &fields, doc_key)];
            }
            let mut entries = std::collections::HashSet::new();
            let mut add = |v: Value| {
                fields.push(v);
                entries.insert(Self::idx_entry_key(&index.name, &fields, doc_key));
                fields.pop();
            };
            match last {
                Value::Array(items) => {
                    for v in items.iter().filter(|v| !v.is_array() && !v.is_object()) {
                        add(v.clone());
                    }
                }
                Value::Object(map) => {
                    for k in map.keys() {
                        add(Value::String(k.clone()));
                    }
                }
                _ => {}
            }
            return entries.into_iter().collect();
        }
        if index.index_type != IndexType::Trigram {
            return vec![Self::idx_entry_key(&index.name, values, doc_key)];
        }
        let Some(value) = values.first().filter(|v| !v.is_null()) else {
            return Vec::new();
        };
        let text = solidb_types::text_of(value);
        crate::storage::index::text_trigrams(&text)
            .into_iter()
            .map(|gram| {
                format!(
                    "{}{}:{}:{}",
                    IDX_PREFIX,
                    index.name,
                    hex::encode(gram.as_bytes()),
                    doc_key
                )
                .into_bytes()
            })
            .collect()
    }

    /// Candidates for a LIKE whose pattern holds `grams`: documents of
    /// `index` (a Trigram index) holding the rarest of those trigrams, and
    /// every other one rare enough to intersect cheaply — a superset of the
    /// matches; the caller re-checks the FILTER.
    ///
    /// A common trigram (`CLI` in "Client 1234") can sit in every document,
    /// so the posting lists are not read in order: each is counted up to a
    /// bound that starts at 1,024 and grows ×8 until some trigram fits under
    /// it, which costs a few times the rarest list. That list is read, then
    /// intersected with the other trigrams whose counts came in under the
    /// bound. `None` — the caller scans — when `grams` is empty (the index
    /// cannot narrow the read), or when even the rarest trigram is in more
    /// than a quarter of the collection (or past `cap`): fetching that many
    /// documents one by one costs more than reading them all in order.
    pub fn index_trigram_candidates(
        &self,
        index: &Index,
        grams: &std::collections::BTreeSet<String>,
        cap: usize,
    ) -> Option<Vec<Document>> {
        if index.index_type != IndexType::Trigram || grams.is_empty() {
            return None;
        }
        let cf = self.ks.handle(&self.db)?;
        let prefixes: Vec<Vec<u8>> = grams
            .iter()
            .map(|gram| {
                format!(
                    "{}{}:{}:",
                    IDX_PREFIX,
                    index.name,
                    hex::encode(gram.as_bytes())
                )
                .into_bytes()
            })
            .collect();
        // Entries under `prefix`, counting stopped once past `bound`.
        let count_upto = |prefix: &[u8], bound: usize| -> Option<usize> {
            let mut n = 0usize;
            self.for_each_index_entry(&cf, prefix, |_| {
                n += 1;
                Ok(n <= bound)
            })
            .ok()?;
            Some(n)
        };
        // Beyond this, an index read loses to the scan (`%sarl%` in every
        // "… SARL" name: 925 ms against 220 ms on 200k documents).
        let worthwhile = (self.count() / 4).max(1024).min(cap);
        let mut bound = 1024usize;
        let counted: Vec<(usize, &Vec<u8>)> = loop {
            let mut counts = Vec::with_capacity(prefixes.len());
            for prefix in &prefixes {
                let n = count_upto(prefix, bound)?;
                if n == 0 {
                    // A trigram no document holds: nothing can match.
                    return Some(Vec::new());
                }
                counts.push((n, prefix));
            }
            if counts.iter().any(|(n, _)| *n <= bound) {
                break counts;
            }
            if bound >= worthwhile {
                return None;
            }
            bound = bound.saturating_mul(8);
        };
        let mut known: Vec<(usize, &Vec<u8>)> =
            counted.into_iter().filter(|(n, _)| *n <= bound).collect();
        known.sort_by_key(|(n, _)| *n);
        let (rarest, rest) = known.split_first()?;
        if rarest.0 > worthwhile {
            return None;
        }
        let read = |prefix: &[u8]| -> Option<std::collections::HashSet<Vec<u8>>> {
            let mut keys = std::collections::HashSet::new();
            self.for_each_index_entry(&cf, prefix, |doc_key| {
                keys.insert(doc_key.to_vec());
                Ok(true)
            })
            .ok()?;
            Some(keys)
        };
        let mut candidates = read(rarest.1)?;
        for (_, prefix) in rest {
            if candidates.is_empty() {
                break;
            }
            let other = read(prefix)?;
            candidates.retain(|k| other.contains(k));
        }
        let doc_keys: Vec<Vec<u8>> = candidates
            .iter()
            .map(|k| Self::doc_key(&String::from_utf8_lossy(k)))
            .collect();
        Some(
            self.db
                .multi_get_ks(&cf, doc_keys.iter().map(|k| k.as_slice()))
                .into_iter()
                .filter_map(|r| r.ok())
                .flatten()
                .filter_map(|bytes| deserialize_doc(&bytes).ok())
                .collect(),
        )
    }

    /// Encode index field values the way `idx_entry_key` does: hex of the
    /// order-preserving codec per value, joined with `_`. Neither hex nor `_`
    /// contains `:`, so `idx:<name>:<encoded>:` is an exact value prefix.
    pub fn encode_index_values(values: &[Value]) -> String {
        values
            .iter()
            .map(|v| hex::encode(crate::storage::codec::encode_key(v)))
            .collect::<Vec<_>>()
            .join("_")
    }

    fn index_field_values(index: &Index, doc_value: &Value) -> Vec<Value> {
        index
            .fields
            .iter()
            .map(|f| extract_field_value(doc_value, f))
            .collect()
    }

    /// One token per unique index the document has a (non-null) value for:
    /// `<index>:<encoded values>`. Used to lock the value (audit D4) so the
    /// uniqueness check and the write that claims the value are atomic, and
    /// to catch duplicates inside a single batch.
    pub fn unique_tokens(&self, doc_value: &Value) -> Vec<String> {
        let Some(meta) = self.index_meta() else {
            return Vec::new();
        };
        meta.indexes
            .iter()
            .filter(|i| i.unique)
            .filter_map(|index| {
                let values = Self::index_field_values(index, doc_value);
                if values.iter().all(|v| v.is_null()) {
                    None
                } else {
                    Some(format!(
                        "{}:{}",
                        index.name,
                        Self::encode_index_values(&values)
                    ))
                }
            })
            .collect()
    }

    /// Check unique constraints before inserting/updating a document.
    ///
    /// Only atomic with the write when the caller holds the document's key
    /// stripe and the stripes for `unique_tokens(doc_value)` (audit D4).
    pub fn check_unique_constraints(&self, doc_key: &str, doc_value: &Value) -> DbResult<()> {
        let Some(meta) = self.index_meta() else {
            return Ok(());
        };
        if !meta.indexes.iter().any(|i| i.unique) {
            return Ok(());
        }
        let db = &self.db;
        let cf = self.ks.handle(&self.db).ok_or_else(|| {
            DbError::CollectionNotFound(format!(
                "{} (column family dropped mid-operation)",
                self.name
            ))
        })?;

        for index in meta.indexes.iter().filter(|i| i.unique) {
            let field_values = Self::index_field_values(index, doc_value);

            // Skip if all values are null
            if field_values.iter().all(|v| v.is_null()) {
                continue;
            }

            let value_part = Self::encode_index_values(&field_values);
            // Key format: idx:<index_name>:<value_part>:<doc_key>
            let prefix = format!("{}{}:{}:", IDX_PREFIX, index.name, value_part);

            // Every entry under the value, not just the first: the first may be
            // this document's own (or a stale) entry while a later one belongs
            // to another document.
            for item in db.prefix_iterator_ks(&cf, prefix.as_bytes()) {
                let Ok((key, value)) = item else {
                    break;
                };
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                let existing_key = String::from_utf8_lossy(&value); // Value in index is doc_key
                if existing_key == doc_key {
                    continue; // Allow update of the same document
                }
                // An entry whose document is gone or no longer holds the
                // value is leftover garbage (from before D4 was fixed), not a
                // conflict — it must not make the value unusable forever.
                let holds_value = self.get(&existing_key).is_ok_and(|doc| {
                    let values = Self::index_field_values(index, &doc.to_value());
                    Self::encode_index_values(&values) == value_part
                });
                if holds_value {
                    return Err(DbError::InvalidDocument(format!(
                        "Unique constraint violated: fields '{:?}' with value {:?} already exists in index '{}'",
                        index.fields, field_values, index.name
                    )));
                }
            }
        }
        // On a cluster, the writer node holds the value for this document
        // too, or says which other document has it (card #1075).
        if let Some(arbiter) = crate::storage::unique_arbiter::of(&self.db) {
            let tokens = self.unique_tokens(doc_value);
            if !tokens.is_empty() {
                arbiter(&crate::storage::unique_arbiter::Claim {
                    collection: &self.name,
                    key: doc_key,
                    document: doc_value,
                    tokens,
                })?;
            }
        }
        Ok(())
    }

    /// Update indexes on document insert
    #[allow(dead_code)]
    pub fn update_indexes_on_insert(&self, doc_key: &str, doc_value: &Value) -> DbResult<()> {
        let indexes = self.get_all_indexes();

        // Preload bloom/cuckoo filters
        for index in &indexes {
            if index.index_type == IndexType::Bloom {
                let _ = self.get_or_create_bloom_filter(&index.name);
            } else if index.index_type == IndexType::Cuckoo {
                self.preload_cuckoo_filter(&index.name);
            }
        }

        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for index in indexes {
            let field_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(doc_value, f))
                .collect();

            if index.holds(&field_values) {
                for entry_key in Self::index_entry_keys(&index, &field_values, doc_key) {
                    db.put_ks(&cf, entry_key, doc_key.as_bytes()).map_err(|e| {
                        DbError::InternalError(format!("Failed to update index: {}", e))
                    })?;
                }

                if index.index_type == IndexType::Bloom {
                    for value in field_values {
                        self.bloom_insert(&index.name, &value.to_string());
                    }
                } else if index.index_type == IndexType::Cuckoo {
                    for value in field_values {
                        self.cuckoo_insert(&index.name, &value.to_string());
                    }
                }
            }
        }
        let _ = db;

        // Update geo indexes
        let geo_indexes = self.get_all_geo_indexes();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for geo_index in geo_indexes {
            let field_value = extract_field_value(doc_value, &geo_index.field);
            if !field_value.is_null() {
                let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
                let geo_data = serde_json::to_vec(&field_value)?;
                db.put_ks(&cf, entry_key, &geo_data).map_err(|e| {
                    DbError::InternalError(format!("Failed to update geo index: {}", e))
                })?;
            }
        }

        Ok(())
    }

    /// Update indexes on document update
    #[allow(dead_code)]
    pub fn update_indexes_on_update(
        &self,
        doc_key: &str,
        old_value: &Value,
        new_value: &Value,
    ) -> DbResult<()> {
        let indexes = self.get_all_indexes();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for index in indexes {
            let old_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(old_value, f))
                .collect();
            let new_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(new_value, f))
                .collect();

            // Remove old entry
            if index.holds(&old_values) {
                for old_entry_key in Self::index_entry_keys(&index, &old_values, doc_key) {
                    db.delete_ks(&cf, old_entry_key).map_err(|e| {
                        DbError::InternalError(format!("Failed to update index: {}", e))
                    })?;
                }
            }

            // Add new entry
            if index.holds(&new_values) {
                for new_entry_key in Self::index_entry_keys(&index, &new_values, doc_key) {
                    db.put_ks(&cf, new_entry_key, doc_key.as_bytes())
                        .map_err(|e| {
                            DbError::InternalError(format!("Failed to update index: {}", e))
                        })?;
                }
            }
        }
        let _ = db;

        // Update geo indexes
        let geo_indexes = self.get_all_geo_indexes();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for geo_index in geo_indexes {
            let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
            let new_field = extract_field_value(new_value, &geo_index.field);

            if !new_field.is_null() {
                let geo_data = serde_json::to_vec(&new_field)?;
                db.put_ks(&cf, entry_key, &geo_data).map_err(|e| {
                    DbError::InternalError(format!("Failed to update geo index: {}", e))
                })?;
            } else {
                db.delete_ks(&cf, entry_key).map_err(|e| {
                    DbError::InternalError(format!("Failed to update geo index: {}", e))
                })?;
            }
        }

        Ok(())
    }

    /// Update indexes on document delete
    #[allow(dead_code)]
    pub fn update_indexes_on_delete(&self, doc_key: &str, doc_value: &Value) -> DbResult<()> {
        let indexes = self.get_all_indexes();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for index in indexes {
            let field_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(doc_value, f))
                .collect();

            if index.holds(&field_values) {
                for entry_key in Self::index_entry_keys(&index, &field_values, doc_key) {
                    db.delete_ks(&cf, entry_key).map_err(|e| {
                        DbError::InternalError(format!("Failed to update index: {}", e))
                    })?;
                }
            }
        }
        let _ = db;

        // Update geo indexes
        let geo_indexes = self.get_all_geo_indexes();
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .expect("Column family should exist");

        for geo_index in geo_indexes {
            let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
            db.delete_ks(&cf, entry_key).map_err(|e| {
                DbError::InternalError(format!("Failed to update geo index: {}", e))
            })?;
        }

        Ok(())
    }

    /// Get an index for a field
    pub fn get_index_for_field(&self, field: &str) -> Option<Index> {
        self.index_meta()?
            .indexes
            .iter()
            // A trigram index holds trigrams, not the field's values.
            .filter(|index| !index.index_type.is_posting())
            .find(|index| index.fields.first().map(|s| s.as_str()) == Some(field))
            .cloned()
    }

    /// Get a single-field index for a field. Used by equality and range
    /// lookups that encode only one value into the lookup prefix: a compound
    /// index `[a, b]` stores entries keyed by `<hex_a>_<hex_b>` joined by `_`,
    /// so a prefix built from `<hex_a>` alone never matches its entries and
    /// silently returns no results.
    pub fn get_single_field_index_for_field(&self, field: &str) -> Option<Index> {
        self.index_meta()?
            .indexes
            .iter()
            .find(|index| {
                // A trigram index holds trigrams, not the field's values.
                !index.index_type.is_posting()
                    && index.fields.len() == 1
                    && index.fields.first().map(|s| s.as_str()) == Some(field)
            })
            .cloned()
    }

    /// Lookup documents where field > value
    pub fn index_lookup_gt(
        &self,
        field: &str,
        value: &Value,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        self.index_range_scan(field, value, false, true, limit)
    }

    /// Lookup documents where field >= value
    pub fn index_lookup_gte(
        &self,
        field: &str,
        value: &Value,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        self.index_range_scan(field, value, true, true, limit)
    }

    /// Lookup documents where field < value
    pub fn index_lookup_lt(
        &self,
        field: &str,
        value: &Value,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        self.index_range_scan(field, value, false, false, limit)
    }

    /// Lookup documents where field <= value
    pub fn index_lookup_lte(
        &self,
        field: &str,
        value: &Value,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        self.index_range_scan(field, value, true, false, limit)
    }

    fn index_range_scan(
        &self,
        field: &str,
        value: &Value,
        inclusive: bool,
        forward: bool,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        let index = self.get_single_field_index_for_field(field)?;
        let index_name = &index.name;
        let value_key = crate::storage::codec::encode_key(value);
        let value_str = hex::encode(value_key);

        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;

        let prefix_base = format!("{}{}:", IDX_PREFIX, index_name);
        let seek_key = format!("{}{}:", prefix_base, value_str);

        // `None` reads the whole range. A hidden default cap here used to stop
        // an unlimited read at 1000 keys and hand back a silently truncated
        // result; bounding memory is the caller's job — the query executor
        // passes `scan_cap()`, so an oversized range fails its row budget
        // instead of losing rows.
        let cap = limit.unwrap_or(usize::MAX);
        let mut doc_keys = Vec::new();

        if forward {
            let mode = IterMode::From(seek_key.as_bytes(), Direction::Forward);
            let iter = db.iterator_ks(&cf, mode);

            for result in iter {
                if let Ok((k, v)) = result {
                    if !k.starts_with(prefix_base.as_bytes()) {
                        break;
                    }
                    // Check inclusion/exclusion
                    // If key starts with seek_key, it matches the value exactly
                    if !inclusive && k.starts_with(seek_key.as_bytes()) {
                        continue;
                    }

                    let val_str = String::from_utf8_lossy(&v);
                    doc_keys.push(Self::doc_key(&val_str));
                }
                if doc_keys.len() >= cap {
                    break;
                }
            }
        } else {
            // Entries equal to `value` are `<seek_key><doc_key>`, which sort
            // AFTER `seek_key` itself: a reverse seek there starts below them
            // and `<=` silently lost every row equal to its bound. Seek past
            // them instead — `;` is the byte after `:`, and no hex digit sits
            // between the two, so only this value's entries lie in the gap.
            let reverse_seek = format!("{}{};", prefix_base, value_str);
            let mode = IterMode::From(reverse_seek.as_bytes(), Direction::Reverse);
            let iter = db.iterator_ks(&cf, mode);

            for result in iter {
                if let Ok((k, v)) = result {
                    if !k.starts_with(prefix_base.as_bytes()) {
                        break;
                    }

                    if !inclusive && k.starts_with(seek_key.as_bytes()) {
                        continue;
                    }

                    let val_str = String::from_utf8_lossy(&v);
                    doc_keys.push(Self::doc_key(&val_str));
                }
                if doc_keys.len() >= cap {
                    break;
                }
            }
        }

        if doc_keys.is_empty() {
            return Some(Vec::new());
        }

        let results = db.multi_get_ks(&cf, doc_keys.iter().map(|k| k.as_slice()));
        let docs: Vec<Document> = results
            .into_iter()
            .filter_map(|r| r.ok())
            .flatten()
            .filter_map(|bytes| deserialize_doc(&bytes).ok())
            .collect();

        Some(docs)
    }

    // Bloom and Cuckoo indexes keep the same entries as a hash index, and
    // lookups read those entries. Their filter is not consulted to rule a
    // value out: the write path (`compute_index_entries_for_insert`, the
    // atomic batches) never fed it, only index creation and rebuilds did,
    // so every value written after the index was created read as absent
    // and `FILTER d.x == v` answered `[]` (card #1177). Saving one prefix
    // seek is not worth a filter that has to follow every write, delete,
    // replication and restart to be right.

    /// Lookup documents using index (equality)
    pub fn index_lookup_eq(&self, field: &str, value: &Value) -> Option<Vec<Document>> {
        let index = self.get_single_field_index_for_field(field)?;
        // A sparse index skips null values at insert time (`Index::holds`),
        // so there `field == null` falls back to a full scan to find docs
        // whose indexed field is null. A non-sparse one holds them.
        if value.is_null() && index.sparse {
            return None;
        }

        let value_str = hex::encode(crate::storage::codec::encode_key(value));

        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;

        // Prefix for the lookup
        let prefix = format!("{}{}:{}:", IDX_PREFIX, index.name, value_str);
        let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());

        // Collect document keys from index
        let doc_keys: Vec<Vec<u8>> = iter
            .filter_map(|r| r.ok())
            .take_while(|(k, _)| k.starts_with(prefix.as_bytes()))
            .map(|(_, v)| {
                // Value in index is doc_key
                // But we need to use doc_key() helper to get the lookup key for the document?
                // Wait, previous implem:
                // let key_str = String::from_utf8_lossy(&v);
                // Self::doc_key(&key_str)
                // Yes.
                let key_str = String::from_utf8_lossy(&v);
                Self::doc_key(&key_str)
            })
            .collect();

        if doc_keys.is_empty() {
            return Some(Vec::new());
        }

        // Use multi_get for batch retrieval
        let results = db.multi_get_ks(&cf, doc_keys.iter().map(|k| k.as_slice()));

        let docs: Vec<Document> = results
            .into_iter()
            .filter_map(|r| r.ok())
            .flatten()
            .filter_map(|bytes| deserialize_doc(&bytes).ok())
            .collect();

        Some(docs)
    }

    /// Whether an index holds exactly `[first, second]`, in that order.
    pub fn has_pair_index(&self, first: &str, second: &str) -> bool {
        self.pair_index_name(first, second).is_some()
    }

    fn pair_index_name(&self, first: &str, second: &str) -> Option<String> {
        self.index_meta()?
            .indexes
            .iter()
            .find(|index| {
                // Sparse or not: an entry that is there is a document
                // whose two fields are what the entry says.
                !index.index_type.is_posting()
                    && index.fields.len() == 2
                    && index.fields[0] == first
                    && index.fields[1] == second
            })
            .map(|index| index.name.clone())
    }

    /// Whether the index on `[first_field, second_field]` holds an entry
    /// whose first field is a string starting with `start`.
    pub fn index_pairs_start_with(
        &self,
        first_field: &str,
        second_field: &str,
        start: &str,
    ) -> bool {
        let (Some(name), Some(cf)) = (
            self.pair_index_name(first_field, second_field),
            self.ks.handle(&self.db),
        ) else {
            return false;
        };
        // `idx:<name>:` then the hex of `04 <start…>`: the string's first bytes.
        let mut prefix = Self::idx_entry_key(&name, &[], "");
        prefix.pop();
        let mut encoded = vec![0x04];
        encoded.extend_from_slice(start.as_bytes());
        prefix.extend_from_slice(hex::encode(encoded).as_bytes());
        self.db
            .prefix_iterator_ks(&cf, &prefix)
            .flatten()
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
    }

    /// The entries of the index on `[first_field, second_field]` whose first
    /// field is the string `first`: each one's second field, when it is a
    /// string, and its document key, in the index's order (by second field).
    /// Read from the index entries alone: no document is fetched. `None`
    /// when there is no such index.
    ///
    /// An edge collection indexed on `[_from, _to]` answers "the vertices
    /// this one points to" this way.
    pub fn index_pairs(
        &self,
        first_field: &str,
        second_field: &str,
        first: &str,
    ) -> Option<Vec<(String, String)>> {
        let name = self.pair_index_name(first_field, second_field)?;
        let cf = self.ks.handle(&self.db)?;
        // `idx:<name>:<hex(first)>_<hex(second)>:<key>` (`idx_entry_key`).
        let mut prefix = Self::idx_entry_key(&name, &[Value::String(first.to_string())], "");
        *prefix.last_mut()? = b'_';
        let mut pairs = Vec::new();
        for (key, doc_key) in self.db.prefix_iterator_ks(&cf, &prefix).flatten() {
            let Some(rest) = key.strip_prefix(prefix.as_slice()) else {
                break;
            };
            let Some(end) = rest.iter().position(|b| *b == b':') else {
                continue;
            };
            let Ok(encoded) = hex::decode(&rest[..end]) else {
                continue;
            };
            let (Some(Value::String(second)), Ok(doc_key)) = (
                crate::storage::codec::decode_key(&encoded),
                std::str::from_utf8(&doc_key),
            ) else {
                continue;
            };
            pairs.push((second, doc_key.to_string()));
        }
        Some(pairs)
    }

    /// [`Self::index_lookup_eq`] with only `fields` of each document decoded
    /// (the others are stepped over in the stored bytes), as values: for a
    /// caller that reads one or two fields of many documents, such as the
    /// ends of a vertex's edges.
    pub fn index_lookup_eq_projected(
        &self,
        field: &str,
        value: &Value,
        fields: &[String],
    ) -> Option<Vec<Value>> {
        let index = self.get_single_field_index_for_field(field)?;
        if value.is_null() && index.sparse {
            return None;
        }
        let value_str = hex::encode(crate::storage::codec::encode_key(value));
        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;
        let prefix = format!("{}{}:{}:", IDX_PREFIX, index.name, value_str);
        let doc_keys: Vec<Vec<u8>> = db
            .prefix_iterator_ks(&cf, prefix.as_bytes())
            .filter_map(|r| r.ok())
            .take_while(|(k, _)| k.starts_with(prefix.as_bytes()))
            .map(|(_, v)| Self::doc_key(&String::from_utf8_lossy(&v)))
            .collect();
        if doc_keys.is_empty() {
            return Some(Vec::new());
        }
        Some(
            db.multi_get_pinned_ks(&cf, &doc_keys)
                .into_iter()
                .filter_map(|found| {
                    crate::storage::serializer::deserialize_doc_projected(&found.ok()??, fields)
                        .ok()
                })
                .collect(),
        )
    }

    /// The index-entry prefix of `field == value`, as [`Self::index_lookup_eq`]
    /// reads it.
    fn index_eq_prefix(&self, field: &str, value: &Value) -> EqPrefix {
        let Some(index) = self.get_single_field_index_for_field(field) else {
            return EqPrefix::NoIndex;
        };
        if value.is_null() && index.sparse {
            return EqPrefix::NoIndex;
        }
        let value_str = hex::encode(crate::storage::codec::encode_key(value));
        EqPrefix::Prefix(format!("{}{}:{}:", IDX_PREFIX, index.name, value_str).into_bytes())
    }

    /// How many entries `index` holds — one per document it indexes, so, for
    /// a sparse index, fewer than [`Self::count`] exactly when some document
    /// has all its index fields null. Reads every key of the index.
    pub fn index_entry_count(&self, index: &Index) -> usize {
        let Some(cf) = self.ks.handle(&self.db) else {
            return 0;
        };
        let prefix = format!("{}{}:", IDX_PREFIX, index.name);
        let mut n = 0usize;
        let _ = self.for_each_index_entry(&cf, prefix.as_bytes(), |_| {
            n += 1;
            Ok(true)
        });
        n
    }

    /// The index entries under `prefix`, in order: `f` gets each entry's
    /// value (the document key) and returns `false` to stop.
    fn for_each_index_entry(
        &self,
        cf: &KsCf,
        prefix: &[u8],
        mut f: impl FnMut(&[u8]) -> DbResult<bool>,
    ) -> DbResult<()> {
        // The prefix ends in ':' (or '_'), so ';' (or '`') is the first key
        // past it.
        let mut upper = prefix.to_vec();
        *upper.last_mut().expect("non-empty prefix") += 1;
        let iter = self.db.iterator_ks_bounded(
            cf,
            IterMode::From(prefix, Direction::Forward),
            None,
            Some(&upper),
        );
        for item in iter {
            let (k, v) = item.map_err(|e| DbError::InternalError(e.to_string()))?;
            if !k.starts_with(prefix) || !f(&v)? {
                break;
            }
        }
        Ok(())
    }

    /// How many documents [`Self::index_lookup_eq`] would return, read from
    /// the index alone: one entry per document, and no document fetched.
    /// `check` is called every 64k entries so a caller can enforce a
    /// deadline. `None` when no single-field index serves `field`.
    pub fn index_count_eq(
        &self,
        field: &str,
        value: &Value,
        mut check: impl FnMut() -> DbResult<()>,
    ) -> DbResult<Option<u64>> {
        let prefix = match self.index_eq_prefix(field, value) {
            EqPrefix::NoIndex => return Ok(None),
            EqPrefix::Prefix(p) => p,
        };
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(None);
        };
        let mut n = 0u64;
        self.for_each_index_entry(&cf, &prefix, |_| {
            n += 1;
            if n.is_multiple_of(65_536) {
                check()?;
            }
            Ok(true)
        })?;
        Ok(Some(n))
    }

    /// How many documents match every `field == value` of `conditions`,
    /// read from a composite (multi-field) index alone — one condition is
    /// enough, read as the index's first field. The index's leading fields
    /// must be exactly the condition fields, in any order: its entries
    /// `idx:<name>:hex(v1)_…_hex(vn)[_…]:<key>` then share one prefix — `:`
    /// after it when the index has no other field, `_` when it has more — and
    /// there is one entry per matching document.
    ///
    /// `None` (the caller scans) when no index fits, when a field appears
    /// twice, when every value is null and the only fitting indexes are
    /// sparse (such rows are not in them), or when a value is an array or
    /// object (the codec compares those as JSON text, not as `==` does).
    /// `check` is called every 64k entries.
    pub fn index_count_eq_composite(
        &self,
        conditions: &[(String, Value)],
        mut check: impl FnMut() -> DbResult<()>,
    ) -> DbResult<Option<u64>> {
        let distinct_fields = conditions
            .iter()
            .enumerate()
            .all(|(i, (f, _))| conditions[..i].iter().all(|(g, _)| g != f));
        if conditions.is_empty()
            || !distinct_fields
            || conditions
                .iter()
                .any(|(_, v)| matches!(v, Value::Array(_) | Value::Object(_)))
        {
            return Ok(None);
        }
        let n = conditions.len();
        // An index with exactly these fields first, else the shortest longer one.
        let Some(index) = self
            .get_all_indexes()
            .into_iter()
            .filter(|index| {
                // One condition on a single-field index is
                // `index_count_eq`'s. Rows whose index fields are all null
                // are only in a non-sparse index.
                matches!(index.index_type, IndexType::Persistent | IndexType::Hash)
                    && index.fields.len() >= n.max(2)
                    && (!index.sparse || !conditions.iter().all(|(_, v)| v.is_null()))
                    && index.fields[..n]
                        .iter()
                        .all(|f| conditions.iter().any(|(cf, _)| cf == f))
            })
            .min_by_key(|index| index.fields.len())
        else {
            return Ok(None);
        };
        let values: Vec<Value> = index.fields[..n]
            .iter()
            .filter_map(|f| {
                conditions
                    .iter()
                    .find(|(cf, _)| cf == f)
                    .map(|(_, v)| v.clone())
            })
            .collect();
        let separator = if index.fields.len() == n { ':' } else { '_' };
        let prefix = format!(
            "{}{}:{}{}",
            IDX_PREFIX,
            index.name,
            Self::encode_index_values(&values),
            separator
        );
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(None);
        };
        let mut count = 0u64;
        self.for_each_index_entry(&cf, prefix.as_bytes(), |_| {
            count += 1;
            if count.is_multiple_of(65_536) {
                check()?;
            }
            Ok(true)
        })?;
        Ok(Some(count))
    }

    /// [`Self::index_eq_doc_keys`] then [`Self::raw_rows_of`] them: rows
    /// `offset..offset + limit` of [`Self::index_lookup_eq`], written for
    /// `shape` straight from the stored bytes (see
    /// [`crate::storage::raw_rows`]). `Ok(None)` when no single-field index
    /// serves `field`, or when a document is missing or cannot be copied
    /// this way: the caller then runs the query the ordinary way. The flag
    /// says whether the index holds the value at all, rows skipped by
    /// `offset` included.
    pub fn index_raw_eq(
        &self,
        field: &str,
        value: &Value,
        offset: usize,
        limit: usize,
        shape: &crate::storage::raw_rows::RawShape,
        check: impl FnMut(usize) -> DbResult<()>,
    ) -> DbResult<Option<(usize, Vec<u8>, bool)>> {
        let Some((keys, seen)) = self.index_eq_doc_keys(field, value, offset, limit, check)? else {
            return Ok(None);
        };
        Ok(self
            .raw_rows_of(&keys, shape)?
            .map(|body| (keys.len(), body, seen)))
    }

    /// The storage keys (`doc:<key>`) of rows `offset..offset + limit` of
    /// [`Self::index_lookup_eq`], in index order, read from the index alone.
    /// `Ok(None)` when no single-field index serves `field`. The flag says
    /// whether the index holds the value at all, rows skipped by `offset`
    /// included. `check` is called every 4096 keys.
    pub fn index_eq_doc_keys(
        &self,
        field: &str,
        value: &Value,
        offset: usize,
        limit: usize,
        mut check: impl FnMut(usize) -> DbResult<()>,
    ) -> DbResult<Option<(Vec<Vec<u8>>, bool)>> {
        let prefix = match self.index_eq_prefix(field, value) {
            EqPrefix::NoIndex => return Ok(None),
            EqPrefix::Prefix(p) => p,
        };
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(None);
        };
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let mut skipped = 0usize;
        let mut seen = false;
        self.for_each_index_entry(&cf, &prefix, |doc_key| {
            seen = true;
            if limit == 0 {
                return Ok(false);
            }
            if skipped < offset {
                skipped += 1;
                return Ok(true);
            }
            let mut key = Vec::with_capacity(DOC_PREFIX.len() + doc_key.len());
            key.extend_from_slice(DOC_PREFIX.as_bytes());
            key.extend_from_slice(doc_key);
            keys.push(key);
            if keys.len().is_multiple_of(4096) {
                check(keys.len())?;
            }
            Ok(keys.len() < limit)
        })?;
        Ok(Some((keys, seen)))
    }

    /// The documents stored under `keys` (as [`Self::index_eq_doc_keys`]
    /// returns them), each written as one row for `shape` straight from its
    /// stored bytes, in order, read at one point in time without copying
    /// them out of the engine first. `Ok(None)` when a document is missing
    /// or cannot be copied this way: the ordinary path drops a missing one,
    /// and the caller leaves the whole query to it rather than reproduce
    /// that here.
    pub fn raw_rows_of(
        &self,
        keys: &[Vec<u8>],
        shape: &crate::storage::raw_rows::RawShape,
    ) -> DbResult<Option<Vec<u8>>> {
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(keys.len() * 512);
        for doc in self.db.multi_get_pinned_ks(&cf, keys) {
            let Ok(Some(bytes)) = doc else {
                return Ok(None);
            };
            if crate::storage::raw_rows::write_row(&bytes, shape, &mut out).is_none() {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }

    /// Documents of a multi-field `index` whose leading fields equal
    /// `eq_values` and whose next field lies within `lower`/`upper`
    /// (`(value, inclusive)`), read as one bounded range of the index.
    ///
    /// Entries are `idx:<name>:hex(v1)_hex(v2)_…:<doc_key>`. The key codec is
    /// order-preserving, ranks types like `compare_values`, and is
    /// prefix-free, so under the prefix `P` of the equality values the
    /// entries are ordered by the next field: those equal to `v` all start
    /// with `P + hex(v)` followed by `_` or `:`, both below `0x7f`, and only
    /// those entries lie between `P + hex(v)` and `P + hex(v) + 0x7f`.
    ///
    /// Stops after `cap` documents. `None` (the caller scans) when the index
    /// is not a regular one, when `eq_values` covers the whole index while a
    /// bound is given, when any value is an array or object (the codec orders
    /// those as JSON text, not as SDBQL compares them), or, for a sparse
    /// index, when `eq_values` is empty or all null (rows whose index fields
    /// are all null are not in it) unless `nulls_rejected`: the caller's
    /// FILTER rejects every such row, so the index still holds every match
    /// (a single-field range that excludes null). On a non-sparse index, with
    /// `eq_values` empty, the bounds apply to the first field.
    pub fn index_scan_composite(
        &self,
        index: &crate::storage::index::Index,
        eq_values: &[Value],
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        cap: usize,
        nulls_rejected: bool,
    ) -> Option<Vec<Document>> {
        let range = self.composite_key_range(index, eq_values, lower, upper, nulls_rejected)?;
        self.index_scan_range_at(&self.scan_snapshot()?, range, cap)
    }

    /// Read a range from composite_key_range at the caller's view, including
    /// the document lookups. Several ranges of an IN share that view.
    pub fn index_scan_range_at(
        &self,
        snapshot: &crate::storage::kv::KvSnapshot<'_>,
        range: (Vec<u8>, Vec<u8>, Vec<u8>),
        cap: usize,
    ) -> Option<Vec<Document>> {
        let (prefix, start, end) = range;
        if cap == 0 || start >= end {
            return Some(Vec::new());
        }

        let cf = self.ks.handle(&self.db)?;
        let mut doc_keys = Vec::new();
        let iter = self.db.iterator_ks_bounded_at(
            &cf,
            IterMode::From(&start, Direction::Forward),
            Some(&start),
            Some(&end),
            Some(snapshot),
        );
        for item in iter {
            let (k, v) = item.ok()?;
            if !k.starts_with(&prefix) || k.as_ref() >= end.as_slice() {
                break;
            }
            doc_keys.push(Self::doc_key(std::str::from_utf8(&v).ok()?));
            if doc_keys.len() >= cap {
                break;
            }
        }
        if doc_keys.is_empty() {
            return Some(Vec::new());
        }
        cf.multi_get_at(snapshot, &doc_keys)
            .ok()?
            .into_iter()
            .map(|hit| deserialize_doc(&hit?).ok())
            .collect()
    }

    /// The key range [`Self::index_scan_composite`] reads, as
    /// `(prefix, start, end)`, or `None` where it declines: the rules about
    /// which reads of a compound index return every match are these.
    pub fn composite_key_range(
        &self,
        index: &crate::storage::index::Index,
        eq_values: &[Value],
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        nulls_rejected: bool,
    ) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let n = eq_values.len();
        let has_range = lower.is_some() || upper.is_some();
        let complex = |v: &Value| matches!(v, Value::Array(_) | Value::Object(_));
        let posting = matches!(index.index_type, IndexType::Multikey | IndexType::NonEmpty)
            && n == index.fields.len()
            && !has_range;
        if !(posting || matches!(index.index_type, IndexType::Persistent | IndexType::Hash))
            || n > index.fields.len()
            || (n == index.fields.len() && has_range)
            || (index.sparse && !nulls_rejected && (n == 0 || eq_values.iter().all(Value::is_null)))
            || eq_values.iter().any(complex)
            || lower.is_some_and(|(v, _)| complex(v))
            || upper.is_some_and(|(v, _)| complex(v))
        {
            return None;
        }
        Some(Self::index_key_range(
            &index.name,
            index.fields.len(),
            eq_values,
            lower,
            upper,
        ))
    }

    /// The stored bytes of each document an index entry in `[start, end)`
    /// under `prefix` names, in index order: what
    /// [`Self::index_scan_composite`] decodes, handed over undecoded. An
    /// entry whose document is gone is passed over, as there. Returns how
    /// many documents `f` saw.
    pub fn for_each_indexed_doc_bytes(
        &self,
        prefix: &[u8],
        start: &[u8],
        end: &[u8],
        mut f: impl FnMut(&[u8]) -> DbResult<()>,
    ) -> DbResult<usize> {
        const BATCH: usize = 1024;
        let mut seen = 0usize;
        let mut from = start.to_vec();
        loop {
            let (doc_keys, resume) = self.index_entry_doc_keys(prefix, &from, end, BATCH);
            seen += self.for_each_doc_bytes_of(&doc_keys, &mut f)?;
            match resume {
                Some(next) => from = next,
                None => return Ok(seen),
            }
        }
    }

    /// The keys (as stored, `doc:` included) of the documents the first
    /// `limit` index entries of `[start, end)` under `prefix` name, in
    /// index order, and the entry to go on from when there are more. The
    /// entries are lent by the engine: only the document keys are copied.
    pub fn index_entry_doc_keys(
        &self,
        prefix: &[u8],
        start: &[u8],
        end: &[u8],
        limit: usize,
    ) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        let mut doc_keys = Vec::new();
        let mut resume = None;
        if start >= end {
            return (doc_keys, resume);
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return (doc_keys, resume);
        };
        let walked = self.db.for_each_ks(&cf, start, end, 0, None, |k, v| {
            if !k.starts_with(prefix) {
                return false;
            }
            if doc_keys.len() == limit {
                resume = Some(k.to_vec());
                return false;
            }
            doc_keys.push(Self::doc_key_of_entry(v));
            true
        });
        if let Err(e) = walked {
            tracing::warn!("index read of '{}' stopped early: {}", self.name, e);
        }
        (doc_keys, resume)
    }

    /// The stored bytes of the documents under `doc_keys` (as
    /// [`Self::index_entry_doc_keys`] returns them), in that order; one
    /// that is gone is passed over. Returns how many `f` saw.
    pub fn for_each_doc_bytes_of(
        &self,
        doc_keys: &[Vec<u8>],
        mut f: impl FnMut(&[u8]) -> DbResult<()>,
    ) -> DbResult<usize> {
        let Some(cf) = self.ks.handle(&self.db) else {
            return Ok(0);
        };
        let mut seen = 0usize;
        for batch in doc_keys.chunks(1024) {
            for bytes in self
                .db
                .multi_get_pinned_ks(&cf, batch)
                .into_iter()
                .filter_map(|r| r.ok())
                .flatten()
            {
                seen += 1;
                f(&bytes)?;
            }
        }
        Ok(seen)
    }

    /// The key of the document an index entry's value names (`doc:<key>`),
    /// as `doc_key` of its text gives it.
    fn doc_key_of_entry(value: &[u8]) -> Vec<u8> {
        let mut doc_key = Vec::with_capacity(DOC_PREFIX.len() + value.len());
        doc_key.extend_from_slice(DOC_PREFIX.as_bytes());
        match std::str::from_utf8(value) {
            Ok(_) => doc_key.extend_from_slice(value),
            Err(_) => doc_key.extend_from_slice(String::from_utf8_lossy(value).as_bytes()),
        }
        doc_key
    }

    /// The first and the last key of `[start, end)`.
    fn ends_of_key_range(&self, start: &[u8], end: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        if start >= end {
            return None;
        }
        let cf = self.ks.handle(&self.db)?;
        let mut first = None;
        let _ = self.db.for_each_ks(&cf, start, end, 0, None, |k, _| {
            first = Some(k.to_vec());
            false
        });
        let last = self
            .db
            .iterator_ks_bounded(&cf, IterMode::End, Some(start), Some(end))
            .next()
            .and_then(|r| r.ok())
            .map(|(k, _)| k.to_vec());
        Some((first?, last?))
    }

    /// `[start, end)` cut into at most `n` consecutive ranges of about the
    /// same width in key space, between the first and the last key it
    /// holds; the whole range when there is nothing to cut. How many keys
    /// fall in each is not known: a caller hands them out one by one.
    pub fn key_range_slices(&self, start: &[u8], end: &[u8], n: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let whole = vec![(start.to_vec(), end.to_vec())];
        if n < 2 {
            return whole;
        }
        let Some(space) = self
            .ends_of_key_range(start, end)
            .and_then(|(first, last)| KeySpace::between(&first, &last))
        else {
            return whole;
        };
        let n = (n as u128).min(space.width);
        let mut out = Vec::with_capacity(n as usize);
        let mut lower = start.to_vec();
        for i in 1..n {
            let cut = space.key_at(space.width * i / n);
            if cut.as_slice() > lower.as_slice() && cut.as_slice() < end {
                out.push((std::mem::replace(&mut lower, cut.clone()), cut));
            }
        }
        out.push((lower, end.to_vec()));
        out
    }

    /// The entries of the single-field index `index_name` a read of the
    /// values above `value` walks (`>`, or `>=` when `inclusive`), as
    /// `(prefix, start, end)`: what [`Self::index_range_scan`] iterates
    /// forward. An encoded value is never the prefix of another, so
    /// `<hex>:` up to `<hex>;` holds this value's entries only.
    pub fn single_field_key_range(
        index_name: &str,
        value: &Value,
        inclusive: bool,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let prefix = format!("{}{}:", IDX_PREFIX, index_name);
        let hex = hex::encode(crate::storage::codec::encode_key(value));
        // `;` is the byte after `:`: one past everything under one value,
        // or under the prefix.
        let start = if inclusive {
            format!("{prefix}{hex}:")
        } else {
            format!("{prefix}{hex};")
        };
        let end = format!("{}{};", IDX_PREFIX, index_name);
        (prefix.into_bytes(), start.into_bytes(), end.into_bytes())
    }

    /// The keys of `index_name` (an index on `n_fields` fields) whose leading
    /// fields equal `eq_values` and whose next field lies within
    /// `lower`/`upper`: `(prefix, start, end)`, the range `[start, end)` all
    /// under `prefix`. See [`Self::index_scan_composite`] for why one range
    /// covers it; no rule about which reads are exact is applied here.
    pub fn index_key_range(
        index_name: &str,
        n_fields: usize,
        eq_values: &[Value],
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = eq_values.len();
        // `idx:<name>:` alone when nothing is fixed: the bounds then apply to
        // the first field's encoding, which starts right after it.
        let prefix = if n == 0 {
            format!("{}{}:", IDX_PREFIX, index_name)
        } else {
            let separator = if n >= n_fields { ':' } else { '_' };
            format!(
                "{}{}:{}{}",
                IDX_PREFIX,
                index_name,
                Self::encode_index_values(eq_values),
                separator
            )
        }
        .into_bytes();
        let bound = |v: &Value, past_equal: bool| {
            let mut key = prefix.clone();
            key.extend_from_slice(hex::encode(crate::storage::codec::encode_key(v)).as_bytes());
            if past_equal {
                key.push(0x7f);
            }
            key
        };
        // `>= v` starts at the entries equal to v, `> v` past them.
        let start = match lower {
            Some((v, inclusive)) => bound(v, !inclusive),
            None => prefix.clone(),
        };
        // `<= v` ends past the entries equal to v, `< v` before them.
        let end = match upper {
            Some((v, inclusive)) => bound(v, inclusive),
            None => {
                // The prefix ends in ':' or '_'; the next byte is the first
                // key past every entry under it.
                let mut end = prefix.clone();
                *end.last_mut().expect("non-empty prefix") += 1;
                end
            }
        };
        (prefix, start, end)
    }

    /// How many index keys lie in `[start, end)` under `prefix`, counting
    /// stopped once past `bound`: what the planner compares candidate reads
    /// by, without fetching a document.
    pub fn count_key_range(&self, prefix: &[u8], start: &[u8], end: &[u8], bound: usize) -> usize {
        if start >= end {
            return 0;
        }
        let Some(cf) = self.ks.handle(&self.db) else {
            return 0;
        };
        let mut n = 0usize;
        let iter = self.db.iterator_ks_bounded(
            &cf,
            IterMode::From(start, Direction::Forward),
            Some(start),
            Some(end),
        );
        for item in iter {
            let Ok((k, _)) = item else { continue };
            if !k.starts_with(prefix) || k.as_ref() >= end {
                break;
            }
            n += 1;
            if n > bound {
                break;
            }
        }
        n
    }

    /// Lookup documents using index (equality) with limit
    pub fn index_lookup_eq_limit(
        &self,
        field: &str,
        value: &Value,
        limit: usize,
    ) -> Option<Vec<Document>> {
        let index = self.get_single_field_index_for_field(field)?;
        if value.is_null() && index.sparse {
            return None;
        }

        let value_str = hex::encode(crate::storage::codec::encode_key(value));

        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;

        let prefix = format!("{}{}:{}:", IDX_PREFIX, index.name, value_str);
        let iter = db.prefix_iterator_ks(&cf, prefix.as_bytes());

        let doc_keys: Vec<Vec<u8>> = iter
            .filter_map(|r| r.ok())
            .take_while(|(k, _)| k.starts_with(prefix.as_bytes()))
            .take(limit)
            .map(|(_, v)| {
                let key_str = String::from_utf8_lossy(&v);
                Self::doc_key(&key_str)
            })
            .collect();

        if doc_keys.is_empty() {
            return Some(Vec::new());
        }

        let results = db.multi_get_ks(&cf, doc_keys.iter().map(|k| k.as_slice()));
        let docs: Vec<Document> = results
            .into_iter()
            .filter_map(|r| r.ok())
            .flatten()
            .filter_map(|bytes| deserialize_doc(&bytes).ok())
            .collect();

        Some(docs)
    }

    /// Share the key range, direction and row limit with the full document walk.
    pub fn primary_rows<T>(
        &self,
        ascending: bool,
        limit: Option<usize>,
        mut decode: impl FnMut(&[u8]) -> Option<T>,
    ) -> Option<Vec<T>> {
        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;
        let prefix = DOC_PREFIX.as_bytes();

        let iter = if ascending {
            let mode = IterMode::From(prefix, Direction::Forward);
            db.iterator_ks(&cf, mode)
        } else {
            // For descending, we seek past the end of the prefix
            let mut seek_key = prefix.to_vec();
            seek_key.push(0xFF);
            let mode = IterMode::From(&seek_key, Direction::Reverse);
            db.iterator_ks(&cf, mode)
        };

        let docs: Vec<T> = iter
            .filter_map(|r| r.ok())
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter_map(|(_, v)| decode(&v))
            .take(limit.unwrap_or(usize::MAX))
            .collect();

        Some(docs)
    }

    /// Keep a projection in primary-key order, including descending pages.
    pub fn primary_rows_projected(
        &self,
        ascending: bool,
        limit: Option<usize>,
        fields: &[String],
    ) -> Option<Vec<Value>> {
        self.primary_rows(ascending, limit, |v| {
            crate::storage::serializer::deserialize_doc_projected(v, fields).ok()
        })
    }

    /// Get documents sorted by indexed field
    pub fn index_sorted(
        &self,
        field: &str,
        ascending: bool,
        limit: Option<usize>,
    ) -> Option<Vec<Document>> {
        // Optimization for Primary Key Sort
        if field == "_id" || field == "_key" {
            return self.primary_rows(ascending, limit, |v| deserialize_doc(v).ok());
        }

        let index = self.get_index_for_field(field)?;
        let index_name = index.name.clone();
        let prefix = format!("{}{}:", IDX_PREFIX, index_name);

        let db = &self.db;
        let cf = self.ks.handle(&self.db)?;
        let prefix_bytes = prefix.as_bytes();

        let snapshot = self.scan_snapshot()?;
        let mut upper = prefix_bytes.to_vec();
        upper.push(0xff);
        let mode = if ascending {
            IterMode::From(prefix_bytes, Direction::Forward)
        } else {
            IterMode::From(&upper, Direction::Reverse)
        };
        let iter =
            db.iterator_ks_bounded_at(&cf, mode, Some(prefix_bytes), Some(&upper), Some(&snapshot));
        let mut docs = Vec::new();
        let mut keys = Vec::new();
        for entry in iter.take(limit.unwrap_or(usize::MAX)) {
            let (k, v) = entry.ok()?;
            if !k.starts_with(prefix_bytes) {
                break;
            }
            keys.push(std::str::from_utf8(&v).ok()?.to_owned());
            if keys.len() == 512 {
                docs.extend(self.get_many_at(&snapshot, &keys).ok()?);
                keys.clear();
            }
        }
        if !keys.is_empty() {
            docs.extend(self.get_many_at(&snapshot, &keys).ok()?);
        }
        Some(docs)
    }

    /// The documents of `index` whose leading fields equal `eq_values` (every
    /// field but the last) and whose last field lies within `lower`/`upper`
    /// (`(value, inclusive)`, `None` for open), in the order of that last
    /// field — the sort field. The range is the one
    /// [`Self::index_key_range`] gives: inside it the entries are ordered by
    /// the sort value (the codec is order-preserving and prefix-free), then
    /// by document key, so the read walks it — backwards, from its upper end,
    /// for a descending sort — and stops once `accept` has kept `want`
    /// documents. With `eq_values` empty the index is a single-field one and
    /// the range is the bounds alone.
    ///
    /// Rows with equal sort values come out in key order both ways, as the
    /// stable sort of a key-ordered scan leaves them: a backward read puts
    /// each run of equal values back in key order. That is why the sort field
    /// must be the index's last one.
    ///
    /// The caller has established that the range holds every row the FILTER
    /// can accept (a sparse index leaves out rows whose fields are all null).
    /// `accept` re-checks each document against the whole FILTER: the index
    /// only narrows the candidates, and conditions outside the range are left
    /// to it. Documents are fetched in batches sized from what is still
    /// wanted and how many of those read so far were kept, so a page whose
    /// rows all pass costs about the page.
    ///
    /// Returns the documents kept and the number read. `None` — the caller
    /// falls back to the scan — when the index is not a regular one, when
    /// `eq_values` does not fix every field but the last, when a value or a
    /// bound is an array or object, when a sort value read is an array or
    /// object (the codec orders those as JSON text, not as SORT does), or
    /// when more than `max_scan` entries would be read.
    #[allow(clippy::too_many_arguments)]
    pub fn index_sorted_range(
        &self,
        index: &crate::storage::index::Index,
        eq_values: &[Value],
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        ascending: bool,
        want: usize,
        max_scan: usize,
        accept: &mut dyn FnMut(&Document) -> bool,
    ) -> Option<(Vec<Document>, usize)> {
        let sort_field = index.fields.last()?;
        self.index_sorted_range_by(
            index,
            eq_values,
            lower,
            upper,
            ascending,
            want,
            max_scan,
            &mut |bytes| {
                let Ok(doc) = deserialize_doc(bytes) else {
                    return Some(None);
                };
                // `doc.data` holds the field as `to_value` has it: a system
                // field it lacks is a string there, never an array or object.
                if is_complex(&extract_field_value(&doc.data, sort_field)) {
                    return None;
                }
                Some(accept(&doc).then_some(doc))
            },
        )
    }

    /// [`Self::index_sorted_range`] with each document's stored bytes handed
    /// to `take`, which keeps it as a `T` (`Some(Some(t))`), rejects it
    /// (`Some(None)`) or gives the whole read up (`None`, which the read
    /// then returns: a sort value that is an array or object, a document it
    /// cannot read). A document that is missing is skipped.
    #[allow(clippy::too_many_arguments)]
    pub fn index_sorted_range_by<T>(
        &self,
        index: &crate::storage::index::Index,
        eq_values: &[Value],
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        ascending: bool,
        want: usize,
        max_scan: usize,
        take: &mut dyn FnMut(&[u8]) -> Option<Option<T>>,
    ) -> Option<(Vec<T>, usize)> {
        const BATCH: usize = 256;

        if Self::is_primary_index(index) {
            if !eq_values.is_empty() {
                return None;
            }
            return self.primary_sorted_range_by(lower, upper, ascending, want, max_scan, take);
        }

        let complex = is_complex;
        let (_, leading) = index.fields.split_last()?;
        if !matches!(index.index_type, IndexType::Persistent | IndexType::Hash)
            || eq_values.len() != leading.len()
            || eq_values.iter().any(complex)
            || lower.is_some_and(|(v, _)| complex(v))
            || upper.is_some_and(|(v, _)| complex(v))
        {
            return None;
        }
        let (prefix, start, end) =
            Self::index_key_range(&index.name, index.fields.len(), eq_values, lower, upper);
        if start >= end || want == 0 {
            return Some((Vec::new(), 0));
        }
        let prefix_bytes = prefix.as_slice();
        let cf = self.ks.handle(&self.db)?;
        let iter = if ascending {
            self.db.iterator_ks_bounded(
                &cf,
                IterMode::From(&start, Direction::Forward),
                Some(&start),
                Some(&end),
            )
        } else {
            // `end` is never an entry (it ends in a byte no entry has
            // there), so the reverse seek lands on the last entry below it.
            self.db
                .iterator_ks(&cf, IterMode::From(&end, Direction::Reverse))
        };
        // `<prefix><hex(sort value)>:<doc key>`: the hex part is the tie group.
        let mut entries = iter
            .filter_map(|r| r.ok())
            .skip_while(|(k, _)| k.as_ref() >= end.as_slice())
            .take_while(|(k, _)| {
                k.starts_with(prefix_bytes)
                    && k.as_ref() >= start.as_slice()
                    && k.as_ref() < end.as_slice()
            })
            .map(|(k, v)| {
                let rest = &k[prefix_bytes.len()..];
                let group = rest.split(|b| *b == b':').next().unwrap_or(rest).to_vec();
                (group, Self::doc_key(&String::from_utf8_lossy(&v)))
            })
            .peekable();
        let mut ties = std::collections::VecDeque::new();
        let mut keys = std::iter::from_fn(|| {
            if ties.is_empty() {
                let (group, first) = entries.next()?;
                ties.push_back(first);
                while let Some((_, key)) = entries.next_if(|(g, _)| *g == group) {
                    ties.push_back(key);
                }
                if !ascending {
                    ties.make_contiguous().reverse();
                }
            }
            ties.pop_front()
        });

        let mut kept = Vec::new();
        let mut scanned = 0usize;
        while kept.len() < want {
            // What is still wanted, scaled by the share kept so far (all of
            // it read again when nothing was kept yet).
            let missing = want - kept.len();
            let size = if kept.is_empty() {
                missing.max(scanned)
            } else {
                missing.saturating_mul(scanned).div_ceil(kept.len())
            }
            .clamp(1, BATCH);
            let batch: Vec<Vec<u8>> = keys.by_ref().take(size).collect();
            if batch.is_empty() {
                break;
            }
            scanned += batch.len();
            if scanned > max_scan {
                return None;
            }
            for bytes in self
                .db
                .multi_get_pinned_ks(&cf, &batch)
                .into_iter()
                .filter_map(|r| r.ok())
                .flatten()
            {
                if let Some(t) = take(&bytes)? {
                    kept.push(t);
                }
                if kept.len() == want {
                    break;
                }
            }
        }
        Some((kept, scanned))
    }

    /// The primary index: the documents themselves, stored under
    /// `doc:<key>` and so in the byte order of `_key`, which is the order
    /// SDBQL sorts strings in. It is not in the index list; the planner offers
    /// it for `SORT d._key` (`FILTER d._key > @k SORT d._key LIMIT n`, the
    /// key pagination of Soli's `in_batches`), and a read of it walks the
    /// documents from the bound instead of sorting the collection.
    pub fn primary_index() -> crate::storage::index::Index {
        crate::storage::index::Index {
            name: PRIMARY_INDEX.to_string(),
            fields: vec!["_key".to_string()],
            index_type: IndexType::Persistent,
            unique: true,
            sparse: false,
            codec: crate::storage::codec::CODEC_VERSION,
        }
    }

    /// Whether `index` is [`Self::primary_index`].
    pub fn is_primary_index(index: &crate::storage::index::Index) -> bool {
        index.name == PRIMARY_INDEX && index.fields.len() == 1 && index.fields[0] == "_key"
    }

    /// The document keys between two bounds on `_key`, as `(prefix, start,
    /// end)` for [`Self::count_key_range`]: `start` inclusive, `end`
    /// exclusive. `None` when a bound is not a string (a number sorts before
    /// every key, but the walk is kept to what it can read exactly).
    #[allow(clippy::type_complexity)]
    pub fn primary_key_range(
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let text = |b: Option<(&Value, bool)>| -> Option<Option<(String, bool)>> {
            match b {
                None => Some(None),
                Some((Value::String(s), inclusive)) => Some(Some((s.clone(), inclusive))),
                Some(_) => None,
            }
        };
        let prefix = DOC_PREFIX.as_bytes().to_vec();
        let start = match text(lower)? {
            None => prefix.clone(),
            Some((key, true)) => Self::doc_key(&key),
            // The first key after `key` is `key` followed by a 0 byte.
            Some((key, false)) => {
                let mut k = Self::doc_key(&key);
                k.push(0);
                k
            }
        };
        let end = match text(upper)? {
            None => {
                let mut e = prefix.clone();
                *e.last_mut()? += 1;
                e
            }
            Some((key, false)) => Self::doc_key(&key),
            Some((key, true)) => {
                let mut k = Self::doc_key(&key);
                k.push(0);
                k
            }
        };
        Some((prefix, start, end))
    }

    /// [`Self::index_sorted_range_by`] on [`Self::primary_index`]: the
    /// documents from a bound on `_key`, in key order, read as they are
    /// stored (one walk, no index entry to follow).
    fn primary_sorted_range_by<T>(
        &self,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
        ascending: bool,
        want: usize,
        max_scan: usize,
        take: &mut dyn FnMut(&[u8]) -> Option<Option<T>>,
    ) -> Option<(Vec<T>, usize)> {
        let (_, start, end) = Self::primary_key_range(lower, upper)?;
        if start >= end || want == 0 {
            return Some((Vec::new(), 0));
        }
        let cf = self.ks.handle(&self.db)?;
        let iter = if ascending {
            self.db.iterator_ks_bounded(
                &cf,
                IterMode::From(&start, Direction::Forward),
                Some(&start),
                Some(&end),
            )
        } else {
            self.db.iterator_ks_bounded(
                &cf,
                IterMode::From(&end, Direction::Reverse),
                Some(&start),
                Some(&end),
            )
        };
        let mut kept = Vec::new();
        let mut scanned = 0usize;
        for (key, bytes) in iter.filter_map(|r| r.ok()) {
            // Past the far end of the walk: stop. Before its near end
            // (not expected of a bounded walk): skip.
            let before = key.as_ref() < start.as_slice();
            let after = key.as_ref() >= end.as_slice();
            if (ascending && after) || (!ascending && before) {
                break;
            }
            if before || after {
                continue;
            }
            scanned += 1;
            if scanned > max_scan {
                return None;
            }
            if let Some(t) = take(&bytes)? {
                kept.push(t);
                if kept.len() == want {
                    break;
                }
            }
        }
        Some((kept, scanned))
    }

    // ==================== Bloom/Cuckoo Filter Support ====================

    pub fn get_or_create_bloom_filter(&self, index_name: &str) -> DbResult<BloomFilter> {
        if let Some(filter) = self.bloom_filters.get(index_name) {
            return Ok(filter.clone());
        }

        // Try load from DB
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .ok_or(DbError::InternalError("CF not found".into()))?;
        let key = format!("{}{}", BLO_IDX_PREFIX, index_name);
        let new_filter = if let Ok(Some(bytes)) = db.get_ks(&cf, key.as_bytes()) {
            // Deserialize bloom filter from bytes
            if let Ok(filter) = serde_json::from_slice::<BloomFilter>(&bytes) {
                filter
            } else {
                BloomFilter::with_num_bits(1024 * 8).expected_items(1000)
            }
        } else {
            BloomFilter::with_num_bits(1024 * 8).expected_items(1000)
        };

        // Insert into cache and return
        self.bloom_filters
            .insert(index_name.to_string(), new_filter.clone());
        Ok(new_filter)
    }

    pub fn save_bloom_filter(&self, index_name: &str, filter: &BloomFilter) -> DbResult<()> {
        let db = &self.db;
        let cf = self
            .ks
            .handle(&self.db)
            .ok_or(DbError::InternalError("CF not found".into()))?;
        let key = format!("{}{}", BLO_IDX_PREFIX, index_name);
        let bytes = serde_json::to_vec(filter)?;
        db.put_ks(&cf, key.as_bytes(), &bytes)
            .map_err(|e| DbError::InternalError(e.to_string()))?;
        Ok(())
    }

    pub fn bloom_insert(&self, index_name: &str, item: &str) {
        if let Ok(filter) = self.get_or_create_bloom_filter(index_name) {
            let mut filter = filter;
            filter.insert(item.as_bytes());
            // Update cache
            self.bloom_filters.insert(index_name.to_string(), filter);
        }
    }

    pub fn bloom_check(&self, index_name: &str, item: &str) -> bool {
        if let Ok(filter) = self.get_or_create_bloom_filter(index_name) {
            filter.contains(item.as_bytes())
        } else {
            true // Fallback to true if filter issue
        }
    }

    // Cuckoo filter helpers

    pub fn preload_cuckoo_filter(&self, index_name: &str) {
        if self.cuckoo_filters.contains_key(index_name) {
            return;
        }

        let db = &self.db;
        if let Some(cf) = self.ks.handle(&self.db) {
            let key = format!("{}{}", CFO_IDX_PREFIX, index_name);
            if let Ok(Some(_bytes)) = db.get_ks(&cf, key.as_bytes()) {
                // CuckooFilter doesn't implement Serialize/Deserialize due to DefaultHasher,
                // so we create a new empty filter instead of deserializing
                // This means bloom filters are rebuilt on restart - acceptable for the use case
                self.cuckoo_filters
                    .insert(index_name.to_string(), CuckooFilter::new());
            } else {
                self.cuckoo_filters
                    .insert(index_name.to_string(), CuckooFilter::new());
            }
        }
    }

    pub fn save_cuckoo_filter(
        &self,
        index_name: &str,
        _filter: &CuckooFilter<DefaultHasher>,
    ) -> DbResult<()> {
        let _cf = self
            .ks
            .handle(&self.db)
            .ok_or(DbError::InternalError("CF not found".into()))?;
        let _key = format!("{}{}", CFO_IDX_PREFIX, index_name);

        Ok(())
    }

    pub fn cuckoo_insert(&self, index_name: &str, item: &str) {
        self.preload_cuckoo_filter(index_name);
        if let Some(mut filter) = self.cuckoo_filters.get_mut(index_name) {
            let _ = filter.add(item);
        }
    }

    pub fn cuckoo_delete(&self, index_name: &str, item: &str) {
        self.preload_cuckoo_filter(index_name);
        if let Some(mut filter) = self.cuckoo_filters.get_mut(index_name) {
            let _ = filter.delete(item);
        }
    }

    pub fn cuckoo_check(&self, index_name: &str, item: &str) -> bool {
        self.preload_cuckoo_filter(index_name);
        if let Some(filter) = self.cuckoo_filters.get(index_name) {
            filter.contains(item)
        } else {
            true
        }
    }

    // ==================== Index Entry Computation Helpers (for Atomic Batch Operations) ====================

    /// Compute index entries to add for a document insert (without writing to DB)
    /// Returns: (regular_index_entries, geo_index_entries)
    /// Each entry is (key_bytes, value_bytes)
    pub fn compute_index_entries_for_insert(
        &self,
        doc_key: &str,
        doc_value: &Value,
    ) -> DbResult<(IndexEntries, IndexEntries)> {
        // One snapshot of the definitions, read in place: this runs for every
        // document written.
        let meta = self.index_meta().unwrap_or_default();
        Self::index_entries_for_insert(&meta, doc_key, doc_value)
    }

    /// [`Self::compute_index_entries_for_insert`] with the definitions in
    /// hand: a batch looks them up once, not once per document.
    pub fn index_entries_for_insert(
        meta: &super::index_meta::IndexMetaSnapshot,
        doc_key: &str,
        doc_value: &Value,
    ) -> DbResult<(IndexEntries, IndexEntries)> {
        let mut regular_entries = Vec::new();

        for index in &meta.indexes {
            let field_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(doc_value, f))
                .collect();

            if index.holds(&field_values) {
                for entry_key in Self::index_entry_keys(index, &field_values, doc_key) {
                    regular_entries.push((entry_key, doc_key.as_bytes().to_vec()));
                }
            }
        }

        // Compute geo index entries
        let mut geo_entries = Vec::new();

        for geo_index in &meta.geo {
            let field_value = extract_field_value(doc_value, &geo_index.field);
            if !field_value.is_null() {
                let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
                let geo_data = serde_json::to_vec(&field_value)?;
                geo_entries.push((entry_key, geo_data));
            }
        }

        Ok((regular_entries, geo_entries))
    }

    /// Compute index entries for a document update (without writing to DB)
    /// Returns: (entries_to_add, keys_to_remove, geo_entries_to_add, geo_keys_to_remove)
    pub fn compute_index_entries_for_update(
        &self,
        doc_key: &str,
        old_value: &Value,
        new_value: &Value,
    ) -> DbResult<(IndexEntries, IndexKeys, IndexEntries, IndexKeys)> {
        let meta = self.index_meta().unwrap_or_default();
        let mut entries_to_add = Vec::new();
        let mut keys_to_remove = Vec::new();

        for index in &meta.indexes {
            let old_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(old_value, f))
                .collect();
            let new_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(new_value, f))
                .collect();

            // The same values name the same entries: nothing to take out
            // and put back. Most updates touch no indexed attribute, and
            // each index then cost the batch two operations per document.
            if old_values == new_values {
                continue;
            }

            // Remove old entry
            if index.holds(&old_values) {
                keys_to_remove.extend(Self::index_entry_keys(index, &old_values, doc_key));
            }

            // Add new entry
            if index.holds(&new_values) {
                for new_entry_key in Self::index_entry_keys(index, &new_values, doc_key) {
                    entries_to_add.push((new_entry_key, doc_key.as_bytes().to_vec()));
                }
            }
        }

        // Compute geo index entries
        let mut geo_entries_to_add = Vec::new();
        let mut geo_keys_to_remove = Vec::new();

        for geo_index in &meta.geo {
            let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
            let new_field = extract_field_value(new_value, &geo_index.field);

            // Always remove old geo entry
            geo_keys_to_remove.push(entry_key.clone());

            // Add new if field exists
            if !new_field.is_null() {
                let geo_data = serde_json::to_vec(&new_field)?;
                geo_entries_to_add.push((entry_key, geo_data));
            }
        }

        Ok((
            entries_to_add,
            keys_to_remove,
            geo_entries_to_add,
            geo_keys_to_remove,
        ))
    }

    /// Compute index entries to remove for a document delete (without writing to DB)
    /// Returns: (regular_keys_to_remove, geo_keys_to_remove)
    pub fn compute_index_entries_for_delete(
        &self,
        doc_key: &str,
        doc_value: &Value,
    ) -> DbResult<(IndexKeys, IndexKeys)> {
        let meta = self.index_meta().unwrap_or_default();
        let mut keys_to_remove = Vec::new();

        for index in &meta.indexes {
            let field_values: Vec<Value> = index
                .fields
                .iter()
                .map(|f| extract_field_value(doc_value, f))
                .collect();

            if index.holds(&field_values) {
                keys_to_remove.extend(Self::index_entry_keys(index, &field_values, doc_key));
            }
        }

        // Compute geo index keys to remove
        let mut geo_keys_to_remove = Vec::new();

        for geo_index in &meta.geo {
            let entry_key = Self::geo_entry_key(&geo_index.name, doc_key);
            geo_keys_to_remove.push(entry_key);
        }

        Ok((keys_to_remove, geo_keys_to_remove))
    }
}

/// An array or object: what the index codec orders as JSON text rather
/// than as SORT and the comparison operators do.
fn is_complex(v: &Value) -> bool {
    matches!(v, Value::Array(_) | Value::Object(_))
}

/// What an equality reads in a single-field index.
enum EqPrefix {
    /// No index serves the field (or the value is null): not answerable here.
    NoIndex,
    /// The entries of the matching documents share this prefix.
    Prefix(Vec<u8>),
}

/// The keys between two keys, as numbers: what follows the bytes the two
/// share, read as hex digits when both go on with some (an index key holds
/// its values in hex, and positions between two digits' byte values name
/// no key), else as bytes.
struct KeySpace {
    /// What the two keys share.
    common: Vec<u8>,
    /// Hex digits read after it; fewer than 2 reads eight bytes.
    hex: usize,
    /// The first key's number.
    low: u128,
    /// Numbers from the first key to the last, both included.
    width: u128,
}

impl KeySpace {
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    }

    /// `None` when `first` is not before `last`, or the two differ only
    /// past what is read.
    fn between(first: &[u8], last: &[u8]) -> Option<KeySpace> {
        if first >= last {
            return None;
        }
        let common = first.iter().zip(last).take_while(|(a, b)| a == b).count();
        let digits = |k: &[u8]| {
            k[common.min(k.len())..]
                .iter()
                .take(16)
                .take_while(|b| Self::nibble(**b).is_some())
                .count()
        };
        let mut space = KeySpace {
            common: first[..common].to_vec(),
            hex: digits(first).min(digits(last)),
            low: 0,
            width: 0,
        };
        let (low, high) = (space.number(first), space.number(last));
        if high <= low {
            return None;
        }
        space.low = low;
        space.width = high - low + 1;
        Some(space)
    }

    /// The number of the bytes of `key` after the shared ones.
    fn number(&self, key: &[u8]) -> u128 {
        let tail = &key[self.common.len().min(key.len())..];
        if self.hex >= 2 {
            (0..self.hex).fold(0u128, |n, i| {
                n << 4 | tail.get(i).and_then(|b| Self::nibble(*b)).unwrap_or(0) as u128
            })
        } else {
            let mut w = [0u8; 8];
            let take = tail.len().min(8);
            w[..take].copy_from_slice(&tail[..take]);
            u64::from_be_bytes(w) as u128
        }
    }

    /// A key at position `at`.
    fn key_at(&self, at: u128) -> Vec<u8> {
        let x = self.low + at;
        let mut key = self.common.clone();
        if self.hex >= 2 {
            key.extend((0..self.hex).rev().map(|i| {
                let n = (x >> (4 * i)) as u8 & 0xf;
                if n < 10 {
                    b'0' + n
                } else {
                    b'a' + n - 10
                }
            }));
        } else {
            key.extend_from_slice(&(x as u64).to_be_bytes());
        }
        key
    }
}

#[cfg(test)]
mod key_space_tests {
    use super::KeySpace;

    /// Between two index keys the positions are hex values: every cut is a
    /// key an entry could have, in order, between the two.
    #[test]
    fn cuts_between_two_hex_values_are_hex_and_in_order() {
        let first: &[u8] = b"idx:d:0340a4:m1_x";
        let last: &[u8] = b"idx:d:0340c1:m9_y";
        let space = KeySpace::between(first, last).unwrap();
        assert_eq!(space.common, b"idx:d:0340".to_vec());
        assert_eq!((space.hex, space.width), (2, 0xc1 - 0xa4 + 1));
        let cuts: Vec<Vec<u8>> = (0..space.width).map(|at| space.key_at(at)).collect();
        assert_eq!(cuts[0], b"idx:d:0340a4".to_vec());
        assert_eq!(cuts[cuts.len() - 1], b"idx:d:0340c1".to_vec());
        assert!(cuts.windows(2).all(|w| w[0] < w[1]));
        assert!(cuts
            .iter()
            .all(|k| k.as_slice() <= last && k[10..].iter().all(|b| b.is_ascii_hexdigit())));
    }

    /// Keys that do not go on in hex are read as bytes.
    #[test]
    fn other_keys_are_cut_by_their_bytes() {
        let first: &[u8] = b"doc:m1_2025";
        let last: &[u8] = b"doc:m9_2026";
        let space = KeySpace::between(first, last).unwrap();
        assert_eq!(space.common, b"doc:m".to_vec());
        assert_eq!(space.hex, 1);
        let mid = space.key_at(space.width / 2);
        assert!(mid.as_slice() > first && mid.as_slice() < last);
    }

    #[test]
    fn nothing_to_cut_between_equal_or_reversed_keys() {
        assert!(KeySpace::between(b"a", b"a").is_none());
        assert!(KeySpace::between(b"b", b"a").is_none());
    }
}
