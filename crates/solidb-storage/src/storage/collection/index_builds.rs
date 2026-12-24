//! An index being built is recorded in `_meta`, from the batch that
//! publishes its definition until every document has its entries.
//!
//! The definition is visible from its first batch, so that writes keep the
//! index while the documents already there are read. A server killed in
//! between restarted with an index that looked ready and held a part of the
//! documents: a query that went through it returned that part (found by
//! `faults crash`: 50 entries for 300 documents). The next start finds the
//! record and finishes the build before anything reads the index.

use super::Collection;
use crate::error::{DbError, DbResult};
use crate::storage::engine::META_CF;
use crate::storage::index::IndexType;
use crate::storage::kv::{Kv as DB, KvBatch};
use std::sync::Arc;

const PREFIX: &str = "index_build:";

/// A build under way. Dropped without [`Self::finish`] (an error that left
/// the index there, a panic), its record stays for the next start.
#[must_use]
pub(super) struct IndexBuild {
    db: Arc<DB>,
    key: String,
}

impl IndexBuild {
    /// Every document has its entries, or the index is gone.
    pub(super) fn finish(self) {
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

impl Collection {
    /// Record in `batch` that the indexes `names` are being built. Written
    /// with the definition it publishes, or before the entries it removes.
    pub(super) fn begin_index_build(
        &self,
        names: &[&str],
        batch: &mut KvBatch,
    ) -> DbResult<IndexBuild> {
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
        })
    }

    /// Give every document its entries in those of the indexes `names` that
    /// still exist. The entries already there are written again as they
    /// are: writes kept them current. Returns how many indexes that was.
    pub(crate) fn finish_index_builds(&self, names: &[String]) -> DbResult<usize> {
        let _invalidate = self.invalidate_cached_queries_on_exit();
        let mut finished = 0;
        for index in self.get_all_indexes() {
            if names.contains(&index.name) {
                self.backfill_index(&index)?;
                self.save_index_filter(&index.name, &index.index_type)?;
                finished += 1;
            }
        }
        for index in self.get_all_fulltext_indexes() {
            if names.contains(&index.name) {
                self.backfill_fulltext_index(&index)?;
                finished += 1;
            }
        }
        for index in self.get_all_geo_indexes() {
            if names.contains(&index.name) {
                self.backfill_geo_index(&index)?;
                finished += 1;
            }
        }
        Ok(finished)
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

    /// Write `batch`, which publishes an index definition.
    pub(super) fn publish_index(&self, batch: KvBatch) -> DbResult<()> {
        self.db
            .write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to create index: {e}")))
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
        let _ = coll.begin_index_build(names, &mut batch).unwrap();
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
