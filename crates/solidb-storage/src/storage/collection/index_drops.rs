//! Dropping an index while queries run.
//!
//! A query chooses an index, then reads it, in several steps for a join. An
//! index whose entries went meanwhile gave it part of the documents, or none,
//! without an error. So an index is left out of the reads first, as one being
//! built is (`super::index_builds`); the queries that may have chosen it end;
//! then its definition and its entries go in one write.
//!
//! What a query may have chosen is known from [`IndexReads`]: within one,
//! [`Collection::readable_index_meta`] notes the collection it was asked for.

use super::index_meta::invalidate_index_meta;
use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::keyspace::KsState;
use crate::storage::kv::KvBatch;
use crate::storage::Instant;
use std::cell::RefCell;
use std::time::Duration;

/// How long a drop waits for the queries that may read the index: past what
/// the server lets one run (30 s).
const LONGEST_READ: Duration = Duration::from_secs(35);

/// The collections whose indexes this thread's query looked up, each with
/// what a drop there waits for.
type Noted = Vec<(Arc<KsState>, Arc<()>)>;

thread_local! {
    static NOTED: RefCell<Option<Noted>> = const { RefCell::new(None) };
}

/// A query under way on this thread, from before it looks an index up until
/// its last read. One started within another is part of it.
#[must_use]
pub struct IndexReads {
    outermost: bool,
}

impl IndexReads {
    pub fn begin() -> Self {
        NOTED.with_borrow_mut(|noted| {
            let outermost = noted.is_none();
            if outermost {
                *noted = Some(Vec::new());
            }
            Self { outermost }
        })
    }
}

impl Drop for IndexReads {
    fn drop(&mut self) {
        if self.outermost {
            NOTED.take();
        }
    }
}

/// The query of this thread, if any, is about to look up the indexes of the
/// keyspace of `state`.
pub(super) fn note_index_read(state: &Arc<KsState>) {
    NOTED.with_borrow_mut(|noted| {
        if let Some(noted) = noted {
            if !noted.iter().any(|(s, _)| Arc::ptr_eq(s, state)) {
                noted.push((Arc::clone(state), state.index_read()));
            }
        }
    });
}

/// An index left out of the reads, until dropped.
struct Hidden<'a> {
    collection: &'a Collection,
    key: String,
}

impl Drop for Hidden<'_> {
    fn drop(&mut self) {
        let collection = self.collection;
        collection.ks.state().end_index_build(&self.key);
        invalidate_index_meta(&collection.db, &collection.name);
    }
}

impl Collection {
    /// Remove the index `name`: its definition at `meta_key`, and every
    /// entry under `prefixes` (each ends in ':'). Never called while holding
    /// a guard from this collection.
    pub(super) fn remove_index(
        &self,
        name: &str,
        meta_key: Vec<u8>,
        prefixes: &[String],
    ) -> DbResult<()> {
        let cf = self.live_cf()?;
        let state = self.ks.state();
        let hidden = Hidden {
            collection: self,
            key: format!("drop:{}", uuid::Uuid::new_v4()),
        };
        state.begin_index_build(&hidden.key, name);
        self.invalidate_index_meta();
        // A query that drops the index it has just made (an automatic one no
        // document has a value for) would wait for itself.
        if NOTED.with_borrow(Option::is_none) {
            self.wait_for_index_reads(name);
        }

        let mut batch = KvBatch::default();
        batch.delete_ks(&cf, meta_key);
        for prefix in prefixes {
            let from = prefix.clone().into_bytes();
            let mut to = from.clone();
            *to.last_mut().expect("the prefix ends in ':'") += 1;
            batch.delete_range_ks(&cf, from, to);
        }
        // No write between the two: it would add entries for a definition
        // it read before.
        let _keys = self.lock_all_keys();
        self.db
            .write(batch)
            .map_err(|e| DbError::InternalError(format!("Failed to drop index '{name}': {e}")))?;
        drop(hidden);
        Ok(())
    }

    fn wait_for_index_reads(&self, name: &str) {
        let before = self.ks.state().index_reads_so_far();
        let start = Instant::now();
        let mut pause = Duration::from_micros(50);
        while before.iter().any(|read| read.strong_count() > 0) {
            if start.elapsed() > LONGEST_READ {
                tracing::warn!(
                    collection = %self.name,
                    index = %name,
                    "index dropped while a query that may read it still runs"
                );
                return;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{IndexType, StorageEngine};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn with_index(engine: &StorageEngine) -> Collection {
        engine.create_collection("c".to_string(), None).unwrap();
        let coll = engine.get_collection("c").unwrap();
        for i in 0..100 {
            coll.insert(json!({"f": i % 10})).unwrap();
        }
        let fields = vec!["f".to_string()];
        coll.create_index("f".to_string(), fields, IndexType::Persistent, false)
            .unwrap();
        coll
    }

    /// The entries stay until the query that chose the index has ended, and
    /// the queries that start meanwhile do not choose it.
    #[test]
    fn a_drop_waits_for_the_queries_that_chose_the_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let coll = with_index(&engine);
        let index = coll.get_index("f").unwrap();
        let dropped = AtomicBool::new(false);
        std::thread::scope(|threads| {
            let query = IndexReads::begin();
            assert_eq!(coll.readable_indexes().len(), 1);
            threads.spawn(|| {
                coll.drop_index("f").unwrap();
                dropped.store(true, Ordering::SeqCst);
            });
            while !coll.readable_indexes().is_empty() {
                std::thread::yield_now();
            }
            // Still kept by the writes, and whole.
            coll.insert(json!({"f": 3})).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert!(!dropped.load(Ordering::SeqCst));
            assert_eq!(coll.index_entry_count(&index), 101);
            drop(query);
        });
        assert_eq!(coll.index_entry_count(&index), 0);
        assert!(coll.get_index("f").is_none());
        assert!(coll.ks.state().indexes_being_built().is_empty());
    }

    /// A query that read other collections, or none of the indexes, is not
    /// waited for; nor does one wait for itself.
    #[test]
    fn a_drop_waits_for_nothing_else() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let coll = with_index(&engine);
        engine.create_collection("other".to_string(), None).unwrap();
        let other = engine.get_collection("other").unwrap();
        let start = Instant::now();
        let query = IndexReads::begin();
        other.readable_index_meta();
        std::thread::scope(|threads| {
            threads.spawn(|| coll.drop_index("f").unwrap());
        });
        let fields = vec!["f".to_string()];
        coll.create_index("f".to_string(), fields, IndexType::Persistent, false)
            .unwrap();
        assert_eq!(coll.readable_indexes().len(), 1);
        coll.drop_index("f").unwrap();
        drop(query);
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(coll.get_index("f").is_none());
    }
}
