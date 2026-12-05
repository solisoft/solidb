//! Sync state management
//!
//! Tracks synchronization state including:
//! - Local sequence numbers
//! - Origin sequences for deduplication
//! - Peer tracking and health
//! - Persisted in _system._sync collection

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use super::protocol::NodeStats;
use crate::storage::StorageEngine;

/// Sync state persisted in _system database
pub struct SyncState {
    storage: Arc<StorageEngine>,
    node_id: String,

    /// Current local sequence number
    local_sequence: RwLock<u64>,

    /// Highest sequence received from each origin node (for deduplication)
    origin_sequences: RwLock<HashMap<String, u64>>,

    /// For each origin, the sequence up to which its writes were already in
    /// the full sync this node started from
    /// (`SyncMessage::FullSyncOrigins`). Kept apart from `origin_sequences`:
    /// only what a full sync carries is skipped below it (documents,
    /// collections, indexes, foreign keys: `worker::in_full_sync`). Blob
    /// chunks are not in a full sync and still have to be replayed;
    /// columnar collections have their own floor, below.
    snapshot_floor: RwLock<HashMap<String, u64>>,

    /// The same, for the operations on columnar collections. Apart from
    /// `snapshot_floor` because not every full sync carries them: only one
    /// that said so (`SyncMessage::FullSyncColumnarIncluded`) raises it.
    columnar_floor: RwLock<HashMap<String, u64>>,

    /// Pull cursor per peer *address*: the last sequence of that peer's log we
    /// have applied. Audit H9: this used to share `origin_sequences`, keyed by
    /// address there, so an origin id equal to a peer's address (e.g. a client
    /// `device_id`) could move the cursor past the peer's head and stop
    /// replication from it. The two maps now never alias.
    pull_cursors: RwLock<HashMap<String, u64>>,

    /// Last sequence we sent to each peer
    sent_sequences: RwLock<HashMap<String, u64>>,

    /// Last heartbeat time from each peer
    last_heartbeat: RwLock<HashMap<String, Instant>>,

    /// Stats from each node
    node_stats: RwLock<HashMap<String, NodeStats>>,

    /// Known peer addresses
    peers: RwLock<HashMap<String, PeerInfo>>,
}

/// Information about a peer node
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub node_id: String,
    pub sync_address: String,
    pub http_address: String,
    pub last_seen: Instant,
    pub is_connected: bool,
}

impl SyncState {
    const SYNC_COLLECTION: &'static str = "_sync";
    const STATE_KEY: &'static str = "sync_state";
    const PEERS_KEY: &'static str = "peers";

    /// Create new sync state, loading persisted data if available
    pub fn new(storage: Arc<StorageEngine>, node_id: String) -> Self {
        let state = Self {
            storage,
            node_id,
            local_sequence: RwLock::new(0),
            origin_sequences: RwLock::new(HashMap::new()),
            snapshot_floor: RwLock::new(HashMap::new()),
            columnar_floor: RwLock::new(HashMap::new()),
            pull_cursors: RwLock::new(HashMap::new()),
            sent_sequences: RwLock::new(HashMap::new()),
            last_heartbeat: RwLock::new(HashMap::new()),
            node_stats: RwLock::new(HashMap::new()),
            peers: RwLock::new(HashMap::new()),
        };
        state.load();
        state
    }

    /// Load state from _system._sync
    fn load(&self) {
        // Try to get the sync collection
        let sync_coll = match self
            .storage
            .get_database("_system")
            .and_then(|db| db.get_collection(Self::SYNC_COLLECTION))
        {
            Ok(c) => c,
            Err(_) => return, // Collection doesn't exist yet, that's fine
        };

        // Try to load persisted state
        if let Ok(doc) = sync_coll.get(Self::STATE_KEY) {
            if let Some(data) = doc.data.as_object() {
                if let Some(seq) = data.get("sequence").and_then(|v| v.as_u64()) {
                    *self.local_sequence.write().unwrap() = seq;
                }
                if let Some(origins) = data.get("origin_sequences").and_then(|v| v.as_object()) {
                    let mut map = self.origin_sequences.write().unwrap();
                    for (k, v) in origins {
                        if let Some(seq) = v.as_u64() {
                            map.insert(k.clone(), seq);
                        }
                    }
                }
                if let Some(floor) = data.get("snapshot_floor").and_then(|v| v.as_object()) {
                    let mut map = self.snapshot_floor.write().unwrap();
                    for (k, v) in floor {
                        if let Some(seq) = v.as_u64() {
                            map.insert(k.clone(), seq);
                        }
                    }
                }
                if let Some(floor) = data.get("columnar_floor").and_then(|v| v.as_object()) {
                    let mut map = self.columnar_floor.write().unwrap();
                    for (k, v) in floor {
                        if let Some(seq) = v.as_u64() {
                            map.insert(k.clone(), seq);
                        }
                    }
                }
                match data.get("pull_cursors").and_then(|v| v.as_object()) {
                    Some(cursors) => {
                        let mut map = self.pull_cursors.write().unwrap();
                        for (k, v) in cursors {
                            if let Some(seq) = v.as_u64() {
                                map.insert(k.clone(), seq);
                            }
                        }
                    }
                    None => {
                        // State persisted before the split: the pull cursors
                        // live in `origin_sequences` under the peer's
                        // `host:port`. Copy those across so an upgrade does not
                        // restart every pull from sequence 0. They are left in
                        // place too; an entry there only affects origins
                        // literally named like an address.
                        let origins = self.origin_sequences.read().unwrap();
                        let mut map = self.pull_cursors.write().unwrap();
                        for (k, seq) in origins.iter() {
                            if looks_like_socket_address(k) {
                                map.insert(k.clone(), *seq);
                            }
                        }
                    }
                }
                if let Some(sent) = data.get("sent_sequences").and_then(|v| v.as_object()) {
                    let mut map = self.sent_sequences.write().unwrap();
                    for (k, v) in sent {
                        if let Some(seq) = v.as_u64() {
                            map.insert(k.clone(), seq);
                        }
                    }
                }
            }
        }

        // Load peers
        if let Ok(doc) = sync_coll.get(Self::PEERS_KEY) {
            // `persist` nests the map under "peers"; reading the document's
            // top level instead produced a bogus peer named "peers".
            let peers_obj = doc
                .data
                .get("peers")
                .and_then(|p| p.as_object())
                .or_else(|| doc.data.as_object());
            if let Some(peers) = peers_obj {
                let mut map = self.peers.write().unwrap();
                for (node_id, info) in peers {
                    if node_id.starts_with('_') {
                        continue; // document metadata (_key, _rev, ...)
                    }
                    if let Some(obj) = info.as_object() {
                        let sync_addr = obj
                            .get("sync_address")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let http_addr = obj
                            .get("http_address")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        map.insert(
                            node_id.clone(),
                            PeerInfo {
                                node_id: node_id.clone(),
                                sync_address: sync_addr,
                                http_address: http_addr,
                                last_seen: Instant::now(),
                                is_connected: false,
                            },
                        );
                    }
                }
            }
        }
    }

    /// Persist state to _system._sync
    pub fn persist(&self) {
        // Get or create the sync collection
        let sync_coll = match self.storage.get_database("_system") {
            Ok(db) => {
                match db.get_collection(Self::SYNC_COLLECTION) {
                    Ok(c) => c,
                    Err(_) => {
                        // Try to create it
                        let _ = db.create_collection(Self::SYNC_COLLECTION.to_string(), None);
                        match db.get_collection(Self::SYNC_COLLECTION) {
                            Ok(c) => c,
                            Err(_) => return,
                        }
                    }
                }
            }
            Err(_) => return,
        };

        let seq = *self.local_sequence.read().unwrap();
        let origins: HashMap<String, u64> = self.origin_sequences.read().unwrap().clone();
        let cursors: HashMap<String, u64> = self.pull_cursors.read().unwrap().clone();
        let floor: HashMap<String, u64> = self.snapshot_floor.read().unwrap().clone();
        let columnar_floor: HashMap<String, u64> = self.columnar_floor.read().unwrap().clone();
        let sent: HashMap<String, u64> = self.sent_sequences.read().unwrap().clone();

        let state_doc = serde_json::json!({
            "_key": Self::STATE_KEY,
            "sequence": seq,
            "origin_sequences": origins,
            "pull_cursors": cursors,
            "snapshot_floor": floor,
            "columnar_floor": columnar_floor,
            "sent_sequences": sent,
        });

        // Delete and insert to upsert
        let _ = sync_coll.insert_or_replace(state_doc);

        // Persist peers
        let peers = self.peers.read().unwrap();
        let peers_doc = serde_json::json!({
            "_key": Self::PEERS_KEY,
            "peers": peers.iter().map(|(id, info)| {
                (id.clone(), serde_json::json!({
                    "sync_address": info.sync_address,
                    "http_address": info.http_address,
                }))
            }).collect::<HashMap<_, _>>(),
        });

        let _ = sync_coll.insert_or_replace(peers_doc);
    }

    /// Get the local node ID
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Get and increment the next sequence number
    pub fn next_sequence(&self) -> u64 {
        let mut seq = self.local_sequence.write().unwrap();
        *seq += 1;
        *seq
    }

    /// Get current sequence without incrementing
    pub fn current_sequence(&self) -> u64 {
        *self.local_sequence.read().unwrap()
    }

    /// Update the sequence received from an origin node
    pub fn update_origin_sequence(&self, origin: &str, seq: u64) {
        let mut origins = self.origin_sequences.write().unwrap();
        let current = origins.get(origin).copied().unwrap_or(0);
        if seq > current {
            origins.insert(origin.to_string(), seq);
        }
    }

    /// Get highest sequence received from an origin
    pub fn get_origin_sequence(&self, origin: &str) -> u64 {
        self.origin_sequences
            .read()
            .unwrap()
            .get(origin)
            .copied()
            .unwrap_or(0)
    }

    /// Last sequence of `peer_addr`'s log that we have pulled and applied.
    pub fn get_pull_cursor(&self, peer_addr: &str) -> u64 {
        self.pull_cursors
            .read()
            .unwrap()
            .get(peer_addr)
            .copied()
            .unwrap_or(0)
    }

    /// Advance the pull cursor for `peer_addr` (never moves backwards).
    pub fn update_pull_cursor(&self, peer_addr: &str, seq: u64) {
        let mut cursors = self.pull_cursors.write().unwrap();
        let current = cursors.get(peer_addr).copied().unwrap_or(0);
        if seq > current {
            cursors.insert(peer_addr.to_string(), seq);
        }
    }

    /// Refresh the liveness of a node already tracked by heartbeats, without
    /// replacing its last stats.
    ///
    /// Any authenticated request from a peer proves liveness as well as a
    /// heartbeat does (audit A7). Nodes not yet tracked are left alone, so a
    /// node that only pulls from us never becomes subject to eviction.
    pub fn touch_heartbeat(&self, node_id: &str) {
        if let Some(last) = self.last_heartbeat.write().unwrap().get_mut(node_id) {
            *last = Instant::now();
        }
    }

    /// Every origin this node has applied entries of, with how far.
    pub fn origin_sequences(&self) -> Vec<(String, u64)> {
        self.origin_sequences
            .read()
            .unwrap()
            .iter()
            .map(|(origin, seq)| (origin.clone(), *seq))
            .collect()
    }

    /// Record that the full sync this node started from already held
    /// `origin`'s document writes up to `seq` (never moves backwards).
    pub fn raise_snapshot_floor(&self, origin: &str, seq: u64) {
        let mut floor = self.snapshot_floor.write().unwrap();
        if seq > floor.get(origin).copied().unwrap_or(0) {
            floor.insert(origin.to_string(), seq);
        }
    }

    /// Record that the full sync this node started from already held
    /// `origin`'s columnar operations up to `seq` (never moves backwards).
    pub fn raise_columnar_floor(&self, origin: &str, seq: u64) {
        let mut floor = self.columnar_floor.write().unwrap();
        if seq > floor.get(origin).copied().unwrap_or(0) {
            floor.insert(origin.to_string(), seq);
        }
    }

    /// Whether an operation on a columnar collection is already in the full
    /// sync this node started from.
    pub fn in_columnar_snapshot(&self, origin: &str, origin_seq: u64) -> bool {
        self.columnar_floor
            .read()
            .unwrap()
            .get(origin)
            .is_some_and(|floor| *floor >= origin_seq)
    }

    /// Whether a *document* write (insert, update, delete) must not be
    /// applied: already applied, or already in the full sync this node
    /// started from.
    pub fn is_duplicate_document(&self, origin: &str, origin_seq: u64) -> bool {
        self.is_duplicate(origin, origin_seq)
            || self
                .snapshot_floor
                .read()
                .unwrap()
                .get(origin)
                .is_some_and(|floor| *floor >= origin_seq)
    }

    /// Every origin's snapshot floor (see `snapshot_floor_of`).
    pub fn snapshot_floors(&self) -> Vec<(String, u64)> {
        self.snapshot_floor
            .read()
            .unwrap()
            .iter()
            .map(|(o, s)| (o.clone(), *s))
            .collect()
    }

    /// Up to which of `origin`'s sequences the full sync this node started
    /// from held its documents (0: none).
    pub fn snapshot_floor_of(&self, origin: &str) -> u64 {
        self.snapshot_floor
            .read()
            .unwrap()
            .get(origin)
            .copied()
            .unwrap_or(0)
    }

    /// How far this node has applied `origin`'s own log: the highest of
    /// its sequences applied here.
    pub fn applied_from(&self, origin: &str) -> u64 {
        self.origin_sequences
            .read()
            .unwrap()
            .get(origin)
            .copied()
            .unwrap_or(0)
    }

    /// Check if an entry is a duplicate (already applied)
    pub fn is_duplicate(&self, origin: &str, origin_seq: u64) -> bool {
        let origins = self.origin_sequences.read().unwrap();
        origins.get(origin).copied().unwrap_or(0) >= origin_seq
    }

    /// Update last sequence sent to a peer
    pub fn update_sent_sequence(&self, peer: &str, seq: u64) {
        self.sent_sequences
            .write()
            .unwrap()
            .insert(peer.to_string(), seq);
    }

    /// Get last sequence sent to a peer
    pub fn get_sent_sequence(&self, peer: &str) -> u64 {
        self.sent_sequences
            .read()
            .unwrap()
            .get(peer)
            .copied()
            .unwrap_or(0)
    }

    /// Minimum across all tracked peers of the highest sequence they have
    /// already pulled. Returns `None` if no peer has ever pulled — caller
    /// must decide what fallback to use (typically: do nothing).
    pub fn min_sent_sequence(&self) -> Option<u64> {
        self.sent_sequences.read().unwrap().values().copied().min()
    }

    /// Snapshot of per-peer sent sequences (for diagnostics / admin endpoints).
    pub fn all_sent_sequences(&self) -> HashMap<String, u64> {
        self.sent_sequences.read().unwrap().clone()
    }

    /// Record heartbeat from a peer
    pub fn update_heartbeat(&self, node_id: &str, stats: NodeStats) {
        self.last_heartbeat
            .write()
            .unwrap()
            .insert(node_id.to_string(), Instant::now());
        self.node_stats
            .write()
            .unwrap()
            .insert(node_id.to_string(), stats);
    }

    /// Get list of nodes that haven't sent heartbeat in timeout duration
    pub fn dead_nodes(&self, timeout: Duration) -> Vec<String> {
        let now = Instant::now();
        let heartbeats = self.last_heartbeat.read().unwrap();
        heartbeats
            .iter()
            .filter(|(_, last)| now.duration_since(**last) > timeout)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Get list of all known peers
    /// Whether this node has ever pulled from, or been pulled by, a peer
    /// (the persisted cursors say so). Such a node keeps its sync log
    /// active from startup: a peer resuming from its cursor needs every
    /// entry since, not just those written after it reconnects.
    pub fn has_replicated_with_peers(&self) -> bool {
        !self.pull_cursors.read().unwrap().is_empty()
            || !self.sent_sequences.read().unwrap().is_empty()
    }

    pub fn get_peers(&self) -> Vec<PeerInfo> {
        self.peers.read().unwrap().values().cloned().collect()
    }

    /// Add or update a peer
    pub fn add_peer(&self, node_id: String, sync_address: String, http_address: String) {
        let mut peers = self.peers.write().unwrap();
        peers.insert(
            node_id.clone(),
            PeerInfo {
                node_id,
                sync_address,
                http_address,
                last_seen: Instant::now(),
                is_connected: false,
            },
        );
    }

    /// Remove a peer
    pub fn remove_peer(&self, node_id: &str) {
        self.peers.write().unwrap().remove(node_id);
        self.last_heartbeat.write().unwrap().remove(node_id);
        self.node_stats.write().unwrap().remove(node_id);
        self.sent_sequences.write().unwrap().remove(node_id);
    }

    /// Mark peer as connected/disconnected
    pub fn set_peer_connected(&self, node_id: &str, connected: bool) {
        if let Some(peer) = self.peers.write().unwrap().get_mut(node_id) {
            peer.is_connected = connected;
            if connected {
                peer.last_seen = Instant::now();
            }
        }
    }

    /// Get stats for all nodes
    pub fn get_all_stats(&self) -> HashMap<String, NodeStats> {
        self.node_stats.read().unwrap().clone()
    }
}

/// `host:port` with a numeric port — the shape of a peer sync address, and
/// not of a node id (a UUID or an operator-chosen name).
fn looks_like_socket_address(s: &str) -> bool {
    match s.rsplit_once(':') {
        Some((host, port)) => !host.is_empty() && port.parse::<u16>().is_ok(),
        None => false,
    }
}

impl Clone for SyncState {
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            node_id: self.node_id.clone(),
            local_sequence: RwLock::new(*self.local_sequence.read().unwrap()),
            origin_sequences: RwLock::new(self.origin_sequences.read().unwrap().clone()),
            snapshot_floor: RwLock::new(self.snapshot_floor.read().unwrap().clone()),
            columnar_floor: RwLock::new(self.columnar_floor.read().unwrap().clone()),
            pull_cursors: RwLock::new(self.pull_cursors.read().unwrap().clone()),
            sent_sequences: RwLock::new(self.sent_sequences.read().unwrap().clone()),
            last_heartbeat: RwLock::new(self.last_heartbeat.read().unwrap().clone()),
            node_stats: RwLock::new(self.node_stats.read().unwrap().clone()),
            peers: RwLock::new(self.peers.read().unwrap().clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_storage() -> Arc<StorageEngine> {
        let tmp = TempDir::new().unwrap();
        Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap())
    }

    #[test]
    fn test_sync_state_new() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        assert_eq!(state.node_id(), "node1");
        assert_eq!(state.current_sequence(), 0);
    }

    /// Below the floor a full sync left, document writes are not applied
    /// again; what else a log carries still is. The floor survives a
    /// restart.
    #[test]
    fn document_writes_below_the_snapshot_floor_are_duplicates() {
        let storage = create_test_storage();
        storage.initialize().unwrap();
        let state = SyncState::new(storage.clone(), "n3".to_string());
        assert!(!state.is_duplicate_document("n2", 5));

        state.raise_snapshot_floor("n2", 10);
        state.raise_snapshot_floor("n2", 4);
        assert!(state.is_duplicate_document("n2", 10));
        assert!(!state.is_duplicate_document("n2", 11));
        assert!(!state.is_duplicate_document("n1", 1));
        // Not a duplicate for an entry that is not a document write.
        assert!(!state.is_duplicate("n2", 5));

        // Once applied, an entry is a duplicate of either kind.
        state.update_origin_sequence("n2", 12);
        assert!(state.is_duplicate_document("n2", 12));
        assert!(state.is_duplicate("n2", 12));

        state.persist();
        let again = SyncState::new(storage, "n3".to_string());
        assert!(again.is_duplicate_document("n2", 10));
    }

    #[test]
    fn test_next_sequence() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        assert_eq!(state.next_sequence(), 1);
        assert_eq!(state.next_sequence(), 2);
        assert_eq!(state.next_sequence(), 3);
        assert_eq!(state.current_sequence(), 3);
    }

    #[test]
    fn test_origin_sequences() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        // Initial is 0
        assert_eq!(state.get_origin_sequence("node2"), 0);

        // Update
        state.update_origin_sequence("node2", 5);
        assert_eq!(state.get_origin_sequence("node2"), 5);

        // Won't decrease
        state.update_origin_sequence("node2", 3);
        assert_eq!(state.get_origin_sequence("node2"), 5);

        // Will increase
        state.update_origin_sequence("node2", 10);
        assert_eq!(state.get_origin_sequence("node2"), 10);
    }

    #[test]
    fn test_is_duplicate() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        state.update_origin_sequence("node2", 5);

        // Lower or equal is duplicate
        assert!(state.is_duplicate("node2", 3));
        assert!(state.is_duplicate("node2", 5));

        // Higher is not duplicate
        assert!(!state.is_duplicate("node2", 6));

        // Unknown origin is not duplicate if > 0
        assert!(!state.is_duplicate("unknown", 1));
    }

    #[test]
    fn pull_cursors_and_origin_sequences_do_not_alias() {
        // Audit H9: an origin named like a peer address must not move the
        // pull cursor for that peer, and vice versa.
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        state.update_pull_cursor("10.0.0.2:6746", 40);
        state.update_origin_sequence("10.0.0.2:6746", 1_000_000);

        assert_eq!(state.get_pull_cursor("10.0.0.2:6746"), 40);
        assert_eq!(state.get_origin_sequence("10.0.0.2:6746"), 1_000_000);

        state.update_pull_cursor("10.0.0.2:6746", 30);
        assert_eq!(state.get_pull_cursor("10.0.0.2:6746"), 40);
    }

    #[test]
    fn pull_cursors_survive_persist_and_reload() {
        let tmp = TempDir::new().unwrap();
        let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        storage.initialize().unwrap();
        let state = SyncState::new(storage.clone(), "node1".to_string());
        state.update_pull_cursor("10.0.0.2:6746", 77);
        state.update_origin_sequence("node-b", 12);
        state.persist();

        let reloaded = SyncState::new(storage, "node1".to_string());
        assert_eq!(reloaded.get_pull_cursor("10.0.0.2:6746"), 77);
        assert_eq!(reloaded.get_origin_sequence("node-b"), 12);
        assert_eq!(reloaded.get_pull_cursor("node-b"), 0);
    }

    #[test]
    fn socket_address_detection() {
        assert!(looks_like_socket_address("10.0.0.2:6746"));
        assert!(looks_like_socket_address("node-b.internal:6745"));
        assert!(looks_like_socket_address("[::1]:6745"));
        assert!(!looks_like_socket_address("node-b"));
        assert!(!looks_like_socket_address(
            "0b0a8e3c-5c1b-4a8e-9a57-3f3d1d2e4f50"
        ));
        assert!(!looks_like_socket_address(":6745"));
    }

    #[test]
    fn test_sent_sequences() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        assert_eq!(state.get_sent_sequence("peer1"), 0);

        state.update_sent_sequence("peer1", 10);
        assert_eq!(state.get_sent_sequence("peer1"), 10);

        state.update_sent_sequence("peer1", 20);
        assert_eq!(state.get_sent_sequence("peer1"), 20);
    }

    #[test]
    fn test_add_peer() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        state.add_peer(
            "node2".to_string(),
            "127.0.0.1:6746".to_string(),
            "127.0.0.1:8080".to_string(),
        );

        let peers = state.get_peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "node2");
        assert_eq!(peers[0].sync_address, "127.0.0.1:6746");
    }

    #[test]
    fn test_remove_peer() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        state.add_peer("node2".to_string(), "addr".to_string(), "http".to_string());
        state.update_sent_sequence("node2", 5);

        assert_eq!(state.get_peers().len(), 1);

        state.remove_peer("node2");

        assert_eq!(state.get_peers().len(), 0);
        assert_eq!(state.get_sent_sequence("node2"), 0);
    }

    #[test]
    fn test_set_peer_connected() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        state.add_peer("node2".to_string(), "addr".to_string(), "http".to_string());

        let peers = state.get_peers();
        assert!(!peers[0].is_connected);

        state.set_peer_connected("node2", true);

        let peers = state.get_peers();
        assert!(peers[0].is_connected);
    }

    #[test]
    fn test_dead_nodes() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        let stats = NodeStats {
            cpu_usage: 25.0,
            memory_used: 1024,
            disk_used: 2048,
            document_count: 1000,
            collections_count: 10,
        };

        state.update_heartbeat("node2", stats);

        // Just added, should not be dead
        let dead = state.dead_nodes(Duration::from_secs(1));
        assert!(dead.is_empty());

        // After timeout, would be dead
        std::thread::sleep(Duration::from_millis(20));
        let dead = state.dead_nodes(Duration::from_millis(10));
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0], "node2");
    }

    #[test]
    fn test_get_all_stats() {
        let storage = create_test_storage();
        let state = SyncState::new(storage, "node1".to_string());

        let stats1 = NodeStats {
            cpu_usage: 50.0,
            memory_used: 2048,
            disk_used: 4096,
            document_count: 1000,
            collections_count: 5,
        };

        state.update_heartbeat("node2", stats1);

        let all_stats = state.get_all_stats();
        assert_eq!(all_stats.len(), 1);
        assert_eq!(all_stats.get("node2").unwrap().document_count, 1000);
    }

    #[test]
    fn test_sync_state_clone() {
        let storage = create_test_storage();
        let state1 = SyncState::new(storage, "node1".to_string());

        state1.next_sequence();
        state1.next_sequence();

        let state2 = state1.clone();

        assert_eq!(state1.current_sequence(), state2.current_sequence());
        assert_eq!(state1.node_id(), state2.node_id());
    }

    /// A sequence of 0 is "nothing yet": raising a cursor or floor to it
    /// records no origin and no peer.
    #[test]
    fn a_zero_sequence_records_nothing() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        state.update_origin_sequence("a", 0);
        state.raise_snapshot_floor("a", 0);
        state.raise_columnar_floor("a", 0);
        state.update_pull_cursor("10.0.0.2:6746", 0);
        assert!(state.origin_sequences().is_empty());
        assert!(state.snapshot_floors().is_empty());
        assert!(!state.in_columnar_snapshot("a", 0));
        assert!(!state.has_replicated_with_peers());
    }

    #[test]
    fn floors_and_applied_sequences_are_read_back() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        state.raise_snapshot_floor("n2", 10);
        state.raise_snapshot_floor("n2", 4);
        assert_eq!(state.snapshot_floors(), vec![("n2".to_string(), 10)]);
        assert_eq!(state.snapshot_floor_of("n2"), 10);
        assert_eq!(state.snapshot_floor_of("n3"), 0);

        state.update_origin_sequence("n2", 12);
        assert_eq!(state.applied_from("n2"), 12);
        assert_eq!(state.applied_from("n3"), 0);

        state.raise_columnar_floor("n2", 8);
        assert!(state.in_columnar_snapshot("n2", 8));
        assert!(!state.in_columnar_snapshot("n2", 9));
    }

    #[test]
    fn the_slowest_peer_bounds_what_was_sent() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        assert_eq!(state.min_sent_sequence(), None);
        assert!(state.all_sent_sequences().is_empty());
        state.update_sent_sequence("p1", 9);
        state.update_sent_sequence("p2", 5);
        assert_eq!(state.min_sent_sequence(), Some(5));
        assert_eq!(
            state.all_sent_sequences(),
            HashMap::from([("p1".to_string(), 9), ("p2".to_string(), 5)])
        );
    }

    #[test]
    fn replicated_with_peers_means_a_pull_or_a_send() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        assert!(!state.has_replicated_with_peers());

        let pulled = SyncState::new(create_test_storage(), "node1".to_string());
        pulled.update_pull_cursor("10.0.0.2:6746", 3);
        assert!(pulled.has_replicated_with_peers());

        let sent = SyncState::new(create_test_storage(), "node1".to_string());
        sent.update_sent_sequence("p1", 3);
        assert!(sent.has_replicated_with_peers());
    }

    /// Any authenticated request keeps a tracked node alive; an untracked
    /// one is not added.
    #[test]
    fn touching_a_heartbeat_keeps_a_node_alive() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        state.update_heartbeat("node2", NodeStats::default());
        std::thread::sleep(Duration::from_millis(30));
        state.touch_heartbeat("node2");
        state.touch_heartbeat("node3");
        assert!(state.dead_nodes(Duration::from_millis(20)).is_empty());
        assert!(state.get_all_stats().contains_key("node2"));
        assert!(!state.get_all_stats().contains_key("node3"));
    }

    /// Dead means silent for *longer* than the timeout.
    #[test]
    fn a_node_silent_for_exactly_the_timeout_is_alive() {
        let state = SyncState::new(create_test_storage(), "node1".to_string());
        // Heard from no earlier than now: silent for zero.
        state.last_heartbeat.write().unwrap().insert(
            "node2".to_string(),
            Instant::now() + Duration::from_secs(3600),
        );
        assert!(state.dead_nodes(Duration::ZERO).is_empty());
    }

    #[test]
    fn test_peer_info() {
        let info = PeerInfo {
            node_id: "node2".to_string(),
            sync_address: "127.0.0.1:6746".to_string(),
            http_address: "127.0.0.1:8080".to_string(),
            last_seen: Instant::now(),
            is_connected: true,
        };

        assert_eq!(info.node_id, "node2");
        assert!(info.is_connected);
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use serde_json::json;

    fn engine() -> (Arc<StorageEngine>, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        storage.initialize().unwrap();
        (Arc::new(storage), tmp)
    }

    #[test]
    fn peers_and_cursors_come_back_after_a_restart() {
        let (storage, _tmp) = engine();
        let state = SyncState::new(storage.clone(), "me".to_string());
        state.add_peer(
            "n2".to_string(),
            "10.0.0.2:6746".to_string(),
            "10.0.0.2:6745".to_string(),
        );
        state.update_pull_cursor("10.0.0.2:6746", 42);
        state.update_origin_sequence("n2", 40);
        state.raise_snapshot_floor("n2", 30);
        state.persist();

        let again = SyncState::new(storage, "me".to_string());
        let peers = again.get_peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "n2");
        assert_eq!(peers[0].sync_address, "10.0.0.2:6746");
        assert_eq!(peers[0].http_address, "10.0.0.2:6745");
        assert!(!peers[0].is_connected);
        assert_eq!(again.get_pull_cursor("10.0.0.2:6746"), 42);
        assert!(again.is_duplicate("n2", 40));
        assert_eq!(again.snapshot_floor_of("n2"), 30);
    }

    #[test]
    fn a_state_from_before_the_pull_cursors_keeps_its_place() {
        let (storage, _tmp) = engine();
        let db = storage.get_database("_system").unwrap();
        db.create_collection(SyncState::SYNC_COLLECTION.to_string(), None)
            .unwrap();
        let coll = db.get_collection(SyncState::SYNC_COLLECTION).unwrap();
        // The pull cursors lived among the origins, under the peer's address.
        coll.insert(json!({
            "_key": SyncState::STATE_KEY,
            "sequence": 7,
            "origin_sequences": {"10.0.0.9:6746": 12, "n9": 3},
        }))
        .unwrap();
        // Peers stored at the top level, as an older build did.
        coll.insert(json!({
            "_key": SyncState::PEERS_KEY,
            "n9": {"sync_address": "10.0.0.9:6746"},
            "broken": "not an object",
        }))
        .unwrap();
        let state = SyncState::new(storage, "me".to_string());
        assert_eq!(state.get_pull_cursor("10.0.0.9:6746"), 12);
        assert_eq!(
            state.get_pull_cursor("n9"),
            0,
            "an origin is not a peer address"
        );
        let peers = state.get_peers();
        assert_eq!(peers.len(), 1, "{peers:?}");
        assert_eq!(peers[0].node_id, "n9");
        assert_eq!(peers[0].http_address, "");
    }
}
