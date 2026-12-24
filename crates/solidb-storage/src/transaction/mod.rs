pub mod lock_manager;
pub mod manager;
pub mod wal;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Unique identifier for a transaction (timestamp-based for ordering)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TransactionId(u64);

impl TransactionId {
    /// Create a new transaction ID: current timestamp (nanos), bumped past
    /// the last issued ID when the clock tick is too coarse to distinguish
    /// concurrent callers. A raw timestamp collides under concurrency — two
    /// threads beginning transactions in the same clock tick used to get the
    /// SAME ID, which merges their entries at WAL replay and confuses the
    /// lock table.
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST: AtomicU64 = AtomicU64::new(0);

        let now = crate::storage::SystemTime::now()
            .duration_since(crate::storage::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;

        let mut last = LAST.load(Ordering::Relaxed);
        loop {
            let candidate = now.max(last + 1);
            match LAST.compare_exchange_weak(last, candidate, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Self(candidate),
                Err(actual) => last = actual,
            }
        }
    }

    /// Create a transaction ID from a raw value
    pub fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Get the raw value
    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

impl Default for TransactionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tx:{}", self.0)
    }
}

/// Transaction state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionState {
    /// Transaction is active and accepting operations
    Active,
    /// Transaction is being committed (two-phase commit)
    Preparing,
    /// Transaction has been committed successfully
    Committed,
    /// Transaction has been aborted/rolled back
    Aborted,
}

/// Isolation level for transactions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IsolationLevel {
    /// Read uncommitted data (dirty reads possible) - no WAL needed
    ReadUncommitted,
    /// Read only committed data (default)
    #[default]
    ReadCommitted,
    /// Repeatable reads within transaction
    RepeatableRead,
    /// Fully serializable execution
    Serializable,
}

impl IsolationLevel {
    /// Whether a transaction at this level records what its queries read
    /// and has it checked at commit ([`ReadSet`]).
    pub fn tracks_reads(&self) -> bool {
        matches!(
            self,
            IsolationLevel::RepeatableRead | IsolationLevel::Serializable
        )
    }

    /// Returns true if this isolation level requires WAL for durability
    pub fn requires_wal(&self) -> bool {
        match self {
            IsolationLevel::ReadUncommitted => false,
            IsolationLevel::ReadCommitted => true,
            IsolationLevel::RepeatableRead => true,
            IsolationLevel::Serializable => true,
        }
    }
}

/// Type of operation within a transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Operation {
    /// Insert a document
    Insert {
        database: String,
        collection: String,
        key: String,
        data: Value,
    },
    /// Update a document
    Update {
        database: String,
        collection: String,
        key: String,
        old_data: Value,
        new_data: Value,
    },
    /// Delete a document
    Delete {
        database: String,
        collection: String,
        key: String,
        old_data: Value,
    },
    /// Store a blob chunk
    PutBlobChunk {
        database: String,
        collection: String,
        key: String,
        chunk_index: u32,
        data: Vec<u8>,
    },
    /// Delete blob data
    DeleteBlob {
        database: String,
        collection: String,
        key: String,
    },
}

impl Operation {
    /// Get the database name for this operation
    pub fn database(&self) -> &str {
        match self {
            Operation::Insert { database, .. } => database,
            Operation::Update { database, .. } => database,
            Operation::Delete { database, .. } => database,
            Operation::PutBlobChunk { database, .. } => database,
            Operation::DeleteBlob { database, .. } => database,
        }
    }

    /// Get the collection name for this operation
    pub fn collection(&self) -> &str {
        match self {
            Operation::Insert { collection, .. } => collection,
            Operation::Update { collection, .. } => collection,
            Operation::Delete { collection, .. } => collection,
            Operation::PutBlobChunk { collection, .. } => collection,
            Operation::DeleteBlob { collection, .. } => collection,
        }
    }

    /// Get the document key for this operation
    pub fn key(&self) -> &str {
        match self {
            Operation::Insert { key, .. } => key,
            Operation::Update { key, .. } => key,
            Operation::Delete { key, .. } => key,
            Operation::PutBlobChunk { key, .. } => key,
            Operation::DeleteBlob { key, .. } => key,
        }
    }
}

/// What a transaction's queries read, per collection (`db:coll`), for the
/// levels that [`IsolationLevel::tracks_reads`]. Shared by the clones of a
/// transaction, never serialized.
#[derive(Debug, Clone, Default)]
pub struct ReadSet(
    std::sync::Arc<
        parking_lot::Mutex<
            std::collections::BTreeMap<
                String,
                std::sync::Arc<crate::storage::keyspace::ReadTracker>,
            >,
        >,
    >,
);

impl ReadSet {
    /// A handle of `collection` whose reads are recorded here. The first
    /// call for a collection is the moment its range rule starts from.
    pub fn track(&self, collection: &crate::storage::Collection) -> crate::storage::Collection {
        let tracker = std::sync::Arc::clone(
            self.0
                .lock()
                .entry(collection.name.clone())
                .or_insert_with(|| collection.ks.new_tracker()),
        );
        collection.tracked(tracker)
    }

    /// Every collection read, in name order.
    pub fn trackers(
        &self,
    ) -> Vec<(
        String,
        std::sync::Arc<crate::storage::keyspace::ReadTracker>,
    )> {
        self.0
            .lock()
            .iter()
            .map(|(name, tracker)| (name.clone(), std::sync::Arc::clone(tracker)))
            .collect()
    }

    /// A document read twice at two revisions, if any.
    pub fn conflict(&self) -> Option<String> {
        self.0
            .lock()
            .values()
            .find_map(|tracker| tracker.conflict())
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }
}

/// Represents an active transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    /// Unique transaction identifier
    pub id: TransactionId,
    /// Current state
    pub state: TransactionState,
    /// Isolation level
    pub isolation_level: IsolationLevel,
    /// List of operations performed in this transaction
    pub operations: Vec<Operation>,
    /// Timestamp when transaction started (for MVCC)
    pub read_timestamp: u64,
    /// Timestamp when transaction commits (for MVCC)
    pub write_timestamp: Option<u64>,
    /// When the transaction was created
    pub created_at: DateTime<Utc>,
    /// Validation errors encountered (cleared on successful validation)
    pub validation_errors: Vec<String>,
    /// What its queries read, at the levels that track it.
    #[serde(skip)]
    pub reads: Option<ReadSet>,
    /// Write-only identity checks for levels that do not track query reads.
    #[serde(skip)]
    pub(crate) write_targets: Option<ReadSet>,
}

impl Transaction {
    /// Create a new transaction
    pub fn new(isolation_level: IsolationLevel) -> Self {
        let id = TransactionId::new();
        let read_timestamp = id.as_u64();

        Self {
            id,
            state: TransactionState::Active,
            isolation_level,
            operations: Vec::new(),
            read_timestamp,
            write_timestamp: None,
            created_at: Utc::now(),
            validation_errors: Vec::new(),
            reads: isolation_level.tracks_reads().then(ReadSet::default),
            write_targets: None,
        }
    }

    /// Remember the first keyspace behind the name, even for a blind insert.
    /// Do not expose a tracker to queries at Read Committed.
    pub(crate) fn pin_write_target(&mut self, collection: &crate::storage::Collection) {
        let targets = match &self.reads {
            Some(reads) => reads,
            None => self.write_targets.get_or_insert_with(ReadSet::default),
        };
        targets
            .0
            .lock()
            .entry(collection.name.clone())
            .or_insert_with(|| collection.ks.new_tracker());
    }

    /// Add an operation to the transaction
    pub fn add_operation(&mut self, operation: Operation) {
        self.operations.push(operation);
    }

    /// Check if the transaction is active
    pub fn is_active(&self) -> bool {
        self.state == TransactionState::Active
    }

    /// Add a validation error
    pub fn add_validation_error(&mut self, error: String) {
        self.validation_errors.push(error);
    }

    /// Check if transaction has validation errors
    pub fn has_validation_errors(&self) -> bool {
        !self.validation_errors.is_empty()
    }

    /// Get all validation errors
    pub fn get_validation_errors(&self) -> &[String] {
        &self.validation_errors
    }

    /// Clear validation errors
    pub fn clear_validation_errors(&mut self) {
        self.validation_errors.clear();
    }

    /// Mark transaction as preparing to commit
    pub fn prepare(&mut self) {
        self.state = TransactionState::Preparing;
        self.write_timestamp = Some(TransactionId::new().as_u64());
    }

    /// Mark transaction as committed
    pub fn commit(&mut self) {
        self.state = TransactionState::Committed;
    }

    /// Mark transaction as aborted
    pub fn abort(&mut self) {
        self.state = TransactionState::Aborted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transaction_id_ordering() {
        let id1 = TransactionId::new();
        std::thread::sleep(std::time::Duration::from_nanos(100));
        let id2 = TransactionId::new();
        assert!(id1 < id2);
    }

    #[test]
    fn test_transaction_lifecycle() {
        let mut tx = Transaction::new(IsolationLevel::ReadCommitted);
        assert_eq!(tx.state, TransactionState::Active);
        assert!(tx.is_active());

        tx.prepare();
        assert_eq!(tx.state, TransactionState::Preparing);
        assert!(!tx.is_active());
        assert!(tx.write_timestamp.is_some());

        tx.commit();
        assert_eq!(tx.state, TransactionState::Committed);
    }

    #[test]
    fn test_transaction_operations() {
        let mut tx = Transaction::new(IsolationLevel::ReadCommitted);

        tx.add_operation(Operation::Insert {
            database: "_system".to_string(),
            collection: "users".to_string(),
            key: "user1".to_string(),
            data: serde_json::json!({"name": "Alice"}),
        });

        assert_eq!(tx.operations.len(), 1);
        assert_eq!(tx.operations[0].database(), "_system");
        assert_eq!(tx.operations[0].collection(), "users");
        assert_eq!(tx.operations[0].key(), "user1");
    }

    #[test]
    fn test_isolation_level_default() {
        let level = IsolationLevel::default();
        assert_eq!(level, IsolationLevel::ReadCommitted);
    }

    #[test]
    fn test_transaction_id_from_u64() {
        let id = TransactionId::from_u64(12345);
        assert_eq!(id.as_u64(), 12345);
    }

    #[test]
    fn test_transaction_id_display() {
        let id = TransactionId::from_u64(99);
        assert_eq!(format!("{}", id), "tx:99");
    }

    #[test]
    fn test_transaction_id_default() {
        let id1 = TransactionId::default();
        let id2 = TransactionId::default();
        // Both should be unique
        assert!(id1.as_u64() > 0);
        assert!(id2.as_u64() > 0);
    }

    #[test]
    fn test_transaction_abort() {
        let mut tx = Transaction::new(IsolationLevel::Serializable);
        tx.abort();
        assert_eq!(tx.state, TransactionState::Aborted);
        assert!(!tx.is_active());
    }

    #[test]
    fn test_transaction_validation_errors() {
        let mut tx = Transaction::new(IsolationLevel::ReadCommitted);
        assert!(!tx.has_validation_errors());

        tx.add_validation_error("Error 1".to_string());
        tx.add_validation_error("Error 2".to_string());

        assert!(tx.has_validation_errors());
        assert_eq!(tx.get_validation_errors().len(), 2);

        tx.clear_validation_errors();
        assert!(!tx.has_validation_errors());
    }

    #[test]
    fn test_operation_update() {
        let op = Operation::Update {
            database: "db".to_string(),
            collection: "coll".to_string(),
            key: "key1".to_string(),
            old_data: serde_json::json!({"a": 1}),
            new_data: serde_json::json!({"a": 2}),
        };

        assert_eq!(op.database(), "db");
        assert_eq!(op.collection(), "coll");
        assert_eq!(op.key(), "key1");
    }

    #[test]
    fn test_operation_delete() {
        let op = Operation::Delete {
            database: "mydb".to_string(),
            collection: "mycoll".to_string(),
            key: "doc1".to_string(),
            old_data: serde_json::json!({}),
        };

        assert_eq!(op.database(), "mydb");
        assert_eq!(op.collection(), "mycoll");
        assert_eq!(op.key(), "doc1");
    }

    #[test]
    fn test_operation_put_blob_chunk() {
        let op = Operation::PutBlobChunk {
            database: "blobs".to_string(),
            collection: "files".to_string(),
            key: "file1".to_string(),
            chunk_index: 0,
            data: vec![1, 2, 3, 4],
        };

        assert_eq!(op.database(), "blobs");
        assert_eq!(op.collection(), "files");
        assert_eq!(op.key(), "file1");
    }

    #[test]
    fn test_operation_delete_blob() {
        let op = Operation::DeleteBlob {
            database: "blobs".to_string(),
            collection: "files".to_string(),
            key: "file2".to_string(),
        };

        assert_eq!(op.database(), "blobs");
        assert_eq!(op.key(), "file2");
    }

    #[test]
    fn test_isolation_level_variants() {
        let levels = [
            IsolationLevel::ReadUncommitted,
            IsolationLevel::ReadCommitted,
            IsolationLevel::RepeatableRead,
            IsolationLevel::Serializable,
        ];

        for level in levels {
            let tx = Transaction::new(level);
            assert_eq!(tx.isolation_level, level);
        }
    }

    #[test]
    fn test_transaction_state_variants() {
        let mut tx = Transaction::new(IsolationLevel::ReadCommitted);

        assert_eq!(tx.state, TransactionState::Active);

        tx.prepare();
        assert_eq!(tx.state, TransactionState::Preparing);

        tx.commit();
        assert_eq!(tx.state, TransactionState::Committed);
    }

    #[test]
    fn test_transaction_serialization() {
        let tx = Transaction::new(IsolationLevel::ReadCommitted);
        let json = serde_json::to_string(&tx).unwrap();
        assert!(json.contains("Active"));

        let deserialized: Transaction = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.id.as_u64(), tx.id.as_u64());
    }

    /// Which levels check their reads at commit and which keep a WAL
    /// (card #1188: survivors of the mutation pass).
    #[test]
    fn each_level_says_what_it_keeps() {
        use IsolationLevel::*;
        let levels = [ReadUncommitted, ReadCommitted, RepeatableRead, Serializable];
        let tracks: Vec<bool> = levels.iter().map(|l| l.tracks_reads()).collect();
        let wal: Vec<bool> = levels.iter().map(|l| l.requires_wal()).collect();
        assert_eq!(tracks, [false, false, true, true]);
        assert_eq!(wal, [false, true, true, true]);
    }

    /// A read set records each collection read, and names a document read
    /// at two revisions (card #1188).
    #[test]
    fn a_read_set_names_a_document_read_at_two_revisions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.create_collection("docs".to_string(), None).unwrap();
        let docs = engine.get_collection("docs").unwrap();
        docs.insert(serde_json::json!({"_key": "k", "n": 1}))
            .unwrap();

        let reads = ReadSet::default();
        assert!(reads.is_empty());
        assert!(reads.trackers().is_empty());
        let tracked = reads.track(&docs);
        assert!(!reads.is_empty());
        let names: Vec<String> = reads.trackers().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, std::slice::from_ref(&docs.name));

        tracked.get("k").unwrap();
        assert_eq!(reads.conflict(), None, "one read is no conflict");
        docs.update("k", serde_json::json!({"n": 2})).unwrap();
        tracked.get("k").unwrap();
        let conflict = reads.conflict().expect("read at two revisions");
        assert!(conflict.contains('k'), "{conflict}");
    }
}
