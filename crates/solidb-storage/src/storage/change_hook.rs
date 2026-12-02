//! What a server does with every write a collection commits, besides its
//! changefeed: fire the collection's triggers (card #1215).
//!
//! Triggers were fired by the HTTP document handlers alone, so a write made
//! in SDBQL, through the driver, by a Lua script, an import or a
//! transaction's commit fired none. Every one of those announces what it
//! wrote (`Collection::publish_changes`, `emit_change`), which is where the
//! hook is called: once per document written, after the write.
//!
//! A write applied from another node (replication) is announced too, but
//! the node that took the write fired its triggers already: the replication
//! paths announce [`quietly`], and so do the paths that only move documents
//! between nodes (resharding).
//!
//! The hook is per engine, keyed like the cascade observers of
//! `foreign_keys` by the address of the engine's database handle.

use super::collection::ChangeEvent;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::kv::Kv as DB;

/// Told of the writes to the collections it wants.
pub trait ChangeHook: Send + Sync {
    /// Whether writes to `collection` (`db:name`) concern the hook: the
    /// events of a write are built for it only then.
    fn wants(&self, collection: &str) -> bool;

    /// One document written to `collection`, after the write.
    fn changed(&self, collection: &str, event: &ChangeEvent);
}

static HOOKS: Lazy<DashMap<usize, Arc<dyn ChangeHook>>> = Lazy::new(DashMap::new);
/// Whether any engine has a hook: writes on one without pay one load.
static ANY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static QUIET: Cell<u32> = const { Cell::new(0) };
}

/// Have `hook` told of the writes on `db`'s collections.
pub fn set(db: &Arc<DB>, hook: Arc<dyn ChangeHook>) {
    HOOKS.insert(Arc::as_ptr(db) as usize, hook);
    ANY.store(true, Ordering::Release);
}

/// Forget the hook of `db` (an engine shut down).
pub fn clear(db: &Arc<DB>) {
    HOOKS.remove(&(Arc::as_ptr(db) as usize));
}

/// Run `f` with the hook off on this thread: the writes it makes were made
/// elsewhere first (replication) or only move documents (resharding).
pub fn quietly<T>(f: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            QUIET.with(|q| q.set(q.get().saturating_sub(1)));
        }
    }
    QUIET.with(|q| q.set(q.get() + 1));
    let _restore = Restore;
    f()
}

/// The hook that wants the writes to `collection` on `db`, if any.
pub(crate) fn hook_for(db: &Arc<DB>, collection: &str) -> Option<Arc<dyn ChangeHook>> {
    if !ANY.load(Ordering::Acquire) || QUIET.with(|q| q.get() > 0) {
        return None;
    }
    let hook = HOOKS.get(&(Arc::as_ptr(db) as usize))?.clone();
    hook.wants(collection).then_some(hook)
}
