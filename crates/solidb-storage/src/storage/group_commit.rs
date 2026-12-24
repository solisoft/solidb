//! Transaction commits written in groups by one thread, so that no
//! connection's thread waits for an fsync.
//!
//! A durable commit used to hold a thread from its write to the end of its
//! group's fsync: the driver handed its async worker to another thread
//! (`block_in_place`), the engine put the writer to sleep, and both were
//! woken afterwards. With 32 committers on 8 CPUs, about a third of a
//! transfer's CPU was scheduling. Here a connection prepares its commit
//! (locks, checks, the batch) and hands it over; the committer writes
//! every commit waiting at that moment as one batch with one fsync,
//! finishes each (generations, events, locks released) and tells its
//! connection, which waited as a future.
//!
//! One thread does it all. A second one, finishing each group while the
//! first wrote the next, was tried: no faster over five round trips, and
//! 14% slower in one request at 32 clients (a ninth busy thread on eight
//! CPUs).
//!
//! What a prepared commit holds is released by the committer, never by a
//! task that would need a free worker to be polled: a worker blocked on a
//! key a suspended task held could otherwise wait for ever.

use std::sync::mpsc;
use std::sync::{Arc, Weak};

use super::collection::txn::StagedTransaction;
use super::collection::Collection;
use super::keyspace::{HeldCommitGate, ReadTracker};
use super::kv::{Kv as DB, KvBatch, KvWriteOptions};
use crate::error::{DbError, DbResult};
use crate::transaction::Operation;
use std::collections::HashMap;

/// A commit ready to be written: its batch, and what it holds until the
/// write has landed.
#[derive(Default)]
pub struct PreparedCommit {
    pub batch: KvBatch,
    /// Each written collection with what to do once the batch is in.
    pub staged: Vec<(Collection, StagedTransaction)>,
    /// Key and unique-value locks, released before the collections are
    /// finished.
    /// The numbers the commit's inserts took (`storage::counters`), whose
    /// lock is taken before a collection's key locks and released with
    /// them.
    pub counters: Vec<super::collection::counters::Numbering>,
    pub guards: Vec<super::collection::locks::WriteGuard>,
    /// Commit gates, released after the locks.
    pub gates: Vec<HeldCommitGate>,
    /// Foreign-key gates (`storage::foreign_keys`), taken first and
    /// released last.
    pub fk_gates: Vec<super::foreign_keys::HeldGate>,
    /// The writes the commit's deletes cascaded into, and who is told of
    /// them once they are stored.
    pub cascaded: Vec<super::foreign_keys::Cascaded>,
    pub observer: Option<super::foreign_keys::CascadeObserver>,
    /// What the observer is told of a commit of a cluster's writer, and
    /// the record of it to remove then ([`Self::commit_under`]).
    unlogged: Option<(Commit, Arc<DB>)>,
}

/// A transaction committed by a cluster's writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The writer's term it was committed under.
    pub term: u64,
    /// Its name in the replication log.
    pub id: String,
}

/// In `_meta`: a commit whose writes may not be in the replication log.
const UNLOGGED_PREFIX: &str = "unlogged_commit:";

/// A commit stored by a process that stopped before it was logged.
#[derive(Debug)]
pub struct UnloggedCommit {
    pub commit: Commit,
    /// Its documents as they are stored now, `None` for those not there.
    pub writes: Vec<super::foreign_keys::Cascaded>,
}

/// The commits [`PreparedCommit::commit_under`] recorded and nobody
/// removed. `resolve` finds a collection by its `db:coll` name; a write to
/// one that is gone is left out.
pub fn unlogged_commits(
    db: &DB,
    resolve: &dyn Fn(&str) -> DbResult<Collection>,
) -> Vec<UnloggedCommit> {
    let Some(meta) = db.cf_handle(super::engine::META_CF) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (key, value) in db.prefix_iterator_cf(&meta, UNLOGGED_PREFIX).flatten() {
        let Some(id) = key.strip_prefix(UNLOGGED_PREFIX.as_bytes()) else {
            break;
        };
        type Record = (u64, Vec<(String, String, String)>);
        let Ok((term, keys)) = serde_json::from_slice::<Record>(&value) else {
            continue;
        };
        let writes = keys
            .into_iter()
            .filter_map(|(database, collection, key)| {
                let stored = resolve(&format!("{database}:{collection}")).ok()?;
                let document = match stored.get(&key) {
                    Ok(d) => Some(d.to_value()),
                    Err(DbError::DocumentNotFound(_)) => None,
                    Err(_) => return None,
                };
                Some(super::foreign_keys::Cascaded {
                    database,
                    collection,
                    key,
                    document,
                })
            })
            .collect();
        found.push(UnloggedCommit {
            commit: Commit {
                term,
                id: String::from_utf8_lossy(id).into_owned(),
            },
            writes,
        });
    }
    found
}

/// The commit is in the replication log.
pub fn forget_unlogged(db: &DB, commit: &Commit) {
    if let Some(meta) = db.cf_handle(super::engine::META_CF) {
        // Left behind, it is found in the log at the next start.
        if let Err(e) = db.delete_cf(&meta, format!("{UNLOGGED_PREFIX}{}", commit.id)) {
            tracing::warn!("commit {} still recorded as not logged: {e}", commit.id);
        }
    }
}

/// Lock, check and stage the operations of one atomic write: everything a
/// commit does before its write. Nothing is written; dropping the result
/// releases what it holds. `resolve` finds a collection by its `db:coll`
/// name.
///
/// `whole`: every operation is reported to whoever replicates, not only
/// those the deletes cascaded into. That is a transaction's commit, whose
/// writes no handler logs: they were stored and never replicated. A write
/// made outside a transaction is logged by the handler that asked for it,
/// and reports its cascades alone.
pub fn prepare(
    db: &Arc<DB>,
    operations: Vec<Operation>,
    reads: &[(String, Arc<ReadTracker>)],
    resolve: &dyn Fn(&str) -> DbResult<Collection>,
    whole: bool,
) -> DbResult<PreparedCommit> {
    // Foreign keys first, and their gates before any other lock: the
    // operations a delete cascades into are staged with the others.
    // Group by collection, keeping each collection's operations in order.
    // The operations are moved, not copied: they hold the documents.
    let checked = super::foreign_keys::check_operations(db, operations, resolve)?;
    let operations = checked.operations;
    // Asked once: a deferred replication log wants none of it.
    let whole = whole && super::foreign_keys::wants_commits(db);
    // What the deletes cascaded into, for whoever replicates: told once the
    // batch is written.
    let observer = (whole || checked.cascaded_from < operations.len())
        .then(|| super::foreign_keys::cascade_observer(db))
        .flatten();
    // A whole commit's operations are taken further down, once its inserts
    // hold their counters' numbers.
    let cascaded = match &observer {
        Some(_) if !whole => operations[checked.cascaded_from..]
            .iter()
            .filter_map(reported)
            .collect(),
        _ => Vec::new(),
    };
    let mut order: Vec<String> = Vec::new();
    let mut ops_by_collection: HashMap<String, Vec<Operation>> = HashMap::new();
    for op in operations {
        let known = order
            .iter()
            .find(|name| name.split_once(':') == Some((op.database(), op.collection())));
        match known {
            Some(name) => ops_by_collection
                .get_mut(name)
                .expect("every name in `order` has a group")
                .push(op),
            None => {
                let name = format!("{}:{}", op.database(), op.collection());
                order.push(name.clone());
                ops_by_collection.insert(name, vec![op]);
            }
        }
    }

    // Collections are locked in name order: a commit is the only writer
    // that holds write stripes of several collections at once, and a
    // fixed order keeps two commits from deadlocking on them. The
    // collections only read are locked too, in the same order.
    let read_by: HashMap<&str, &Arc<ReadTracker>> = reads
        .iter()
        .map(|(name, tracker)| (name.as_str(), tracker))
        .collect();
    for (name, _) in reads {
        if !ops_by_collection.contains_key(name) {
            order.push(name.clone());
        }
    }
    order.sort();

    let collections = order
        .iter()
        .map(|name| resolve(name))
        .collect::<DbResult<Vec<_>>>()?;

    // Commit gates, before any key lock: shared for a collection this
    // commit writes, exclusive for one it read by range, held until the
    // written collections' generations have moved (`finish`), so a
    // commit that checks a generation sees every commit before it.
    let mut prepared = PreparedCommit {
        fk_gates: checked.gates,
        cascaded,
        observer,
        ..Default::default()
    };
    for (name, collection) in order.iter().zip(&collections) {
        let state = collection.ks.state();
        if read_by.get(name.as_str()).is_some_and(|t| t.is_ranged()) {
            prepared.gates.push(state.hold_commit_gate(true));
        } else if ops_by_collection.contains_key(name) {
            prepared.gates.push(state.hold_commit_gate(false));
        }
    }

    for (coll_name, collection) in order.iter().zip(collections) {
        let mut ops = ops_by_collection.remove(coll_name).unwrap_or_default();
        // Counters before the keys: the numbers are in the documents
        // before their unique values are locked and checked.
        if let Some(numbering) = collection.number_operations(&mut ops)? {
            numbering.stage(&mut prepared.batch, &collection.live_cf()?);
            prepared.counters.push(numbering);
        }
        if whole && prepared.observer.is_some() {
            prepared.cascaded.extend(ops.iter().filter_map(reported));
        }
        let tracker = read_by.get(coll_name.as_str());
        let read_keys: Vec<(String, Option<Box<str>>)> = tracker
            .map(|t| {
                t.points()
                    .into_iter()
                    .map(|(key, rev)| (String::from_utf8_lossy(&key).into_owned(), rev))
                    .collect()
            })
            .unwrap_or_default();
        prepared
            .guards
            .extend(collection.lock_for_transaction_reading(&ops, &read_keys));
        if let Some(tracker) = tracker {
            collection.validate_reads(tracker, &read_keys)?;
        }
        if !ops.is_empty() {
            // A formerly empty collection may have switched to shard routing
            // after the transaction staged its first local document.
            if collection
                .get_shard_config()
                .is_some_and(|c| c.num_shards > 0)
            {
                return Err(crate::error::DbError::TransactionConflict(format!(
                    "Collection '{coll_name}' now routes writes to shards"
                )));
            }
            let plan = collection.stage_transaction_operations(ops, &mut prepared.batch)?;
            prepared.staged.push((collection, plan));
        }
    }
    Ok(prepared)
}

/// An operation as whoever replicates is told of it: the document as it is
/// stored, or `None` for one deleted.
fn reported(op: &Operation) -> Option<super::foreign_keys::Cascaded> {
    let document = match op {
        Operation::Insert { data, .. } => Some(data.clone()),
        Operation::Update { new_data, .. } => Some(new_data.clone()),
        Operation::Delete { .. } => None,
        _ => return None,
    };
    Some(super::foreign_keys::Cascaded {
        database: op.database().to_string(),
        collection: op.collection().to_string(),
        key: op.key().to_string(),
        document,
    })
}

impl PreparedCommit {
    /// Commit as the writer of a cluster under `term`. The replication log
    /// is another store, written after this one: a process killed in
    /// between left a commit here that no other node ever had, and that
    /// nobody could set aside (`faults cluster` writer-crash, 2026-12-22).
    /// The batch then says itself that it is not logged yet; the next start
    /// logs it ([`unlogged_commits`]).
    pub fn commit_under(&mut self, db: &Arc<DB>, term: Option<u64>) -> DbResult<()> {
        let Some(term) = term else {
            return Ok(());
        };
        let commit = Commit {
            term,
            id: uuid::Uuid::now_v7().simple().to_string(),
        };
        if self.observer.is_some() && !self.cascaded.is_empty() {
            let meta = db.cf_handle(super::engine::META_CF).ok_or_else(|| {
                DbError::InternalError("the _meta column family is missing".to_string())
            })?;
            let keys: Vec<_> = self
                .cascaded
                .iter()
                .map(|w| (&w.database, &w.collection, &w.key))
                .collect();
            let record = serde_json::to_vec(&(term, keys))
                .map_err(|e| DbError::InternalError(format!("commit record: {e}")))?;
            self.batch
                .put_cf(&meta, format!("{UNLOGGED_PREFIX}{}", commit.id), record);
        }
        self.unlogged = Some((commit, db.clone()));
        Ok(())
    }

    /// Note in the batch that what the deletes cascaded into is not logged
    /// yet, as the delete itself is (`super::unlogged`).
    pub(super) fn note_cascaded(&mut self, db: &Arc<DB>) {
        if !super::unlogged::watching() {
            return;
        }
        let mut documents: std::collections::BTreeMap<_, Vec<&str>> = Default::default();
        for write in &self.cascaded {
            let name = format!("{}:{}", write.database, write.collection);
            let keys = documents.entry((name, write.document.is_none()));
            keys.or_default().push(&write.key);
        }
        for ((name, deleted), keys) in documents {
            super::unlogged::note(db, &mut self.batch, &name, deleted, keys.into_iter());
        }
    }

    /// The batch is written: count it, release the locks, move the
    /// generations and publish the changes, then open the gates.
    pub fn finish(self) {
        for (collection, plan) in &self.staged {
            collection.count_transaction_operations(plan);
        }
        drop(self.guards);
        drop(self.counters);
        for (collection, plan) in self.staged {
            collection.finish_transaction_operations(plan);
        }
        // Before the gates open: a later write to these documents is
        // logged after this one.
        if let Some(observer) = self.observer {
            if !self.cascaded.is_empty() {
                let commit = self.unlogged.as_ref().map(|(commit, _)| commit.clone());
                observer(self.cascaded, commit);
                if let Some((commit, db)) = &self.unlogged {
                    forget_unlogged(db, commit);
                }
            }
        }
        drop(self.gates);
        drop(self.fk_gates);
    }
}

struct Job {
    prepared: PreparedCommit,
    sync: bool,
    done: tokio::sync::oneshot::Sender<DbResult<()>>,
}

/// Commits gathered into one write at most.
const MAX_GROUP: usize = 256;

pub struct GroupCommitter {
    jobs: mpsc::Sender<Job>,
}

impl GroupCommitter {
    pub fn start(db: &Arc<DB>) -> Self {
        let (jobs, queue) = mpsc::channel();
        let db = Arc::downgrade(db);
        std::thread::Builder::new()
            .name("solidb-commit".to_string())
            .spawn(move || run(db, queue))
            .expect("the commit thread starts");
        GroupCommitter { jobs }
    }

    /// Write `prepared` with the commits waiting beside it, and finish it.
    pub async fn commit(&self, prepared: PreparedCommit, sync: bool) -> DbResult<()> {
        let (done, finished) = tokio::sync::oneshot::channel();
        let job = Job {
            prepared,
            sync,
            done,
        };
        if self.jobs.send(job).is_err() {
            return Err(DbError::InternalError(
                "the commit thread has stopped".to_string(),
            ));
        }
        finished.await.unwrap_or_else(|_| {
            Err(DbError::InternalError(
                "the commit thread dropped a commit".to_string(),
            ))
        })
    }
}

fn run(db: Weak<DB>, queue: mpsc::Receiver<Job>) {
    while let Ok(first) = queue.recv() {
        let mut group = vec![first];
        while group.len() < MAX_GROUP {
            match queue.try_recv() {
                Ok(job) => group.push(job),
                Err(_) => break,
            }
        }
        let Some(db) = db.upgrade() else {
            fail(group, "the database is closed");
            continue;
        };
        // One batch for as many as the engine merges; a batch it cannot
        // merge starts the next write.
        let mut batch = KvBatch::default();
        let mut sync = false;
        let mut merged: Vec<Job> = Vec::with_capacity(group.len());
        for mut job in group {
            if let Err(alone) = batch.append(std::mem::take(&mut job.prepared.batch)) {
                write(
                    &db,
                    std::mem::take(&mut batch),
                    sync,
                    std::mem::take(&mut merged),
                );
                batch = alone;
                sync = false;
            }
            sync |= job.sync;
            merged.push(job);
        }
        write(&db, batch, sync, merged);
    }
}

fn write(db: &DB, batch: KvBatch, sync: bool, jobs: Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    let mut opts = KvWriteOptions::default();
    opts.set_sync(sync);
    match db.write_opt(batch, &opts) {
        Ok(()) => {
            for job in jobs {
                job.prepared.finish();
                let _ = job.done.send(Ok(()));
            }
        }
        Err(e) => fail(jobs, &format!("Failed to commit transaction batch: {}", e)),
    }
}

/// Nothing was written: each commit lets go of what it held and its
/// connection is told why.
fn fail(jobs: Vec<Job>, why: &str) {
    for job in jobs {
        drop(job.prepared);
        let _ = job.done.send(Err(DbError::InternalError(why.to_string())));
    }
}
