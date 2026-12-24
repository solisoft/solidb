//! Building vector indexes from the documents, while writes run.
//!
//! The new index is filled apart, and takes its place once it is whole:
//! one being created cannot be searched until then
//! ([`Collection::get_vector_index`] answers `Unavailable`), one being
//! rebuilt answers from its old contents.
//!
//! The documents are read without their locks, and embedding their texts can
//! take minutes: what is written meanwhile is noted in the keyspace's state
//! (`KsState::note_vector_write`, before the write looks the index up) and
//! read again into the new index. The last of it is, with every key locked,
//! as the index is put in place. Those writes were lost (card #1396: 430
//! documents of 20,000 missing, 446 deleted ones still there).

use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::index::{extract_field_value, VectorIndexConfig, VectorQuantization};
use crate::storage::keyspace::{KsState, VectorWrites};
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::llm_client::LLMClient;
use crate::storage::serializer::{deserialize_doc, deserialize_doc_projected};
use crate::storage::vector::VectorIndex;

/// What to do with a document that holds the text of an index's
/// `embedding_source`, and no vector.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum MissingVectors {
    /// Embed the text now.
    Embed,
    /// Leave it to the embedding worker.
    Await,
}

/// Few enough writes to read again while every key is locked.
const LAST_WRITES: usize = 200;

/// Notes the writes until it is dropped.
struct VectorBuild {
    state: Arc<KsState>,
    index: String,
}

impl Drop for VectorBuild {
    fn drop(&mut self) {
        self.state.end_vector_build(&self.index);
    }
}

impl Collection {
    /// Fill a new index `config` from the documents and put it in place.
    /// Its definition is stored already.
    pub(super) fn build_vector_index(
        &self,
        config: &VectorIndexConfig,
        missing: MissingVectors,
    ) -> DbResult<Arc<VectorIndex>> {
        let state = Arc::clone(self.ks.state());
        if !state.begin_vector_build(&config.name) {
            return Err(DbError::ConflictError(format!(
                "vector index '{}' is being built already",
                config.name
            )));
        }
        let _build = VectorBuild {
            state: Arc::clone(&state),
            index: config.name.clone(),
        };
        // A write that saw no such index may be about to land.
        self.wait_for_held_keys();

        let index = Arc::new(VectorIndex::new(config.clone())?);
        // Every vector in one batch: the graph is built once, on every CPU.
        index.insert_many(self.vectors_of_documents(config, missing)?);
        // Quantized from the config, at creation (card #996): every node
        // that creates the index builds the same one, where a later
        // quantize call reached only the node it was sent to.
        if config.quantization != VectorQuantization::None {
            index.quantize_as(config.quantization)?;
        }

        // Each round leaves what was written during it: soon a few.
        for _ in 0..10 {
            let writes = state.take_vector_writes(&config.name);
            let few = writes.keys.len() <= LAST_WRITES;
            self.read_again(config, &index, writes)?;
            if few {
                break;
            }
        }
        {
            let _all = self.lock_all_keys();
            self.read_again(config, &index, state.take_vector_writes(&config.name))?;
            self.vector_indexes
                .insert(config.name.clone(), Arc::clone(&index));
            // A write that committed before the lock may note itself only
            // now: from here on it finds the new index by itself.
            self.read_again(config, &index, state.end_vector_build(&config.name))?;
        }

        let configs = self.get_all_vector_index_configs();
        let Some(now) = configs.iter().find(|c| c.name == config.name) else {
            self.vector_indexes.remove(&config.name);
            return Err(DbError::InvalidDocument(format!(
                "Vector Index '{}' was dropped while it was being built",
                config.name
            )));
        };
        if now.quantization != config.quantization {
            index.quantize_as(now.quantization)?;
        }
        Ok(index)
    }

    /// Bring the documents of `writes` in `index` to what they are now.
    fn read_again(
        &self,
        config: &VectorIndexConfig,
        index: &VectorIndex,
        writes: VectorWrites,
    ) -> DbResult<()> {
        if writes.truncated {
            index.clear();
        }
        if writes.keys.is_empty() {
            return Ok(());
        }
        let cf = self.live_cf()?;
        for key in &writes.keys {
            let stored = self
                .db
                .get_ks(&cf, Self::doc_key(key))
                .map_err(|e| DbError::InternalError(e.to_string()))?;
            Self::remove_doc_nodes(index, key);
            if let Some(doc) = stored.and_then(|bytes| deserialize_doc(&bytes).ok()) {
                self.put_in_vector_index(config, Some(index), key, &doc.to_value());
            }
        }
        Ok(())
    }

    /// The vectors index `config` takes from the documents, by node key.
    ///
    /// The documents are read one at a time, and of each only the fields
    /// the index reads: collecting the whole collection first held every
    /// document decoded at once (6.6 GB for a million vectors of 128
    /// dimensions, card #985).
    fn vectors_of_documents(
        &self,
        config: &VectorIndexConfig,
        missing: MissingVectors,
    ) -> DbResult<Vec<(String, Vec<f32>)>> {
        let mut vectors: Vec<(String, Vec<f32>)> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        let mut text_keys: Vec<String> = Vec::new();
        let top = |path: &str| path.split('.').next().unwrap_or(path).to_string();
        let mut read_fields = vec![top(&config.field)];
        if let Some(source) = &config.embedding_source {
            read_fields.push(top(source));
        }
        read_fields.sort();
        read_fields.dedup();
        let (lower, upper) = super::crud::doc_key_range();
        self.for_each_doc_in(&lower, &upper, None, |key, bytes| {
            let Ok(doc_value) = deserialize_doc_projected(bytes, &read_fields) else {
                return Ok(true);
            };
            let key = String::from_utf8_lossy(key).into_owned();
            let entries = self.index_entries(config, &key, &doc_value);
            let Some(source) = &config.embedding_source else {
                vectors.extend(entries);
                return Ok(true);
            };
            if !entries.is_empty() {
                if missing == MissingVectors::Await {
                    self.clear_embed_pending(&config.name, &key);
                }
                vectors.extend(entries);
            } else if missing == MissingVectors::Await {
                // No index to put it in: marks it, or clears its mark.
                self.put_in_vector_index(config, None, &key, &doc_value);
            } else if let Some(text) = extract_field_value(&doc_value, source).as_str() {
                if !text.trim().is_empty() {
                    texts.push(text.to_string());
                    text_keys.push(key);
                }
            }
            Ok(true)
        })?;

        for (key, v) in text_keys.into_iter().zip(embed_texts(config, &texts)) {
            if v.len() == config.dimension {
                vectors.push((key, v));
            } else if !v.is_empty() {
                tracing::warn!(
                    "Batch embed dim mismatch for key {} in index {}: got {} expected {}",
                    key,
                    config.name,
                    v.len(),
                    config.dimension
                );
            }
        }
        Ok(vectors)
    }

    /// Build every vector index again from the documents, and persist it.
    /// The indexes answer from their old contents meanwhile. Returns how
    /// many were rebuilt.
    pub fn rebuild_vector_indexes(&self) -> usize {
        self.rebuild_vector_indexes_with(false)
    }

    /// The same, for a start after an unclean shutdown (card #1200): a
    /// vector index is persisted on a throttle, so after a crash the copy on
    /// disk lacks the inserts, deletes and updates of its last window, and
    /// nothing else would ever bring them in. Nothing reads it yet: the old
    /// contents are let go first, not to hold both in memory.
    pub fn rebuild_vector_indexes_at_start(&self) -> usize {
        self.rebuild_vector_indexes_with(true)
    }

    fn rebuild_vector_indexes_with(&self, at_start: bool) -> usize {
        let configs = self.get_all_vector_index_configs();
        if configs.is_empty() {
            return 0;
        }
        let _invalidate = self.invalidate_cached_queries_on_exit();
        let started = crate::storage::Instant::now();
        let mut rebuilt = 0;
        for config in &configs {
            // Loaded first: a search that loaded it from disk during the
            // build could put the old copy over the new one.
            match self.get_vector_index(&config.name) {
                Ok(old) if at_start => old.clear(),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    collection = %self.name,
                    index = %config.name,
                    error = %e,
                    "vector index could not be loaded for its rebuild"
                ),
            }
            match self.build_vector_index(config, MissingVectors::Await) {
                Ok(_) => rebuilt += 1,
                Err(e) => tracing::warn!(
                    collection = %self.name,
                    index = %config.name,
                    error = %e,
                    "vector index could not be rebuilt"
                ),
            }
        }
        if let Err(e) = self.persist_vector_indexes() {
            tracing::warn!("Failed to persist rebuilt vector indexes: {}", e);
        }
        tracing::info!(
            collection = %self.name,
            "vector indexes ({rebuilt}) rebuilt from the documents in {:?}",
            started.elapsed()
        );
        rebuilt
    }
}

/// The embedding of each text, in order; empty for one that has none.
/// Asked for 200 at a time, not one request a document.
fn embed_texts(config: &VectorIndexConfig, texts: &[String]) -> Vec<Vec<f32>> {
    if texts.is_empty() {
        return Vec::new();
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = config;
        tracing::warn!("Embedding generation is not available on wasm32");
        Vec::new()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let provider = config.embedding_provider.as_deref();
        let client = match LLMClient::from_env(provider, config.embedding_model.clone()) {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!("Could not create embed client for index build: {}", e);
                return Vec::new();
            }
        };
        let mut all = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(200) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let mut found = client.embed_batch_blocking(&refs).unwrap_or_else(|e| {
                tracing::warn!("Batch embedding chunk failed: {}", e);
                Vec::new()
            });
            // The next texts keep their places after a request that failed.
            found.resize(chunk.len(), Vec::new());
            all.extend(found);
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageEngine;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn collection(engine: &StorageEngine) -> Collection {
        engine.create_database("d".into()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("c".into(), None).unwrap();
        db.get_collection("c").unwrap()
    }

    fn consistent(c: &Collection) {
        let report = serde_json::to_value(c.check_indexes().unwrap()).unwrap();
        assert_eq!(report["consistent"], true, "{report}");
    }

    fn config() -> VectorIndexConfig {
        VectorIndexConfig::new("v".into(), "v".into(), 4)
    }

    fn doc(key: String, n: usize) -> serde_json::Value {
        let n = n as f32;
        json!({"_key": key, "v": [n.sin(), n.cos(), 1.0, (n / 7.0).sin()]})
    }

    #[test]
    fn an_index_holds_what_was_written_while_it_was_built() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let c = collection(&engine);
        c.insert_batch((0..6_000).map(|i| doc(format!("k{i}"), i)).collect())
            .unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    c.insert(doc(format!("w{i}"), i)).unwrap();
                    if i < 2_000 {
                        c.delete(&format!("k{}", i * 2)).unwrap();
                        let moved = doc(format!("k{}", i * 2 + 1), i + 9);
                        c.update(&format!("k{}", i * 2 + 1), moved).unwrap();
                    }
                    i += 1;
                }
            });
            c.create_vector_index(config()).unwrap();
            // A rebuild answers all along, and misses nothing either.
            let rebuild = threads.spawn(|| c.rebuild_all_indexes().unwrap());
            while !rebuild.is_finished() {
                let near = c.vector_search("v", &[0.0, 1.0, 1.0, 0.0], 10, None);
                assert_eq!(near.unwrap().len(), 10);
            }
            assert!(rebuild.join().unwrap() > 0);
            stop.store(true, Ordering::Relaxed);
        });
        consistent(&c);
    }

    #[test]
    fn writes_noted_during_a_build_are_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let c = collection(&engine);
        for i in 0..5 {
            c.insert(doc(format!("k{i}"), i)).unwrap();
        }
        c.create_vector_index(config()).unwrap();
        let state = Arc::clone(c.ks.state());

        // A build of the same index is refused, a search is not.
        assert!(state.begin_vector_build("v"));
        assert!(!state.begin_vector_build("v"));
        let again = c.build_vector_index(&config(), MissingVectors::Await);
        assert!(matches!(again, Err(DbError::ConflictError(_))));
        assert_eq!(
            c.vector_search("v", &[0.0, 1.0, 1.0, 0.0], 9, None)
                .unwrap()
                .len(),
            5
        );

        // One that has nothing to answer from says why.
        let kept = c.vector_indexes.remove("v").unwrap().1;
        let cf = c.live_cf().unwrap();
        c.db.delete_ks(&cf, Collection::vec_data_key("v")).unwrap();
        let search = c.vector_search("v", &[0.0; 4], 1, None);
        assert!(matches!(search, Err(DbError::Unavailable(_))));
        assert!(c.create_vector_index(config()).is_err());

        // What was read before: k0 to k4. Then a delete, a change, a new one.
        c.delete("k0").unwrap();
        c.update("k1", doc("k1".into(), 40)).unwrap();
        c.insert(doc("k9".into(), 9)).unwrap();
        c.read_again(&config(), &kept, state.end_vector_build("v"))
            .unwrap();
        assert!(!kept.contains("k0") && kept.contains("k9"));
        let moved = kept.get("k1").unwrap();
        assert!((moved[0] - 40f32.sin()).abs() < 0.01, "{moved:?}");

        // A truncate leaves only what came after it.
        assert!(state.begin_vector_build("v"));
        c.truncate().unwrap();
        c.insert(doc("new".into(), 1)).unwrap();
        c.read_again(&config(), &kept, state.end_vector_build("v"))
            .unwrap();
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("new"));
    }

    #[test]
    fn a_rebuild_brings_back_an_index_that_was_never_filled() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let c = collection(&engine);
        c.insert(doc("a".into(), 1)).unwrap();
        c.create_vector_index(config()).unwrap();
        // As a server killed during the creation leaves it.
        c.vector_indexes.clear();
        let cf = c.live_cf().unwrap();
        c.db.delete_ks(&cf, Collection::vec_data_key("v")).unwrap();
        assert!(c.get_vector_index("v").is_err());
        assert_eq!(c.rebuild_vector_indexes_at_start(), 1);
        consistent(&c);
    }
}
