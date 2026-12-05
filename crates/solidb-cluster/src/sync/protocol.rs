//! Binary protocol for P2P master-master synchronization
//!
//! Uses bincode for efficient binary serialization over TCP.
//! Includes LZ4 compression for large batches.
//!
//! Extended for offline-first sync with version vectors and client sessions.

use crate::sync::version_vector::VersionVector;
use serde::{Deserialize, Serialize};

/// Type of operation in the replication log
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Operation {
    Insert,
    Update,
    Delete,
    CreateCollection,
    DeleteCollection,
    TruncateCollection,
    CreateDatabase,
    DeleteDatabase,
    PutBlobChunk,
    DeleteBlob,
    // Columnar collection operations
    ColumnarInsert,
    ColumnarDelete,
    ColumnarCreateCollection,
    ColumnarDropCollection,
    ColumnarTruncate,

    // ---------------------------------------------------------------------
    // APPEND ONLY BELOW THIS LINE.
    //
    // `SyncMessage` goes over the wire as bincode (see `encode`), which
    // identifies enum variants by their *position*. Inserting a variant in the
    // middle renumbers every variant after it, so a node running the new build
    // would send `ColumnarInsert` and a node running the old build would decode
    // it as whatever now sits at that index — silent misinterpretation during a
    // rolling upgrade. Appending is safe: an old node hits an unknown index and
    // fails the decode loudly instead.
    // ---------------------------------------------------------------------
    /// Index definitions. Without these an index created on one node existed
    /// only on that node: peers ran unindexed scans, and a TTL index on one
    /// node meant documents expired there and lived forever everywhere else.
    /// Payload is a JSON `IndexSpec` (create) or `IndexRef` (drop).
    CreateIndex,
    DropIndex,
    /// Foreign key definitions (`storage::foreign_keys`). Payload is the
    /// JSON `ForeignKey` (create) or `{"name": …}` (drop). The writes a
    /// delete cascades into travel as ordinary `Update` / `Delete` entries.
    CreateForeignKey,
    DropForeignKey,
    /// An index on a column of a columnar collection. The key is the
    /// column; the payload of a create is the JSON `ColumnarIndexType`.
    ColumnarCreateIndex,
    ColumnarDropIndex,
    /// A counter field (`storage::counters`), declared, changed or handed
    /// to another node: the key is the field, the payload the JSON
    /// `CounterRecord` (definition and state). The later one wins on a
    /// node that applies it, so these are replayed in any order.
    PutCounter,
    /// A counter dropped: the key is the field, the payload `{"epoch": …}`.
    DropCounter,
    /// How long a columnar collection keeps its rows: the payload is
    /// `{"seconds": n}` or `{"seconds": null}`. Each node removes its own
    /// old rows; the removals are not logged.
    ColumnarSetRetention,
    /// A column added to a columnar collection (the payload is its JSON
    /// `ColumnDef`), dropped (the key is its name) or renamed (the key is
    /// the old name, the payload `{"name": new}`). Each is applied once: a
    /// column that is already there, already gone or already renamed is
    /// left as it is.
    ColumnarAddColumn,
    ColumnarDropColumn,
    ColumnarRenameColumn,
    /// What a collection asks of its documents, declared in place of what
    /// it had: its field rules (`storage::field_rules`; the payload is the
    /// JSON list, empty to remove them) and its JSON schema (the payload is
    /// the JSON `CollectionSchema`, absent to remove it). The last one
    /// applied stands.
    SetFieldRules,
    SetSchema,
    /// Document versioning turned on or off for a collection (card #998):
    /// the payload is `{"enabled": bool}`. The last one applied stands; a
    /// node turning it on records its documents as a baseline, as the
    /// origin did.
    SetVersioning,
    /// A named instant of a versioned collection set or removed (card
    /// #1001): `{"name", "micros"}` or `{"name", "deleted": true}`.
    SetVersionTag,
    /// The writes of one transaction's commit follow: the payload is
    /// `{"writes": n}`, the `Insert` / `Update` / `Delete` entries right
    /// after this one. A node applies them as one storage write, so that
    /// a reader there sees the transaction whole or not at all, and a pull
    /// never ends inside them (card #1076). Applies nothing itself.
    TransactionBegin,
}

/// How many document writes follow a [`Operation::TransactionBegin`] entry
/// whose payload is `data`. `None` for any other entry.
pub fn transaction_writes(operation: Operation, data: Option<&[u8]>) -> Option<usize> {
    if operation != Operation::TransactionBegin {
        return None;
    }
    let payload: serde_json::Value = serde_json::from_slice(data?).ok()?;
    payload.get("writes")?.as_u64().map(|n| n as usize)
}

/// The election term of the writer that committed the writes behind a
/// `TransactionBegin` (card #1086): `{"writes": n, "term": t}`. `None` for
/// writes stored as one outside a writer (a delete's cascade).
pub fn transaction_term(operation: Operation, data: Option<&[u8]>) -> Option<u64> {
    if operation != Operation::TransactionBegin {
        return None;
    }
    let payload: serde_json::Value = serde_json::from_slice(data?).ok()?;
    payload.get("term")?.as_u64()
}

/// A single entry in the sync log
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncEntry {
    /// Local sequence number on this node (legacy, for compatibility)
    pub sequence: u64,
    /// Node that originated this entry
    pub origin_node: String,
    /// Sequence on the origin node (legacy, for compatibility)
    pub origin_sequence: u64,
    /// HLC timestamp (physical time component)
    pub hlc_ts: u64,
    /// HLC counter component
    pub hlc_count: u32,
    /// Database name
    pub database: String,
    /// Collection name
    pub collection: String,
    /// Type of operation
    pub operation: Operation,
    /// Document key
    pub document_key: String,
    /// Document data (binary, not JSON)
    #[serde(with = "serde_bytes")]
    pub document_data: Option<Vec<u8>>,
    /// Shard ID for sharded collections
    pub shard_id: Option<u16>,

    // === New fields for offline-first sync ===
    /// Full version vector (replaces sequence numbers for conflict detection)
    pub version_vector: Option<VersionVector>,
    /// Parent version vectors (causal history)
    pub parent_vectors: Vec<VersionVector>,
    /// Is this a delta (patch) or full document?
    pub is_delta: bool,
    /// Delta patch data (if is_delta is true)
    #[serde(with = "serde_bytes")]
    pub delta_data: Option<Vec<u8>>,
    /// Client session ID (for client-initiated changes)
    pub session_id: Option<String>,
    /// Device ID that made the change
    pub device_id: Option<String>,
}

/// Shard configuration for a collection
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ShardConfig {
    /// Number of shards
    pub num_shards: u16,
    /// Replication factor (how many copies)
    pub replication_factor: u16,
    /// Shard key field (default: "_key")
    pub shard_key: String,
}

impl ShardConfig {
    pub fn new(num_shards: u16, replication_factor: u16) -> Self {
        Self {
            num_shards,
            replication_factor,
            shard_key: "_key".to_string(),
        }
    }
}

/// Shard assignment for a single shard
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardAssignment {
    pub shard_id: u16,
    pub owner: String,
    pub replicas: Vec<String>,
}

/// Node statistics for health monitoring
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NodeStats {
    pub cpu_usage: f32,
    pub memory_used: u64,
    pub disk_used: u64,
    pub document_count: u64,
    pub collections_count: u32,
}

/// Messages exchanged between nodes over TCP
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncMessage {
    // === Authentication ===
    /// Server sends challenge with timestamp to prevent replay attacks
    AuthChallenge {
        challenge: Vec<u8>,
        /// Unix timestamp when challenge was generated (milliseconds)
        timestamp: u64,
        /// Nonce to prevent replay (random bytes)
        nonce: Vec<u8>,
    },
    /// Client responds with HMAC (computes HMAC over challenge + timestamp + nonce)
    AuthResponse { hmac: Vec<u8> },
    /// Server confirms auth result
    AuthResult { success: bool, message: String },

    // === Incremental Sync ===
    /// Request entries after a sequence
    IncrementalSyncRequest {
        from_node: String,
        after_sequence: u64,
        /// Max batch size in bytes (default 1MB)
        max_batch_bytes: u32,
    },

    // === Full Sync (for new nodes) ===
    /// Request full sync
    FullSyncRequest { from_node: String },
    /// Start of full sync
    FullSyncStart {
        total_databases: u32,
        total_collections: u32,
        total_documents: u64,
    },
    /// Database definition
    FullSyncDatabase { name: String },
    /// Collection definition
    FullSyncCollection {
        database: String,
        name: String,
        shard_config: Option<ShardConfig>,
        /// "document" / "edge" / "blob" / "timeseries".
        ///
        /// Full sync used to recreate every collection with `None`, so a blob
        /// collection came back as a document collection (making its blobs
        /// unreadable) and a timeseries collection lost the type its insert
        /// path keys off.
        ///
        /// Adding this field changes the bincode layout: bincode is not
        /// self-describing and `#[serde(default)]` cannot fill a field that is
        /// simply absent from the byte stream. Both ends of a full sync must
        /// therefore run the same build. That is acceptable because full sync
        /// is a manual `SyncCommand::RequestFullSync`, and a mixed-version run
        /// already produced a wrongly-typed collection — but it is a real
        /// constraint, not a compatible addition.
        collection_type: Option<String>,
    },
    /// Batch of documents (LZ4 compressed if large)
    FullSyncDocuments {
        database: String,
        collection: String,
        /// The batch, encoded by [`encode_documents`] and possibly LZ4
        /// compressed. Opaque here on purpose: only that pair of functions may
        /// decide what is inside.
        data: Vec<u8>,
        compressed: bool,
        doc_count: u32,
    },
    /// End of full sync
    FullSyncComplete { final_sequence: u64 },

    // === Batch Sync Response ===
    /// Batch of sync entries
    SyncBatch {
        entries: Vec<SyncEntry>,
        has_more: bool,
        current_sequence: u64,
        /// Compressed data (if large)
        compressed: bool,
    },

    // === Health & Heartbeat ===
    /// Periodic heartbeat
    Heartbeat {
        node_id: String,
        sequence: u64,
        stats: NodeStats,
    },
    /// Heartbeat acknowledgment
    HeartbeatAck { node_id: String },

    // === Node Management ===
    /// Node joining cluster
    NodeJoin {
        node_id: String,
        address: String,
        http_address: String,
    },
    /// Node leaving cluster (graceful)
    NodeLeave { node_id: String },
    /// Node detected as dead (after timeout)
    NodeDead { node_id: String },

    // === Shard Management ===
    /// Shard rebalance after node failure/join
    ShardRebalance {
        database: String,
        collection: String,
        assignments: Vec<ShardAssignment>,
    },

    // === Client Sync (Offline-First) ===
    /// Register a new client sync session
    ClientRegisterSession {
        device_id: String,
        api_key: String,
        /// Optional: filter query for partial sync
        filter_query: Option<String>,
        /// Collections to subscribe to
        subscriptions: Vec<String>,
    },
    /// Response to session registration
    ClientSessionRegistered {
        session_id: String,
        /// Server's current version vector
        server_vector: VersionVector,
        /// Server capabilities
        supports_delta_sync: bool,
        supports_crdt: bool,
    },
    /// Client pulling changes from server
    ClientPullRequest {
        session_id: String,
        /// Client's current version vector
        client_vector: VersionVector,
        /// Maximum number of changes to return
        limit: Option<usize>,
    },
    /// Server response with changes
    ClientPullResponse {
        /// Changes for client to apply
        changes: Vec<SyncEntry>,
        /// Server's version vector after these changes
        server_vector: VersionVector,
        /// Whether there are more changes
        has_more: bool,
        /// Conflicts detected (if any)
        conflicts: Vec<ConflictEntry>,
    },
    /// Client pushing changes to server
    ClientPushRequest {
        session_id: String,
        /// Changes from client
        changes: Vec<SyncEntry>,
        /// Client's vector before these changes
        client_vector: VersionVector,
    },
    /// Server response to push
    ClientPushResponse {
        /// Server's new version vector
        server_vector: VersionVector,
        /// Conflicts that need resolution
        conflicts: Vec<ConflictEntry>,
        /// Number of changes accepted
        accepted: usize,
        /// Number of changes rejected
        rejected: usize,
    },
    /// Acknowledge receipt of changes
    ClientSyncAck {
        session_id: String,
        /// Vector up to which client has applied changes
        applied_vector: VersionVector,
    },
    /// Real-time subscription request
    ClientSubscribe {
        session_id: String,
        collections: Vec<String>,
    },
    /// Unsubscribe from collections
    ClientUnsubscribe {
        session_id: String,
        collections: Vec<String>,
    },
    /// Server notifying client of new changes (push)
    ClientNotifyChanges {
        session_id: String,
        /// Brief notification, client should pull
        has_changes: bool,
        /// Collections with changes
        collections: Vec<String>,
    },

    // ---------------------------------------------------------------------
    // APPEND ONLY BELOW THIS LINE — bincode numbers variants by position; see
    // the note on `Operation`.
    // ---------------------------------------------------------------------
    /// One slice of a single replication entry too large for one frame
    /// (audit A6). Sent instead of a `SyncBatch` in reply to an
    /// `IncrementalSyncRequest`: parts `0..total_parts` follow back to back,
    /// and their concatenated `data` is the bincode encoding of one
    /// `SyncEntry`. An entry that did not fit used to fail the send, and the
    /// requester retried the same sequence forever.
    SyncEntryPart {
        /// Sequence of the entry being carried
        sequence: u64,
        part: u32,
        total_parts: u32,
        /// Responder's log head, as in `SyncBatch`
        current_sequence: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },

    /// Full sync: what is declared on a collection, sent after its
    /// `FullSyncCollection` and before its documents. Each item is JSON: an
    /// `IndexSpec`, a `ForeignKey`. A node that declared them before its
    /// replication log had a reader never logged them, and a joining node
    /// had no other way to learn them.
    ///
    /// Appended, like every variant below `SyncEntryPart`: an older
    /// requester reports an unexpected message and carries on.
    FullSyncDefinitions {
        database: String,
        collection: String,
        indexes: Vec<Vec<u8>>,
        foreign_keys: Vec<Vec<u8>>,
    },
    /// Full sync: how far the serving node had applied each origin's log
    /// (its own included) when the sync began. The documents it sends hold
    /// every document write up to there, so the requester must not apply
    /// those again from the logs it then pulls: an `Insert` from one peer's
    /// log brought back a document that another peer's log had deleted
    /// before the snapshot.
    FullSyncOrigins { origins: Vec<(String, u64)> },
    /// Full sync: the serving node sends its columnar collections
    /// ([`SyncMessage::FullSyncColumnar`]), so the origins it ends with
    /// stand for the columnar operations too. Sent once, before the first
    /// database, whether or not there is such a collection: a node that
    /// does not send it (an older build) carries none, and the requester
    /// then keeps replaying columnar operations from the logs.
    FullSyncColumnarIncluded,
    /// Full sync: a part of a columnar collection, after the
    /// `FullSyncCollection` of the collection that backs it
    /// (`_columnar_<collection>`): its definition, then its rows, then its
    /// indexes.
    FullSyncColumnar {
        database: String,
        collection: String,
        part: ColumnarPart,
    },
    /// Full sync: the counter fields of a collection, each a JSON
    /// `CounterRecord` (`storage::counters`), sent before its documents.
    /// They are in no log when they were declared while the log was
    /// deferred.
    FullSyncCounters {
        database: String,
        collection: String,
        counters: Vec<Vec<u8>>,
    },
    /// Full sync: what a collection asks of its documents, sent before
    /// them: its field rules (a JSON list, empty when it has none) and its
    /// JSON schema (a JSON `CollectionSchema`). Declared while the log was
    /// deferred, they are in no log.
    FullSyncValidation {
        database: String,
        collection: String,
        rules: Vec<u8>,
        schema: Option<Vec<u8>>,
    },
    /// Full sync: the collection keeps document history (card #998), sent
    /// before its documents. The history itself is not sent: the node
    /// records the documents it receives from then on.
    FullSyncVersioning {
        database: String,
        collection: String,
        /// Its named instants: name, epoch microseconds.
        tags: Vec<(String, u64)>,
    },
}

/// What a [`SyncMessage::FullSyncColumnar`] carries (`sync::columnar` writes
/// and reads each).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ColumnarPart {
    /// The columns and the compression, as JSON.
    Definition(Vec<u8>),
    /// Rows with their ids, in id order; LZ4 when `compressed`.
    Rows {
        data: Vec<u8>,
        compressed: bool,
        row_count: u32,
    },
    /// The indexed columns, each with its JSON `ColumnarIndexType`. After
    /// the rows: an index is built from the rows that are there.
    Indexes(Vec<(String, Vec<u8>)>),
}

/// Entry describing a conflict for client resolution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictEntry {
    /// Document key
    pub document_key: String,
    /// Collection name
    pub collection: String,
    /// Local (server) version vector
    pub local_vector: VersionVector,
    /// Remote (client) version vector
    pub remote_vector: VersionVector,
    /// Server document data
    pub local_data: Option<Vec<u8>>,
    /// Client document data
    pub remote_data: Option<Vec<u8>>,
    /// Timestamp when conflict was detected
    pub detected_at: u64,
}

/// Encodes a batch of documents for [`SyncMessage::FullSyncDocuments`].
///
/// # Why not bincode
///
/// It was bincode, and **every full sync failed at its first batch**. The error
/// is worth quoting because it names its own cause:
///
/// ```text
/// Full sync request failed: Decode error: Bincode does not support the
/// serde::Deserializer::deserialize_any method
/// ```
///
/// A document is a `serde_json::Value`, which is self-describing: deserialising
/// one means asking the format "what comes next?", and bincode cannot answer
/// because it writes no type information. Serialising worked, so the sender
/// reported success and the receiver could never decode a single batch. That
/// asymmetry is why the bug survived: the seed's own view showed the new member
/// as healthy while the member had nothing.
///
/// JSON for the payload, then. It is bulkier, which is what the LZ4 layer above
/// is for, and it is the format the documents are already in.
///
/// Both directions live in one place so the two ends cannot be changed apart —
/// which is exactly how they came to disagree.
pub fn encode_documents(batch: &[serde_json::Value]) -> Result<Vec<u8>, String> {
    serde_json::to_vec(batch).map_err(|e| format!("encoding {} document(s): {e}", batch.len()))
}

/// Decodes what [`encode_documents`] produced.
pub fn decode_documents(data: &[u8]) -> Result<Vec<serde_json::Value>, String> {
    serde_json::from_slice(data).map_err(|e| format!("decoding a document batch: {e}"))
}

/// Incremental [`encode_documents`]: builds the same JSON array one document
/// at a time, so a sender can stop at a byte budget without serialising each
/// document twice (audit A6). Lives here so the format still has one owner.
pub struct DocumentBatchEncoder {
    buf: Vec<u8>,
    count: u32,
}

impl Default for DocumentBatchEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentBatchEncoder {
    pub fn new() -> Self {
        Self {
            buf: vec![b'['],
            count: 0,
        }
    }

    /// Encode one document for [`Self::push_encoded`].
    pub fn encode_one(doc: &serde_json::Value) -> Result<Vec<u8>, String> {
        serde_json::to_vec(doc).map_err(|e| format!("encoding a document: {e}"))
    }

    /// Append a document produced by [`Self::encode_one`].
    pub fn push_encoded(&mut self, doc_json: &[u8]) {
        if self.count > 0 {
            self.buf.push(b',');
        }
        self.buf.extend_from_slice(doc_json);
        self.count += 1;
    }

    /// Bytes [`Self::finish`] would return now.
    pub fn encoded_len(&self) -> usize {
        self.buf.len() + 1
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.buf.push(b']');
        self.buf
    }
}

impl SyncMessage {
    /// Encode a message in the frame the connection pool reads.
    ///
    /// `[compressed: 1 byte][length: 4 bytes BE][bincode]` — the same shape
    /// `ConnectionPool::send` writes, because the only reader of these bytes is
    /// `ConnectionPool::receive`.
    ///
    /// This used to emit `[length][bincode]` with no leading byte, one byte
    /// short of what the reader expects. Everything shifted: the reader took
    /// the first length byte as the compressed flag, and bincode was handed the
    /// length prefix as the start of a message — "invalid value: integer
    /// 33554432, expected variant index 0 <= i < 27", which is `2u32` big-endian
    /// read as a little-endian discriminant.
    ///
    /// It was never noticed because nothing had ever run a full sync: the only
    /// caller is the responder below, and the request that triggers it could
    /// not be sent — the sync worker's command sender was discarded at
    /// construction.
    ///
    /// The flag is always 0. Compression belongs to the pool, and the one
    /// message that carries bulk data (`FullSyncDocuments`) compresses its own
    /// payload already.
    pub fn encode(&self) -> Vec<u8> {
        let payload = bincode::serialize(self).expect("Failed to serialize SyncMessage");
        let len = payload.len() as u32;
        let mut result = Vec::with_capacity(5 + payload.len());
        result.push(0);
        result.extend_from_slice(&len.to_be_bytes());
        result.extend(payload);
        result
    }

    /// Decode message from bincode bytes (without length prefix)
    pub fn decode(bytes: &[u8]) -> Result<Self, bincode::Error> {
        bincode::deserialize(bytes)
    }

    /// Bytes of frame header [`encode`] writes before the payload.
    ///
    /// Named rather than left as a literal, because thirteen tests hard-coded
    /// `4` and went on hard-coding it after the header grew to five. They kept
    /// failing with the same "expected variant index 0 <= i < 27" error the
    /// header change was made to fix, which reads as a regression in the thing
    /// that was just repaired.
    pub const HEADER_LEN: usize = 5;

    /// Decodes a whole frame, header included.
    ///
    /// The counterpart to [`encode`], and the reason it exists: `encode` returns
    /// a *frame* while `decode` takes a *body*, so every caller had to slice off
    /// a header whose length only lives in `encode`. That asymmetry is what let a
    /// one-byte change break a suite of tests silently — they were slicing a
    /// constant nobody had told them about.
    pub fn decode_frame(frame: &[u8]) -> Result<Self, bincode::Error> {
        use bincode::ErrorKind;
        if frame.len() < Self::HEADER_LEN {
            return Err(Box::new(ErrorKind::Custom(format!(
                "frame is {} bytes, shorter than the {}-byte header",
                frame.len(),
                Self::HEADER_LEN
            ))));
        }
        let declared = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
        let body = &frame[Self::HEADER_LEN..];
        if body.len() != declared {
            // Checked rather than trusted: a body shorter than its own header
            // claims is a truncated read, and decoding it anyway produces the
            // same unhelpful discriminant error as a framing mistake.
            return Err(Box::new(ErrorKind::Custom(format!(
                "frame declares {declared} bytes of payload and carries {}",
                body.len()
            ))));
        }
        Self::decode(body)
    }
}

impl SyncEntry {
    /// Create a new sync entry for a document operation
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sequence: u64,
        origin_node: String,
        origin_sequence: u64,
        hlc_ts: u64,
        hlc_count: u32,
        database: String,
        collection: String,
        operation: Operation,
        document_key: String,
        document_data: Option<Vec<u8>>,
        shard_id: Option<u16>,
    ) -> Self {
        Self {
            sequence,
            origin_node,
            origin_sequence,
            hlc_ts,
            hlc_count,
            database,
            collection,
            operation,
            document_key,
            document_data,
            shard_id,
            // New fields for offline sync
            version_vector: None,
            parent_vectors: Vec::new(),
            is_delta: false,
            delta_data: None,
            session_id: None,
            device_id: None,
        }
    }

    /// Create a new sync entry with version vector support
    pub fn with_version_vector(
        origin_node: String,
        database: String,
        collection: String,
        operation: Operation,
        document_key: String,
        document_data: Option<Vec<u8>>,
        version_vector: VersionVector,
    ) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        Self {
            sequence: 0,
            origin_node: origin_node.clone(),
            origin_sequence: 0,
            hlc_ts: now,
            hlc_count: 0,
            database,
            collection,
            operation,
            document_key,
            document_data,
            shard_id: None,
            version_vector: Some(version_vector),
            parent_vectors: Vec::new(),
            is_delta: false,
            delta_data: None,
            session_id: None,
            device_id: Some(origin_node),
        }
    }

    /// Set the version vector
    pub fn set_version_vector(&mut self, vector: VersionVector) {
        self.version_vector = Some(vector);
    }

    /// Add a parent vector (causal history)
    pub fn add_parent_vector(&mut self, vector: VersionVector) {
        self.parent_vectors.push(vector);
    }

    /// Mark this entry as a delta (patch)
    pub fn set_delta(&mut self, patch_data: Vec<u8>) {
        self.is_delta = true;
        self.delta_data = Some(patch_data);
    }

    /// Get the effective version vector (new style or legacy)
    pub fn effective_vector(&self) -> Option<VersionVector> {
        self.version_vector.clone()
    }
}

/// Compute shard ID for a document key
pub fn compute_shard_id(key: &str, num_shards: u16) -> u16 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % num_shards as u64) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sync_message_encode_decode() {
        let msg = SyncMessage::Heartbeat {
            node_id: "node1".to_string(),
            sequence: 42,
            stats: NodeStats::default(),
        };

        let encoded = msg.encode();
        let decoded = SyncMessage::decode_frame(&encoded).unwrap();

        match decoded {
            SyncMessage::Heartbeat {
                node_id, sequence, ..
            } => {
                assert_eq!(node_id, "node1");
                assert_eq!(sequence, 42);
            }
            _ => panic!("Wrong message type"),
        }
    }

    #[test]
    fn test_compute_shard_id() {
        let shard = compute_shard_id("doc123", 8);
        assert!(shard < 8);

        // Same key should give same shard
        assert_eq!(compute_shard_id("doc123", 8), shard);
    }

    #[test]
    fn a_document_batch_survives_a_round_trip() {
        // The test that was missing. Encoding used to succeed and decoding used
        // to fail every single time, so nothing short of a round trip would have
        // caught it — and no round trip existed.
        let batch = vec![
            serde_json::json!({"_key": "a", "n": 1, "nested": {"deep": [1, 2, 3]}}),
            serde_json::json!({"_key": "b", "text": "héllo", "flag": true, "nil": null}),
            serde_json::json!({"_key": "c", "float": 1.5, "big": 9007199254740991i64}),
        ];
        let encoded = encode_documents(&batch).expect("encodes");
        let decoded = decode_documents(&encoded).expect("decodes");
        assert_eq!(decoded, batch);
    }

    #[test]
    fn the_incremental_encoder_matches_encode_documents() {
        let docs = vec![
            serde_json::json!({"_key": "a", "n": 1}),
            serde_json::json!({"_key": "b", "s": "é\n"}),
        ];
        let mut enc = DocumentBatchEncoder::new();
        assert!(enc.is_empty());
        for d in &docs {
            enc.push_encoded(&DocumentBatchEncoder::encode_one(d).unwrap());
        }
        assert_eq!(enc.count(), 2);
        let len = enc.encoded_len();
        let bytes = enc.finish();
        assert_eq!(bytes.len(), len);
        assert_eq!(bytes, encode_documents(&docs).unwrap());
        assert_eq!(decode_documents(&bytes).unwrap(), docs);
        assert!(decode_documents(&DocumentBatchEncoder::new().finish())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn an_entry_part_round_trips() {
        let msg = SyncMessage::SyncEntryPart {
            sequence: 9,
            part: 1,
            total_parts: 3,
            current_sequence: 12,
            data: vec![1, 2, 3],
        };
        match SyncMessage::decode_frame(&msg.encode()).unwrap() {
            SyncMessage::SyncEntryPart {
                sequence,
                part,
                total_parts,
                current_sequence,
                data,
            } => {
                assert_eq!(
                    (sequence, part, total_parts, current_sequence),
                    (9, 1, 3, 12)
                );
                assert_eq!(data, vec![1, 2, 3]);
            }
            other => panic!("decoded as {:?}", other),
        }
    }

    #[test]
    fn an_empty_batch_round_trips_as_empty() {
        // Distinguishable from a failure that used to produce empty bytes.
        let encoded = encode_documents(&[]).expect("encodes");
        assert!(decode_documents(&encoded).expect("decodes").is_empty());
    }

    #[test]
    fn garbage_fails_to_decode_rather_than_yielding_no_documents() {
        // "Zero documents" and "could not read the batch" must not be the same
        // outcome: the first reports a successful sync of nothing.
        assert!(decode_documents(b"\x00\x01\x02not json").is_err());
    }

    #[test]
    fn the_system_collections_a_second_node_needs_survive_the_round_trip() {
        // The shape that actually mattered: `_admins` is what makes a joining
        // node authenticatable, and it never arrived because this batch could
        // not be decoded.
        let admins = vec![serde_json::json!({
            "_key": "admin",
            "username": "admin",
            "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA",
            "roles": ["admin"],
            "created_at": 1785000000
        })];
        let decoded = decode_documents(&encode_documents(&admins).unwrap()).unwrap();
        assert_eq!(decoded, admins);
        assert_eq!(decoded[0]["username"], "admin");
    }

    #[test]
    fn a_frame_shorter_than_its_own_header_is_refused() {
        // A truncated read. Decoding it anyway yields the same "expected variant
        // index" error a framing mistake does, which is how one gets mistaken
        // for the other.
        let error = SyncMessage::decode_frame(&[0, 0, 0])
            .unwrap_err()
            .to_string();
        assert!(error.contains("shorter than"), "{error}");
    }

    #[test]
    fn a_frame_that_lies_about_its_length_is_refused() {
        let mut frame = SyncMessage::FullSyncComplete { final_sequence: 7 }.encode();
        frame.push(0xff);
        let error = SyncMessage::decode_frame(&frame).unwrap_err().to_string();
        assert!(error.contains("declares"), "{error}");
    }

    #[test]
    fn the_header_length_matches_what_encode_writes() {
        // The constant and the writer must agree. They did not for one commit,
        // and thirteen tests carried the old value.
        let frame = SyncMessage::FullSyncComplete { final_sequence: 1 }.encode();
        let declared = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
        assert_eq!(frame.len(), SyncMessage::HEADER_LEN + declared);
    }

    #[test]
    fn a_frame_of_just_a_header_is_judged_on_its_payload() {
        // Five bytes is a whole header: what is wrong is the missing payload
        // it declares, not the header.
        let error = SyncMessage::decode_frame(&[0, 0, 0, 0, 3])
            .unwrap_err()
            .to_string();
        assert!(error.contains("declares 3 bytes"), "{error}");
    }

    /// Only a `TransactionBegin` announces writes, and its term.
    #[test]
    fn a_transaction_begin_says_how_many_writes_follow_and_its_term() {
        let payload = br#"{"writes": 3, "term": 7}"#;
        assert_eq!(
            transaction_writes(Operation::TransactionBegin, Some(payload)),
            Some(3)
        );
        assert_eq!(
            transaction_term(Operation::TransactionBegin, Some(payload)),
            Some(7)
        );
        assert_eq!(transaction_writes(Operation::Insert, Some(payload)), None);
        assert_eq!(transaction_term(Operation::Insert, Some(payload)), None);
        // A delete's cascade carries no term.
        assert_eq!(
            transaction_term(Operation::TransactionBegin, Some(br#"{"writes": 2}"#)),
            None
        );
        assert_eq!(transaction_writes(Operation::TransactionBegin, None), None);
    }

    #[test]
    fn an_entry_carries_its_vectors_and_delta() {
        let mut entry = SyncEntry::new(
            1,
            "n1".to_string(),
            1,
            0,
            0,
            "db".to_string(),
            "c".to_string(),
            Operation::Update,
            "k".to_string(),
            None,
            None,
        );
        assert_eq!(entry.effective_vector(), None);
        assert!(!entry.is_delta);

        let vv = VersionVector::with_node("n1", 4);
        entry.set_version_vector(vv.clone());
        assert_eq!(entry.effective_vector(), Some(vv.clone()));
        assert_eq!(entry.effective_vector().unwrap().get("n1"), 4);

        entry.add_parent_vector(VersionVector::with_node("n1", 3));
        entry.add_parent_vector(VersionVector::with_node("n2", 1));
        assert_eq!(
            entry.parent_vectors,
            vec![
                VersionVector::with_node("n1", 3),
                VersionVector::with_node("n2", 1)
            ]
        );

        entry.set_delta(b"[]".to_vec());
        assert!(entry.is_delta);
        assert_eq!(entry.delta_data.as_deref(), Some(&b"[]"[..]));
    }

    #[test]
    fn keys_spread_over_the_shards() {
        let shards: std::collections::HashSet<u16> = (0..200)
            .map(|i| compute_shard_id(&format!("doc{i}"), 8))
            .collect();
        assert!(shards.iter().all(|s| *s < 8));
        // 200 keys over 8 shards reach every one of them.
        assert_eq!(shards.len(), 8, "{shards:?}");
    }
}

/// Largest payload a peer may claim after LZ4 decompression.
///
/// Frames are capped at 10 MB, but `lz4_flex::decompress_size_prepended`
/// trusts the 4-byte size prefix *inside* the payload and allocates that many
/// zeroed bytes before it looks at the compressed data. A 9-byte frame
/// claiming `0xFFFFFFFF` made the node try to allocate 4 GiB — and this runs
/// on the sync port before the HMAC handshake completes, so it was a
/// pre-authentication remote abort (a failed allocation in Rust aborts the
/// process rather than unwinding).
///
/// 4x the frame cap: real batches compress well, so the honest ratio stays far
/// below this, while the allocation a hostile peer can provoke is bounded.
pub const MAX_DECOMPRESSED_SIZE: usize = 40 * 1024 * 1024;

/// `lz4_flex::decompress_size_prepended` with the size prefix checked first.
///
/// Use this everywhere instead of calling `lz4_flex` directly on bytes that
/// came off a socket.
pub fn decompress_checked(data: &[u8]) -> Result<Vec<u8>, String> {
    let declared = lz4_flex::block::uncompressed_size(data)
        .map_err(|e| format!("malformed compressed frame: {}", e))?
        .0;
    if declared > MAX_DECOMPRESSED_SIZE {
        return Err(format!(
            "declared decompressed size {} exceeds the {} byte limit",
            declared, MAX_DECOMPRESSED_SIZE
        ));
    }
    lz4_flex::decompress_size_prepended(data).map_err(|e| format!("decompression failed: {}", e))
}

#[cfg(test)]
mod decompress_tests {
    use super::*;

    #[test]
    fn oversized_size_prefix_is_rejected_without_allocating() {
        // 4-byte little-endian size prefix of 0xFFFFFFFF (~4 GiB) followed by
        // junk: the shape of the pre-auth abort.
        let mut frame = vec![0xFF, 0xFF, 0xFF, 0xFF];
        frame.extend_from_slice(&[0u8; 5]);
        let err = decompress_checked(&frame).expect_err("must be refused");
        assert!(err.contains("exceeds"), "unexpected error: {}", err);
    }

    #[test]
    fn honest_frames_still_round_trip() {
        let payload = b"solidb sync payload".repeat(64);
        let compressed = lz4_flex::compress_prepend_size(&payload);
        assert_eq!(
            decompress_checked(&compressed).expect("round trip"),
            payload
        );
    }

    /// The limit is 40 MiB, and a payload of exactly that size is taken:
    /// a batch at the cap must not be refused by its own peer.
    #[test]
    fn a_payload_at_the_limit_is_taken() {
        // Stated in bytes, not through the constant: peers on either side
        // of an upgrade must agree on it (card #1234).
        let forty_mib = vec![0u8; 40 << 20];
        let compressed = lz4_flex::compress_prepend_size(&forty_mib);
        assert_eq!(decompress_checked(&compressed).expect("40 MiB"), forty_mib);
        let payload = vec![0u8; MAX_DECOMPRESSED_SIZE];
        let compressed = lz4_flex::compress_prepend_size(&payload);
        assert_eq!(
            decompress_checked(&compressed).expect("at the limit"),
            payload
        );

        let over = lz4_flex::compress_prepend_size(&vec![0u8; MAX_DECOMPRESSED_SIZE + 1]);
        assert!(decompress_checked(&over).unwrap_err().contains("exceeds"));
    }

    #[test]
    fn truncated_frames_are_rejected() {
        assert!(decompress_checked(&[0u8; 2]).is_err());
    }
}

#[cfg(test)]
mod version_vector_entry_tests {
    use super::*;

    #[test]
    fn an_entry_made_with_a_version_vector_carries_it() {
        let mut vv = VersionVector::new();
        vv.increment("dev1");
        let e = SyncEntry::with_version_vector(
            "dev1".to_string(),
            "d".to_string(),
            "c".to_string(),
            Operation::Update,
            "k".to_string(),
            Some(b"{}".to_vec()),
            vv.clone(),
        );
        assert_eq!(e.version_vector, Some(vv));
        assert_eq!(e.device_id.as_deref(), Some("dev1"));
        assert_eq!(e.origin_node, "dev1");
        assert_eq!((e.sequence, e.origin_sequence), (0, 0));
        assert!(e.hlc_ts > 0);
        assert!(!e.is_delta && e.parent_vectors.is_empty());
    }
}
