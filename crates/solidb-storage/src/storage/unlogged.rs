//! Writes stored and not yet in the replication log.
//!
//! The log is another store, written after the documents by whoever asked for
//! the write (an HTTP handler, the driver, a query). A process killed in
//! between left the documents on this node alone, for good: no peer was ever
//! told, and nothing looked for them (card #1399; three bulk inserts of
//! 3,000 documents in 32 `kill -9`). So the batch that stores a document says
//! itself that it is not logged yet, as a commit of a cluster's writer does
//! (`group_commit::PreparedCommit::commit_under`), and the next start logs
//! what it finds ([`unlogged_writes`]).
//!
//! Only a write whose caller logs it afterwards is noted: the caller says so
//! with a [`Watch`]. The write and its log entry are made on one thread with
//! nothing awaited in between, so a thread-local links them: appending to the
//! log ([`logged`]) lets go of what this thread noted. A record is removed by
//! the next noted write's batch, or by [`forget_logged`], which the server
//! calls every few seconds: a write costs a small put and a small delete in a
//! batch it makes anyway, never a write of its own.

use super::kv::{Kv as DB, KvBatch};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// In `_meta`: `unlogged_write:<id>` → [`Record`].
const PREFIX: &str = "unlogged_write:";

/// The log's sequence before the write, the collection (`db:coll`), whether
/// the documents were deleted, and their keys.
type Record = (u64, String, bool, Vec<String>);

/// Records whose writes are logged, still to be removed from storage.
static LOGGED: Mutex<Vec<(Weak<DB>, u64)>> = Mutex::new(Vec::new());

#[derive(Default)]
struct Thread {
    /// How many [`Watch`]es are open, one within another.
    watches: usize,
    /// How many [`Unrelated`] appends are under way.
    unrelated: usize,
    /// The log's sequence, or an earlier one.
    sequence: u64,
    noted: Vec<(Weak<DB>, u64)>,
}

thread_local! {
    static THREAD: RefCell<Thread> = RefCell::new(Thread::default());
}

/// While it lives, the documents this thread writes are ones it logs next.
/// Not to be held across an `.await`.
#[must_use]
pub struct Watch {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Watch {
    /// `sequence`: the log's, read before the write.
    pub fn begin(sequence: u64) -> Self {
        THREAD.with_borrow_mut(|t| {
            if t.watches == 0 {
                t.sequence = sequence;
            }
            t.watches += 1;
        });
        Self {
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        THREAD.with_borrow_mut(|t| t.watches -= 1);
    }
}

/// While it lives, what this thread appends to the log is not what it noted:
/// the deletes a foreign key cascaded into, logged before the delete itself.
#[must_use]
pub struct Unrelated {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Unrelated {
    pub fn begin() -> Self {
        THREAD.with_borrow_mut(|t| t.unrelated += 1);
        Self {
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for Unrelated {
    fn drop(&mut self) {
        THREAD.with_borrow_mut(|t| t.unrelated -= 1);
    }
}

/// Entries were appended to the log, up to `sequence`: what this thread
/// noted is among them.
pub fn logged(sequence: u64) {
    THREAD.with_borrow_mut(|t| {
        if t.unrelated > 0 {
            return;
        }
        t.sequence = sequence;
        if !t.noted.is_empty() {
            LOGGED.lock().unwrap().append(&mut t.noted);
        }
    });
}

/// Whether [`note`] would add anything.
pub(super) fn watching() -> bool {
    THREAD.with_borrow(|t| t.watches > 0)
}

/// Note in `batch`, which writes the documents `keys` of `collection`
/// (`db:coll`), that they are not logged yet.
pub(super) fn note<'a>(
    db: &Arc<DB>,
    batch: &mut KvBatch,
    collection: &str,
    deleted: bool,
    keys: impl Iterator<Item = &'a str>,
) {
    if !watching() {
        return;
    }
    let keys: Vec<&str> = keys.collect();
    let Some(meta) = db.cf_handle(super::engine::META_CF) else {
        return;
    };
    if keys.is_empty() {
        return;
    }
    let id = next_id();
    let sequence = THREAD.with_borrow(|t| t.sequence);
    let Ok(record) = serde_json::to_vec(&(sequence, collection, deleted, keys)) else {
        return;
    };
    batch.put_cf(&meta, record_key(id), record);
    for id in take_logged(db) {
        batch.delete_cf(&meta, record_key(id));
    }
    THREAD.with_borrow_mut(|t| t.noted.push((Arc::downgrade(db), id)));
}

fn record_key(id: u64) -> String {
    format!("{PREFIX}{id:016x}")
}

/// Ids grow, across restarts too: records are read in the order they were
/// written.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        NEXT.store(now.max(0) as u64, Ordering::Relaxed);
    });
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The records of `db` to remove; those of a closed one are dropped.
fn take_logged(db: &Arc<DB>) -> Vec<u64> {
    let mut mine = Vec::new();
    LOGGED.lock().unwrap().retain(|(owner, id)| {
        if std::ptr::eq(owner.as_ptr(), Arc::as_ptr(db)) {
            mine.push(*id);
            return false;
        }
        owner.strong_count() > 0
    });
    mine
}

/// Remove the records of the writes logged since the last noted one, on
/// every open instance: on a node that no longer writes they would stay, and
/// the next start would read the log from there.
pub fn forget_logged() {
    let logged = std::mem::take(&mut *LOGGED.lock().unwrap());
    let mut left = logged;
    while let Some((owner, _)) = left.first() {
        let owner = owner.clone();
        let (mine, others): (Vec<_>, Vec<_>) =
            left.into_iter().partition(|(o, _)| o.ptr_eq(&owner));
        left = others;
        if let Some(db) = owner.upgrade() {
            remove(&db, mine.into_iter().map(|(_, id)| record_key(id)));
        }
    }
}

fn remove(db: &DB, keys: impl Iterator<Item = String>) {
    let Some(meta) = db.cf_handle(super::engine::META_CF) else {
        return;
    };
    let mut batch = KvBatch::default();
    for key in keys {
        batch.delete_cf(&meta, key);
    }
    // Left behind, they are found in the log at the next start.
    if let Err(e) = db.write(batch) {
        tracing::warn!("writes still recorded as not logged: {e}");
    }
}

/// Documents a previous run wrote and may not have logged.
#[derive(Debug, PartialEq, Eq)]
pub struct UnloggedWrite {
    /// The write is not in the log at or before this sequence.
    pub after: u64,
    pub database: String,
    pub collection: String,
    pub deleted: bool,
    pub keys: Vec<String>,
}

/// The records found in storage, oldest first, and their keys there for
/// [`forget`]. Before the first write of this run.
pub fn unlogged_writes(db: &DB) -> (Vec<UnloggedWrite>, Vec<String>) {
    let (mut writes, mut records) = (Vec::new(), Vec::new());
    let Some(meta) = db.cf_handle(super::engine::META_CF) else {
        return (writes, records);
    };
    for (key, value) in db.prefix_iterator_cf(&meta, PREFIX).flatten() {
        if !key.starts_with(PREFIX.as_bytes()) {
            break;
        }
        records.push(String::from_utf8_lossy(&key).into_owned());
        let Ok((after, name, deleted, keys)) = serde_json::from_slice::<Record>(&value) else {
            continue;
        };
        let Some((database, collection)) = name.split_once(':') else {
            continue;
        };
        writes.push(UnloggedWrite {
            after,
            database: database.to_string(),
            collection: collection.to_string(),
            deleted,
            keys,
        });
    }
    (writes, records)
}

/// The writes of these records are in the log.
pub fn forget(db: &DB, records: Vec<String>) {
    remove(db, records.into_iter());
}
