//! Keyspaces: where a collection's keys live.
//!
//! A collection used to be one RocksDB column family, and every create or drop
//! of one rewrote and fsynced the whole OPTIONS file — a cost proportional to
//! the instance's total collection count (≈0.2 s per create at 1,232
//! collections). A keyspace decouples the two:
//!
//! - **Legacy**: the collection's own column family, keys stored as-is. What
//!   1.x wrote, and what a 2.0 instance still reads until the startup
//!   migration has moved the collection.
//! - **Shared**: the single [`SHARED_CF`] column family, every key prefixed by
//!   eight bytes — the database id then the collection id, both big-endian
//!   `u32`. Ids are never reused, so a dropped-then-recreated collection gets
//!   a fresh, empty range, and dropping a whole database is one range delete.
//!
//! Collection code keeps building *logical* keys (`doc:…`, `idx:…`). The
//! `*_ks` methods here are the only place the prefix is added or stripped:
//! [`KsDbExt`] mirrors the `*_cf` reads, writes and iterators of
//! [`Kv`], [`KsBatchExt`] mirrors [`KvBatch`]. A raw `*_cf` call
//! does not accept a [`KsCf`], so a site that was not converted fails to
//! compile rather than writing an unprefixed key into the shared family.
//!
//! Every shared-layout iterator is bounded to its keyspace (lower and upper
//! bound), so a scan that forgets to stop at the end of its logical prefix
//! still cannot walk into the next collection.

use crate::error::{DbError, DbResult};
use crate::storage::counters::CounterDef;
use crate::storage::kv::Kv as DB;
use crate::storage::kv::{
    Direction, IterMode, Kv, KvBatch, KvCf, KvError, KvIter, KvPinned, KvReadOptions, KvSnapshot,
};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Weak};

/// The column family every shared-layout collection lives in. No `:` in the
/// name, so a 1.x binary's registry backfill never mistakes it for a
/// collection.
pub use solidb_kv::SHARED_CF;

/// Database id of engine-level collections created without a database
/// (`StorageEngine::create_collection("bare")`).
pub const BARE_DB_ID: u32 = 0;

/// Never allocated: keeps every keyspace's exclusive upper bound
/// (`prefix + 1`) representable without a carry out of eight bytes.
pub const RESERVED_DB_ID: u32 = u32::MAX;

/// `(db_id << 32) | coll_id`.
pub type KsNum = u64;

pub fn ks_num(db_id: u32, coll_id: u32) -> KsNum {
    ((db_id as u64) << 32) | coll_id as u64
}

pub fn ks_db_id(ks: KsNum) -> u32 {
    (ks >> 32) as u32
}

/// The eight-byte key prefix of one shared keyspace, or nothing for a legacy
/// one. `Copy`, so a [`KsCf`] can carry it without borrowing the collection.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct KsPrefix {
    bytes: [u8; 8],
    len: u8,
}

impl KsPrefix {
    pub const LEGACY: KsPrefix = KsPrefix {
        bytes: [0; 8],
        len: 0,
    };

    pub fn shared(ks: KsNum) -> Self {
        KsPrefix {
            bytes: ks.to_be_bytes(),
            len: 8,
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.len == 0
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    /// The physical key for a logical one.
    #[inline]
    pub fn key(&self, logical: &[u8]) -> Vec<u8> {
        if self.len == 0 {
            return logical.to_vec();
        }
        let mut k = Vec::with_capacity(8 + logical.len());
        k.extend_from_slice(self.as_bytes());
        k.extend_from_slice(logical);
        k
    }

    /// Exclusive upper bound of the whole keyspace, `None` for legacy (the end
    /// of the column family is the end of the collection).
    pub fn upper(&self) -> Option<Vec<u8>> {
        if self.len == 0 {
            return None;
        }
        let n = u64::from_be_bytes(self.bytes);
        // RESERVED_DB_ID is never allocated, so this cannot overflow.
        Some((n + 1).to_be_bytes().to_vec())
    }

    /// Strip the prefix from a physical key read back from the engine
    /// (a slice of the same buffer, no copy).
    #[inline]
    fn strip(&self, physical: bytes::Bytes) -> bytes::Bytes {
        if self.len == 0 {
            physical
        } else {
            physical.slice(self.len as usize..)
        }
    }
}

/// Liveness shared by every handle of one keyspace. Interned per
/// (RocksDB instance, keyspace), so marking it dead reaches handles that other
/// code still holds.
#[derive(Debug, Default)]
pub struct KsState {
    pub(crate) tally: std::sync::OnceLock<Arc<crate::storage::kv::tallies::Tally>>,
    pub(crate) view_backing: std::sync::atomic::AtomicBool,
    // Shared by engine and database handles, retired with this keyspace.
    index_reads: parking_lot::RwLock<std::collections::BTreeMap<String, (AtomicU64, u64)>>,
    /// Builds of new indexes under way: `(build, index name)`
    /// (`collection::index_builds`). Reads leave these indexes out.
    index_builds: parking_lot::Mutex<Vec<(String, String)>>,
    /// The queries that may have chosen an index here, which a drop waits
    /// for (`collection::index_drops`).
    readers: parking_lot::Mutex<IndexReaders>,
    /// Vector indexes being built, by name, with what was written since
    /// (`collection::vector_builds`).
    vector_builds: parking_lot::Mutex<std::collections::BTreeMap<String, VectorWrites>>,
    dead: AtomicBool,
    /// What every commit writes to, away from `dead`, which every read and
    /// write of the keyspace loads: on one cache line, each commit would
    /// take that line from all the other cores.
    commits: OwnCacheLines<CommitState>,
    /// The collection's counter fields (`storage::counters`).
    counters: CounterSlot,
}

/// Every query holds a clone of `now` as it was when it looked an index up; a
/// drop puts another in its place and waits until the clones are gone.
#[derive(Debug, Default)]
struct IndexReaders {
    now: Arc<()>,
    before: Vec<std::sync::Weak<()>>,
}

/// What a vector index being built may have missed.
#[derive(Debug, Default)]
pub(crate) struct VectorWrites {
    /// The documents written.
    pub(crate) keys: std::collections::HashSet<String>,
    /// The collection was truncated.
    pub(crate) truncated: bool,
}

/// What every handle of a keyspace shares about its counter fields.
#[derive(Debug, Default)]
struct CounterSlot {
    /// [`COUNTERS_UNKNOWN`], [`COUNTERS_NONE`] or [`COUNTERS_SOME`]: a
    /// collection without a counter pays one load of it per insert.
    known: AtomicU8,
    defs: parking_lot::RwLock<Arc<Vec<CounterDef>>>,
    /// Held by an insert from the number it takes until its batch is
    /// written, so that numbers are stored in the order they were given
    /// and a write that fails gives its number back.
    lock: parking_lot::Mutex<()>,
}

const COUNTERS_UNKNOWN: u8 = 0;
const COUNTERS_NONE: u8 = 1;
const COUNTERS_SOME: u8 = 2;

#[derive(Debug, Default)]
struct CommitState {
    /// Moved after every committed change to the keyspace's documents or
    /// indexes (`Collection::invalidate_cached_queries`). A transaction that
    /// read a range of the collection compares it at commit.
    write_gen: AtomicU64,
    /// Moved by the changes a kept neighbourhood cannot follow one document
    /// at a time (`storage::kept`): a batch, a truncate, an index created
    /// or dropped. A single document write leaves it alone.
    coarse_gen: AtomicU64,
    /// Held shared by a transaction commit writing this keyspace, from its
    /// checks until its generation has moved; exclusively by a commit that
    /// has to find the generation unchanged. See [`ReadTracker`].
    commit_gate: parking_lot::RwLock<()>,
}

/// `T` starting on a cache line of its own (128 bytes: two lines, for the
/// adjacent-line prefetcher).
#[derive(Debug, Default)]
#[repr(align(128))]
struct OwnCacheLines<T>(T);

// A cursor executes synchronously on one worker. Attribute the first
// automatic index seek to that execution, not to unrelated concurrent traffic.
thread_local! {
    static ADVISED_SEEK: std::cell::RefCell<Option<String>> = const {std::cell::RefCell::new(None)};
}

pub fn observe_advised_seek<T>(run: impl FnOnce() -> T) -> (T, Option<String>) {
    ADVISED_SEEK.take();
    let result = run();
    (result, ADVISED_SEEK.take())
}

impl KsState {
    pub(crate) fn begin_index_build(&self, build: &str, index: &str) {
        self.index_builds
            .lock()
            .push((build.to_owned(), index.to_owned()));
    }

    pub(crate) fn end_index_build(&self, build: &str) {
        self.index_builds.lock().retain(|(b, _)| b != build);
    }

    /// What a query holds while it may read an index it looked up from here
    /// on.
    pub(crate) fn index_read(&self) -> Arc<()> {
        Arc::clone(&self.readers.lock().now)
    }

    /// The queries that looked an index up so far, each while it lives.
    pub(crate) fn index_reads_so_far(&self) -> Vec<std::sync::Weak<()>> {
        let mut readers = self.readers.lock();
        let now = std::mem::take(&mut readers.now);
        readers.before.push(Arc::downgrade(&now));
        drop(now);
        readers.before.retain(|read| read.strong_count() > 0);
        readers.before.clone()
    }

    /// Note, from now on, what is written for vector index `index`. False
    /// when it is being built already.
    pub(crate) fn begin_vector_build(&self, index: &str) -> bool {
        let mut builds = self.vector_builds.lock();
        if builds.contains_key(index) {
            return false;
        }
        builds.insert(index.to_owned(), VectorWrites::default());
        true
    }

    /// What was written since the build began, or since the last call.
    pub(crate) fn take_vector_writes(&self, index: &str) -> VectorWrites {
        let mut builds = self.vector_builds.lock();
        builds
            .get_mut(index)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// The same, and the last time: nothing is noted any more.
    pub(crate) fn end_vector_build(&self, index: &str) -> VectorWrites {
        self.vector_builds.lock().remove(index).unwrap_or_default()
    }

    pub(crate) fn vector_index_being_built(&self, index: &str) -> bool {
        self.vector_builds.lock().contains_key(index)
    }

    pub(crate) fn note_vector_write(&self, key: &str) {
        for writes in self.vector_builds.lock().values_mut() {
            writes.keys.insert(key.to_owned());
        }
    }

    pub(crate) fn note_vector_truncate(&self) {
        for writes in self.vector_builds.lock().values_mut() {
            writes.truncated = true;
        }
    }

    /// The indexes that do not hold every document yet.
    pub(crate) fn indexes_being_built(&self) -> Vec<String> {
        let builds = self.index_builds.lock();
        builds.iter().map(|(_, index)| index.clone()).collect()
    }

    pub fn index_activity(&self, name: &str) -> (u64, u64) {
        let map = self.index_reads.read();
        let written = self.write_generation();
        map.get(name).map_or((0, written), |(reads, start)| {
            (
                reads.load(Ordering::Relaxed),
                written.saturating_sub(*start),
            )
        })
    }

    pub(crate) fn reset_index_activity(&self, name: &str) {
        let mut map = self.index_reads.write();
        if map.len() < 1024 {
            map.insert(
                name.to_owned(),
                (AtomicU64::new(0), self.write_generation()),
            );
        }
    }

    pub(crate) fn forget_index_activity(&self, name: &str) {
        self.index_reads.write().remove(name);
    }

    // Count physical index seeks, including misses, never metadata lookups.
    fn note_seek(&self, mode: &IterMode) {
        let IterMode::From(key, _) = mode else { return };
        let Some(rest) = key.strip_prefix(b"idx:") else {
            return;
        };
        let Some(end) = rest.iter().position(|&b| b == b':') else {
            return;
        };
        let Ok(name) = std::str::from_utf8(&rest[..end]) else {
            return;
        };
        if name.starts_with("_advisor_") {
            ADVISED_SEEK.with_borrow_mut(|n| {
                n.get_or_insert_with(|| name.into());
            });
        }
        if let Some((reads, _)) = self.index_reads.read().get(name) {
            reads.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut map = self.index_reads.write();
        if map.len() < 1024 {
            map.entry(name.into())
                .or_default()
                .0
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub fn write_generation(&self) -> u64 {
        self.commits.0.write_gen.load(Ordering::Acquire)
    }

    pub fn coarse_generation(&self) -> u64 {
        self.commits.0.coarse_gen.load(Ordering::Acquire)
    }

    pub fn bump_coarse_generation(&self) {
        self.commits.0.coarse_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub fn bump_write_generation(&self) {
        self.commits.0.write_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// The counters of the collection as last stored by this process:
    /// `None` when they have not been read yet, an empty list when it has
    /// none.
    pub fn counters(&self) -> Option<Arc<Vec<CounterDef>>> {
        match self.counters.known.load(Ordering::Acquire) {
            COUNTERS_UNKNOWN => None,
            COUNTERS_NONE => Some(Arc::new(Vec::new())),
            _ => Some(Arc::clone(&self.counters.defs.read())),
        }
    }

    /// Whether the collection is known to have no counter: the one check a
    /// write to a collection without one makes.
    pub fn has_no_counter(&self) -> bool {
        self.counters.known.load(Ordering::Acquire) == COUNTERS_NONE
    }

    /// Remember the counters just read from, or written to, the collection.
    pub fn set_counters(&self, defs: Vec<CounterDef>) {
        let known = if defs.is_empty() {
            COUNTERS_NONE
        } else {
            COUNTERS_SOME
        };
        let mut slot = self.counters.defs.write();
        *slot = Arc::new(defs);
        self.counters.known.store(known, Ordering::Release);
    }

    /// Take the lock every numbered insert of the collection holds, as a
    /// value that owns its hold: a commit prepared on one thread may be
    /// written on another.
    pub fn hold_counter_lock(self: &Arc<Self>) -> HeldCounterLock {
        std::mem::forget(self.counters.lock.lock());
        HeldCounterLock {
            state: Arc::clone(self),
        }
    }

    pub fn commit_gate(&self) -> &parking_lot::RwLock<()> {
        &self.commits.0.commit_gate
    }

    /// Take the commit gate, shared or exclusively, as a value that owns
    /// its hold: a commit prepared on one thread may be written and
    /// finished on another (`storage::group_commit`).
    pub fn hold_commit_gate(self: &Arc<Self>, exclusive: bool) -> HeldCommitGate {
        if exclusive {
            std::mem::forget(self.commit_gate().write());
        } else {
            std::mem::forget(self.commit_gate().read());
        }
        HeldCommitGate {
            state: Arc::clone(self),
            exclusive,
        }
    }
}

/// A hold on a collection's counter lock, released when dropped.
pub struct HeldCounterLock {
    state: Arc<KsState>,
}

impl Drop for HeldCounterLock {
    fn drop(&mut self) {
        // SAFETY: `hold_counter_lock` took the lock and forgot its guard;
        // this value is the only thing that releases it, once.
        unsafe {
            self.state.counters.lock.force_unlock();
        }
    }
}

/// A hold on a keyspace's commit gate, released when dropped.
pub struct HeldCommitGate {
    state: Arc<KsState>,
    exclusive: bool,
}

impl Drop for HeldCommitGate {
    fn drop(&mut self) {
        // SAFETY: `hold_commit_gate` took the lock this way and forgot its
        // guard; this value is the only thing that releases it, once.
        unsafe {
            if self.exclusive {
                self.state.commit_gate().force_unlock_write();
            } else {
                self.state.commit_gate().force_unlock_read();
            }
        }
    }
}

/// What a transaction at `repeatable_read` or `serializable` read from one
/// collection, recorded where every read of a collection passes: the
/// keyspace calls below. The commit checks it (`StorageEngine::
/// commit_transaction`) and refuses when another writer got in between.
///
/// - A document read by its key (`get`, `multi_get` of a `doc:` key) is
///   remembered with the revision it had, or as absent.
/// - Any other read — an iterator, an index entry, a scan — marks the
///   collection as read by range: the commit then requires that nothing at
///   all was committed to it since the transaction first opened it. That is
///   coarse, and it is what covers a document that appears (a phantom).
/// - Reads of index definitions and other metadata are not data reads.
#[derive(Debug)]
pub struct ReadTracker {
    state: Arc<KsState>,
    /// The keyspace's write generation when the transaction first opened it,
    /// taken before anything was read.
    generation: u64,
    ranged: AtomicBool,
    /// Document key -> the revision read (`None`: there was no document).
    points: parking_lot::Mutex<HashMap<Vec<u8>, Option<Box<str>>>>,
    /// Set when a key was read a second time at another revision.
    conflict: parking_lot::Mutex<Option<String>>,
}

/// Past this many documents read by key in one collection, the transaction
/// is held to the coarser range rule instead of growing without bound.
const MAX_TRACKED_POINTS: usize = 100_000;

const DOC_KEY_PREFIX: &[u8] = b"doc:";
/// Legacy TTL expiry entries live under the document prefix.
const LEGACY_TTL_KEY_PREFIX: &[u8] = b"doc:ttl_exp:";
/// Definitions, not data: reading them says nothing about the documents.
const METADATA_KEY_PREFIXES: &[&[u8]] = &[
    b"idx_meta:",
    b"geo_meta:",
    b"ft_meta:",
    b"ttl_meta:",
    b"vec_meta:",
    // A collection's counters and their state (`storage::counters`).
    b"_stats:counter",
];

impl ReadTracker {
    fn new(state: Arc<KsState>) -> Self {
        ReadTracker {
            generation: state.write_generation(),
            state,
            ranged: AtomicBool::new(false),
            points: parking_lot::Mutex::new(HashMap::new()),
            conflict: parking_lot::Mutex::new(None),
        }
    }

    /// The transaction read this collection other than by document key.
    pub fn mark_ranged(&self) {
        self.ranged.store(true, Ordering::Release);
    }

    pub fn is_ranged(&self) -> bool {
        self.ranged.load(Ordering::Acquire)
    }

    /// Whether anything was committed to the collection since the
    /// transaction opened it.
    pub fn generation_moved(&self) -> bool {
        self.state.write_generation() != self.generation
    }

    pub fn state(&self) -> &Arc<KsState> {
        &self.state
    }

    /// The documents read by key: key (without the `doc:` prefix) and the
    /// revision read.
    pub fn points(&self) -> Vec<(Vec<u8>, Option<Box<str>>)> {
        self.points
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// A key this transaction read twice at two revisions, if any.
    pub fn conflict(&self) -> Option<String> {
        self.conflict.lock().clone()
    }

    fn is_metadata(logical: &[u8]) -> bool {
        METADATA_KEY_PREFIXES.iter().any(|p| logical.starts_with(p))
    }

    /// A point read of `logical`, which returned `value`.
    fn note_get(&self, logical: &[u8], value: Option<&[u8]>) {
        if Self::is_metadata(logical) {
            return;
        }
        let Some(key) = logical
            .strip_prefix(DOC_KEY_PREFIX)
            .filter(|_| !logical.starts_with(LEGACY_TTL_KEY_PREFIX))
        else {
            self.mark_ranged();
            return;
        };
        let rev: Option<Box<str>> = match value {
            None => None,
            Some(bytes) => match stored_rev(bytes) {
                Some(rev) => Some(rev),
                None => {
                    self.mark_ranged();
                    return;
                }
            },
        };
        let mut points = self.points.lock();
        match points.get(key) {
            Some(seen) if *seen != rev => {
                let mut conflict = self.conflict.lock();
                if conflict.is_none() {
                    *conflict = Some(format!(
                        "Read conflict: document '{}' changed since this transaction \
                         first read it; roll back and retry",
                        String::from_utf8_lossy(key)
                    ));
                }
            }
            Some(_) => {}
            None if points.len() >= MAX_TRACKED_POINTS => self.mark_ranged(),
            None => {
                points.insert(key.to_vec(), rev);
            }
        }
    }

    /// A read of a range starting at `start` (`None`: the whole keyspace).
    fn note_range(&self, start: Option<&[u8]>) {
        if start.is_some_and(Self::is_metadata) {
            return;
        }
        self.mark_ranged();
    }
}

/// The revision of a stored document, from its header when it has one.
fn stored_rev(bytes: &[u8]) -> Option<Box<str>> {
    if let Some(rev) = crate::storage::serializer::StoredDocRef::parse(bytes)
        .and_then(|doc| std::str::from_utf8(doc.rev).ok())
    {
        return Some(rev.into());
    }
    crate::storage::serializer::deserialize_doc(bytes)
        .ok()
        .map(|doc| doc.rev.into())
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum KsId {
    Legacy(Arc<str>),
    Shared(KsNum),
}

static STATES: Lazy<DashMap<(usize, KsId), Weak<KsState>>> = Lazy::new(DashMap::new);

fn db_key(db: &Arc<DB>) -> usize {
    Arc::as_ptr(db) as usize
}

fn intern_state(db: &Arc<DB>, id: &KsId) -> Arc<KsState> {
    let key = (db_key(db), id.clone());
    if let Some(existing) = STATES.get(&key).and_then(|w| w.upgrade()) {
        return existing;
    }
    let mut entry = STATES.entry(key).or_default();
    if let Some(existing) = entry.upgrade() {
        return existing;
    }
    let state = Arc::new(KsState::default());
    *entry = Arc::downgrade(&state);
    state
}

/// Mark a keyspace dead: every handle of it now reports `CollectionNotFound`.
pub fn mark_dead(db: &Arc<DB>, id: &KsId) {
    if let Some(state) = STATES
        .get(&(db_key(db), id.clone()))
        .and_then(|w| w.upgrade())
    {
        state.dead.store(true, Ordering::Release);
    }
}

/// Mark dead every shared keyspace of one database (a database drop).
pub fn mark_database_dead(db: &Arc<DB>, db_id: u32) {
    let me = db_key(db);
    for entry in STATES.iter() {
        let (ptr, id) = entry.key();
        if *ptr != me {
            continue;
        }
        if let KsId::Shared(n) = id {
            if ks_db_id(*n) == db_id {
                if let Some(state) = entry.value().upgrade() {
                    state.dead.store(true, Ordering::Release);
                }
            }
        }
    }
}

/// Drop interned entries whose handles are all gone (called opportunistically).
pub fn prune_states() {
    STATES.retain(|_, w| w.strong_count() > 0);
}

/// One statement's local document visits. Only handles lent to that
/// statement share this counter, including those used by scan workers.
/// Neither the catalog nor a transaction retains it between statements.
#[derive(Debug, Default)]
pub struct DocumentReads {
    visits: AtomicU64,
    unknown: AtomicBool,
}

impl DocumentReads {
    pub fn total(&self) -> Option<u64> {
        (!self.unknown.load(Ordering::Relaxed)).then(|| self.visits.load(Ordering::Relaxed))
    }

    pub fn unavailable(&self) {
        self.unknown.store(true, Ordering::Relaxed);
    }

    pub fn add(&self, n: u64) {
        if n != 0 && self.visits.fetch_add(n, Ordering::Relaxed) > u64::MAX - n {
            self.unavailable();
        }
    }

    fn is_document(key: &[u8]) -> bool {
        key.starts_with(DOC_KEY_PREFIX) && !key.starts_with(LEGACY_TTL_KEY_PREFIX)
    }

    fn point(&self, key: &[u8], found: bool) {
        if found && Self::is_document(key) {
            self.add(1);
        }
    }
}

/// Where one collection's keys live. Owned by `Collection`; cheap to clone.
#[derive(Clone, Debug)]
pub struct Keyspace {
    cf_name: Arc<str>,
    prefix: KsPrefix,
    id: KsId,
    state: Arc<KsState>,
    /// Set on the handle a tracking transaction reads through.
    tracker: Option<Arc<ReadTracker>>,
    pub(crate) reads: Option<Arc<DocumentReads>>,
}

impl Keyspace {
    /// A 1.x collection in its own column family.
    pub fn legacy(db: &Arc<DB>, cf_name: &str) -> Self {
        let cf_name: Arc<str> = Arc::from(cf_name);
        let id = KsId::Legacy(cf_name.clone());
        Keyspace {
            state: intern_state(db, &id),
            cf_name,
            prefix: KsPrefix::LEGACY,
            id,
            tracker: None,
            reads: None,
        }
    }

    /// A collection in the shared column family.
    pub fn shared(db: &Arc<DB>, ks: KsNum) -> Self {
        let id = KsId::Shared(ks);
        Keyspace {
            state: intern_state(db, &id),
            cf_name: Arc::from(SHARED_CF),
            prefix: KsPrefix::shared(ks),
            id,
            tracker: None,
            reads: None,
        }
    }

    pub fn id(&self) -> &KsId {
        &self.id
    }

    pub fn state(&self) -> &Arc<KsState> {
        &self.state
    }

    /// A tracker for a transaction that starts reading this keyspace now.
    pub fn new_tracker(&self) -> Arc<ReadTracker> {
        Arc::new(ReadTracker::new(Arc::clone(&self.state)))
    }

    /// This keyspace, its reads recorded on `tracker`.
    pub fn tracked(&self, tracker: Arc<ReadTracker>) -> Keyspace {
        Keyspace {
            tracker: Some(tracker),
            ..self.clone()
        }
    }

    pub fn tracker(&self) -> Option<&Arc<ReadTracker>> {
        self.tracker.as_ref()
    }

    pub fn prefix(&self) -> KsPrefix {
        self.prefix
    }

    pub fn is_legacy(&self) -> bool {
        self.prefix.is_legacy()
    }

    pub fn cf_name(&self) -> &str {
        &self.cf_name
    }

    pub fn is_dead(&self) -> bool {
        self.state.is_dead()
    }

    /// The handle to read and write through, or `None` when the keyspace was
    /// dropped (or, for legacy, its column family is gone).
    pub fn handle<'a>(&'a self, db: &'a DB) -> Option<KsCf<'a>> {
        if self.state.is_dead() {
            return None;
        }
        db.cf_handle(&self.cf_name).map(|cf| KsCf {
            state: &self.state,
            cf,
            prefix: self.prefix,
            tracker: self.tracker.as_deref(),
            reads: self.reads.as_ref(),
        })
    }

    /// [`Keyspace::handle`], as a `CollectionNotFound` error naming `what`.
    pub fn live<'a>(&'a self, db: &'a DB, what: &str) -> DbResult<KsCf<'a>> {
        self.handle(db)
            .ok_or_else(|| DbError::CollectionNotFound(format!("{} (dropped mid-operation)", what)))
    }

    /// Physical `[lo, hi)` of the whole keyspace. Legacy: the first and just
    /// past the last key of the column family, or `None` when it is empty.
    pub fn physical_range(&self, db: &DB) -> Option<(Vec<u8>, Vec<u8>)> {
        if let Some(hi) = self.prefix.upper() {
            return Some((self.prefix.as_bytes().to_vec(), hi));
        }
        let cf = db.cf_handle(&self.cf_name)?;
        let first = db.iterator_cf(&cf, IterMode::Start).next()?.ok()?.0;
        let mut last = db.iterator_cf(&cf, IterMode::End).next()?.ok()?.0.to_vec();
        last.push(0);
        Some((first.to_vec(), last))
    }

    /// Approximate on-disk size of the keyspace (flushed data only).
    pub fn approximate_size(&self, db: &DB) -> u64 {
        let Some(cf) = db.cf_handle(&self.cf_name) else {
            return 0;
        };
        let Some((lo, hi)) = self.physical_range(db) else {
            return 0;
        };
        db.approximate_size_cf(&cf, &lo, &hi)
    }
}

/// A column family together with the key prefix of one keyspace.
pub struct KsCf<'a> {
    state: &'a KsState,
    pub cf: KvCf<'a>,
    pub prefix: KsPrefix,
    /// Records what is read through this handle (see [`ReadTracker`]).
    /// Borrowed, so that a handle stays a plain value: one is made for
    /// every read and write.
    pub tracker: Option<&'a ReadTracker>,
    reads: Option<&'a Arc<DocumentReads>>,
}

impl KsCf<'_> {
    pub fn prefix(&self) -> KsPrefix {
        self.prefix
    }

    /// Snapshot equivalent of multi_get_ks, including logical-key read tracking.
    pub fn multi_get_at<K: AsRef<[u8]>>(
        &self,
        snapshot: &KvSnapshot<'_>,
        keys: &[K],
    ) -> Result<Vec<Option<bytes::Bytes>>, KvError> {
        let physical: Vec<_> = keys.iter().map(|k| self.key(k.as_ref())).collect();
        let found = snapshot.multi_get_cf(&self.cf, &physical);
        if let (Some(reads), Ok(rows)) = (self.reads, &found) {
            for (key, row) in keys.iter().zip(rows) {
                reads.point(key.as_ref(), row.is_some());
            }
        }
        if let Some(tracker) = self.tracker {
            match &found {
                Ok(values) => {
                    for (key, value) in keys.iter().zip(values) {
                        tracker.note_get(key.as_ref(), value.as_deref());
                    }
                }
                Err(_) => tracker.mark_ranged(),
            }
        }
        found
    }

    #[inline]
    pub fn key(&self, logical: &[u8]) -> Vec<u8> {
        self.prefix.key(logical)
    }
}

/// Iterator over one keyspace yielding logical (prefix-stripped) keys.
pub struct KsIter<'a> {
    inner: KvIter<'a>,
    prefix: KsPrefix,
    reads: Option<Arc<DocumentReads>>,
}

impl Iterator for KsIter<'_> {
    type Item = Result<(bytes::Bytes, bytes::Bytes), KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let prefix = self.prefix;
        self.inner.next().map(|r| {
            r.map(|(k, v)| {
                let key = prefix.strip(k);
                if let Some(reads) = &self.reads {
                    reads.point(&key, true);
                }
                (key, v)
            })
        })
    }
}

impl std::iter::FusedIterator for KsIter<'_> {}

/// Read options bounded to the keyspace, optionally narrowed by logical bounds.
/// The first key after every key that starts with `prefix`: its last byte
/// below 0xff incremented, the rest dropped. `None` when there is none (an
/// empty prefix or one of 0xff bytes only): the keyspace's own end bounds it.
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|b| *b != 0xff)?;
    let mut upper = prefix[..=last].to_vec();
    upper[last] += 1;
    Some(upper)
}

fn bounded_opts(prefix: KsPrefix, lower: Option<&[u8]>, upper: Option<&[u8]>) -> KvReadOptions {
    let mut opts = KvReadOptions::default();
    match (lower, prefix.is_legacy()) {
        (Some(lo), _) => opts.set_iterate_lower_bound(prefix.key(lo)),
        (None, false) => opts.set_iterate_lower_bound(prefix.as_bytes().to_vec()),
        (None, true) => {}
    }
    match (upper, prefix.upper()) {
        (Some(hi), _) => opts.set_iterate_upper_bound(prefix.key(hi)),
        (None, Some(end)) => opts.set_iterate_upper_bound(end),
        (None, None) => {}
    }
    opts
}

/// `*_cf` operations of [`Kv`], through a keyspace.
pub trait KsDbExt {
    fn get_ks<K: AsRef<[u8]>>(&self, cf: &KsCf, key: K) -> Result<Option<Vec<u8>>, KvError>;
    fn get_pinned_ks<K: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        key: K,
    ) -> Result<Option<KvPinned<'_>>, KvError>;
    fn put_ks<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        key: K,
        value: V,
    ) -> Result<(), KvError>;
    fn delete_ks<K: AsRef<[u8]>>(&self, cf: &KsCf, key: K) -> Result<(), KvError>;
    fn multi_get_ks<K: AsRef<[u8]>, I: IntoIterator<Item = K>>(
        &self,
        cf: &KsCf,
        keys: I,
    ) -> Vec<Result<Option<Vec<u8>>, KvError>>;
    /// [`Kv::multi_get_pinned_cf`] on logical keys: the values without a copy.
    fn multi_get_pinned_ks<K: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        keys: &[K],
    ) -> Vec<Result<Option<KvPinned<'_>>, KvError>>;
    /// Seek to the logical `prefix` and iterate forward to the end of the
    /// keyspace (like `prefix_iterator_cf` without a prefix extractor: the
    /// caller stops when keys no longer start with `prefix`).
    fn prefix_iterator_ks<P: AsRef<[u8]>>(&self, cf: &KsCf, prefix: P) -> KsIter<'_>;
    /// `iterator_cf`, bounded to the keyspace. `From` keys are logical.
    fn iterator_ks(&self, cf: &KsCf, mode: IterMode) -> KsIter<'_>;
    /// `iterator_ks` with extra logical bounds (`lower` inclusive, `upper`
    /// exclusive) — the replacement for `iterator_cf_opt` with
    /// `set_iterate_*_bound`.
    fn iterator_ks_bounded(
        &self,
        cf: &KsCf,
        mode: IterMode,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
    ) -> KsIter<'_>;
    /// Apply the same bounds and tracking at an optional fixed snapshot.
    fn iterator_ks_bounded_at(
        &self,
        cf: &KsCf,
        mode: IterMode,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> KsIter<'_>;
    /// `iterator_cf_opt`: the caller's read options (readahead, …) with the
    /// keyspace bounds added. Do not set iterate bounds on `opts` — they would
    /// be physical; use [`KsDbExt::iterator_ks_bounded`] for logical bounds.
    fn iterator_ks_opt(&self, cf: &KsCf, opts: KvReadOptions, mode: IterMode) -> KsIter<'_>;
    /// Compact `[start, end)` (logical); `None` means the keyspace edge.
    fn compact_range_ks(&self, cf: &KsCf, start: Option<&[u8]>, end: Option<&[u8]>);
    /// Call `f` with each logical key and value in `[lower, upper)`
    /// (logical), in order, until it returns `false` — borrowed, see
    /// [`Kv::for_each_cf_opt`]. `readahead` as in
    /// [`KvReadOptions::set_readahead_size`].
    fn for_each_ks(
        &self,
        cf: &KsCf,
        lower: &[u8],
        upper: &[u8],
        readahead: usize,
        snapshot: Option<&KvSnapshot<'_>>,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), KvError>;
    /// Approximate sizes of logical `[start, end)` ranges (see
    /// [`Kv::approximate_sizes_cf`]).
    fn approximate_sizes_ks(&self, cf: &KsCf, ranges: &[(Vec<u8>, Vec<u8>)]) -> Vec<u64>;
    /// [`Kv::split_points_cf`] of logical `[lo, hi)`, as logical keys.
    fn split_points_ks(
        &self,
        cf: &KsCf,
        lo: &[u8],
        hi: &[u8],
        n: usize,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> Option<Vec<Vec<u8>>>;
}

impl KsDbExt for Kv {
    fn get_ks<K: AsRef<[u8]>>(&self, cf: &KsCf, key: K) -> Result<Option<Vec<u8>>, KvError> {
        let key = key.as_ref();
        let found = if cf.prefix.is_legacy() {
            self.get_cf(&cf.cf, key)
        } else {
            self.get_cf(&cf.cf, cf.key(key))
        };
        if let Some(reads) = cf.reads {
            reads.point(key, matches!(found, Ok(Some(_))));
        }
        if let Some(tracker) = &cf.tracker {
            match &found {
                Ok(value) => tracker.note_get(key, value.as_deref()),
                Err(_) => tracker.mark_ranged(),
            }
        }
        found
    }

    fn get_pinned_ks<K: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        key: K,
    ) -> Result<Option<KvPinned<'_>>, KvError> {
        let key = key.as_ref();
        let found = if cf.prefix.is_legacy() {
            self.get_pinned_cf(&cf.cf, key)
        } else {
            self.get_pinned_cf(&cf.cf, cf.key(key))
        };
        if let Some(reads) = cf.reads {
            reads.point(key, matches!(found, Ok(Some(_))));
        }
        if let Some(tracker) = &cf.tracker {
            match &found {
                Ok(value) => tracker.note_get(key, value.as_deref()),
                Err(_) => tracker.mark_ranged(),
            }
        }
        found
    }

    fn put_ks<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        key: K,
        value: V,
    ) -> Result<(), KvError> {
        if cf.prefix.is_legacy() {
            return self.put_cf(&cf.cf, key, value);
        }
        self.put_cf(&cf.cf, cf.key(key.as_ref()), value)
    }

    fn delete_ks<K: AsRef<[u8]>>(&self, cf: &KsCf, key: K) -> Result<(), KvError> {
        if cf.prefix.is_legacy() {
            return self.delete_cf(&cf.cf, key);
        }
        self.delete_cf(&cf.cf, cf.key(key.as_ref()))
    }

    fn multi_get_ks<K: AsRef<[u8]>, I: IntoIterator<Item = K>>(
        &self,
        cf: &KsCf,
        keys: I,
    ) -> Vec<Result<Option<Vec<u8>>, KvError>> {
        let physical: Vec<Vec<u8>> = keys.into_iter().map(|k| cf.key(k.as_ref())).collect();
        let found = self.multi_get_cf(physical.iter().map(|k| (&cf.cf, k)));
        if let Some(reads) = cf.reads {
            let strip = cf.prefix.as_bytes().len();
            for (key, value) in physical.iter().zip(&found) {
                reads.point(&key[strip..], matches!(value, Ok(Some(_))));
            }
        }
        if let Some(tracker) = &cf.tracker {
            let strip = cf.prefix.as_bytes().len();
            for (key, value) in physical.iter().zip(&found) {
                match value {
                    Ok(value) => tracker.note_get(&key[strip..], value.as_deref()),
                    Err(_) => tracker.mark_ranged(),
                }
            }
        }
        found
    }

    fn multi_get_pinned_ks<K: AsRef<[u8]>>(
        &self,
        cf: &KsCf,
        keys: &[K],
    ) -> Vec<Result<Option<KvPinned<'_>>, KvError>> {
        let found = if cf.prefix.is_legacy() {
            self.multi_get_pinned_cf(&cf.cf, keys)
        } else {
            let physical: Vec<Vec<u8>> = keys.iter().map(|k| cf.key(k.as_ref())).collect();
            self.multi_get_pinned_cf(&cf.cf, &physical)
        };
        if let Some(reads) = cf.reads {
            for (key, value) in keys.iter().zip(&found) {
                reads.point(key.as_ref(), matches!(value, Ok(Some(_))));
            }
        }
        if let Some(tracker) = &cf.tracker {
            for (key, value) in keys.iter().zip(&found) {
                match value {
                    Ok(value) => tracker.note_get(key.as_ref(), value.as_deref()),
                    Err(_) => tracker.mark_ranged(),
                }
            }
        }
        found
    }

    /// Bounded to the prefix: without an upper bound, a prefix with no live
    /// key left walks every deleted key after it until the next live one in
    /// the keyspace (a `_jobs` index whose entries churn: 100–300 ms for an
    /// empty lookup). Callers still stop on the first key outside it.
    fn prefix_iterator_ks<P: AsRef<[u8]>>(&self, cf: &KsCf, prefix: P) -> KsIter<'_> {
        let prefix = prefix.as_ref();
        let upper = prefix_successor(prefix);
        self.iterator_ks_bounded(
            cf,
            IterMode::From(prefix, Direction::Forward),
            None,
            upper.as_deref(),
        )
    }

    fn iterator_ks(&self, cf: &KsCf, mode: IterMode) -> KsIter<'_> {
        self.iterator_ks_bounded(cf, mode, None, None)
    }

    fn iterator_ks_bounded(
        &self,
        cf: &KsCf,
        mode: IterMode,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
    ) -> KsIter<'_> {
        self.iterator_ks_bounded_at(cf, mode, lower, upper, None)
    }

    fn iterator_ks_bounded_at(
        &self,
        cf: &KsCf,
        mode: IterMode,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> KsIter<'_> {
        cf.state.note_seek(&mode);
        if let Some(tracker) = &cf.tracker {
            tracker.note_range(match &mode {
                IterMode::From(k, _) => Some(k),
                _ => lower,
            });
        }
        let opts = bounded_opts(cf.prefix, lower, upper);
        let inner = match mode {
            IterMode::From(k, dir) => {
                let physical = cf.key(k);
                self.iterator_cf_opt_at(&cf.cf, opts, IterMode::From(&physical, dir), snapshot)
            }
            other => self.iterator_cf_opt_at(&cf.cf, opts, other, snapshot),
        };
        KsIter {
            inner,
            prefix: cf.prefix,
            reads: cf.reads.cloned(),
        }
    }

    fn iterator_ks_opt(&self, cf: &KsCf, read: KvReadOptions, mode: IterMode) -> KsIter<'_> {
        cf.state.note_seek(&mode);
        if let Some(tracker) = &cf.tracker {
            tracker.note_range(match &mode {
                IterMode::From(k, _) => Some(k),
                _ => None,
            });
        }
        let mut opts = read;
        if let Some(end) = cf.prefix.upper() {
            opts.set_iterate_lower_bound(cf.prefix.as_bytes().to_vec());
            opts.set_iterate_upper_bound(end);
        }
        let inner = match mode {
            IterMode::From(k, dir) => {
                let physical = cf.key(k);
                self.iterator_cf_opt(&cf.cf, opts, IterMode::From(&physical, dir))
            }
            other => self.iterator_cf_opt(&cf.cf, opts, other),
        };
        KsIter {
            inner,
            prefix: cf.prefix,
            reads: cf.reads.cloned(),
        }
    }

    fn compact_range_ks(&self, cf: &KsCf, start: Option<&[u8]>, end: Option<&[u8]>) {
        if cf.prefix.is_legacy() {
            self.compact_range_cf(&cf.cf, start, end);
            return;
        }
        let lo = start.map_or_else(|| cf.prefix.as_bytes().to_vec(), |s| cf.key(s));
        let hi = end.map_or_else(|| cf.prefix.upper().unwrap_or_default(), |e| cf.key(e));
        self.compact_range_cf(&cf.cf, Some(&lo), Some(&hi));
    }

    fn for_each_ks(
        &self,
        cf: &KsCf,
        lower: &[u8],
        upper: &[u8],
        readahead: usize,
        snapshot: Option<&KvSnapshot<'_>>,
        mut f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), KvError> {
        if let Some(tracker) = &cf.tracker {
            tracker.note_range(Some(lower));
        }
        let mut opts = bounded_opts(cf.prefix, Some(lower), Some(upper));
        opts.set_readahead_size(readahead);
        let start = cf.key(lower);
        let strip = cf.prefix.as_bytes().len();
        let Some(reads) = cf.reads else {
            return self.for_each_cf_opt(&cf.cf, opts, &start, snapshot, |k, v| f(&k[strip..], v));
        };
        // Count before filtering. Merge once per range instead of contending
        // on a shared atomic for every row of a parallel aggregation.
        let mut visited = 0;
        let result = self.for_each_cf_opt(&cf.cf, opts, &start, snapshot, |k, v| {
            let key = &k[strip..];
            visited += u64::from(DocumentReads::is_document(key));
            f(key, v)
        });
        reads.add(visited);
        result
    }

    fn split_points_ks(
        &self,
        cf: &KsCf,
        lo: &[u8],
        hi: &[u8],
        n: usize,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> Option<Vec<Vec<u8>>> {
        if let Some(tracker) = &cf.tracker {
            tracker.note_range(Some(lo));
        }
        let strip = cf.prefix.as_bytes().len();
        let points = self.split_points_cf(&cf.cf, &cf.key(lo), &cf.key(hi), n, snapshot)?;
        Some(points.into_iter().map(|k| k[strip..].to_vec()).collect())
    }

    fn approximate_sizes_ks(&self, cf: &KsCf, ranges: &[(Vec<u8>, Vec<u8>)]) -> Vec<u64> {
        let physical: Vec<(Vec<u8>, Vec<u8>)> =
            ranges.iter().map(|(s, e)| (cf.key(s), cf.key(e))).collect();
        self.approximate_sizes_cf(&cf.cf, &physical)
    }
}

/// [`KvBatch`] writes through a keyspace.
pub trait KsBatchExt {
    fn put_ks<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, cf: &KsCf, key: K, value: V);
    fn delete_ks<K: AsRef<[u8]>>(&mut self, cf: &KsCf, key: K);
    /// Range delete `[from, to)`, both logical.
    fn delete_range_ks<K: AsRef<[u8]>>(&mut self, cf: &KsCf, from: K, to: K);
}

impl KsBatchExt for KvBatch {
    fn put_ks<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, cf: &KsCf, key: K, value: V) {
        if cf.prefix.is_legacy() {
            self.put_cf(&cf.cf, key, value);
        } else {
            self.put_cf(&cf.cf, cf.key(key.as_ref()), value);
        }
    }

    fn delete_ks<K: AsRef<[u8]>>(&mut self, cf: &KsCf, key: K) {
        if cf.prefix.is_legacy() {
            self.delete_cf(&cf.cf, key);
        } else {
            self.delete_cf(&cf.cf, cf.key(key.as_ref()));
        }
    }

    fn delete_range_ks<K: AsRef<[u8]>>(&mut self, cf: &KsCf, from: K, to: K) {
        self.delete_range_cf(&cf.cf, cf.key(from.as_ref()), cf.key(to.as_ref()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ks_numbers_and_prefixes() {
        let ks = ks_num(7, 3);
        assert_eq!(ks_db_id(ks), 7);
        let p = KsPrefix::shared(ks);
        assert_eq!(p.as_bytes(), &[0, 0, 0, 7, 0, 0, 0, 3]);
        assert_eq!(p.key(b"doc:a"), b"\0\0\0\x07\0\0\0\x03doc:a".to_vec());
        assert_eq!(p.upper().unwrap(), vec![0, 0, 0, 7, 0, 0, 0, 4]);
        // The last collection id of a database rolls over into the next db id.
        let last = KsPrefix::shared(ks_num(7, u32::MAX));
        assert_eq!(last.upper().unwrap(), vec![0, 0, 0, 8, 0, 0, 0, 0]);
        assert!(KsPrefix::LEGACY.upper().is_none());
        assert_eq!(KsPrefix::LEGACY.key(b"doc:a"), b"doc:a".to_vec());
    }

    #[test]
    fn a_prefix_successor_follows_every_key_of_the_prefix() {
        assert_eq!(prefix_successor(b"idx:a:"), Some(b"idx:a;".to_vec()));
        assert_eq!(prefix_successor(&[1, 0xff, 0xff]), Some(vec![2]));
        assert_eq!(prefix_successor(&[0xff, 0xff]), None);
        assert_eq!(prefix_successor(b""), None);
        let upper = prefix_successor(b"idx:a:").unwrap();
        assert!(b"idx:a:\xff\xff".as_slice() < upper.as_slice());
        assert!(b"idx:a;".as_slice() >= upper.as_slice());
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn ks() -> impl Strategy<Value = KsNum> {
            (0..RESERVED_DB_ID, any::<u32>()).prop_map(|(db, coll)| ks_num(db, coll))
        }

        proptest! {
            /// A shared keyspace's physical keys (card #1176): each gives
            /// back its logical key, keeps its order, stays below the
            /// keyspace's upper bound, and every key of a keyspace sorts
            /// before every key of the next one.
            #[test]
            fn keyspace_prefixes_keep_keys_apart_and_in_order(
                a in ks(),
                b in ks(),
                x in prop::collection::vec(any::<u8>(), 0..24),
                y in prop::collection::vec(any::<u8>(), 0..24),
            ) {
                let pa = KsPrefix::shared(a);
                let kx = pa.key(&x);
                let ky = pa.key(&y);
                prop_assert!(kx.starts_with(pa.as_bytes()));
                prop_assert_eq!(&pa.strip(bytes::Bytes::from(kx.clone()))[..], &x[..]);
                prop_assert_eq!(kx.cmp(&ky), x.cmp(&y));
                let upper = pa.upper().unwrap();
                prop_assert!(kx.as_slice() >= pa.as_bytes() && kx < upper);
                let pb = KsPrefix::shared(b);
                let other = pb.key(&y);
                if a != b {
                    prop_assert_eq!(kx.cmp(&other), a.cmp(&b));
                }
                prop_assert_eq!(&KsPrefix::LEGACY.key(&x), &x);
            }
        }
    }
}
