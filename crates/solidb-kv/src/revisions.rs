//! Local revisions of shared document keyspaces. Record keys even in a batch
//! built before the first revision request. Only publication matters.
mod history;
use super::{Kv, KvCf};
pub use history::CollectionChanges;
use history::{Capture, History};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::Uuid;

pub const SHARED_CF: &str = "__keyspaces__";

pub const DOC_PREFIX: &str = "doc:";
pub const ROW_POLICY_META_KEY: &str = "row_policy";
pub const SHARD_CONFIG_KEY: &str = "_stats:shard_config";

pub(super) struct Revision {
    incarnation: Uuid,
    generation: AtomicU64,
    history: Option<Box<History>>,
}
impl Revision {
    fn token(&self) -> String {
        format!(
            "{}-{:016x}",
            self.incarnation.simple(),
            self.generation.load(Ordering::Relaxed)
        )
    }
}

// Writers hold shared guards so concurrent commits can still group.
pub(super) type Registry = RwLock<HashMap<u64, RwLock<Revision>>>;

impl Kv {
    /// Run a metadata-only read with publication excluded for this keyspace.
    /// The callback must not write or acquire another revision guard.
    pub fn with_revision<T>(&self, id: u64, read: impl FnOnce(String) -> T) -> T {
        self.read_revision(id, |rev| read(rev.token()))
    }

    fn read_revision<T>(&self, id: u64, read: impl FnOnce(&Revision) -> T) -> T {
        let mut registry = self.revisions.read();
        if !registry.contains_key(&id) {
            drop(registry);
            let mut entries = self.revisions.write();
            entries.entry(id).or_insert_with(|| {
                RwLock::new(Revision {
                    incarnation: Uuid::new_v4(),
                    generation: AtomicU64::default(),
                    history: None,
                })
            });
            registry = parking_lot::RwLockWriteGuard::downgrade(entries);
        }
        let mut rev = registry[&id].write();
        // Saturated counters are never handed out, even after concurrent writes.
        if *rev.generation.get_mut() == u64::MAX {
            rev.incarnation = Uuid::new_v4();
            rev.history = None;
            *rev.generation.get_mut() = 0;
        }
        read(&rev)
    }
}

#[derive(Default)]
pub(super) struct Changes {
    // No heap allocation for a batch writing just one collection.
    first: Option<u64>,
    additional: Option<Box<Additional>>,
    capture: Capture,
}

#[derive(Default)]
struct Additional {
    ids: HashSet<u64>,
    ranges: Vec<(u64, u64)>,
}

impl Changes {
    fn add(&mut self, id: u64) {
        if *self.first.get_or_insert(id) != id {
            self.additional
                .get_or_insert_with(Default::default)
                .ids
                .insert(id);
        }
    }

    pub fn record(&mut self, cf: &KvCf, key: &[u8], put: bool) {
        if cf.0.name() != SHARED_CF || key.len() < 8 {
            return;
        }
        let logical = &key[8..];
        if let Some(doc) = logical.strip_prefix(DOC_PREFIX.as_bytes()) {
            let id = u64::from_be_bytes(key[..8].try_into().unwrap());
            self.add(id);
            self.capture.record(cf.2, id, doc, put);
        } else if logical == ROW_POLICY_META_KEY.as_bytes()
            || logical == SHARD_CONFIG_KEY.as_bytes()
        {
            self.add(u64::from_be_bytes(key[..8].try_into().unwrap()));
            self.capture = Capture::Gap;
        }
    }

    pub fn range(&mut self, cf: &KvCf, from: &[u8], to: &[u8]) {
        if cf.0.name() != SHARED_CF || from >= to {
            return;
        }
        self.capture = Capture::Gap;
        let prefix = |key: &[u8]| {
            let mut bytes = [0; 8];
            let n = key.len().min(8);
            bytes[..n].copy_from_slice(&key[..n]);
            u64::from_be_bytes(bytes)
        };
        let (lo, hi) = (prefix(from), prefix(to));
        if lo == hi {
            self.add(lo);
        } else {
            self.additional
                .get_or_insert_with(Default::default)
                .ranges
                .push((lo, if to.len() <= 8 { hi - 1 } else { hi }));
        }
    }

    pub fn append(&mut self, other: Self) {
        self.capture.append(other.capture);
        if let Some(id) = other.first {
            self.add(id);
        }
        if let Some(extra) = other.additional {
            for id in extra.ids {
                self.add(id);
            }
            if !extra.ranges.is_empty() {
                self.additional
                    .get_or_insert_with(Default::default)
                    .ranges
                    .extend(extra.ranges);
            }
        }
    }

    pub fn around<T, E>(self, db: &Kv, write: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        if self.first.is_none() && self.additional.is_none() {
            return write();
        }
        // A drop can cover a whole database. Retire affected watchers under
        // the exclusive registry lock so a recreation starts with a new UUID.
        if let Some(extra) = self.additional.as_ref().filter(|e| !e.ranges.is_empty()) {
            let mut registry = db.revisions.write();
            registry.retain(|&id, _| {
                self.first != Some(id)
                    && !extra.ids.contains(&id)
                    && !extra.ranges.iter().any(|&(lo, hi)| lo <= id && id <= hi)
            });
            return write();
        }
        // Holding this read lock through publication also orders the *first*
        // observation against batches for which there was no watcher yet.
        let registry = db.revisions.read();
        let limit = db.change_limit.load(Ordering::Relaxed);
        if limit > 0 {
            let ids = self.first.into_iter().chain(
                self.additional
                    .iter()
                    .flat_map(|extra| extra.ids.iter().copied()),
            );
            let watched: Vec<_> = ids
                .filter_map(|id| registry.get(&id).map(|rev| (id, rev)))
                .collect();
            if watched.is_empty() {
                return write();
            }
            return self.capture.publish(db, limit, watched, write);
        }
        let first = self
            .first
            .and_then(|id| registry.get(&id))
            .map(|r| r.read());
        let mut guards = Vec::new();
        if let Some(extra) = self.additional {
            for id in extra.ids {
                if let Some(r) = registry.get(&id) {
                    guards.push(r.read());
                }
            }
        }
        let result = write();
        // An I/O error may follow visibility (e.g. fsync). Invalidate on
        // ambiguous failures too. Aborted transactions never submit a batch.
        for rev in first.into_iter().chain(guards) {
            let mut n = rev.generation.load(Ordering::Relaxed);
            while n < u64::MAX {
                match rev.generation.compare_exchange_weak(
                    n,
                    n + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(current) => n = current,
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KvBatch;

    #[test]
    fn publication_fences_revision_even_for_a_prebuilt_batch() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::open(dir.path(), &[SHARED_CF]).unwrap();
        let cf = db.cf_handle(SHARED_CF).unwrap();
        let mut batch = KvBatch::default();
        for id in [1u64, 2] {
            let mut part = KvBatch::default();
            part.put_cf(&cf, [id.to_be_bytes().as_slice(), b"doc:x"].concat(), b"v");
            batch.append(part).ok().unwrap();
        }
        let token = |id| db.with_revision(id, |s| s);
        let before = [token(1), token(2), token(3)];
        db.write_unsynced(batch).unwrap();
        assert_ne!(before[0], token(1));
        assert_ne!(before[1], token(2));
        assert_eq!(before[2], token(3));

        let mut changes = Changes::default();
        changes.add(1);
        let prior = token(1);
        std::thread::scope(|scope| {
            let (published, visible) = std::sync::mpsc::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            let kv = &db;
            scope.spawn(move || {
                changes
                    .around(kv, || {
                        // Simulate a visible batch before its write call returns.
                        published.send(()).unwrap();
                        wait.recv().unwrap();
                        Ok::<_, ()>(())
                    })
                    .unwrap();
            });
            visible.recv().unwrap();
            assert!(db.revisions.read()[&1].try_write().is_none());
            assert_eq!(before[2], token(3));
            let read = scope.spawn(|| token(1));
            resume.send(()).unwrap();
            assert_ne!(prior, read.join().unwrap());
        });
    }
}
