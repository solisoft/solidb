//! The storage engine's vocabulary, owned by SoliDB.
//!
//! Collection code talks to the engine in these types — iteration modes,
//! read options, errors, pinned reads — instead of the engine's own, so
//! that the engine underneath can change without touching it. The engine is
//! solistore (github.com/solisoft/solistore). RocksDB was the other one until
//! 3.3.0; a directory of it is refused with the way to convert it (see
//! [`open`]). The feature `engine-solistore` is kept, empty, for the build
//! lines that name it.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

use solidb_types::DbError;

pub mod memory_limit;
pub mod profile;
pub mod tallies;

mod revisions;
pub use revisions::{
    CollectionChanges, DOC_PREFIX, ROW_POLICY_META_KEY, SHARD_CONFIG_KEY, SHARED_CF,
};
#[cfg(feature = "engine-solistore")]
mod select;
#[cfg(feature = "engine-solistore")]
pub mod solistore;
#[cfg(feature = "engine-solistore")]
pub use select::{open, open_sync_log, EngineKind};

#[cfg(not(feature = "engine-solistore"))]
pub mod memory;
#[cfg(not(feature = "engine-solistore"))]
pub use memory::{
    open, open_sync_log, EngineKind, Kv, KvBatch, KvCf, KvIter, KvPinned, KvSnapshot,
};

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
#[cfg(feature = "engine-solistore")]
pub struct KvPinned<'a>(::solistore::Bytes, PhantomData<&'a ()>);

#[cfg(feature = "engine-solistore")]
impl Deref for KvPinned<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(feature = "engine-solistore")]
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
/// Method names follow those of RocksDB, the engine it replaced; the types
/// are SoliDB's.
/// Methods without `_cf` act on the default column family.
#[cfg(feature = "engine-solistore")]
pub struct Kv {
    revisions: revisions::Registry,
    change_limit: std::sync::atomic::AtomicUsize,
    tallies: tallies::Registry,
    db: ::solistore::Db,
}

#[cfg(feature = "engine-solistore")]
impl From<::solistore::Db> for Kv {
    fn from(db: ::solistore::Db) -> Self {
        Kv {
            db,
            revisions: Default::default(),
            change_limit: Default::default(),
            tallies: Default::default(),
        }
    }
}

#[cfg(feature = "engine-solistore")]
impl Kv {
    pub fn engine_kind(&self) -> EngineKind {
        EngineKind::Solistore
    }

    pub fn cf_handle(&self, name: &str) -> Option<KvCf<'_>> {
        self.db
            .cf_handle(name)
            .map(|cf| KvCf(cf, &self.tallies, &self.change_limit))
    }

    /// The default column family.
    pub fn default_cf(&self) -> KvCf<'_> {
        KvCf(self.db.default_cf(), &self.tallies, &self.change_limit)
    }

    pub fn cf_names(&self) -> Vec<String> {
        self.db.cf_names()
    }

    // ---- reads

    pub fn get<K: AsRef<[u8]>>(&self, key: K) -> Result<Option<Vec<u8>>, KvError> {
        self.get_cf(&self.default_cf(), key)
    }

    pub fn get_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<Option<Vec<u8>>, KvError> {
        Ok(self.db.get(&cf.0, key)?.map(|v| v.to_vec()))
    }

    pub fn get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
    ) -> Result<Option<KvPinned<'_>>, KvError> {
        Ok(self.db.get(&cf.0, key)?.map(|v| KvPinned(v, PhantomData)))
    }

    /// Several keys of one column family at once, read at one point in
    /// time, without copying the values (solistore's shared buffers). In
    /// the order of `keys`.
    pub fn multi_get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        keys: &[K],
    ) -> Vec<Result<Option<KvPinned<'_>>, KvError>> {
        match self.db.multi_get(&cf.0, keys) {
            Ok(values) => values
                .into_iter()
                .map(|v| Ok(v.map(|v| KvPinned(v, PhantomData))))
                .collect(),
            Err(e) => {
                let e = KvError::from(e);
                keys.iter().map(|_| Err(e.clone())).collect()
            }
        }
    }

    /// Several keys at once, read at one point in time.
    pub fn multi_get_cf<'c, 'h: 'c, K: AsRef<[u8]>>(
        &self,
        keys: impl IntoIterator<Item = (&'c KvCf<'h>, K)>,
    ) -> Vec<Result<Option<Vec<u8>>, KvError>> {
        solistore::multi_get(&self.db, keys)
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
        let mut batch = KvBatch::default();
        batch.put_cf(cf, key, value);
        self.write_opt(batch, opts)
    }

    pub fn delete<K: AsRef<[u8]>>(&self, key: K) -> Result<(), KvError> {
        self.delete_cf(&self.default_cf(), key)
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<(), KvError> {
        let mut batch = KvBatch::default();
        batch.delete_cf(cf, key);
        self.write(batch)
    }

    /// Apply a batch atomically.
    pub fn write(&self, batch: KvBatch) -> Result<(), KvError> {
        self.write_opt(batch, &KvWriteOptions::default())
    }

    pub fn write_opt(&self, batch: KvBatch, opts: &KvWriteOptions) -> Result<(), KvError> {
        if batch.is_empty() {
            return Ok(());
        }
        Ok(batch.1.around(self, || {
            batch
                .2
                .around(self, || self.db.write_opt(batch.0, &opts.to_solistore()))
        })?)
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
        self.iterator_cf_opt_at(cf, opts, mode, None)
    }

    /// Keep a bounded scan and its later point reads on the same committed view.
    pub fn iterator_cf_opt_at<'a>(
        &'a self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        mode: IterMode,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> KvIter<'a> {
        let mut read = opts.to_solistore();
        read.snapshot = snapshot.map(|s| s.0.clone());
        let inner = match self.db.iterator_opt(&cf.0, read, mode.to_solistore()) {
            Ok(it) => IterState::Open(it),
            Err(e) => IterState::Failed(Some(e.into())),
        };
        KvIter(inner, PhantomData)
    }

    /// Walk forward from `start` (physical) within the bounds of `opts`,
    /// calling `f` with each key and value until it returns `false`. The
    /// value is a slice of the cached block and the key the iterator's own
    /// copy, where the iterator item of [`Self::iterator_cf_opt`] copies
    /// both. For long scans that look at each entry once.
    ///
    /// With `snapshot`, the walk reads that point in time (see
    /// [`Self::snapshot`]) instead of the moment it starts.
    pub fn for_each_cf_opt(
        &self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        start: &[u8],
        snapshot: Option<&KvSnapshot<'_>>,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), KvError> {
        let mut read = opts.to_solistore();
        read.snapshot = snapshot.map(|s| s.0.clone());
        let mode = ::solistore::IteratorMode::From(start, ::solistore::Direction::Forward);
        // Borrowed entries: no copy and no allocation per entry.
        Ok(self.db.for_each(&cf.0, read, mode, f)?)
    }

    /// Seek to `prefix` and walk forward to the end of the column family;
    /// the caller stops when keys no longer start with it.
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
        let (start, end) = (
            start.as_ref().map(|s| s.as_ref()),
            end.as_ref().map(|e| e.as_ref()),
        );
        if let Err(e) = self.db.compact_range(&cf.0, start, end) {
            tracing::warn!("compact_range on {}: {}", cf.0.name(), e);
        }
    }

    /// Approximate on-disk size of `[start, end)` (flushed data only); 0
    /// when the engine cannot say.
    pub fn approximate_size_cf(&self, cf: &KvCf, start: &[u8], end: &[u8]) -> u64 {
        self.db.approximate_size(&cf.0, start, end).unwrap_or(0)
    }

    /// [`Self::approximate_size_cf`] of each `[start, end)` range. For
    /// choosing where to split a scan, not for accounting.
    pub fn approximate_sizes_cf(&self, cf: &KvCf, ranges: &[(Vec<u8>, Vec<u8>)]) -> Vec<u64> {
        ranges
            .iter()
            .map(|(s, e)| self.approximate_size_cf(cf, s, e))
            .collect()
    }

    /// Whether [`Self::snapshot`] gives a read view: one point in time that
    /// several iterators, on several threads, can read together. solistore
    /// has had one since 0.3.
    pub fn supports_snapshot(&self) -> bool {
        true
    }

    /// A read view of the whole database as it is now, for
    /// [`Self::for_each_cf_opt`] and [`Self::split_points_cf`]. Released when
    /// dropped; while it lives, the engine keeps the memtables and table
    /// files of the time.
    pub fn snapshot(&self) -> Option<KvSnapshot<'_>> {
        Some(KvSnapshot(self.db.snapshot(), PhantomData))
    }

    /// Keys (physical) that cut `[lo, hi)` of `cf` into about `n` parts of
    /// equal size, as `snapshot` reads it: at most `n - 1`, increasing and
    /// strictly inside. `None` when the engine cannot say; an empty list
    /// when the range is too small to cut.
    pub fn split_points_cf(
        &self,
        cf: &KvCf,
        lo: &[u8],
        hi: &[u8],
        n: usize,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> Option<Vec<Vec<u8>>> {
        match snapshot {
            Some(s) => s.0.split_points(&cf.0, lo, hi, n),
            None => self.db.split_points(&cf.0, lo, hi, n),
        }
        .ok()
    }

    /// Write a batch and return once it is visible, without waiting for
    /// an fsync, whatever the engine's durability: solistore with
    /// `SOLIDB_DURABILITY=full` fsyncs every other write before it returns.
    /// The write is durable once a later [`Self::sync_wal`] has returned.
    /// For a write made under a lock that must not be held across an fsync
    /// (a counter's): nothing may acknowledge it before that sync.
    pub fn write_unsynced(&self, batch: KvBatch) -> Result<(), KvError> {
        if batch.is_empty() {
            return Ok(());
        }
        Ok(batch.1.around(self, || {
            batch.2.around(self, || self.db.write_unsynced(batch.0))
        })?)
    }

    /// Make every write that has returned durable.
    pub fn sync_wal(&self) -> Result<(), KvError> {
        self.db.sync_wal().map_err(Into::into)
    }

    /// Whether every ordinary write is fsynced before it returns
    /// (solistore with `SOLIDB_DURABILITY=full`).
    pub fn syncs_every_write(&self) -> bool {
        solistore::syncs_every_write()
    }

    pub fn flush(&self) -> Result<(), KvError> {
        Ok(self.db.flush()?)
    }

    /// One LSM for every column family: a flush covers them all.
    pub fn flush_cf(&self, _cf: &KvCf) -> Result<(), KvError> {
        self.flush()
    }

    pub fn drop_cf(&self, name: &str) -> Result<(), KvError> {
        Ok(self.db.drop_cf(name)?)
    }

    /// Create a column family. Only the 1.x per-collection layout creates
    /// them at run time; this goes with it.
    pub fn create_cf(&self, name: &str) -> Result<(), KvError> {
        self.db.create_cf(name).map(drop).map_err(Into::into)
    }

    /// Memory held by the engine, database-wide (`cfs` is not needed).
    pub fn memory(&self, _cfs: &[String]) -> KvMemory {
        solistore::memory(&self.db)
    }

    /// Cumulative engine counters, for `/metrics`: name, help, value.
    pub fn engine_counters(&self) -> Vec<(&'static str, &'static str, u64)> {
        {
            {
                let s = self.db.stats();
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
        self.db.checkpoint(target)?;
        select::record(target, self.engine_kind())
    }
}

/// One point in time of a [`Kv`], which several scans (and threads) can read
/// together: see [`Kv::snapshot`]. Holds its own `Arc`s: cheap to clone, and
/// not tied to the `Kv`.
#[cfg(feature = "engine-solistore")]
pub struct KvSnapshot<'a>(::solistore::Snapshot, PhantomData<&'a ()>);

#[cfg(feature = "engine-solistore")]
impl KvSnapshot<'_> {
    /// Point reads in input order at the same sequence as an earlier scan.
    pub fn multi_get_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf<'_>,
        keys: &[K],
    ) -> Result<Vec<Option<bytes::Bytes>>, KvError> {
        Ok(self.0.multi_get(&cf.0, keys)?)
    }
}

/// A handle on one column family of a [`Kv`].
#[cfg(feature = "engine-solistore")]
pub struct KvCf<'a>(
    ::solistore::ColumnFamily,
    &'a tallies::Registry,
    &'a std::sync::atomic::AtomicUsize,
);

#[cfg(feature = "engine-solistore")]
impl KvCf<'_> {
    pub(crate) fn solistore(&self) -> &::solistore::ColumnFamily {
        &self.0
    }
    pub(crate) fn name(&self) -> &str {
        self.0.name()
    }
}

/// Writes applied together by [`Kv::write`].
#[cfg(feature = "engine-solistore")]
pub struct KvBatch(
    ::solistore::WriteBatch,
    tallies::Changes,
    revisions::Changes,
);

#[cfg(feature = "engine-solistore")]
impl Default for KvBatch {
    fn default() -> Self {
        KvBatch(
            ::solistore::WriteBatch::new(),
            Default::default(),
            Default::default(),
        )
    }
}

#[cfg(feature = "engine-solistore")]
impl KvBatch {
    /// Add `other`'s operations after this batch's own, to write the two as
    /// one. Always `Ok` with one engine; the `Result` stays for its callers.
    pub fn append(&mut self, other: KvBatch) -> Result<(), KvBatch> {
        self.0.append(other.0);
        self.1.append(other.1);
        self.2.append(other.2);
        Ok(())
    }

    pub fn put_cf<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K, value: V) {
        self.2.record(cf, key.as_ref(), true);
        self.1.record(cf, key.as_ref(), None);
        self.0.put(&cf.0, key, value)
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K) {
        self.2.record(cf, key.as_ref(), false);
        self.1.record(cf, key.as_ref(), None);
        self.0.delete(&cf.0, key)
    }

    pub fn delete_range_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, from: K, to: K) {
        self.2.range(cf, from.as_ref(), to.as_ref());
        self.1.record(cf, from.as_ref(), Some(to.as_ref()));
        self.0.delete_range(&cf.0, from, to)
    }

    /// Number of operations.
    pub fn len(&self) -> usize {
        self.0.len() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Size of the batch's encoding in bytes.
    pub fn size_in_bytes(&self) -> usize {
        self.0.size_in_bytes()
    }
}

/// An iterator over one column family: physical keys and values.
#[cfg(feature = "engine-solistore")]
pub struct KvIter<'a>(IterState, PhantomData<&'a ()>);

#[cfg(feature = "engine-solistore")]
#[allow(clippy::large_enum_variant)]
enum IterState {
    Open(::solistore::DbIterator),
    /// The iterator could not be created; yields the error once.
    Failed(Option<KvError>),
}

#[cfg(feature = "engine-solistore")]
impl Iterator for KvIter<'_> {
    type Item = Result<(bytes::Bytes, bytes::Bytes), KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            IterState::Open(it) => it.next().map(|r| r.map_err(KvError::from)),
            IterState::Failed(e) => e.take().map(Err),
        }
    }
}
