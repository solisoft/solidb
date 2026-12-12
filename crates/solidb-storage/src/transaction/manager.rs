use super::lock_manager::LockManager;
use super::wal::WalWriter;
use super::{IsolationLevel, Operation, Transaction, TransactionId};
use crate::error::{DbError, DbResult};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[allow(dead_code)]
pub struct TransactionManager {
    active_transactions: Arc<RwLock<HashMap<TransactionId, Arc<RwLock<Transaction>>>>>,
    wal: Arc<WalWriter>,
    lock_manager: Arc<LockManager>,
    timeout: Duration,
    wal_batch_size: usize,
}

impl TransactionManager {
    pub fn new(wal_path: PathBuf) -> DbResult<Self> {
        Self::with_wal_batch_size(wal_path, 100)
    }

    pub fn with_wal_batch_size(wal_path: PathBuf, batch_size: usize) -> DbResult<Self> {
        let wal = WalWriter::with_batch_size(&wal_path, batch_size)?;

        Ok(Self {
            active_transactions: Arc::new(RwLock::new(HashMap::new())),
            wal: Arc::new(wal),
            lock_manager: Arc::new(LockManager::new()),
            timeout: Duration::from_secs(300),
            wal_batch_size: batch_size,
        })
    }

    /// Set transaction timeout
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Begin a new transaction
    ///
    /// Audit M7: nothing is written to the transaction WAL any more. It used
    /// to get a `Begin` line here and a fsynced `Commit` line at commit, but
    /// no operation was ever logged, so replay recovered nothing while the
    /// file grew without bound. Atomicity and durability now come from the
    /// commit being a single storage batch (synced for isolation
    /// levels that `requires_wal`), which RocksDB's own WAL covers.
    pub fn begin(&self, isolation_level: IsolationLevel) -> DbResult<TransactionId> {
        let tx = Transaction::new(isolation_level);
        let tx_id = tx.id;

        {
            let mut active = self.active_transactions.write().unwrap();
            active.insert(tx_id, Arc::new(RwLock::new(tx)));
        }

        tracing::debug!("Transaction {} started", tx_id);
        Ok(tx_id)
    }

    /// Get a transaction (returns a clone for thread safety)
    pub fn get(&self, tx_id: TransactionId) -> DbResult<Arc<RwLock<Transaction>>> {
        let active = self.active_transactions.read().unwrap();
        active.get(&tx_id).cloned().ok_or_else(|| {
            // In a cluster, the usual cause is a request sent to another
            // node than the one that began it (card #1077).
            DbError::TransactionNotFound(format!(
                "{tx_id} is not open on this node: it has committed, rolled back or \
                     expired, or it was begun on another node (a transaction lives on the \
                     node that began it; send each of its requests there)"
            ))
        })
    }

    /// Check if a transaction exists and is active
    pub fn is_active(&self, tx_id: TransactionId) -> bool {
        let active = self.active_transactions.read().unwrap();
        active
            .get(&tx_id)
            .map(|tx| tx.read().unwrap().is_active())
            .unwrap_or(false)
    }

    /// Validate transaction before commit (consistency checks)
    pub fn validate(&self, tx_id: TransactionId) -> DbResult<()> {
        let tx_arc = self.get(tx_id)?;

        // First, collect all errors without holding the write lock. Per
        // key: how many inserts, and whether an update follows a delete.
        // (Keyed by borrowed names: this used to format a key and clone
        // every operation, documents included, on each commit.)
        let errors = {
            let tx = tx_arc.read().unwrap();
            let mut validation_errors = Vec::new();

            #[derive(Default)]
            struct Seen {
                inserts: usize,
                deleted: bool,
                updated_after_delete: bool,
            }
            let mut seen_keys: HashMap<(&str, &str, &str), Seen> = HashMap::new();
            for op in &tx.operations {
                let seen = seen_keys
                    .entry((op.database(), op.collection(), op.key()))
                    .or_default();
                match op {
                    Operation::Insert { .. } => seen.inserts += 1,
                    Operation::Delete { .. } => seen.deleted = true,
                    Operation::Update { .. } if seen.deleted => seen.updated_after_delete = true,
                    _ => {}
                }
            }

            for ((database, collection, key), seen) in &seen_keys {
                let key = format!("{}:{}:{}", database, collection, key);
                if seen.inserts > 1 {
                    validation_errors.push(format!(
                        "Duplicate insert for key {} within transaction",
                        key
                    ));
                }
                if seen.updated_after_delete {
                    validation_errors.push(format!(
                        "Cannot update deleted document {} within transaction",
                        key
                    ));
                }
            }

            validation_errors
        };

        // Now add errors to transaction
        {
            let mut tx = tx_arc.write().unwrap();
            tx.clear_validation_errors();
            for error in errors {
                tx.add_validation_error(error);
            }

            // If there are validation errors, return them
            if tx.has_validation_errors() {
                let error_msg = tx.get_validation_errors().join("; ");
                return Err(DbError::TransactionConflict(format!(
                    "Transaction validation failed: {}",
                    error_msg
                )));
            }
        }

        Ok(())
    }

    /// First half of a commit: freeze the transaction and validate it.
    ///
    /// Moves the transaction from `Active` to `Preparing` — so no further
    /// operations can be added and a concurrent commit, rollback or the
    /// expiry reaper cannot act on it — then runs [`Self::validate`]. On a
    /// validation failure the transaction is aborted (removed, locks
    /// released) before the error is returned; nothing has been written.
    ///
    /// Returns the operations to apply and whether the write must be synced.
    pub fn prepare_commit(&self, tx_id: TransactionId) -> DbResult<(Vec<Operation>, bool)> {
        self.prepare_commit_with_reads(tx_id)
            .map(|(operations, sync, _)| (operations, sync))
    }

    /// [`Self::prepare_commit`], also returning what the transaction's
    /// queries read, for the commit to check (`None` at the levels that do
    /// not track it).
    pub fn prepare_commit_with_reads(
        &self,
        tx_id: TransactionId,
    ) -> DbResult<(Vec<Operation>, bool, Option<super::ReadSet>)> {
        let tx_arc = self.get(tx_id)?;

        let requires_sync = {
            let mut tx = tx_arc.write().unwrap();
            if !tx.is_active() {
                return Err(DbError::TransactionConflict(format!(
                    "Transaction {} is not active (state: {:?})",
                    tx_id, tx.state
                )));
            }
            tx.prepare();
            tx.isolation_level.requires_wal()
        };

        // Audit D2: validate *before* anything is written.
        if let Err(e) = self.validate(tx_id) {
            self.abort(tx_id);
            return Err(e);
        }

        // Taken, not copied: the transaction is frozen, nothing reads its
        // operations again, and they hold every document it wrote.
        let mut tx = tx_arc.write().unwrap();
        Ok((
            std::mem::take(&mut tx.operations),
            requires_sync,
            tx.reads.clone().or_else(|| tx.write_targets.clone()),
        ))
    }

    /// Second half of a commit, once its writes are durable: mark it
    /// committed, forget it, release its locks.
    pub fn finish_commit(&self, tx_id: TransactionId) -> DbResult<()> {
        let tx_arc = self.get(tx_id)?;
        tx_arc.write().unwrap().commit();

        {
            let mut active = self.active_transactions.write().unwrap();
            active.remove(&tx_id);
        }
        self.lock_manager.release_locks(tx_id);

        tracing::debug!("Transaction {} committed", tx_id);
        Ok(())
    }

    /// Commit a transaction that has no storage effects to apply (the
    /// storage engine drives [`Self::prepare_commit`] / [`Self::finish_commit`]
    /// itself so it can write in between).
    pub fn commit(&self, tx_id: TransactionId) -> DbResult<()> {
        self.prepare_commit(tx_id)?;
        self.finish_commit(tx_id)
    }

    /// Abort regardless of state: used when a commit fails part-way, after
    /// the transaction has already left `Active`. Nothing was written, so
    /// dropping it and its locks is the whole rollback.
    pub fn abort(&self, tx_id: TransactionId) {
        let removed = {
            let mut active = self.active_transactions.write().unwrap();
            active.remove(&tx_id)
        };
        if let Some(tx_arc) = removed {
            tx_arc.write().unwrap().abort();
        }
        self.lock_manager.release_locks(tx_id);
        tracing::debug!("Transaction {} aborted", tx_id);
    }

    pub fn rollback(&self, tx_id: TransactionId) -> DbResult<()> {
        let tx_arc = self.get(tx_id)?;

        {
            let mut tx = tx_arc.write().unwrap();
            if tx.state == super::TransactionState::Preparing {
                // A commit is writing this transaction right now; yanking its
                // locks mid-write would let another writer in before the
                // commit finishes. The committer cleans up on either outcome.
                return Err(DbError::TransactionConflict(format!(
                    "Transaction {} is being committed",
                    tx_id
                )));
            }
            tx.abort();
        }

        {
            let mut active = self.active_transactions.write().unwrap();
            active.remove(&tx_id);
        }

        // Release locks
        self.lock_manager.release_locks(tx_id);

        tracing::debug!("Transaction {} rolled back", tx_id);
        Ok(())
    }

    /// Get all active transaction IDs
    pub fn active_transaction_ids(&self) -> Vec<TransactionId> {
        let active = self.active_transactions.read().unwrap();
        active.keys().copied().collect()
    }

    /// Get transaction count
    pub fn transaction_count(&self) -> usize {
        let active = self.active_transactions.read().unwrap();
        active.len()
    }

    /// Clean up expired transactions
    pub fn cleanup_expired(&self) -> usize {
        let now = chrono::Utc::now();
        let mut expired = Vec::new();

        {
            let active = self.active_transactions.read().unwrap();
            for (tx_id, tx_arc) in active.iter() {
                let tx = tx_arc.read().unwrap();
                // A transaction mid-commit is not abandoned.
                if tx.is_active()
                    && now
                        .signed_duration_since(tx.created_at)
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        > self.timeout
                {
                    expired.push(*tx_id);
                }
            }
        }

        let count = expired.len();
        for tx_id in expired {
            tracing::warn!("Aborting expired transaction {}", tx_id);
            let _ = self.rollback(tx_id);
        }

        count
    }

    pub fn wal(&self) -> &Arc<WalWriter> {
        &self.wal
    }

    pub fn lock_manager(&self) -> &Arc<LockManager> {
        &self.lock_manager
    }

    /// Nothing in the transaction WAL is needed once its contents are
    /// applied (see [`Self::begin`]), so a checkpoint empties it rather than
    /// appending a marker to a file that would otherwise only grow.
    pub fn checkpoint(&self) -> DbResult<()> {
        self.wal.truncate()
    }
}

impl std::fmt::Debug for TransactionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionManager")
            .field("active_count", &self.transaction_count())
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_begin_transaction() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        assert!(manager.is_active(tx_id));
        assert_eq!(manager.transaction_count(), 1);
    }

    #[test]
    fn test_commit_transaction() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        manager.commit(tx_id).unwrap();

        assert!(!manager.is_active(tx_id));
        assert_eq!(manager.transaction_count(), 0);
    }

    #[test]
    fn test_rollback_transaction() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        manager.rollback(tx_id).unwrap();

        assert!(!manager.is_active(tx_id));
        assert_eq!(manager.transaction_count(), 0);
    }

    #[test]
    fn test_multiple_transactions() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let tx1 = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx2 = manager.begin(IsolationLevel::Serializable).unwrap();

        assert_eq!(manager.transaction_count(), 2);
        assert!(manager.is_active(tx1));
        assert!(manager.is_active(tx2));

        manager.commit(tx1).unwrap();
        assert_eq!(manager.transaction_count(), 1);

        manager.rollback(tx2).unwrap();
        assert_eq!(manager.transaction_count(), 0);
    }

    #[test]
    fn test_transaction_not_found() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let fake_id = TransactionId::new();
        assert!(manager.get(fake_id).is_err());
    }

    #[test]
    fn test_double_commit() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        manager.commit(tx_id).unwrap();

        // Second commit should fail (transaction not found)
        assert!(manager.commit(tx_id).is_err());
    }

    #[test]
    fn test_failed_validation_aborts_and_releases_locks() {
        let dir = tempdir().unwrap();
        let manager = TransactionManager::new(dir.path().join("test.wal")).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        manager
            .lock_manager()
            .acquire_exclusive(tx_id, "db", "c", "k")
            .unwrap();
        {
            let tx_arc = manager.get(tx_id).unwrap();
            let mut tx = tx_arc.write().unwrap();
            for _ in 0..2 {
                tx.add_operation(Operation::Insert {
                    database: "db".into(),
                    collection: "c".into(),
                    key: "k".into(),
                    data: serde_json::json!({}),
                });
            }
        }

        assert!(matches!(
            manager.prepare_commit(tx_id),
            Err(DbError::TransactionConflict(_))
        ));
        // Gone, and its lock is free for the next transaction.
        assert_eq!(manager.transaction_count(), 0);
        let other = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        assert!(manager
            .lock_manager()
            .acquire_exclusive(other, "db", "c", "k")
            .is_ok());
    }

    #[test]
    fn test_rollback_refused_while_preparing() {
        let dir = tempdir().unwrap();
        let manager = TransactionManager::new(dir.path().join("test.wal")).unwrap();

        let tx_id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        manager.prepare_commit(tx_id).unwrap();
        assert!(manager.rollback(tx_id).is_err());
        assert_eq!(manager.cleanup_expired(), 0);
        manager.finish_commit(tx_id).unwrap();
        assert_eq!(manager.transaction_count(), 0);
    }

    #[test]
    fn test_begin_and_commit_do_not_grow_wal() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let manager = TransactionManager::new(wal_path.clone()).unwrap();

        for _ in 0..10 {
            let tx = manager.begin(IsolationLevel::Serializable).unwrap();
            manager.commit(tx).unwrap();
        }
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);
    }

    /// The active ids, expiry past the timeout, and the lock manager the
    /// transactions use (card #1188: survivors of the mutation pass).
    #[test]
    fn active_ids_expiry_and_locks() {
        let dir = tempdir().unwrap();
        let mut manager = TransactionManager::new(dir.path().join("t.wal")).unwrap();
        let a = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let b = manager.begin(IsolationLevel::Serializable).unwrap();
        let mut ids = manager.active_transaction_ids();
        ids.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(ids, want);

        manager
            .lock_manager()
            .acquire_exclusive(a, "db", "c", "k")
            .unwrap();
        assert_eq!(
            manager.lock_manager().get_locked_keys(a),
            vec![("db".to_string(), "c".to_string(), "k".to_string())]
        );
        assert!(manager.lock_manager().get_locked_keys(b).is_empty());

        // Within the default timeout nothing expires.
        assert_eq!(manager.cleanup_expired(), 0);
        assert_eq!(manager.transaction_count(), 2);
        // Past a short one, both do, and their locks go with them.
        manager.set_timeout(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(manager.cleanup_expired(), 2);
        assert_eq!(manager.transaction_count(), 0);
        assert!(manager.active_transaction_ids().is_empty());
        assert!(manager.lock_manager().get_locked_keys(a).is_empty());
    }

    /// Validation refuses two inserts of one key and an update after a
    /// delete, and accepts the rest (card #1188).
    #[test]
    fn validation_refuses_what_cannot_be_applied() {
        let dir = tempdir().unwrap();
        let manager = TransactionManager::new(dir.path().join("v.wal")).unwrap();
        let op_insert = |key: &str| Operation::Insert {
            database: "db".into(),
            collection: "c".into(),
            key: key.into(),
            data: serde_json::json!({}),
        };
        let op_update = |key: &str| Operation::Update {
            database: "db".into(),
            collection: "c".into(),
            key: key.into(),
            old_data: serde_json::json!({}),
            new_data: serde_json::json!({"n": 1}),
        };
        let op_delete = |key: &str| Operation::Delete {
            database: "db".into(),
            collection: "c".into(),
            key: key.into(),
            old_data: serde_json::json!({}),
        };
        let run = |ops: Vec<Operation>| {
            let tx = manager.begin(IsolationLevel::ReadCommitted).unwrap();
            for op in ops {
                manager.get(tx).unwrap().write().unwrap().add_operation(op);
            }
            manager.validate(tx).map_err(|e| e.to_string())
        };
        assert!(run(vec![op_insert("a"), op_insert("b"), op_update("a")]).is_ok());
        assert!(run(vec![op_update("a"), op_delete("a")]).is_ok());
        let twice = run(vec![op_insert("a"), op_insert("a")]).unwrap_err();
        assert!(
            twice.contains("Duplicate insert") && twice.contains("db:c:a"),
            "{twice}"
        );
        let after = run(vec![op_delete("a"), op_update("a")]).unwrap_err();
        assert!(
            after.contains("Cannot update deleted") && after.contains("db:c:a"),
            "{after}"
        );
    }
}
