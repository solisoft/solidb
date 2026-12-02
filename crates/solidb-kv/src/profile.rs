//! Process-wide storage engine tuning profile.

use std::sync::OnceLock;

use crate::memory_limit;

/// `_meta` key prefix for persisted legacy column-family drop markers.
pub const PENDING_DROP_MARKER_PREFIX: &str = "pending_drop:";

/// Tuning profile shared by all storage engines opened in this process.
#[derive(Debug, Clone, Copy)]
pub struct EngineProfile {
    /// Shared LRU block cache size (bytes).
    pub block_cache_bytes: usize,
    /// Per-CF memtable size (bytes).
    pub write_buffer_size: usize,
    /// Max memtables kept in memory per CF before flush.
    pub max_write_buffer_number: i32,
    /// Global cap on total memtable memory across ALL CFs (bytes).
    /// `None` leaves it unbounded (the engine default).
    pub db_write_buffer_size: Option<usize>,
    /// Background compaction/flush threads.
    pub max_background_jobs: i32,
    /// Open-file (table cache) limit; `-1` = unlimited.
    pub max_open_files: i32,
    /// Store index/filter blocks in the (bounded) block cache instead of
    /// pinning them per-CF. Caps index/filter RAM at the price of some reads.
    pub cache_index_and_filter_blocks: bool,
    /// Total WAL budget across all column families (bytes).
    pub max_total_wal_size: usize,
    /// Initial memtable arena block (bytes).
    pub arena_block_size: usize,
}

impl EngineProfile {
    /// Throughput-oriented defaults (production), with the fixed 512 MB
    /// block cache SoliDB used whatever the memory up to 2.7. The server
    /// starts from [`Self::prod_sized`].
    pub const fn prod() -> Self {
        Self {
            block_cache_bytes: 512 * 1024 * 1024,
            write_buffer_size: 64 * 1024 * 1024,
            max_write_buffer_number: 3,
            db_write_buffer_size: Some(512 * 1024 * 1024),
            max_background_jobs: 6,
            max_open_files: -1,
            cache_index_and_filter_blocks: false,
            max_total_wal_size: 2 * 1024 * 1024 * 1024,
            arena_block_size: 64 * 1024,
        }
    }

    /// [`Self::prod`] with the block cache sized from the memory this process
    /// may use — its cgroup's limit, else the host's — as
    /// [`memory_limit::block_cache_for`] describes: 6 GiB under a
    /// 16 GiB limit. `--block-cache` overrides it.
    pub fn prod_sized() -> Self {
        Self {
            block_cache_bytes: memory_limit::block_cache_for(memory_limit::detected()),
            ..Self::prod()
        }
    }

    /// Low-memory profile for dev boxes with many idle column families.
    pub const fn dev() -> Self {
        Self {
            block_cache_bytes: 128 * 1024 * 1024,
            write_buffer_size: 8 * 1024 * 1024,
            max_write_buffer_number: 2,
            db_write_buffer_size: Some(128 * 1024 * 1024),
            max_background_jobs: 2,
            max_open_files: 512,
            cache_index_and_filter_blocks: true,
            max_total_wal_size: 256 * 1024 * 1024,
            arena_block_size: 64 * 1024,
        }
    }
}

static PROFILE: OnceLock<EngineProfile> = OnceLock::new();

/// Select the process-wide engine profile. Must be called once, before the
/// first `StorageEngine` is constructed (i.e. before the block cache and any
/// CF options are built). Later calls are ignored.
pub fn set_engine_profile(profile: EngineProfile) {
    let _ = PROFILE.set(profile);
}

/// The active engine profile (defaults to `prod_sized` if never set).
#[inline]
pub fn profile() -> EngineProfile {
    *PROFILE.get_or_init(EngineProfile::prod_sized)
}
