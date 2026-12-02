//! The storage engine's vocabulary, owned by SoliDB.
//!
//! Collection code talks to the engine in these types — iteration modes,
//! read options, errors, pinned reads — instead of the engine's own, so
//! that the engine underneath can change without touching it. The engine is
//! solistore (github.com/solisoft/solistore, feature `engine-solistore`, on
//! by default). RocksDB was the other one until 3.3.0; a directory of it is
//! refused with the way to convert it (see [`open`]).

use std::fmt;
use std::ops::Deref;

use solidb_types::DbError;

pub mod memory_limit;
pub mod profile;

mod select;
#[cfg(feature = "engine-solistore")]
pub mod solistore;

pub use select::{open, open_sync_log, EngineKind};

#[cfg(not(feature = "engine-solistore"))]
compile_error!(
    "SoliDB needs its storage engine: keep the default features, or name \
     `engine-solistore` with --no-default-features"
);

/// Which way an iterator walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Reverse,
}

/// Where an iterator starts. `From` keys are logical (keyspace-relative).
#[derive(Debug, Clone, Copy)]
pub enum IterMode<'a> {
    /// The first key, walking forward.
    Start,
    /// The last key, walking backward.
    End,
    /// The first key at or after this one (`Forward`), or the last at or
    /// before it (`Reverse`).
    From(&'a [u8], Direction),
}

impl<'a> IterMode<'a> {
    #[cfg(feature = "engine-solistore")]
    pub fn to_solistore(self) -> ::solistore::IteratorMode<'a> {
        use ::solistore::{Direction as D, IteratorMode as M};
        match self {
            IterMode::Start => M::Start,
            IterMode::End => M::End,
            IterMode::From(key, Direction::Forward) => M::From(key, D::Forward),
            IterMode::From(key, Direction::Reverse) => M::From(key, D::Reverse),
        }
    }
}

/// Read options for a scan. Bounds set here are *physical* keys; collection
/// code bounds its scans with the keyspace iterators instead.
#[derive(Debug, Clone, Default)]
pub struct KvReadOptions {
    readahead: usize,
    lower: Option<Vec<u8>>,
    upper: Option<Vec<u8>>,
}

impl KvReadOptions {
    /// Bytes to read ahead for a long sequential scan (0: none). An engine
    /// that reads with `pread` and relies on the OS may ignore it.
    pub fn set_readahead_size(&mut self, bytes: usize) {
        self.readahead = bytes;
    }

    /// Inclusive physical lower bound.
    pub fn set_iterate_lower_bound(&mut self, key: Vec<u8>) {
        self.lower = Some(key);
    }

    /// Exclusive physical upper bound.
    pub fn set_iterate_upper_bound(&mut self, key: Vec<u8>) {
        self.upper = Some(key);
    }

    #[cfg(feature = "engine-solistore")]
    pub fn to_solistore(&self) -> ::solistore::ReadOptions {
        // Readahead does not apply: solistore reads with pread and lets the
        // OS read ahead.
        ::solistore::ReadOptions {
            lower_bound: self.lower.clone(),
            upper_bound: self.upper.clone(),
            ..Default::default()
        }
    }
}

/// An error from the storage engine.
#[derive(Debug, Clone)]
pub struct KvError(String);

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KvError {}

#[cfg(feature = "engine-solistore")]
impl From<::solistore::Error> for KvError {
    fn from(e: ::solistore::Error) -> Self {
        KvError(e.to_string())
    }
}

impl KvError {
    pub fn new(message: impl Into<String>) -> Self {
        KvError(message.into())
    }
}

impl From<KvError> for DbError {
    fn from(e: KvError) -> Self {
        DbError::InternalError(e.0)
    }
}

/// A value read without copying it out of the engine's cache.
pub enum KvPinned<'a> {
    /// Never built: holds the lifetime that only RocksDB's variant used,
    /// in a binary without it (card #992).
    #[doc(hidden)]
    Unused(std::marker::PhantomData<&'a ()>, std::convert::Infallible),

    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::Bytes),
}

impl Deref for KvPinned<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            #[cfg(feature = "engine-solistore")]
            KvPinned::Solistore(bytes) => bytes,
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }
}

impl AsRef<[u8]> for KvPinned<'_> {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

// ---------------------------------------------------------------- the engine

/// Write options: `sync` makes the write durable before it returns.
#[derive(Debug, Clone, Copy, Default)]
pub struct KvWriteOptions {
    sync: bool,
}

impl KvWriteOptions {
    pub fn set_sync(&mut self, sync: bool) {
        self.sync = sync;
    }

    /// Options with `sync` set.
    pub fn synced() -> Self {
        KvWriteOptions { sync: true }
    }

    #[cfg(feature = "engine-solistore")]
    fn to_solistore(self) -> ::solistore::WriteOptions {
        ::solistore::WriteOptions { sync: self.sync }
    }
}

/// Memory the engine holds, database-wide.
#[derive(Debug, Clone, Copy, Default)]
pub struct KvMemory {
    /// Live memtables.
    pub memtable_bytes: u64,
    /// Live memtables plus sealed ones waiting for a flush.
    pub memtable_total_bytes: u64,
    /// Index and filter blocks of open table files.
    pub table_readers_bytes: u64,
    /// Table files on disk.
    pub table_files: u64,
    pub block_cache_bytes: u64,
    /// Part of the block cache that cannot be evicted (0 where the engine
    /// does not pin).
    pub block_cache_pinned_bytes: u64,
}

/// The storage engine: a set of named column families of ordered keys.
/// Method names follow RocksDB's, so code reads the same whichever engine
/// is underneath; the types are SoliDB's. Methods without `_cf` act on the
/// default column family.
pub struct Kv {
    engine: Engine,
}

enum Engine {
    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::Db),
}

#[cfg(feature = "engine-solistore")]
impl From<::solistore::Db> for Kv {
    fn from(db: ::solistore::Db) -> Self {
        Kv {
            engine: Engine::Solistore(db),
        }
    }
}

impl Kv {
    pub fn engine_kind(&self) -> EngineKind {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(_) => EngineKind::Solistore,
        }
    }

    pub fn cf_handle(&self, name: &str) -> Option<KvCf<'_>> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => db.cf_handle(name).map(KvCf::Solistore),
        }
    }

    /// The default column family.
    pub fn default_cf(&self) -> KvCf<'_> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => KvCf::Solistore(db.default_cf()),
        }
    }

    pub fn cf_names(&self) -> Vec<String> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => db.cf_names(),
        }
    }

    // ---- reads

    pub fn get<K: AsRef<[u8]>>(&self, key: K) -> Result<Option<Vec<u8>>, KvError> {
        self.get_cf(&self.default_cf(), key)
    }

    pub fn get_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<Option<Vec<u8>>, KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => Ok(db.get(h, key)?.map(|v| v.to_vec())),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    pub fn get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
    ) -> Result<Option<KvPinned<'_>>, KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                Ok(db.get(h, key)?.map(KvPinned::Solistore))
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Several keys of one column family at once, read at one point in
    /// time, without copying the values: RocksDB's batched `MultiGet`
    /// (one super-version, filters probed per batch) and pinned slices, or
    /// solistore's shared buffers. In the order of `keys`.
    pub fn multi_get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        keys: &[K],
    ) -> Vec<Result<Option<KvPinned<'_>>, KvError>> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => match db.multi_get(h, keys) {
                Ok(values) => values
                    .into_iter()
                    .map(|v| Ok(v.map(KvPinned::Solistore)))
                    .collect(),
                Err(e) => {
                    let e = KvError::from(e);
                    keys.iter().map(|_| Err(e.clone())).collect()
                }
            },
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Several keys at once, read at one point in time.
    pub fn multi_get_cf<'c, 'h: 'c, K: AsRef<[u8]>>(
        &self,
        keys: impl IntoIterator<Item = (&'c KvCf<'h>, K)>,
    ) -> Vec<Result<Option<Vec<u8>>, KvError>> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => solistore::multi_get(db, keys),
        }
    }

    // ---- writes

    pub fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&self, key: K, value: V) -> Result<(), KvError> {
        self.put_cf(&self.default_cf(), key, value)
    }

    pub fn put_cf<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
        value: V,
    ) -> Result<(), KvError> {
        self.put_cf_opt(cf, key, value, &KvWriteOptions::default())
    }

    pub fn put_cf_opt<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
        value: V,
        opts: &KvWriteOptions,
    ) -> Result<(), KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                let mut batch = ::solistore::WriteBatch::new();
                batch.put(h, key, value);
                Ok(db.write_opt(batch, &opts.to_solistore())?)
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    pub fn delete<K: AsRef<[u8]>>(&self, key: K) -> Result<(), KvError> {
        self.delete_cf(&self.default_cf(), key)
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<(), KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => Ok(db.delete(h, key)?),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Apply a batch atomically.
    pub fn write(&self, batch: KvBatch) -> Result<(), KvError> {
        self.write_opt(batch, &KvWriteOptions::default())
    }

    pub fn write_opt(&self, batch: KvBatch, opts: &KvWriteOptions) -> Result<(), KvError> {
        match (&self.engine, batch) {
            (_, KvBatch::Empty) => Ok(()),
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvBatch::Solistore(b)) => {
                Ok(db.write_opt(b, &opts.to_solistore())?)
            }
        }
    }

    // ---- iterators

    pub fn iterator(&self, mode: IterMode) -> KvIter<'_> {
        self.iterator_cf(&self.default_cf(), mode)
    }

    /// Seek to `prefix` in the default column family and walk forward to its
    /// end; the caller stops when keys no longer start with it.
    pub fn prefix_iterator<P: AsRef<[u8]>>(&self, prefix: P) -> KvIter<'_> {
        self.iterator(IterMode::From(prefix.as_ref(), Direction::Forward))
    }

    pub fn iterator_cf(&self, cf: &KvCf, mode: IterMode) -> KvIter<'_> {
        self.iterator_cf_opt(cf, KvReadOptions::default(), mode)
    }

    pub fn iterator_cf_opt<'a>(
        &'a self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        mode: IterMode,
    ) -> KvIter<'a> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                match db.iterator_opt(h, opts.to_solistore(), mode.to_solistore()) {
                    Ok(it) => KvIter::Solistore(it),
                    Err(e) => KvIter::Failed(Some(e.into())),
                }
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Walk forward from `start` (physical) within the bounds of `opts`,
    /// calling `f` with each key and value until it returns `false`. The
    /// slices are borrowed from the engine: on RocksDB nothing is copied
    /// (the iterator item of [`Self::iterator_cf_opt`] copies both); on
    /// solistore the value is a slice of the cached block, and the key the
    /// iterator's own copy. For long scans that look at each entry once.
    ///
    /// With `snapshot`, the walk reads that point in time (see
    /// [`Self::snapshot`]) instead of the moment it starts.
    #[allow(unused_mut, unused_variables)]
    pub fn for_each_cf_opt(
        &self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        start: &[u8],
        snapshot: Option<&KvSnapshot<'_>>,
        mut f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                let mut read = opts.to_solistore();
                read.snapshot = match snapshot {
                    Some(KvSnapshot::Solistore(s)) => Some(s.clone()),
                    None => None,
                    #[allow(unreachable_patterns)]
                    _ => unreachable!("solistore is the only engine"),
                };
                let mode = ::solistore::IteratorMode::From(start, ::solistore::Direction::Forward);
                // Borrowed entries: no copy and no allocation per entry.
                Ok(db.for_each(h, read, mode, f)?)
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Seek to `prefix` and walk forward to the end of the column family;
    /// the caller stops when keys no longer start with it (RocksDB's
    /// `prefix_iterator_cf` without a prefix extractor).
    pub fn prefix_iterator_cf<'a, P: AsRef<[u8]>>(
        &'a self,
        cf: &KvCf<'_>,
        prefix: P,
    ) -> KvIter<'a> {
        self.iterator_cf(cf, IterMode::From(prefix.as_ref(), Direction::Forward))
    }

    // ---- maintenance

    pub fn compact_range<S: AsRef<[u8]>, E: AsRef<[u8]>>(&self, start: Option<S>, end: Option<E>) {
        self.compact_range_cf(&self.default_cf(), start, end)
    }

    pub fn compact_range_cf<S: AsRef<[u8]>, E: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        start: Option<S>,
        end: Option<E>,
    ) {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                let (start, end) = (
                    start.as_ref().map(|s| s.as_ref()),
                    end.as_ref().map(|e| e.as_ref()),
                );
                if let Err(e) = db.compact_range(h, start, end) {
                    tracing::warn!("compact_range on {}: {}", h.name(), e);
                }
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Approximate on-disk size of `[start, end)` (flushed data only); 0
    /// when the engine cannot say.
    pub fn approximate_size_cf(&self, cf: &KvCf, start: &[u8], end: &[u8]) -> u64 {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                db.approximate_size(h, start, end).unwrap_or(0)
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// [`Self::approximate_size_cf`] of each `[start, end)` range, unflushed
    /// writes included where the engine can estimate them; in one call on
    /// RocksDB. For choosing where to split a scan, not for accounting.
    pub fn approximate_sizes_cf(&self, cf: &KvCf, ranges: &[(Vec<u8>, Vec<u8>)]) -> Vec<u64> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => ranges
                .iter()
                .map(|(s, e)| db.approximate_size(h, s, e).unwrap_or(0))
                .collect(),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Whether [`Self::snapshot`] gives a read view: one point in time that
    /// several iterators — on several threads — can read together. Both
    /// engines have it (solistore since 0.3); an engine without one would
    /// keep its scans on one thread, each iterator reading the moment it is
    /// created.
    pub fn supports_snapshot(&self) -> bool {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(_) => true,
        }
    }

    /// A read view of the whole database as it is now, for
    /// [`Self::for_each_cf_opt`] and [`Self::split_points_cf`]; `None` when
    /// the engine has none (see [`Self::supports_snapshot`]). Released when
    /// dropped; while it lives, the engine keeps what it reads (RocksDB the
    /// old versions, solistore the memtables and table files of the time).
    pub fn snapshot(&self) -> Option<KvSnapshot<'_>> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => Some(KvSnapshot::Solistore(db.snapshot())),
        }
    }

    /// Keys (physical) that cut `[lo, hi)` of `cf` into about `n` parts of
    /// equal size, as `snapshot` reads it: at most `n - 1`, increasing and
    /// strictly inside. `None` when the engine cannot say (RocksDB: the
    /// caller places the cuts from size estimates); an empty list when the
    /// range is too small to cut.
    pub fn split_points_cf(
        &self,
        cf: &KvCf,
        lo: &[u8],
        hi: &[u8],
        n: usize,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> Option<Vec<Vec<u8>>> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(h)) => {
                let points = match snapshot {
                    Some(KvSnapshot::Solistore(s)) => s.split_points(h, lo, hi, n),
                    None => db.split_points(h, lo, hi, n),
                    #[allow(unreachable_patterns)]
                    _ => unreachable!("solistore is the only engine"),
                };
                points.ok()
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Write a batch and return once it is visible, without waiting for
    /// an fsync, whatever the engine's durability: solistore with
    /// `SOLIDB_DURABILITY=full` fsyncs every other write before it returns.
    /// The write is durable once a later [`Self::sync_wal`] has returned.
    /// For a write made under a lock that must not be held across an fsync
    /// (a counter's): nothing may acknowledge it before that sync.
    pub fn write_unsynced(&self, batch: KvBatch) -> Result<(), KvError> {
        match (&self.engine, batch) {
            (_, KvBatch::Empty) => Ok(()),
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvBatch::Solistore(b)) => Ok(db.write_unsynced(b)?),
        }
    }

    /// Make every write that has returned durable.
    pub fn sync_wal(&self) -> Result<(), KvError> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => db.sync_wal().map_err(Into::into),
        }
    }

    /// Whether every ordinary write is fsynced before it returns
    /// (solistore with `SOLIDB_DURABILITY=full`).
    pub fn syncs_every_write(&self) -> bool {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(_) => solistore::syncs_every_write(),
        }
    }

    pub fn flush(&self) -> Result<(), KvError> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => Ok(db.flush()?),
        }
    }

    pub fn flush_cf(&self, cf: &KvCf) -> Result<(), KvError> {
        match (&self.engine, cf) {
            // One LSM for every column family: a flush covers them all.
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(db), KvCf::Solistore(_)) => Ok(db.flush()?),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    pub fn drop_cf(&self, name: &str) -> Result<(), KvError> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => Ok(db.drop_cf(name)?),
        }
    }

    /// Create a column family. Only the 1.x per-collection layout creates
    /// them at run time; this goes with it.
    pub fn create_cf(&self, name: &str) -> Result<(), KvError> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => db.create_cf(name).map(drop).map_err(Into::into),
        }
    }

    /// Drop the table files wholly inside `[from, to)` without compacting.
    /// Used by the 1.x migration to free space as it goes; solistore never
    /// holds a 1.x layout.
    #[allow(unused_mut, unused_variables)]
    pub fn delete_file_in_range_cf(
        &self,
        cf: &KvCf,
        from: &[u8],
        to: &[u8],
    ) -> Result<(), KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(_), KvCf::Solistore(_)) => Ok(()),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// An integer property of one column family (RocksDB's `rocksdb.*`
    /// names); `Ok(None)` when the engine has no such figure. solistore
    /// keeps its figures database-wide: see [`Kv::memory`].
    #[allow(unused_mut, unused_variables)]
    pub fn property_int_value_cf(&self, cf: &KvCf, name: &str) -> Result<Option<u64>, KvError> {
        match (&self.engine, cf) {
            #[cfg(feature = "engine-solistore")]
            (Engine::Solistore(_), KvCf::Solistore(_)) => Ok(None),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Memory held by the engine. RocksDB's figures are per column family
    /// and summed over `cfs`; its block cache is shared and read once.
    #[allow(unused_mut, unused_variables)]
    pub fn memory(&self, cfs: &[String]) -> KvMemory {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => solistore::memory(db),
        }
    }

    /// Cumulative engine counters, for `/metrics`: name, help, value.
    /// RocksDB's flush and compaction volumes are read from its per-family
    /// statistics text, so they are in steps of 0.01 GB.
    pub fn engine_counters(&self) -> Vec<(&'static str, &'static str, u64)> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => {
                let s = db.stats();
                vec![
                    (
                        "wal_bytes",
                        "Bytes appended to write-ahead logs",
                        s.wal_bytes,
                    ),
                    ("wal_fsyncs", "Write-ahead log fsyncs", s.wal_fsyncs),
                    ("commit_groups", "Commit groups written", s.commit_groups),
                    (
                        "committed_batches",
                        "Batches committed",
                        s.committed_batches,
                    ),
                    ("flushes", "Memtable flushes", s.flushes),
                    ("flush_bytes", "Bytes written by flushes", s.flushed_bytes),
                    ("compactions", "Compactions", s.compactions),
                    (
                        "compaction_read_bytes",
                        "Bytes read by compactions",
                        s.compaction_read_bytes,
                    ),
                    (
                        "compaction_write_bytes",
                        "Bytes written by compactions",
                        s.compaction_written_bytes,
                    ),
                    (
                        "compaction_micros",
                        "Time spent compacting",
                        s.compaction_micros,
                    ),
                    (
                        "l0_slowdowns",
                        "Commit groups delayed by level-0 backlog",
                        s.l0_slowdowns,
                    ),
                    (
                        "l0_stop_micros",
                        "Time writers were stopped by level-0 backlog",
                        s.l0_stop_micros,
                    ),
                    (
                        "memtable_wait_micros",
                        "Time writers waited for a memtable flush",
                        s.memtable_wait_micros,
                    ),
                ]
            }
        }
    }

    /// A consistent copy of the whole database at `target` (hard links),
    /// with the `ENGINE` file that says how to open it.
    pub fn checkpoint(&self, target: &std::path::Path) -> Result<(), KvError> {
        match &self.engine {
            #[cfg(feature = "engine-solistore")]
            Engine::Solistore(db) => db.checkpoint(target)?,
        }
        select::record(target, self.engine_kind())
    }
}

/// One point in time of a [`Kv`], which several scans (and threads) can read
/// together: see [`Kv::snapshot`].
pub enum KvSnapshot<'a> {
    /// Never built: holds the lifetime that only RocksDB's variant used,
    /// in a binary without it (card #992).
    #[doc(hidden)]
    Unused(std::marker::PhantomData<&'a ()>, std::convert::Infallible),

    /// Holds its own `Arc`s: cheap to clone, and not tied to the `Kv`.
    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::Snapshot),
}

/// A handle on one column family of a [`Kv`].
pub enum KvCf<'a> {
    /// Never built: holds the lifetime that only RocksDB's variant used,
    /// in a binary without it (card #992).
    #[doc(hidden)]
    Unused(std::marker::PhantomData<&'a ()>, std::convert::Infallible),

    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::ColumnFamily),
}

/// Writes applied together by [`Kv::write`]. A batch takes its engine from
/// the first column family written to it, so `KvBatch::default()` needs no
/// database.
#[derive(Default)]
pub enum KvBatch {
    #[default]
    Empty,
    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::WriteBatch),
}

impl KvBatch {
    /// Add `other`'s operations after this batch's own, to write the two as
    /// one. `Err(other)` where the engine has no way to (RocksDB), or the
    /// two are not of one engine.
    pub fn append(&mut self, other: KvBatch) -> Result<(), KvBatch> {
        match (&mut *self, other) {
            (_, KvBatch::Empty) => Ok(()),
            (KvBatch::Empty, other) => {
                *self = other;
                Ok(())
            }
            #[cfg(feature = "engine-solistore")]
            (KvBatch::Solistore(mine), KvBatch::Solistore(other)) => {
                mine.append(other);
                Ok(())
            }
            #[allow(unreachable_patterns)]
            (_, other) => Err(other),
        }
    }

    fn for_cf(&mut self, cf: &KvCf) -> &mut Self {
        if let KvBatch::Empty = self {
            *self = match cf {
                #[cfg(feature = "engine-solistore")]
                KvCf::Solistore(_) => KvBatch::Solistore(::solistore::WriteBatch::new()),
                #[allow(unreachable_patterns)]
                _ => unreachable!("solistore is the only engine"),
            };
        }
        self
    }

    pub fn put_cf<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K, value: V) {
        match (self.for_cf(cf), cf) {
            #[cfg(feature = "engine-solistore")]
            (KvBatch::Solistore(b), KvCf::Solistore(h)) => b.put(h, key, value),
            #[cfg(not(feature = "engine-solistore"))]
            (KvBatch::Empty, _) => unreachable!("typed by for_cf"),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K) {
        match (self.for_cf(cf), cf) {
            #[cfg(feature = "engine-solistore")]
            (KvBatch::Solistore(b), KvCf::Solistore(h)) => b.delete(h, key),
            #[cfg(not(feature = "engine-solistore"))]
            (KvBatch::Empty, _) => unreachable!("typed by for_cf"),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    pub fn delete_range_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, from: K, to: K) {
        match (self.for_cf(cf), cf) {
            #[cfg(feature = "engine-solistore")]
            (KvBatch::Solistore(b), KvCf::Solistore(h)) => b.delete_range(h, from, to),
            #[cfg(not(feature = "engine-solistore"))]
            (KvBatch::Empty, _) => unreachable!("typed by for_cf"),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }

    /// Number of operations.
    pub fn len(&self) -> usize {
        match self {
            KvBatch::Empty => 0,
            #[cfg(feature = "engine-solistore")]
            KvBatch::Solistore(b) => b.len() as usize,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Size of the batch's encoding in bytes.
    pub fn size_in_bytes(&self) -> usize {
        match self {
            KvBatch::Empty => 0,
            #[cfg(feature = "engine-solistore")]
            KvBatch::Solistore(b) => b.size_in_bytes(),
        }
    }
}

/// An iterator over one column family: physical keys and values.
#[allow(clippy::large_enum_variant)]
pub enum KvIter<'a> {
    /// Never built: holds the lifetime that only RocksDB's variant used,
    /// in a binary without it (card #992).
    #[doc(hidden)]
    Unused(std::marker::PhantomData<&'a ()>, std::convert::Infallible),

    #[cfg(feature = "engine-solistore")]
    Solistore(::solistore::DbIterator),
    /// The iterator could not be created; yields the error once.
    #[cfg(feature = "engine-solistore")]
    Failed(Option<KvError>),
}

impl Iterator for KvIter<'_> {
    type Item = Result<(bytes::Bytes, bytes::Bytes), KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            #[cfg(feature = "engine-solistore")]
            KvIter::Solistore(it) => it.next().map(|r| r.map_err(KvError::from)),
            #[cfg(feature = "engine-solistore")]
            KvIter::Failed(e) => e.take().map(Err),
            #[allow(unreachable_patterns)]
            _ => unreachable!("solistore is the only engine"),
        }
    }
}
