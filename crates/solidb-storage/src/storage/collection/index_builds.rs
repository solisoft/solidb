//! Building indexes: from the documents already there, while writes run.
//!
//! An index's definition is stored first, so that every write from then on
//! keeps the index, then the documents get their entries ([`Collection::
//! backfill_with`]). Until the last one has them:
//!
//! - the build is noted in the keyspace's state, and reads leave the index
//!   out ([`Collection::readable_index_meta`]): a query that went through it
//!   returned the part of the documents indexed so far (card #1394);
//! - a record in `_meta`, written with the definition, tells the next start
//!   to finish the build. A server killed in between restarted with an index
//!   that looked ready (found by `faults crash`: 50 entries for 300
//!   documents).
//!
//! Writing existing indexes again ([`Collection::rebuild_all_indexes`])
//! leaves them readable: every entry is written over what is there, then
//! those no document accounts for are removed.

use super::index_meta::{invalidate_index_meta, IndexMetaSnapshot};
use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::engine::META_CF;
use crate::storage::index::extract_field_value;
use crate::storage::keyspace::KsState;
use crate::storage::kv::{Kv as DB, KvBatch};
use crate::storage::serializer::deserialize_doc;

const PREFIX: &str = "index_build:";

/// Documents indexed under one hold of their keys' locks.
const CHUNK: usize = 1_000;

/// Entry hashes held at once while the entries of a rebuild are checked
/// (64 MB); past it, they are checked in several passes over the documents.
const HASHES: usize = 8_000_000;

/// A build under way. Dropped without [`Self::finish`] (an error that left
/// the index there, a panic), its record stays for the next start, and a
/// new index stays out of the reads.
#[must_use]
pub(super) struct IndexBuild {
    db: Arc<DB>,
    key: String,
    collection: String,
    /// Set when it builds new indexes, which reads leave out meanwhile.
    hidden_in: Option<Arc<KsState>>,
}

impl IndexBuild {
    /// Every document has its entries, or the index is gone.
    pub(super) fn finish(self) {
        if let Some(state) = &self.hidden_in {
            state.end_index_build(&self.key);
            invalidate_index_meta(&self.db, &self.collection);
        }
        forget(&self.db, &self.key);
    }
}

fn forget(db: &DB, key: &str) {
    if let Some(meta) = db.cf_handle(META_CF) {
        // Left behind, it costs the next start one more pass.
        if let Err(e) = db.delete_cf(&meta, key.as_bytes()) {
            tracing::warn!("an index build is still recorded as under way: {e}");
        }
    }
}

/// The builds a stopped process left: `(record, db:collection, indexes)`.
pub(crate) fn interrupted(db: &DB) -> Vec<(String, String, Vec<String>)> {
    let Some(meta) = db.cf_handle(META_CF) else {
        return Vec::new();
    };
    db.prefix_iterator_cf(&meta, PREFIX)
        .flatten()
        .take_while(|(key, _)| key.starts_with(PREFIX.as_bytes()))
        .filter_map(|(key, value)| {
            let (collection, names) = serde_json::from_slice(&value).ok()?;
            Some((String::from_utf8(key.to_vec()).ok()?, collection, names))
        })
        .collect()
}

/// The indexes of record `key` are whole, or gone.
pub(crate) fn recovered(db: &DB, key: &str) {
    forget(db, key);
}

fn failed(what: &str, e: impl std::fmt::Display) -> DbError {
    DbError::InternalError(format!("Failed to {what} index entries: {e}"))
}

/// The entry keys a pass over the documents calls for, as sorted hashes.
#[derive(Default)]
struct Hashes {
    /// Of `parts` shares of the hashes, the one kept.
    part: u64,
    parts: u64,
    kept: Vec<u64>,
    seen: usize,
}

impl Hashes {
    fn of_part(part: u64, parts: u64) -> Self {
        Self {
            part,
            parts,
            ..Self::default()
        }
    }

    fn has(&self, hash: u64) -> bool {
        hash % self.parts == self.part
    }

    fn add(&mut self, key: &[u8]) {
        self.seen += 1;
        let hash = seahash::hash(key);
        // A share holds more than its due only as far as hashes are uneven;
        // one pass over everything stops keeping past the limit, and counts.
        if self.has(hash) && (self.parts > 1 || self.kept.len() < HASHES) {
            self.kept.push(hash);
        }
    }
}

impl Collection {
    /// Publish the definition of the new index `name`, noted as being built.
    pub(super) fn publish_index(
        &self,
        name: &str,
        meta_key: Vec<u8>,
        definition: &[u8],
    ) -> DbResult<IndexBuild> {
        let cf = self.live_cf()?;
        let mut batch = KvBatch::default();
        batch.put_ks(&cf, meta_key, definition);
        let mut build = self.record_index_build(&[name], &mut batch)?;
        // Noted before the definition can be read.
        self.ks.state().begin_index_build(&build.key, name);
        build.hidden_in = Some(Arc::clone(self.ks.state()));
        if let Err(e) = self.db.write(batch) {
            build.finish();
            return Err(DbError::InternalError(format!(
                "Failed to create index: {e}"
            )));
        }
        self.invalidate_index_meta();
        Ok(build)
    }

    /// Stage in `batch` the record of a build of the indexes `names`.
    fn record_index_build(&self, names: &[&str], batch: &mut KvBatch) -> DbResult<IndexBuild> {
        // One record per build: two at once on a collection each end theirs.
        let key = format!("{PREFIX}{}", uuid::Uuid::new_v4());
        // A bare engine, in tests, has no `_meta`.
        if let Some(meta) = self.db.cf_handle(META_CF) {
            batch.put_cf(
                &meta,
                key.as_bytes(),
                serde_json::to_vec(&(&self.name, names))?,
            );
        }
        Ok(IndexBuild {
            db: Arc::clone(&self.db),
            key,
            collection: self.name.clone(),
            hidden_in: None,
        })
    }

    /// Finish the builds of record `key`, before the collection is served:
    /// give every document its entries in those of the indexes `names` that
    /// still exist, over the entries already there. Returns how many that
    /// was. The indexes stay out of the reads on an error.
    pub(crate) fn finish_index_builds(&self, key: &str, names: &[String]) -> DbResult<usize> {
        let _invalidate = self.invalidate_cached_queries_on_exit();
        let finish = || -> DbResult<usize> {
            let mut meta = self.index_meta().as_deref().cloned().unwrap_or_default();
            let mut finished = 0;
            for index in std::mem::take(&mut meta.indexes) {
                if names.contains(&index.name) {
                    self.backfill_index(&index)?;
                    self.save_index_filter(&index.name, &index.index_type)?;
                    finished += 1;
                }
            }
            meta.fulltext.retain(|i| names.contains(&i.name));
            meta.geo.retain(|i| names.contains(&i.name));
            let others = meta.fulltext.len() + meta.geo.len();
            if others > 0 {
                self.backfill_entries(&meta)?;
            }
            Ok(finished + others)
        };
        finish().inspect_err(|_| {
            for name in names {
                self.ks.state().begin_index_build(key, name);
            }
            self.invalidate_index_meta();
        })
    }

    /// Hand every document to `stage`, which adds its index entries to the
    /// batch (card #1230). For a new index, called once its definition is
    /// published and the keys held then are released
    /// (`wait_for_held_keys`): every write from then on keeps the index
    /// itself. The keys are listed from a snapshot, a chunk at a time, and
    /// each chunk is indexed under its keys' locks from the documents as
    /// they are now: a document written meanwhile is indexed as its writer
    /// left it, one removed is not indexed again, and one inserted after
    /// the snapshot was indexed by its writer. Read from the snapshot
    /// instead, an entry for a value updated or removed in between would
    /// stay behind. Returns the number of documents.
    pub(super) fn backfill_with(
        &self,
        mut stage: impl FnMut(&KsCf, &mut KvBatch, &Document),
    ) -> DbResult<usize> {
        let cf = self
            .ks
            .handle(&self.db)
            .ok_or_else(|| DbError::CollectionNotFound(self.name.clone()))?;
        let prefix = DOC_PREFIX.as_bytes();
        let mut listed = self.db.prefix_iterator_ks(&cf, prefix);
        let mut documents = 0;
        loop {
            let mut keys: Vec<String> = Vec::with_capacity(CHUNK);
            for item in listed.by_ref() {
                let (key, _) = item.map_err(|e| failed("read documents for", e))?;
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
            let doc_keys = keys.iter().map(|k| Self::doc_key(k));
            let mut batch = KvBatch::default();
            for found in self.db.multi_get_ks(&cf, doc_keys) {
                let Some(value) = found.map_err(|e| failed("read documents for", e))? else {
                    continue;
                };
                let Ok(doc) = deserialize_doc(&value) else {
                    continue;
                };
                stage(&cf, &mut batch, &doc);
                documents += 1;
            }
            if !batch.is_empty() {
                self.db.write(batch).map_err(|e| failed("write", e))?;
            }
            if keys.len() < CHUNK {
                break;
            }
        }
        Ok(documents)
    }

    /// The entries `doc` has in the regular, fulltext and geo indexes of
    /// `meta`.
    fn each_index_entry(
        meta: &IndexMetaSnapshot,
        doc: &Document,
        mut entry: impl FnMut(Vec<u8>, &[u8]),
    ) {
        let value = Self::indexed_view(doc, meta);
        for index in &meta.indexes {
            let fields = index.fields.iter();
            let values: Vec<Value> = fields.map(|f| extract_field_value(&value, f)).collect();
            if index.holds(&values) {
                for key in Self::index_entry_keys(index, &values, &doc.key) {
                    entry(key, doc.key.as_bytes());
                }
            }
        }
        for index in &meta.fulltext {
            for field in &index.fields {
                if let Some(text) = extract_field_value(&value, field).as_str() {
                    for term in &Self::ft_terms(index, text) {
                        let key = Self::ft_term_key(&index.name, term, &doc.key);
                        entry(key, doc.key.as_bytes());
                    }
                }
            }
        }
        for index in &meta.geo {
            let point = extract_field_value(&value, &index.field);
            if !point.is_null() {
                if let Ok(bytes) = serde_json::to_vec(&point) {
                    entry(Self::geo_entry_key(&index.name, &doc.key), &bytes);
                }
            }
        }
    }

    /// Give the documents already there their entries in the new fulltext
    /// or geo index `meta` holds. Returns how many documents have one.
    pub(super) fn backfill_entries(&self, meta: &IndexMetaSnapshot) -> DbResult<usize> {
        let mut indexed = 0;
        self.backfill_with(|cf, batch, doc| {
            let mut has = 0;
            Self::each_index_entry(meta, doc, |key, value| {
                batch.put_ks(cf, key, value);
                has = 1;
            });
            indexed += has;
        })?;
        Ok(indexed)
    }

    /// Bring the entries of the indexes of `meta` to what the documents call
    /// for, the indexes staying readable: every entry is written over what
    /// is there, then the others are removed. Returns the number of
    /// documents.
    fn write_entries_again(&self, meta: &IndexMetaSnapshot) -> DbResult<usize> {
        let _invalidate = self.invalidate_cached_queries_on_exit();
        let mut hashes = Hashes::of_part(0, 1);
        let documents = self.backfill_with(|cf, batch, doc| {
            Self::each_index_entry(meta, doc, |key, value| {
                hashes.add(&key);
                batch.put_ks(cf, key, value);
            });
        })?;
        let parts = hashes.seen.div_ceil(HASHES) as u64;
        if parts <= 1 {
            self.remove_stale_entries(meta, hashes)?;
        } else {
            for part in 0..parts {
                let mut hashes = Hashes::of_part(part, parts);
                self.for_each_doc_bytes(|bytes| {
                    if let Ok(doc) = deserialize_doc(bytes) {
                        Self::each_index_entry(meta, &doc, |key, _| hashes.add(&key));
                    }
                    Ok(true)
                })?;
                self.remove_stale_entries(meta, hashes)?;
            }
        }
        // The `ft:` n-grams of older versions: nothing reads them (audit P5).
        let cf = self.live_cf()?;
        for index in &meta.fulltext {
            let from = format!("{}{}:", FT_PREFIX, index.name).into_bytes();
            let mut to = from.clone();
            *to.last_mut().expect("the prefix ends in ':'") += 1;
            let mut batch = KvBatch::default();
            batch.delete_range_ks(&cf, from, to);
            self.db.write(batch).map_err(|e| failed("remove", e))?;
        }
        Ok(documents)
    }

    /// Remove the entries of `meta`'s indexes that are in `hashes`' share
    /// and not among them. A document written since the hashes were taken
    /// has entries they miss: each is looked at again under its document's
    /// lock before it goes.
    fn remove_stale_entries(&self, meta: &IndexMetaSnapshot, mut hashes: Hashes) -> DbResult<()> {
        hashes.kept.sort_unstable();
        let cf = self.live_cf()?;
        // Each with whether its entries end with the document's key (the
        // others hold it as their value).
        let prefixes = (meta.indexes.iter().map(|i| (IDX_PREFIX, &i.name, false)))
            .chain((meta.fulltext.iter()).map(|i| (FT_TERM_PREFIX, &i.name, false)))
            .chain(meta.geo.iter().map(|i| (GEO_PREFIX, &i.name, true)));
        for (family, name, key_last) in prefixes {
            let prefix = format!("{family}{name}:").into_bytes();
            let mut suspects: Vec<(Vec<u8>, String)> = Vec::new();
            for item in self.db.prefix_iterator_ks(&cf, &prefix) {
                let (key, value) = item.map_err(|e| failed("read", e))?;
                if !key.starts_with(&prefix) {
                    break;
                }
                let hash = seahash::hash(&key);
                if !hashes.has(hash) || hashes.kept.binary_search(&hash).is_ok() {
                    continue;
                }
                let doc_key = if key_last {
                    &key[prefix.len()..]
                } else {
                    &value
                };
                let doc_key = String::from_utf8_lossy(doc_key).into_owned();
                suspects.push((key.to_vec(), doc_key));
                if suspects.len() == CHUNK {
                    self.remove_if_stale(meta, &cf, std::mem::take(&mut suspects))?;
                }
            }
            self.remove_if_stale(meta, &cf, suspects)?;
        }
        Ok(())
    }

    /// Remove those of the entries `(key, document)` their document does not
    /// call for.
    fn remove_if_stale(
        &self,
        meta: &IndexMetaSnapshot,
        cf: &KsCf,
        suspects: Vec<(Vec<u8>, String)>,
    ) -> DbResult<()> {
        if suspects.is_empty() {
            return Ok(());
        }
        let _held = self.lock_keys(suspects.iter().map(|(_, doc)| doc.as_str()));
        let doc_keys = suspects.iter().map(|(_, doc)| Self::doc_key(doc));
        let found = self.db.multi_get_ks(cf, doc_keys);
        let mut batch = KvBatch::default();
        for ((key, _), found) in suspects.iter().zip(found) {
            let found = found.map_err(|e| failed("read documents for", e))?;
            let mut called_for = false;
            if let Some(doc) = found.and_then(|bytes| deserialize_doc(&bytes).ok()) {
                Self::each_index_entry(meta, &doc, |entry, _| called_for |= entry == *key);
            }
            if !called_for {
                batch.delete_ks(cf, key);
            }
        }
        self.db.write(batch).map_err(|e| failed("remove", e))
    }

    /// Write the entries of every index again from the documents.
    /// Call this after bulk imports using insert_no_index()
    pub fn rebuild_all_indexes(&self) -> DbResult<usize> {
        let started = crate::storage::Instant::now();
        let meta = self.index_meta().unwrap_or_default();
        tracing::info!(
            "rebuild_all_indexes: {} regular, {} geo, {} fulltext indexes",
            meta.indexes.len(),
            meta.geo.len(),
            meta.fulltext.len()
        );
        let names: Vec<&str> = (meta.indexes.iter().map(|i| i.name.as_str()))
            .chain(meta.geo.iter().map(|i| i.name.as_str()))
            .chain(meta.fulltext.iter().map(|i| i.name.as_str()))
            .collect();
        if names.is_empty() {
            return Ok(match self.rebuild_vector_indexes() {
                0 => 0,
                _ => self.count(),
            });
        }
        // Documents stored without their entries have them only at the end:
        // a server killed before that finishes at its next start.
        let mut batch = KvBatch::default();
        let build = self.record_index_build(&names, &mut batch)?;
        self.db.write(batch).map_err(|e| failed("rebuild", e))?;
        let documents = self.write_entries_again(&meta)?;
        build.finish();

        self.rebuild_vector_indexes();
        tracing::info!(
            "rebuild_all_indexes: {documents} documents in {:?}",
            started.elapsed()
        );
        Ok(documents)
    }

    /// Store the bloom or cuckoo filter a build filled in memory.
    pub(super) fn save_index_filter(&self, name: &str, index_type: &IndexType) -> DbResult<()> {
        match index_type {
            IndexType::Bloom => {
                if let Some(filter) = self.bloom_filters.get(name) {
                    self.save_bloom_filter(name, &filter)?;
                }
            }
            IndexType::Cuckoo => {
                if let Some(filter) = self.cuckoo_filters.get(name) {
                    self.save_cuckoo_filter(name, &filter)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::keyspace::{KsBatchExt, KsDbExt};
    use crate::storage::StorageEngine;
    use serde_json::json;
    use tempfile::TempDir;

    fn open(dir: &TempDir) -> (StorageEngine, Collection) {
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        if engine.get_database("d").is_err() {
            engine.create_database("d".to_string()).unwrap();
        }
        let db = engine.get_database("d").unwrap();
        let coll = db.get_or_create_collection("c").unwrap();
        (engine, coll)
    }

    fn filled(dir: &TempDir) -> (StorageEngine, Collection) {
        let (engine, coll) = open(dir);
        let docs = (0..50)
            .map(|i| {
                json!({"_key": format!("k{i:02}"), "n": i, "tag": format!("t{i}"),
                       "text": "graph databases", "at": {"lat": 48.0, "lon": 2.0}})
            })
            .collect();
        coll.insert_batch(docs).unwrap();
        let index = |name: &str, field: &str, kind| {
            coll.create_index(name.into(), vec![field.into()], kind, false)
                .unwrap();
        };
        index("by_n", "n", IndexType::Persistent);
        index("bloom", "tag", IndexType::Bloom);
        coll.create_fulltext_index_with("words".into(), vec!["text".into()], None, false)
            .unwrap();
        coll.create_geo_index("place".into(), "at".into()).unwrap();
        (engine, coll)
    }

    /// Leave the indexes as a kill in the middle of `names`' build does:
    /// the definitions, no entry, and the record.
    fn interrupt(coll: &Collection, names: &[&str]) {
        let cf = coll.live_cf().unwrap();
        let mut batch = KvBatch::default();
        let _ = coll.record_index_build(names, &mut batch).unwrap();
        for prefix in ["idx:", "ft_term:", "geo:", "blo_idx:"] {
            for (key, _) in coll.db.prefix_iterator_ks(&cf, prefix.as_bytes()).flatten() {
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                batch.delete_ks(&cf, &key);
            }
        }
        coll.db.write(batch).unwrap();
    }

    #[test]
    fn a_build_that_ended_leaves_no_record() {
        let dir = TempDir::new().unwrap();
        let (_engine, coll) = filled(&dir);
        assert!(coll.check_indexes().unwrap().consistent);
        coll.rebuild_all_indexes().unwrap();
        assert!(coll.check_indexes().unwrap().consistent);
        assert_eq!(interrupted(&coll.db), vec![]);
    }

    #[test]
    fn an_interrupted_build_is_finished_at_the_next_start() {
        let dir = TempDir::new().unwrap();
        {
            let (_engine, coll) = filled(&dir);
            interrupt(&coll, &["by_n", "bloom", "words", "place", "gone"]);
            assert!(!coll.check_indexes().unwrap().consistent);
            assert_eq!(interrupted(&coll.db).len(), 1);
        }
        let (_engine, coll) = open(&dir);
        let report = serde_json::to_value(coll.check_indexes().unwrap()).unwrap();
        assert_eq!(report["consistent"], true, "{report}");
        for i in [0, 49] {
            let tag = json!(format!("t{i}"));
            assert_eq!(coll.index_lookup_eq("tag", &tag).unwrap().len(), 1);
            assert_eq!(coll.index_lookup_eq("n", &json!(i)).unwrap().len(), 1);
        }
        assert_eq!(interrupted(&coll.db), vec![]);
    }

    /// What a reader and a writer see while a new index is being built.
    #[test]
    fn an_index_is_read_only_once_every_document_is_in_it() {
        let dir = TempDir::new().unwrap();
        let (_engine, coll) = filled(&dir);
        let c = Index::new("by_tag".into(), vec!["tag".into()], IndexType::Hash, false);
        let build = coll
            .publish_index(
                "by_tag",
                Collection::idx_meta_key("by_tag"),
                &serde_json::to_vec(&c).unwrap(),
            )
            .unwrap();
        coll.drop_index("bloom").unwrap();
        // The planner goes without it, the writes keep it.
        assert!(coll.get_index("by_tag").is_some());
        assert!(!coll.readable_indexes().iter().any(|i| i.name == "by_tag"));
        assert!(coll.index_lookup_eq("tag", &json!("t1")).is_none());
        coll.insert(json!({"_key": "new", "tag": "t1"})).unwrap();
        assert_eq!(coll.index_entry_count(&c), 1);

        coll.backfill_index(&c).unwrap();
        assert!(coll.index_lookup_eq("tag", &json!("t1")).is_none());
        build.finish();
        assert_eq!(coll.index_lookup_eq("tag", &json!("t1")).unwrap().len(), 2);
        assert!(coll.check_indexes().unwrap().consistent);
    }

    #[test]
    fn a_fulltext_search_says_that_its_index_is_being_built() {
        let dir = TempDir::new().unwrap();
        let (_engine, coll) = filled(&dir);
        let words = coll.get_fulltext_index("words").unwrap();
        coll.drop_fulltext_index("words").unwrap();
        let build = coll
            .publish_index(
                "words",
                Collection::ft_meta_key("words"),
                &serde_json::to_vec(&words).unwrap(),
            )
            .unwrap();
        let search = |field: &str| coll.fulltext_search("graph", Some(vec![field.into()]), 99);
        assert!(matches!(search("text"), Err(DbError::Unavailable(_))));
        assert_eq!(search("tag").unwrap().len(), 0);
        let vectors = json!({"name": "vec", "field": "v", "dimension": 2, "metric": "Cosine"});
        coll.create_vector_index(serde_json::from_value(vectors).unwrap())
            .unwrap();
        let hybrid = || {
            let options = HybridSearchOptions::default();
            coll.hybrid_search("vec", "text", &[1.0, 0.0], "graph", &options)
        };
        assert!(matches!(hybrid(), Err(DbError::Unavailable(_))));
        coll.backfill_entries(&IndexMetaSnapshot::of_fulltext(words))
            .unwrap();
        build.finish();
        assert_eq!(search("text").unwrap().len(), 50);
        assert!(!hybrid().unwrap().is_empty());
    }

    /// A rebuild adds what is missing and removes what no document calls
    /// for, in every family, whatever share of the entries a pass checks.
    #[test]
    fn a_rebuild_repairs_the_indexes_in_place() {
        let dir = TempDir::new().unwrap();
        let (_engine, coll) = filled(&dir);
        let cf = coll.live_cf().unwrap();
        let meta = coll.index_meta().unwrap();
        let break_them = || {
            let mut batch = KvBatch::default();
            for (i, doc) in ["k01", "gone"].into_iter().enumerate() {
                let value = [json!(1000 + i)];
                batch.put_ks(&cf, Collection::idx_entry_key("by_n", &value, doc), doc);
                batch.put_ks(&cf, Collection::ft_term_key("words", "stale", doc), doc);
            }
            batch.put_ks(&cf, Collection::geo_entry_key("place", "gone"), b"[1,2]");
            batch.delete_ks(&cf, Collection::geo_entry_key("place", "k02"));
            batch.delete_ks(&cf, Collection::ft_term_key("words", "graph", "k02"));
            batch.put_ks(&cf, b"ft:words:old:k02", b"k02");
            coll.db.write(batch).unwrap();
            assert!(!coll.check_indexes().unwrap().consistent);
        };
        break_them();
        assert_eq!(coll.rebuild_all_indexes().unwrap(), 50);
        let report = serde_json::to_value(coll.check_indexes().unwrap()).unwrap();
        assert_eq!(report["consistent"], true, "{report}");
        assert!(coll.db.get_ks(&cf, b"ft:words:old:k02").unwrap().is_none());

        break_them();
        coll.backfill_entries(&meta).unwrap();
        for part in 0..3 {
            let mut hashes = Hashes::of_part(part, 3);
            coll.for_each_doc_bytes(|bytes| {
                let doc = deserialize_doc(bytes).unwrap();
                Collection::each_index_entry(&meta, &doc, |key, _| hashes.add(&key));
                Ok(true)
            })
            .unwrap();
            coll.remove_stale_entries(&meta, hashes).unwrap();
        }
        assert!(coll.check_indexes().unwrap().consistent);
    }

    #[test]
    fn the_record_of_a_dropped_collection_is_forgotten() {
        let dir = TempDir::new().unwrap();
        {
            let (engine, coll) = filled(&dir);
            interrupt(&coll, &["by_n"]);
            let db = engine.get_database("d").unwrap();
            db.delete_collection("c").unwrap();
        }
        let (_engine, coll) = open(&dir);
        assert_eq!(interrupted(&coll.db), vec![]);
    }
}
