//! Sync worker for background replication
//!
//! Handles:
//! - Incremental sync with peers
//! - Full sync for new nodes
//! - Heartbeat sending/receiving
//! - Dead node detection and removal
//! - Shard rebalancing

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::protocol::{NodeStats, Operation, ShardConfig, SyncEntry, SyncMessage};
use super::state::SyncState;
use super::transport::{ConnectionPool, SyncServer, TransportError, BATCH_BYTE_BUDGET};
use crate::storage::StorageEngine;

/// Pages pulled from one peer per sync tick (audit A7). The loop used to
/// drain `while has_more` with no cap, so a large backlog from one peer
/// monopolised the worker; the rest is picked up on the next tick.
const MAX_PAGES_PER_TICK: usize = 32;

/// Size of one `SyncEntryPart` slice (audit A6). Well under the frame limit
/// even before compression.
const ENTRY_PART_BYTES: usize = 4 * 1024 * 1024;

/// Largest single entry that is split into parts rather than skipped.
/// Bounds what a requester will buffer for reassembly.
const MAX_REASSEMBLED_ENTRY_BYTES: usize = 256 * 1024 * 1024;
const MAX_ENTRY_PARTS: u32 = (MAX_REASSEMBLED_ENTRY_BYTES / ENTRY_PART_BYTES) as u32;

/// Documents read per page during a full sync (audit P8).
const FULL_SYNC_PAGE_SIZE: usize = 1000;

/// Configuration for the sync worker
#[derive(Clone)]
pub struct SyncConfig {
    /// Heartbeat interval
    pub heartbeat_interval: Duration,
    /// Timeout before considering a node dead
    pub dead_node_timeout: Duration,
    /// Maximum batch size in bytes
    pub max_batch_bytes: u32,
    /// Sync interval (how often to check for updates)
    pub sync_interval: Duration,
    /// How often to prune the sync log. Set to None to disable auto-prune.
    pub prune_interval: Option<Duration>,
    /// Minimum number of entries to retain even if every peer is caught up.
    /// Acts as a buffer for peers that briefly fall behind.
    pub prune_retain_buffer: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(5),
            dead_node_timeout: Duration::from_secs(15),
            max_batch_bytes: 1024 * 1024, // 1 MB
            sync_interval: Duration::from_millis(1000),
            prune_interval: Some(Duration::from_secs(300)), // 5 minutes
            prune_retain_buffer: 10_000,
        }
    }
}

/// Command to send to the sync worker
pub enum SyncCommand {
    /// Request full sync from a peer
    RequestFullSync { peer_addr: String },
    /// Add a new peer
    AddPeer {
        node_id: String,
        sync_addr: String,
        http_addr: String,
    },
    /// Remove a peer
    RemovePeer { node_id: String },
    /// Shutdown the worker
    Shutdown,
    /// Pull from the peers now rather than at the next tick: a commit
    /// taken by the writer node waits for its writes here (card #1074).
    SyncNow,
}

/// Sync worker running in background
/// What [`SyncWorker::replay`] did with the entries of an archive.
#[derive(Debug, Default, Clone)]
pub struct Replayed {
    /// Entries replayed.
    pub applied: usize,
    /// Entries at or before the checkpoint's place in the log.
    pub in_checkpoint: usize,
    /// Entries stamped after the instant asked for.
    pub after_instant: usize,
    pub last_sequence: Option<u64>,
    pub last_timestamp: Option<u64>,
}

/// The most one page of a pull from a peer may take (see `sync_with_peers`).
const PEER_PAGE_BUDGET: Duration = Duration::from_secs(3);
/// The budget of a page from a peer that stalled before.
const PEER_PROBE_BUDGET: Duration = Duration::from_secs(1);
/// How long a peer whose page stalled is first left out of the pulls
/// (doubled at each stall in a row, at most 30 s).
const PEER_STALL_BACKOFF: Duration = Duration::from_secs(5);

/// One lock per origin, taken while a pulled batch of its entries is
/// checked, applied and relayed (`apply_pulled_entries`), always in the
/// origins' order.
pub fn origin_lock(origin: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(origin.to_string())
        .or_default()
        .clone()
}

pub struct SyncWorker {
    storage: Arc<StorageEngine>,
    state: Arc<SyncState>,
    pool: Arc<ConnectionPool>,
    sync_log: Arc<super::log::SyncLog>,
    config: SyncConfig,
    command_rx: mpsc::Receiver<SyncCommand>,
    local_node_id: String,
    keyfile_path: String,
    listen_addr: String,
    incoming_rx: Option<mpsc::Receiver<(super::transport::SyncStream, String)>>,
    cluster_manager: Option<Arc<crate::cluster::manager::ClusterManager>>,
    shard_coordinator: Option<Arc<crate::sharding::ShardCoordinator>>,
    system: sysinfo::System,
    /// Peers whose last pull stalled, and until when they are left out.
    /// Peers whose pulls stalled: until when they are left out, and how
    /// many times in a row.
    stalled: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, u32)>>,
}

impl SyncWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Arc<StorageEngine>,
        state: Arc<SyncState>,
        pool: Arc<ConnectionPool>,
        sync_log: Arc<super::log::SyncLog>,
        config: SyncConfig,
        command_rx: mpsc::Receiver<SyncCommand>,
        local_node_id: String,
        keyfile_path: String,
        listen_addr: String,
    ) -> Self {
        Self {
            storage,
            state,
            pool,
            sync_log,
            config,
            command_rx,
            local_node_id,
            keyfile_path,
            listen_addr,
            incoming_rx: None,
            cluster_manager: None,
            shard_coordinator: None,
            system: sysinfo::System::new(),
            stalled: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn with_cluster_manager(
        mut self,
        manager: Arc<crate::cluster::manager::ClusterManager>,
    ) -> Self {
        self.cluster_manager = Some(manager);
        self
    }

    pub fn with_shard_coordinator(
        mut self,
        coordinator: Arc<crate::sharding::ShardCoordinator>,
    ) -> Self {
        self.shard_coordinator = Some(coordinator);
        self
    }

    pub fn with_incoming_channel(
        mut self,
        rx: mpsc::Receiver<(super::transport::SyncStream, String)>,
    ) -> Self {
        self.incoming_rx = Some(rx);
        self
    }

    /// Start the sync worker
    pub async fn run(self) {
        info!("Starting sync worker for node {}", self.local_node_id);

        // Start TCP server
        let server = match SyncServer::bind(
            &self.listen_addr,
            self.keyfile_path.clone(),
            self.local_node_id.clone(),
        )
        .await
        {
            Ok(s) => Arc::new(s),
            Err(e) => {
                error!("Failed to start sync server: {}", e);
                return;
            }
        };

        // Spawn server accept loop
        let accept_pool = self.pool.clone();
        let accept_state = self.state.clone();
        let accept_storage = self.storage.clone();
        let accept_sync_log = self.sync_log.clone();
        let accept_cluster_manager = self.cluster_manager.clone();
        let server_clone = server.clone();
        tokio::spawn(async move {
            loop {
                // Accept only; the handshake runs in the per-connection task
                // with a timeout (audit A8). Running it here let one client
                // that connected and sent nothing block every later peer.
                match server_clone.accept_raw().await {
                    Ok((stream, addr)) => {
                        let pool = accept_pool.clone();
                        let state = accept_state.clone();
                        let storage = accept_storage.clone();
                        let sync_log = accept_sync_log.clone();
                        let cluster_manager = accept_cluster_manager.clone();
                        let keyfile = server_clone.keyfile_path().to_string();
                        tokio::spawn(async move {
                            let stream = match SyncServer::handshake(stream, &keyfile).await {
                                Ok(s) => s,
                                Err(e) => {
                                    warn!("Sync handshake with {} failed: {}", addr, e);
                                    return;
                                }
                            };
                            info!("Authenticated connection from {}", addr);
                            if let Err(e) = Self::handle_connection(
                                stream,
                                addr,
                                pool,
                                state,
                                storage,
                                sync_log,
                                cluster_manager,
                            )
                            .await
                            {
                                error!("Connection handler error: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("Accept error: {}", e);
                        // Avoid a hot loop on persistent accept errors (EMFILE).
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });

        self.run_background().await;
    }

    /// Run background tasks (without binding a port)
    pub async fn run_background(mut self) {
        // Start incoming channel handler if present
        if let Some(mut rx) = self.incoming_rx.take() {
            let pool = self.pool.clone();
            let state = self.state.clone();
            let storage = self.storage.clone();
            let sync_log = self.sync_log.clone();
            let keyfile_path = self.keyfile_path.clone();
            let cluster_manager = self.cluster_manager.clone();

            tokio::spawn(async move {
                while let Some((stream, addr)) = rx.recv().await {
                    let pool = pool.clone();
                    let state = state.clone();
                    let storage = storage.clone();
                    let sync_log = sync_log.clone();
                    let keyfile = keyfile_path.clone();
                    let cluster_manager = cluster_manager.clone();

                    tokio::spawn(async move {
                        // We must authenticate the stream first, as it comes raw from the multiplexer
                        // The multiplexer already verified the magic header, so skip reading it again
                        let auth = tokio::time::timeout(
                            super::transport::SERVER_HANDSHAKE_TIMEOUT,
                            super::transport::SyncServer::authenticate_standalone_skip_magic(
                                stream, &keyfile,
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            Err(TransportError::AuthFailed(
                                "Handshake timed out".to_string(),
                            ))
                        });
                        match auth {
                            Ok(auth_stream) => {
                                if let Err(e) = Self::handle_connection(
                                    auth_stream,
                                    addr,
                                    pool,
                                    state,
                                    storage,
                                    sync_log,
                                    cluster_manager,
                                )
                                .await
                                {
                                    error!("Connection handler error: {}", e);
                                }
                            }
                            Err(e) => {
                                error!("Authentication failed for {}: {}", addr, e);
                            }
                        }
                    });
                }
            });
        }

        // Heartbeats run in their own task on their own connections (audit
        // A7): in this loop they waited behind sync rounds, and after the
        // dead-node timeout every peer evicted this healthy node and
        // rebalanced.
        let heartbeat_task = self.spawn_heartbeat_task();

        // Main worker loop
        let mut sync_interval = tokio::time::interval(self.config.sync_interval);
        sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut health_check_interval = tokio::time::interval(self.config.dead_node_timeout / 2);
        // Prune ticker is created even when prune is disabled — we just skip
        // the body in that case. Defaulting to a long interval keeps the
        // select! arm cheap.
        let prune_period = self
            .config
            .prune_interval
            .unwrap_or(Duration::from_secs(3600));
        let mut prune_interval_ticker = tokio::time::interval(prune_period);
        // Skip the immediate fire of `interval()` so we don't prune on startup.
        prune_interval_ticker.tick().await;

        loop {
            tokio::select! {
                // Handle commands
                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        SyncCommand::Shutdown => {
                            info!("Sync worker shutting down");
                            break;
                        }
                        SyncCommand::AddPeer { node_id, sync_addr, http_addr } => {
                            self.state.add_peer(node_id, sync_addr, http_addr);
                            self.state.persist();
                        }
                        SyncCommand::RemovePeer { node_id } => {
                            self.state.remove_peer(&node_id);
                            self.state.persist();
                        }
                        SyncCommand::RequestFullSync { peer_addr } => {
                            match self.request_full_sync(&peer_addr).await {
                                Ok(()) => {
                                    if let Some(manager) = &self.cluster_manager {
                                        if manager.is_joining() {
                                            manager.set_joining(false);
                                        }
                                    }
                                }
                                Err(e) => error!("Full sync request failed: {}", e),
                            }
                        }
                        SyncCommand::SyncNow => {
                            self.sync_with_peers().await;
                        }
                    }
                }

                // Periodic sync
                _ = sync_interval.tick() => {
                    self.sync_with_peers().await;
                }

                // Health check
                _ = health_check_interval.tick() => {
                    self.check_dead_nodes().await;
                }

                // Periodic prune of the sync log
                _ = prune_interval_ticker.tick() => {
                    if self.config.prune_interval.is_some() {
                        self.prune_sync_log();
                    }
                }
            }
        }

        heartbeat_task.abort();

        // Persist state on shutdown
        self.state.persist();
    }

    /// Sync with all connected peers
    async fn sync_with_peers(&self) {
        // Get peers from both SyncState (persisted) and ClusterManager (discovered)
        let mut peers = self.state.get_peers();
        debug!("sync_with_peers: found {} persisted peers", peers.len());

        // Also get peers from ClusterManager if available
        if let Some(ref manager) = self.cluster_manager {
            let cluster_members = manager.state().get_all_members();
            debug!(
                "sync_with_peers: ClusterManager has {} members",
                cluster_members.len()
            );
            for member in cluster_members {
                // Skip self
                if member.node.id == self.local_node_id {
                    continue;
                }
                // Check if we already have this peer
                let already_known = peers.iter().any(|p| p.node_id == member.node.id);
                if !already_known {
                    debug!(
                        "sync_with_peers: discovered peer {} at {}",
                        member.node.id, member.node.address
                    );
                    // Add to SyncState for future syncs
                    self.state.add_peer(
                        member.node.id.clone(),
                        member.node.address.clone(),     // sync address
                        member.node.api_address.clone(), // http address
                    );
                    // Add to local list for this sync cycle
                    peers.push(super::state::PeerInfo {
                        node_id: member.node.id,
                        sync_address: member.node.address,
                        http_address: member.node.api_address,
                        last_seen: std::time::Instant::now(),
                        is_connected: false,
                    });
                }
            }
        } else {
            debug!("sync_with_peers: no ClusterManager");
        }

        debug!("sync_with_peers: {} peers total", peers.len());
        if peers.is_empty() {
            return;
        }

        // Mark ourselves as syncing in cluster state
        if let Some(ref mgr) = self.cluster_manager {
            mgr.state().mark_status(
                &self.local_node_id,
                crate::cluster::state::NodeStatus::Syncing,
            );
        }

        // Peers are independent connections, so pull from them concurrently:
        // one slow or black-holed peer no longer delays the others (audit A7).
        // A peer that accepts the connection and never answers (paused, a
        // stalled disk) still held the whole round until the read timed out,
        // and with it every pull from the others: a new writer waiting for
        // a majority to hold its commits answered 504 for 20 s (`faults
        // cluster`, writer-freeze). Each page of a pull gets
        // `PEER_PAGE_BUDGET` (`sync_with_peer`); a peer that overruns it is
        // dropped and left out for `PEER_STALL_BACKOFF`.
        // Left out too: a member silent for 5 s (no heartbeat), whose pull
        // would only wait for its page budget.
        let now = std::time::Instant::now();
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        let silent: std::collections::HashSet<String> = self
            .cluster_manager
            .as_ref()
            .map(|m| {
                m.state()
                    .get_all_members()
                    .into_iter()
                    .filter(|mm| now_ms.saturating_sub(mm.last_heartbeat) > 5_000)
                    .map(|mm| mm.node.id)
                    .collect()
            })
            .unwrap_or_default();
        let peers: Vec<_> = {
            let stalled = self.stalled.lock().unwrap_or_else(|e| e.into_inner());
            peers
                .into_iter()
                .filter(|p| !silent.contains(&p.node_id))
                .filter(|p| {
                    stalled
                        .get(&p.node_id)
                        .is_none_or(|(until, _)| *until <= now)
                })
                .collect()
        };
        futures::future::join_all(peers.iter().map(|peer| self.sync_with_peer(peer))).await;

        // Mark ourselves as active again
        if let Some(ref mgr) = self.cluster_manager {
            mgr.state().mark_status(
                &self.local_node_id,
                crate::cluster::state::NodeStatus::Active,
            );
        }
    }

    /// `peer` did not answer within `budget`: left out of the pulls for a
    /// while, longer at each stall in a row.
    fn note_stall(&self, peer: &super::state::PeerInfo, budget: Duration) {
        warn!(
            "Sync with {} stalled past {:?}: left out for a while",
            peer.node_id, budget
        );
        self.state.set_peer_connected(&peer.node_id, false);
        let mut stalled = self.stalled.lock().unwrap_or_else(|e| e.into_inner());
        let times = stalled.get(&peer.node_id).map(|(_, n)| n + 1).unwrap_or(1);
        let backoff =
            (PEER_STALL_BACKOFF * 2u32.pow(times.min(3) - 1)).min(Duration::from_secs(30));
        stalled.insert(
            peer.node_id.clone(),
            (std::time::Instant::now() + backoff, times),
        );
    }

    /// Pull up to [`MAX_PAGES_PER_TICK`] pages from one peer.
    async fn sync_with_peer(&self, peer: &super::state::PeerInfo) {
        debug!(
            "sync_with_peers: syncing with {} at {}",
            peer.node_id, peer.sync_address
        );
        // `connect` returns at once when a connection is already pooled, and
        // is bounded (connect + handshake) when it is not. A paused peer
        // accepts the connection and never completes the handshake: held to
        // the same budget as a page, or it held the round (and every pull
        // from the others) for the handshake's own timeout, and a writer's
        // commits waited 4–5 s for a majority (`faults cluster`,
        // writer-freeze).
        let connect_budget = if self
            .stalled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&peer.node_id)
        {
            PEER_PROBE_BUDGET
        } else {
            PEER_PAGE_BUDGET
        };
        let connected =
            match tokio::time::timeout(connect_budget, self.pool.connect(&peer.sync_address)).await
            {
                Ok(r) => r,
                Err(_) => {
                    self.pool.disconnect(&peer.sync_address).await;
                    self.note_stall(peer, connect_budget);
                    return;
                }
            };
        if let Err(e) = connected {
            debug!(
                "sync_with_peers: failed to connect to {}: {}",
                peer.node_id, e
            );
            self.state.set_peer_connected(&peer.node_id, false);
            return;
        }
        self.state.set_peer_connected(&peer.node_id, true);

        let mut pages = 0;
        let mut has_more = true;
        while has_more && pages < MAX_PAGES_PER_TICK {
            // A page that does not come within the budget: the peer accepts
            // connections and does not answer. Cutting it short is safe:
            // the cursor moves only once a batch is applied, and a batch
            // applied again is skipped as a duplicate.
            // A peer that stalled before is tried with a short budget: it may
            // still be paused, and it holds the round (and every pull from
            // the others) for as long as it is waited for. It gets the full
            // budget again once it has answered.
            let stalled_before = self
                .stalled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&peer.node_id);
            let budget = if stalled_before {
                PEER_PROBE_BUDGET
            } else {
                PEER_PAGE_BUDGET
            };
            let page =
                tokio::time::timeout(budget, self.incremental_sync(&peer.sync_address)).await;
            let Ok(page) = page else {
                self.pool.disconnect(&peer.sync_address).await;
                self.note_stall(peer, budget);
                break;
            };
            // It answered: no longer left out.
            self.stalled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&peer.node_id);
            match page {
                Ok(more) => {
                    has_more = more;
                    pages += 1;
                }
                Err(e) => {
                    warn!("Sync with {} failed: {}", peer.node_id, e);
                    self.state.set_peer_connected(&peer.node_id, false);
                    self.pool.disconnect(&peer.sync_address).await;
                    has_more = false;
                }
            }
            // Let other tasks on this worker thread run between pages.
            tokio::task::yield_now().await;
        }

        if pages > 0 {
            debug!(
                "Synced {} batches from {} (has_more={})",
                pages, peer.node_id, has_more
            );
        }
    }

    /// Incremental sync with a peer
    /// Pulls entries FROM the peer that we haven't received yet
    /// Returns true if there are more entries to sync
    async fn incremental_sync(&self, peer_addr: &str) -> Result<bool, TransportError> {
        // The last sequence of the peer's own log we have applied. Kept apart
        // from the origin de-duplication map (audit H9).
        let after_seq = self.state.get_pull_cursor(peer_addr);

        debug!("incremental_sync: {} after_seq={}", peer_addr, after_seq);

        // Request sync from peer
        let request = SyncMessage::IncrementalSyncRequest {
            from_node: self.local_node_id.clone(),
            after_sequence: after_seq,
            max_batch_bytes: self.config.max_batch_bytes,
        };

        self.pool.send(peer_addr, &request).await?;

        // Wait for response
        let response = self.pool.receive(peer_addr).await?;

        match response {
            SyncMessage::SyncBatch {
                entries,
                current_sequence,
                ..
            } => {
                self.apply_pulled_entries(peer_addr, after_seq, entries, current_sequence)
                    .await
            }
            SyncMessage::SyncEntryPart {
                sequence,
                part,
                total_parts,
                current_sequence,
                data,
            } => {
                if total_parts == 0 {
                    // The peer could not ship this entry at all and says so;
                    // advancing is the only way replication continues. The
                    // document converges on its next write or a full sync.
                    error!(
                        "incremental_sync: {} skipped oversized log entry {} (larger than {} bytes); \
                         this node is missing that write until the document changes again",
                        peer_addr, sequence, MAX_REASSEMBLED_ENTRY_BYTES
                    );
                    self.state.update_pull_cursor(peer_addr, sequence);
                    return Ok(current_sequence > sequence);
                }
                if part != 0 || total_parts > MAX_ENTRY_PARTS {
                    return Err(TransportError::DecodeError(format!(
                        "unexpected entry part {}/{} for sequence {}",
                        part, total_parts, sequence
                    )));
                }
                let mut buf = data;
                for expected in 1..total_parts {
                    match self.pool.receive(peer_addr).await? {
                        SyncMessage::SyncEntryPart {
                            sequence: s,
                            part: p,
                            data: d,
                            ..
                        } if s == sequence && p == expected => {
                            if buf.len() + d.len() > MAX_REASSEMBLED_ENTRY_BYTES {
                                return Err(TransportError::MessageTooLarge(
                                    (buf.len() + d.len()) as u32,
                                ));
                            }
                            buf.extend_from_slice(&d);
                        }
                        _ => {
                            return Err(TransportError::DecodeError(format!(
                                "entry parts for sequence {} arrived out of order",
                                sequence
                            )));
                        }
                    }
                }
                let entry: SyncEntry = bincode::deserialize(&buf)
                    .map_err(|e| TransportError::DecodeError(e.to_string()))?;
                debug!(
                    "incremental_sync: reassembled entry {} ({} bytes, {} parts) from {}",
                    sequence,
                    buf.len(),
                    total_parts,
                    peer_addr
                );
                self.apply_pulled_entries(peer_addr, after_seq, vec![entry], current_sequence)
                    .await
            }
            _ => {
                warn!("Unexpected response from {}", peer_addr);
                Ok(false)
            }
        }
    }

    /// Apply `entries` in the order given, consecutive document writes of
    /// one collection as a batch.
    async fn apply_in_batches(&self, entries: &[SyncEntry]) -> Result<(), TransportError> {
        // Group consecutive entries by (database, collection, operation) for batching
        let mut batch_start = 0;
        while batch_start < entries.len() {
            let first = &entries[batch_start];

            // A transaction's writes: as one write when they are all here
            // (card #1076); otherwise one by one, as the entries after.
            if first.operation == Operation::TransactionBegin {
                let n = super::protocol::transaction_writes(
                    first.operation,
                    first.document_data.as_deref(),
                )
                .unwrap_or(0);
                // A writer's commit no majority had when the next writer
                // was elected (card #1086): set aside, never applied.
                if let (Some(term), Some(manager)) = (
                    super::protocol::transaction_term(
                        first.operation,
                        first.document_data.as_deref(),
                    ),
                    self.cluster_manager.as_ref(),
                ) {
                    if !manager.knows_fences() {
                        return Err(TransportError::ConnectionFailed(
                            "a writer's commit waits until this node has heard the writer's \
                             renewal (fences)"
                                .to_string(),
                        ));
                    }
                    if manager.is_fenced(&first.origin_node, term, first.origin_sequence) {
                        let last = entries
                            .get(batch_start..(batch_start + 1 + n).min(entries.len()))
                            .unwrap_or_default();
                        warn!(
                            "skipped a commit of {} as writer of term {} (sequence {}): set aside \
                             by the next writer",
                            first.origin_node, term, first.origin_sequence
                        );
                        for e in last {
                            self.state
                                .update_origin_sequence(&e.origin_node, e.origin_sequence);
                        }
                        batch_start += 1 + n;
                        continue;
                    }
                }
                self.state
                    .update_origin_sequence(&first.origin_node, first.origin_sequence);
                batch_start += 1;
                if let Some(group) = entries.get(batch_start..batch_start + n) {
                    if self.apply_transaction(group).await {
                        batch_start += n;
                    }
                }
                continue;
            }

            // Only batch data operations
            if matches!(
                first.operation,
                Operation::Insert | Operation::Update | Operation::Delete
            ) {
                let mut batch_end = batch_start + 1;
                while batch_end < entries.len() {
                    let next = &entries[batch_end];
                    if next.database == first.database
                        && next.collection == first.collection
                        && next.operation == first.operation
                    {
                        batch_end += 1;
                    } else {
                        break;
                    }
                }

                // Process batch
                let batch = &entries[batch_start..batch_end];
                self.apply_batch(batch).await?;
                batch_start = batch_end;
            } else {
                // Single entry processing for schema changes
                self.apply_entry(first).await?;
                batch_start += 1;
            }
        }
        Ok(())
    }

    /// Replay the entries of a log archive over the data this node was
    /// started on, a checkpoint: those after `after_sequence` (where the
    /// log stood when the checkpoint was taken) and stamped at or before
    /// `until_ms`, in order, through the path that applies a peer's
    /// entries. What the checkpoint already holds is applied again at
    /// worst, with the same result; an entry of an origin this node had
    /// applied further than is skipped, as a peer's would be.
    pub async fn replay(
        &self,
        entries: Vec<super::log::LogEntry>,
        after_sequence: u64,
        until_ms: Option<u64>,
    ) -> Result<Replayed, TransportError> {
        let mut replayed = Replayed::default();
        let hlc = crate::cluster::HybridLogicalClock::now(&self.local_node_id);
        let mut wanted: Vec<SyncEntry> = Vec::new();
        for entry in &entries {
            if entry.sequence <= after_sequence {
                replayed.in_checkpoint += 1;
            } else if until_ms.is_some_and(|until| entry.timestamp > until) {
                replayed.after_instant += 1;
            } else {
                replayed.last_timestamp = Some(entry.timestamp);
                replayed.last_sequence = Some(entry.sequence);
                wanted.push(entry.to_sync_entry(&hlc));
            }
        }
        replayed.applied = wanted.len();
        // In stretches, so that a long history does not hold the runtime.
        for stretch in wanted.chunks(1000) {
            self.apply_in_batches(stretch).await?;
        }
        self.state.persist();
        Ok(replayed)
    }

    /// Apply entries pulled from `peer_addr` and advance its pull cursor.
    /// Returns whether the peer has more.
    async fn apply_pulled_entries(
        &self,
        peer_addr: &str,
        after_seq: u64,
        entries: Vec<SyncEntry>,
        current_sequence: u64,
    ) -> Result<bool, TransportError> {
        debug!(
            "incremental_sync: {} entries from {} (seq={})",
            entries.len(),
            peer_addr,
            current_sequence
        );

        // Peers are pulled at once, and with relayed entries two of them
        // may carry the same origin's writes: what is already here and the
        // write of what is not must not interleave between the two, or an
        // older write of that origin lands over a newer one (card #1083).
        let mut origins: Vec<&str> = entries
            .iter()
            .map(|e| e.origin_node.as_str())
            .filter(|o| *o != self.local_node_id)
            .collect();
        origins.sort_unstable();
        origins.dedup();
        let mut held = Vec::with_capacity(origins.len());
        for origin in origins {
            held.push(origin_lock(origin).lock_owned().await);
        }
        let relay = self.accept_pulled(peer_addr, &entries);
        let accepted: Vec<SyncEntry> = entries
            .iter()
            .zip(&relay)
            .filter(|(_, r)| r.is_some())
            .map(|(e, _)| e.clone())
            .collect();
        self.apply_in_batches(&accepted).await?;
        // Every entry taken counts as applied, those skipped on purpose too
        // (a node-local collection, a shard's own copy, what the full sync
        // held): otherwise how far this node has an origin's log stays
        // below that origin's head for good, and a new writer waiting to
        // catch up with it waited its whole 15 s (`faults shards`).
        for e in &accepted {
            self.state
                .update_origin_sequence(&e.origin_node, e.origin_sequence);
        }
        self.relay(
            accepted
                .iter()
                .zip(relay.iter().flatten())
                .filter(|(_, r)| **r),
        );
        drop(held);

        // Only update the cursor if we ACTUALLY received entries.
        // We must NOT update to current_sequence if entries are empty, because that implies
        // the server hasn't persisted the data yet (race condition) or we'd skip data.
        if let Some(max_seq) = entries.iter().map(|e| e.sequence).max() {
            if max_seq > after_seq {
                self.state.update_pull_cursor(peer_addr, max_seq);
            }
        }

        debug!("Applied {} entries from {}", entries.len(), peer_addr);

        // Calculate has_more based on what the server claims is the head vs what we have
        // If server has seq 100, and we are at 90 (either via max_seq or after_seq), we have more.
        // Note: current_sequence from server is the "head", entries max is what we just got.
        let latest_we_have = entries
            .iter()
            .map(|e| e.sequence)
            .max()
            .unwrap_or(after_seq);
        // After a batch, ask once more even at the head: that request tells
        // the peer what this node now holds, and a writer waiting for a
        // majority to hold its commit (card #1086) learns it then.
        Ok(current_sequence > latest_we_have || !entries.is_empty())
    }

    /// Which of the entries pulled from `peer_addr` to apply (card #1083):
    /// `None` to leave out, `Some(relay)` to apply, `relay` when this node
    /// did not have it and keeps it in its log for the others.
    ///
    /// A peer's log holds its own entries and those of other origins it
    /// applied, so that a write of a node that is lost still reaches every
    /// survivor from any one that has it. This node's own entries, back from
    /// a peer, are left out. Another origin's entry relayed by the peer is
    /// taken only when it is the next of that origin this node lacks: the
    /// peer's copy may start after a gap (it joined later), and taking an
    /// entry past the gap would mark the ones in it as applied. Those then
    /// come from the origin itself.
    fn accept_pulled(&self, peer_addr: &str, entries: &[SyncEntry]) -> Vec<Option<bool>> {
        let peer = self
            .state
            .get_peers()
            .into_iter()
            .find(|p| p.sync_address == peer_addr)
            .map(|p| p.node_id);
        let mut next: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        entries
            .iter()
            .map(|e| {
                if e.origin_node == self.local_node_id {
                    return None;
                }
                let have = *next.entry(e.origin_node.clone()).or_insert_with(|| {
                    self.state
                        .applied_from(&e.origin_node)
                        .max(self.state.snapshot_floor_of(&e.origin_node))
                });
                if e.origin_sequence <= have {
                    // Already here: the apply path skips it.
                    return Some(false);
                }
                let direct = peer.as_deref().is_none_or(|p| p == e.origin_node);
                if !direct && e.origin_sequence != have + 1 {
                    return None;
                }
                next.insert(e.origin_node.clone(), e.origin_sequence);
                Some(true)
            })
            .collect()
    }

    /// Keep the entries of other origins this node just applied in its own
    /// log, for the peers that pull from it (card #1083).
    /// `SOLIDB_RELAY_REPLICATION=0` turns it off.
    fn relay<'a>(&self, entries: impl Iterator<Item = (&'a SyncEntry, &'a bool)>) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("SOLIDB_RELAY_REPLICATION").as_deref() != Ok("0")) {
            return;
        }
        let kept: Vec<super::log::LogEntry> = entries
            .map(|(e, _)| super::log::LogEntry {
                sequence: 0,
                node_id: e.origin_node.clone(),
                database: e.database.clone(),
                collection: e.collection.clone(),
                operation: e.operation,
                key: e.document_key.clone(),
                data: e.document_data.clone(),
                timestamp: e.hlc_ts,
                origin_sequence: Some(e.origin_sequence),
            })
            .collect();
        if !kept.is_empty() {
            self.sync_log.append_batch(kept);
        }
    }

    /// Apply the writes of one transaction (the entries after its
    /// `TransactionBegin`) as one storage write. `false`, with nothing
    /// applied, when they cannot be: an entry that is not a document write,
    /// a collection with a write path of its own, the API keys (whose
    /// in-memory cache `apply_batch` keeps), or a failed write. The caller
    /// then applies them one by one.
    async fn apply_transaction(&self, group: &[SyncEntry]) -> bool {
        use crate::storage::collection::replicated::{apply_replicated_group, ReplicatedWrites};
        if !group.iter().all(|e| {
            matches!(
                e.operation,
                Operation::Insert | Operation::Update | Operation::Delete
            ) && !(e.database == "_system" && e.collection == "_api_keys")
        }) {
            return false;
        }
        let mut parts: Vec<ReplicatedWrites> = Vec::new();
        for entry in group {
            if is_node_local(&entry.collection)
                || self
                    .storage
                    .is_physical_shard(&entry.database, &entry.collection)
                || self
                    .state
                    .is_duplicate_document(&entry.origin_node, entry.origin_sequence)
            {
                continue;
            }
            let write = match entry.operation {
                Operation::Delete => None,
                _ => match entry
                    .document_data
                    .as_deref()
                    .and_then(|data| serde_json::from_slice(data).ok())
                {
                    Some(doc) => Some(doc),
                    None => return false,
                },
            };
            let at = parts.iter().position(|p| {
                p.collection.name == format!("{}:{}", entry.database, entry.collection)
            });
            let part = match at {
                Some(at) => &mut parts[at],
                None => {
                    if write.is_some() {
                        if self.storage.get_database(&entry.database).is_err() {
                            let _ = self.storage.create_database(entry.database.clone());
                        }
                        if let Ok(db) = self.storage.get_database(&entry.database) {
                            if db.system_collection(&entry.collection).is_err() {
                                let _ = db.create_collection(entry.collection.clone(), None);
                            }
                        }
                    }
                    let Some(collection) = self
                        .storage
                        .get_database(&entry.database)
                        .ok()
                        .and_then(|db| db.system_collection(&entry.collection).ok())
                    else {
                        // A delete in a collection this node does not have.
                        continue;
                    };
                    parts.push(ReplicatedWrites {
                        collection,
                        writes: Vec::new(),
                        stamps: std::collections::HashMap::new(),
                    });
                    parts.last_mut().expect("just pushed")
                }
            };
            part.stamps.insert(
                entry.document_key.clone(),
                crate::storage::collection::versioning::origin_micros(
                    entry.hlc_ts,
                    entry.hlc_count,
                ),
            );
            part.writes.push((entry.document_key.clone(), write));
        }
        match crate::storage::foreign_keys::unchecked(|| apply_replicated_group(parts)) {
            Ok(true) => {
                for entry in group {
                    self.state
                        .update_origin_sequence(&entry.origin_node, entry.origin_sequence);
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                warn!("apply_transaction: applying entry by entry: {}", e);
                false
            }
        }
    }

    /// Apply a batch of sync entries to local storage
    async fn apply_batch(&self, entries: &[SyncEntry]) -> Result<(), TransportError> {
        if entries.is_empty() {
            return Ok(());
        }

        let first = &entries[0];
        let database = &first.database;
        let collection = &first.collection;
        let operation = first.operation;

        if is_node_local(collection) {
            return Ok(());
        }

        // Skip physical shard collections - sharded data is partitioned, NOT replicated cluster-wide
        // Physical shards have names like "users_s0", "users_s1" etc.
        if self.storage.is_physical_shard(database, collection) {
            debug!(
                "apply_batch: Skipping physical shard collection {} (partitioned, not replicated)",
                collection
            );
            return Ok(());
        }

        // Ensure database and collection exist for Write operations
        if matches!(operation, Operation::Insert | Operation::Update) {
            // Create database if it doesn't exist
            if self.storage.get_database(database).is_err() {
                let _ = self.storage.create_database(database.clone());
            }

            if let Ok(db) = self.storage.get_database(database) {
                if db.system_collection(collection).is_err() {
                    let _ = db.create_collection(collection.clone(), None);
                }
            }
        }

        match operation {
            Operation::Insert | Operation::Update => {
                if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.system_collection(collection) {
                        let mut batch_data = Vec::with_capacity(entries.len());
                        // Versions stamped at the origin's time (card #998).
                        let mut stamps = std::collections::HashMap::new();

                        for entry in entries {
                            // Check for duplicate
                            if self
                                .state
                                .is_duplicate_document(&entry.origin_node, entry.origin_sequence)
                            {
                                continue;
                            }

                            if let Some(ref data) = entry.document_data {
                                let doc: serde_json::Value =
                                    serde_json::from_slice(data).map_err(|e| {
                                        TransportError::DecodeError(format!(
                                            "Invalid document: {}",
                                            e
                                        ))
                                    })?;
                                stamps.insert(
                                    entry.document_key.clone(),
                                    crate::storage::collection::versioning::origin_micros(
                                        entry.hlc_ts,
                                        entry.hlc_count,
                                    ),
                                );
                                batch_data.push((entry.document_key.clone(), doc));
                            }
                        }

                        if !batch_data.is_empty() {
                            // Replicated writes to _api_keys must also update the
                            // in-memory auth cache (the HTTP handlers that normally
                            // maintain it are bypassed on this path).
                            let api_key_docs: Vec<serde_json::Value> =
                                if database == "_system" && collection == "_api_keys" {
                                    batch_data.iter().map(|(_, doc)| doc.clone()).collect()
                                } else {
                                    Vec::new()
                                };

                            if let Err(e) =
                                crate::storage::collection::versioning::at_origin(stamps, || {
                                    crate::storage::foreign_keys::unchecked(|| {
                                        coll.upsert_replicated(batch_data)
                                    })
                                })
                            {
                                warn!(
                                    "apply_batch: upsert failed for {}.{}: {}",
                                    database, collection, e
                                );
                                return Err(TransportError::IoError(std::io::Error::other(
                                    format!(
                                        "apply_batch: upsert failed for {}.{}: {}",
                                        database, collection, e
                                    ),
                                )));
                            } else {
                                for doc in &api_key_docs {
                                    notify_api_key_upsert(doc);
                                }
                            }
                        }
                    }
                }
            }
            Operation::Delete => {
                if let Ok(db) = self.storage.get_database(database) {
                    if let Ok(coll) = db.system_collection(collection) {
                        let mut keys_to_delete = Vec::with_capacity(entries.len());
                        let mut stamps = std::collections::HashMap::new();

                        for entry in entries {
                            // Check for duplicate
                            if self
                                .state
                                .is_duplicate_document(&entry.origin_node, entry.origin_sequence)
                            {
                                continue;
                            }
                            stamps.insert(
                                entry.document_key.clone(),
                                crate::storage::collection::versioning::origin_micros(
                                    entry.hlc_ts,
                                    entry.hlc_count,
                                ),
                            );
                            keys_to_delete.push(entry.document_key.clone());
                        }

                        if !keys_to_delete.is_empty() {
                            // Evict replicated _api_keys deletes from the in-memory
                            // auth cache so revoked keys stop authenticating here.
                            if database == "_system" && collection == "_api_keys" {
                                for key in &keys_to_delete {
                                    notify_api_key_delete(key);
                                }
                            }
                            if let Err(e) =
                                crate::storage::collection::versioning::at_origin(stamps, || {
                                    crate::storage::foreign_keys::unchecked(|| {
                                        crate::storage::change_hook::quietly(|| {
                                            coll.delete_batch(keys_to_delete)
                                        })
                                    })
                                })
                            {
                                warn!(
                                    "apply_batch: delete failed for {}.{}: {}",
                                    database, collection, e
                                );
                                return Err(TransportError::IoError(std::io::Error::other(
                                    format!(
                                        "apply_batch: delete failed for {}.{}: {}",
                                        database, collection, e
                                    ),
                                )));
                            }
                        }
                    }
                }
            }
            _ => {
                // Other operations should be handled one by one via apply_entry
                // But if they came here, they are grouped, so we iterate
                for entry in entries {
                    self.apply_entry(entry).await?;
                }
            }
        }

        // Update origin sequence for all processed entries
        for entry in entries {
            self.state
                .update_origin_sequence(&entry.origin_node, entry.origin_sequence);
        }

        Ok(())
    }

    /// Apply a sync entry to local storage
    async fn apply_entry(&self, entry: &SyncEntry) -> Result<(), TransportError> {
        // Check for duplicate
        if self
            .state
            .is_duplicate(&entry.origin_node, entry.origin_sequence)
        {
            return Ok(());
        }
        // Something the full sync this node started from already reflects:
        // documents, and what is created, dropped, truncated or declared.
        // Replaying one node's `DeleteCollection` or `TruncateCollection`
        // emptied a collection another node had recreated or refilled
        // before the snapshot (card #853).
        if in_full_sync(entry.operation)
            && self
                .state
                .is_duplicate_document(&entry.origin_node, entry.origin_sequence)
        {
            return Ok(());
        }
        // The same for a columnar collection, when the full sync carried
        // them (card #884).
        if columnar_in_full_sync(entry.operation)
            && self
                .state
                .in_columnar_snapshot(&entry.origin_node, entry.origin_sequence)
        {
            return Ok(());
        }

        if is_node_local(&entry.collection) {
            return Ok(());
        }

        // Skip physical shard collections - sharded data is partitioned, NOT replicated cluster-wide
        if self
            .storage
            .is_physical_shard(&entry.database, &entry.collection)
        {
            return Ok(());
        }

        use crate::error::DbError;
        let failure = |e: DbError| {
            TransportError::IoError(std::io::Error::other(format!(
                "Applying {:?} to {}.{}: {e}",
                entry.operation, entry.database, entry.collection
            )))
        };
        let dropped = |result: Result<(), DbError>| match result {
            Ok(()) | Err(DbError::CollectionNotFound(_)) => Ok(()),
            Err(e) => Err(failure(e)),
        };
        let created = |result: Result<(), DbError>| match result {
            Ok(()) | Err(DbError::CollectionAlreadyExists(_)) => Ok(()),
            Err(e) => Err(failure(e)),
        };
        // Apply based on operation type
        match entry.operation {
            // Document writes are applied in batches (`apply_batch`), never
            // one by one here.
            Operation::Insert | Operation::Update | Operation::Delete => {}
            Operation::CreateDatabase => {
                created(self.storage.create_database(entry.database.clone()))?
            }
            Operation::DeleteDatabase => dropped(self.storage.delete_database(&entry.database))?,
            Operation::PublishView | Operation::DropView => {
                apply_view(&self.storage, entry).map_err(failure)?
            }
            Operation::RenameDatabase => {
                let to = renamed_to(entry.document_data.as_deref()).ok_or_else(|| {
                    TransportError::DecodeError("Missing database rename target".into())
                })?;
                if let Err(e) = self.storage.rename_database(&entry.database, &to) {
                    let names = self.storage.list_databases();
                    if names.contains(&entry.database) || !names.contains(&to) {
                        return Err(failure(e));
                    }
                }
            }
            Operation::CreateCollection => {
                let db = self
                    .storage
                    .get_database(&entry.database)
                    .map_err(failure)?;
                // Parse metadata from entry.document_data
                let metadata: Option<serde_json::Value> = entry
                    .document_data
                    .as_ref()
                    .and_then(|d| serde_json::from_slice(d).ok());

                // Extract collection type from metadata
                let collection_type = metadata
                    .as_ref()
                    .and_then(|m| m.get("type"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string());

                // Create the collection with type
                let result = db.create_collection(entry.collection.clone(), collection_type);
                let is_new = result.is_ok();
                created(result)?;
                if is_new {
                    if let Some(enabled) = metadata.as_ref().and_then(|m| m["autoIndex"].as_bool())
                    {
                        db.system_collection(&entry.collection)
                            .and_then(|c| c.set_auto_index_override(Some(enabled)))
                            .map_err(failure)?;
                    }
                }
                if let Some(shard_config_obj) = metadata
                    .as_ref()
                    .and_then(|meta| meta.get("shardConfig"))
                    .filter(|v| !v.is_null())
                {
                    let coll = db.system_collection(&entry.collection).map_err(failure)?;
                    // Parse shard config (CollectionShardConfig uses u16)
                    let num_shards = shard_config_obj
                        .get("num_shards")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1) as u16;
                    let shard_key = shard_config_obj
                        .get("shard_key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("_key")
                        .to_string();
                    let replication_factor = shard_config_obj
                        .get("replication_factor")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1) as u16;

                    let shard_config = crate::sharding::coordinator::CollectionShardConfig {
                        num_shards,
                        shard_key,
                        replication_factor,
                        zones: shard_config_obj
                            .get("zones")
                            .and_then(|v| serde_json::from_value(v.clone()).ok()),
                    };

                    coll.set_shard_config(&shard_config).map_err(failure)?;
                    debug!(
                        "Replicated collection {} with shard config: {:?}",
                        entry.collection, shard_config
                    );
                }
            }
            Operation::DeleteCollection => {
                dropped(self.storage.get_database(&entry.database).and_then(|db| {
                    crate::storage::foreign_keys::unchecked(|| {
                        db.delete_collection(&entry.collection)
                    })
                }))?;
            }
            Operation::TruncateCollection => {
                let db = self
                    .storage
                    .get_database(&entry.database)
                    .map_err(failure)?;
                let coll = db.system_collection(&entry.collection).map_err(failure)?;
                if let Some(config) = coll.get_shard_config() {
                    for id in 0..config.num_shards {
                        match db.system_collection(&format!("{}_s{id}", entry.collection)) {
                            Ok(shard) => {
                                crate::storage::foreign_keys::unchecked(|| shard.truncate())
                                    .map_err(failure)?;
                            }
                            Err(DbError::CollectionNotFound(_)) => {} // not hosted on this node
                            Err(e) => return Err(failure(e)),
                        }
                    }
                }
                crate::storage::foreign_keys::unchecked(|| coll.truncate()).map_err(failure)?;
            }
            Operation::PutBlobChunk | Operation::DeleteBlob => {
                // Intentionally a no-op: blob chunks do not travel through the
                // replication log. They are pushed directly at upload time
                // (`sync::blob_replication`) and any that were missed are
                // repaired by `sharding::BlobRebalanceWorker`, because chunks
                // are far too large to buffer in the log.
            }
            Operation::CreateIndex => {
                // The entry names either the logical collection or a physical
                // shard; a node applies whichever of those it actually holds
                // and ignores the rest.
                if let Some(ref data) = entry.document_data {
                    let spec: crate::storage::IndexSpec =
                        serde_json::from_slice(data).map_err(|e| {
                            TransportError::DecodeError(format!("Invalid index spec: {}", e))
                        })?;
                    if let Ok(db) = self.storage.get_database(&entry.database) {
                        if let Ok(coll) = db.system_collection(&entry.collection) {
                            if let Err(e) = coll.apply_index_spec(&spec) {
                                warn!(
                                    "apply_entry: failed to create index '{}' on {}.{}: {}",
                                    spec.name(),
                                    entry.database,
                                    entry.collection,
                                    e
                                );
                            }
                        }
                    }
                }
            }
            Operation::CreateForeignKey => {
                if let Some(ref data) = entry.document_data {
                    let key: crate::storage::foreign_keys::ForeignKey =
                        serde_json::from_slice(data).map_err(|e| {
                            TransportError::DecodeError(format!("Invalid foreign key: {}", e))
                        })?;
                    if let Ok(db) = self.storage.get_database(&entry.database) {
                        if let Ok(coll) = db.system_collection(&entry.collection) {
                            if let Err(e) = coll.apply_foreign_key(&key) {
                                warn!(
                                    "apply_entry: failed to declare foreign key '{}' on {}.{}: {}",
                                    key.name, entry.database, entry.collection, e
                                );
                            }
                        }
                    }
                }
            }
            Operation::PutCounter | Operation::DropCounter => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    if let Ok(coll) = db.system_collection(&entry.collection) {
                        if let Err(e) = super::counters::apply(
                            &coll,
                            entry.operation,
                            &entry.document_key,
                            entry.document_data.as_deref(),
                        ) {
                            warn!(
                                "apply_entry: counter '{}' of {}.{} not applied: {}",
                                entry.document_key, entry.database, entry.collection, e
                            );
                        }
                    }
                }
            }
            Operation::SetFieldRules
            | Operation::SetSchema
            | Operation::SetVersioning
            | Operation::SetVersionTag => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    if let Ok(coll) = db.system_collection(&entry.collection) {
                        let applied = match entry.operation {
                            Operation::SetFieldRules => coll
                                .apply_field_rules(entry.document_data.as_deref().unwrap_or(b"[]")),
                            Operation::SetSchema => {
                                coll.apply_schema(entry.document_data.as_deref())
                            }
                            Operation::SetVersionTag => {
                                coll.apply_version_tag(entry.document_data.as_deref())
                            }
                            _ => coll.apply_versioning(entry.document_data.as_deref()),
                        };
                        if let Err(e) = applied {
                            warn!(
                                "apply_entry: {:?} on {}.{} not applied: {}",
                                entry.operation, entry.database, entry.collection, e
                            );
                        }
                        if entry.operation == Operation::SetVersioning {
                            crate::sharding::versioning::sync_shard_versioning(
                                &db,
                                &entry.collection,
                            );
                        }
                    }
                }
            }
            Operation::DropForeignKey => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    if let Ok(coll) = db.system_collection(&entry.collection) {
                        if let Err(e) = coll.apply_foreign_key_drop(&entry.document_key) {
                            warn!(
                                "apply_entry: failed to drop foreign key '{}' on {}.{}: {}",
                                entry.document_key, entry.database, entry.collection, e
                            );
                        }
                    }
                }
            }
            Operation::DropIndex => {
                if let Some(ref data) = entry.document_data {
                    let index_ref: crate::storage::IndexRef = serde_json::from_slice(data)
                        .map_err(|e| {
                            TransportError::DecodeError(format!("Invalid index ref: {}", e))
                        })?;
                    if let Ok(db) = self.storage.get_database(&entry.database) {
                        if let Ok(coll) = db.system_collection(&entry.collection) {
                            if let Err(e) = coll.apply_index_drop(index_ref.kind, &index_ref.name) {
                                warn!(
                                    "apply_entry: failed to drop index '{}' on {}.{}: {}",
                                    index_ref.name, entry.database, entry.collection, e
                                );
                            }
                        }
                    }
                }
            }
            Operation::ColumnarInsert => {
                if let Some(ref data) = entry.document_data {
                    // Create database if it doesn't exist
                    if self.storage.get_database(&entry.database).is_err() {
                        let _ = self.storage.create_database(entry.database.clone());
                    }

                    let db = self.storage.get_database(&entry.database).map_err(|e| {
                        TransportError::IoError(std::io::Error::other(format!(
                            "apply_entry: database '{}' unavailable for columnar insert: {}",
                            entry.database, e
                        )))
                    })?;
                    match super::columnar::apply_insert(
                        &db,
                        &entry.collection,
                        &entry.document_key,
                        data,
                    ) {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            // A concurrent drop may have removed the collection before this
                            // insert arrived; never stall replication for the rest of the stream.
                            warn!(
                                "apply_entry: skipping columnar insert for missing/dropped {}.{}/{}",
                                entry.database, entry.collection, entry.document_key
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: columnar insert failed for {}.{}/{}: {}",
                                entry.database, entry.collection, entry.document_key, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "columnar insert failed for {}.{}/{}: {}",
                                entry.database, entry.collection, entry.document_key, e
                            ))));
                        }
                    }
                }
            }
            Operation::ColumnarDelete => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    match super::columnar::apply_delete(&db, &entry.collection, &entry.document_key)
                    {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            warn!(
                                "apply_entry: skipping columnar delete for missing/dropped {}.{}/{}",
                                entry.database, entry.collection, entry.document_key
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: columnar delete failed for {}.{}/{}: {}",
                                entry.database, entry.collection, entry.document_key, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "columnar delete failed for {}.{}/{}: {}",
                                entry.database, entry.collection, entry.document_key, e
                            ))));
                        }
                    }
                }
            }
            Operation::ColumnarCreateCollection => {
                // Create database if it doesn't exist
                if self.storage.get_database(&entry.database).is_err() {
                    let _ = self.storage.create_database(entry.database.clone());
                }

                if let Some(data) = entry.document_data.as_ref() {
                    let db = self.storage.get_database(&entry.database).map_err(|e| {
                        TransportError::IoError(std::io::Error::other(format!(
                            "apply_entry: database '{}' unavailable for columnar create: {}",
                            entry.database, e
                        )))
                    })?;
                    if let Err(e) = super::columnar::apply_create(&db, &entry.collection, data) {
                        warn!(
                            "apply_entry: columnar create failed for {}.{}: {}",
                            entry.database, entry.collection, e
                        );
                        return Err(TransportError::IoError(std::io::Error::other(format!(
                            "columnar create failed for {}.{}: {}",
                            entry.database, entry.collection, e
                        ))));
                    }
                }
            }
            Operation::ColumnarDropCollection => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    if let Err(e) = super::columnar::apply_drop(&db, &entry.collection) {
                        warn!(
                            "apply_entry: columnar drop failed for {}.{}: {}",
                            entry.database, entry.collection, e
                        );
                        return Err(TransportError::IoError(std::io::Error::other(format!(
                            "columnar drop failed for {}.{}: {}",
                            entry.database, entry.collection, e
                        ))));
                    }
                }
            }
            Operation::ColumnarCreateIndex | Operation::ColumnarDropIndex => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    let applied = match (&entry.operation, entry.document_data.as_ref()) {
                        (Operation::ColumnarCreateIndex, Some(data)) => {
                            super::columnar::apply_create_index(
                                &db,
                                &entry.collection,
                                &entry.document_key,
                                data,
                            )
                        }
                        (Operation::ColumnarCreateIndex, None) => Ok(()),
                        _ => super::columnar::apply_drop_index(
                            &db,
                            &entry.collection,
                            &entry.document_key,
                        ),
                    };
                    match applied {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            warn!(
                                "apply_entry: skipping columnar index op for missing/dropped {}.{}.{}",
                                entry.database, entry.collection, entry.document_key
                            );
                        }
                        Err(crate::error::DbError::BadRequest(ref msg))
                            if msg.contains("not found") || msg.contains("does not exist") =>
                        {
                            // Permanent replay case (e.g. CreateIndex -> DropIndex -> DropColumn):
                            // never deadlock replication for the rest of the stream.
                            warn!(
                                "apply_entry: skipping permanent columnar index op error for {}.{}.{}: {}",
                                entry.database, entry.collection, entry.document_key, msg
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: columnar index on {}.{}.{} failed: {}",
                                entry.database, entry.collection, entry.document_key, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "columnar index on {}.{}.{} failed: {}",
                                entry.database, entry.collection, entry.document_key, e
                            ))));
                        }
                    }
                }
            }
            Operation::ColumnarTruncate => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    match super::columnar::apply_truncate(&db, &entry.collection) {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            warn!(
                                "apply_entry: skipping columnar truncate for missing/dropped {}.{}",
                                entry.database, entry.collection
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: columnar truncate failed for {}.{}: {}",
                                entry.database, entry.collection, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "columnar truncate failed for {}.{}: {}",
                                entry.database, entry.collection, e
                            ))));
                        }
                    }
                }
            }
            Operation::ColumnarAddColumn
            | Operation::ColumnarDropColumn
            | Operation::ColumnarRenameColumn => {
                if let Ok(db) = self.storage.get_database(&entry.database) {
                    match super::columnar::apply_column_change(
                        &db,
                        &entry.collection,
                        entry.operation,
                        &entry.document_key,
                        entry.document_data.as_deref(),
                    ) {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            warn!(
                                "apply_entry: skipping column '{}' change for missing/dropped {}.{}",
                                entry.document_key, entry.database, entry.collection
                            );
                        }
                        Err(crate::error::DbError::BadRequest(ref msg))
                            if msg.contains("not found")
                                || msg.contains("only column")
                                || msg.contains("already exists") =>
                        {
                            // Permanent schema replay error (e.g. concurrent column drops
                            // leaving only the last column): skip rather than stalling the stream.
                            warn!(
                                "apply_entry: skipping permanent column '{}' change error for {}.{}: {}",
                                entry.document_key, entry.database, entry.collection, msg
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: column '{}' of columnar {}.{} not changed: {}",
                                entry.document_key, entry.database, entry.collection, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "column '{}' of columnar {}.{} not changed: {}",
                                entry.document_key, entry.database, entry.collection, e
                            ))));
                        }
                    }
                }
            }
            Operation::ColumnarSetRetention => {
                if let (Ok(db), Some(data)) = (
                    self.storage.get_database(&entry.database),
                    entry.document_data.as_deref(),
                ) {
                    match super::columnar::apply_set_retention(&db, &entry.collection, data) {
                        Ok(()) => {}
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            warn!(
                                "apply_entry: skipping columnar retention for missing/dropped {}.{}",
                                entry.database, entry.collection
                            );
                        }
                        Err(e) => {
                            warn!(
                                "apply_entry: columnar retention not set for {}.{}: {}",
                                entry.database, entry.collection, e
                            );
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "columnar retention not set for {}.{}: {}",
                                entry.database, entry.collection, e
                            ))));
                        }
                    }
                }
            }
            // Its writes are the entries after it (`apply_in_batches`).
            Operation::TransactionBegin => {}
        }

        // Update origin sequence
        self.state
            .update_origin_sequence(&entry.origin_node, entry.origin_sequence);

        Ok(())
    }

    /// Request full sync from a peer (for new nodes)
    async fn request_full_sync(&self, peer_addr: &str) -> Result<(), TransportError> {
        self.pool.connect(peer_addr).await?;

        let request = SyncMessage::FullSyncRequest {
            from_node: self.local_node_id.clone(),
        };

        self.pool.send(peer_addr, &request).await?;

        // Whether the serving node sends its columnar collections.
        let mut columnar_included = false;
        let mut full_sync_columnar_defs: Vec<(String, String)> = Vec::new();
        let mut view_defs = std::collections::HashMap::<(String, String), serde_json::Value>::new();

        // A refresh is one replacement even when it spans several wire batches.
        // Keep only the current view in memory, and never truncate on disconnect.
        type PendingView = (String, String, serde_json::Value, Vec<serde_json::Value>);
        let mut pending_view: Option<PendingView> = None;

        // Process full sync messages
        loop {
            let msg = self.pool.receive(peer_addr).await?;

            if matches!(
                msg,
                SyncMessage::FullSyncCollection { .. }
                    | SyncMessage::FullSyncDatabase { .. }
                    | SyncMessage::FullSyncComplete { .. }
                    | SyncMessage::FullSyncOrigins { .. }
            ) {
                if let Some((database, name, def, rows)) = pending_view.take() {
                    publish_replica_view(&self.storage, &database, &name, def, rows)
                        .map_err(|e| TransportError::DecodeError(e.to_string()))?;
                }
            }
            match msg {
                SyncMessage::FullSyncStart {
                    total_databases,
                    total_documents,
                    ..
                } => {
                    info!(
                        "Starting full sync: {} databases, {} documents",
                        total_databases, total_documents
                    );
                }
                SyncMessage::FullSyncDatabase { name } => {
                    let _ = self.storage.create_database(name.clone());
                }
                SyncMessage::FullSyncCollection {
                    database,
                    name,
                    collection_type,
                    shard_config,
                } => {
                    if let Ok(db) = self.storage.get_database(&database) {
                        if let Some(def) = view_defs.remove(&(database.clone(), name.clone())) {
                            // Reserve a new name before applying its index definitions.
                            // Existing views keep their rows until the entire stream arrives.
                            if db.system_collection(&name).is_err() {
                                publish_replica_view(
                                    &self.storage,
                                    &database,
                                    &name,
                                    def.clone(),
                                    Vec::new(),
                                )
                                .map_err(|e| TransportError::DecodeError(e.to_string()))?;
                            } else if db
                                .system_collection(&name)
                                .and_then(|c| c.ensure_writable_rows())
                                .is_ok()
                            {
                                return Err(TransportError::DecodeError(format!(
                                    "View name collision: {database}.{name}"
                                )));
                            }
                            pending_view = Some((database.clone(), name.clone(), def, Vec::new()));
                        } else {
                            let _ = db.create_collection(name.clone(), collection_type.clone());
                        }
                        // The `CreateCollection` entries that used to bring
                        // the shard configuration are no longer replayed
                        // below the snapshot.
                        if let (Some(config), Ok(coll)) =
                            (shard_config, db.system_collection(&name))
                        {
                            // The sync protocol (bincode) does not carry
                            // zones: kept from what this node knows, and
                            // brought by the shard tables (card #1130).
                            let zones = coll.get_shard_config().and_then(|c| c.zones);
                            let _ = coll.set_shard_config(
                                &crate::sharding::coordinator::CollectionShardConfig {
                                    num_shards: config.num_shards,
                                    shard_key: config.shard_key,
                                    replication_factor: config.replication_factor,
                                    zones,
                                },
                            );
                        }
                        // The collection may already exist from an earlier sync
                        // with the type unset; make the type stick either way.
                        if let (Some(ref ctype), Ok(coll)) =
                            (collection_type, db.system_collection(&name))
                        {
                            if coll.get_type() != *ctype {
                                let _ = coll.set_type(ctype);
                            }
                        }
                    }
                }
                SyncMessage::FullSyncDocuments {
                    database,
                    collection,
                    data,
                    compressed,
                    doc_count,
                } => {
                    // A shard's documents come from its placement, not a
                    // full sync, even from an older peer that sends them
                    // (card #1130).
                    if self.storage.is_physical_shard(&database, &collection) {
                        let _ = (database, data, compressed, doc_count);
                        continue;
                    }
                    let docs_data = if compressed {
                        super::protocol::decompress_checked(&data)
                            .map_err(TransportError::DecodeError)?
                    } else {
                        data
                    };

                    let docs = super::protocol::decode_documents(&docs_data)
                        .map_err(TransportError::DecodeError)?;

                    if let Some((db, name, _, rows)) = pending_view.as_mut() {
                        if *db == database && *name == collection {
                            rows.extend(docs);
                            continue;
                        }
                    }
                    let keyed: Vec<(String, serde_json::Value)> = docs
                        .into_iter()
                        .filter_map(|doc| {
                            if collection == "_views" && doc["type"] == "materialized" {
                                if let Some(name) = doc["_key"].as_str() {
                                    view_defs.insert((database.clone(), name.to_owned()), doc);
                                }
                                return None;
                            }
                            let key = doc.get("_key").and_then(|k| k.as_str())?.to_string();
                            Some((key, doc))
                        })
                        .collect();
                    if !keyed.is_empty() && !is_node_local(&collection) {
                        if let Ok(db) = self.storage.get_database(&database) {
                            if let Ok(coll) = db.system_collection(&collection) {
                                if let Err(e) = crate::storage::foreign_keys::unchecked(|| {
                                    coll.upsert_replicated(keyed)
                                }) {
                                    warn!(
                                        "Full sync: upsert into {}.{} failed: {}",
                                        database, collection, e
                                    );
                                }
                            }
                        }
                    }
                    debug!(
                        "Synced {} documents to {}.{}",
                        doc_count, database, collection
                    );
                }
                SyncMessage::FullSyncCounters {
                    database,
                    collection,
                    counters,
                } => {
                    if let Ok(coll) = self
                        .storage
                        .get_database(&database)
                        .and_then(|db| db.system_collection(&collection))
                    {
                        super::counters::apply_full_sync(&coll, &counters);
                    }
                }
                SyncMessage::FullSyncValidation {
                    database,
                    collection,
                    rules,
                    schema,
                } => {
                    let Ok(coll) = self
                        .storage
                        .get_database(&database)
                        .and_then(|db| db.system_collection(&collection))
                    else {
                        continue;
                    };
                    if let Err(e) = coll.apply_field_rules(&rules) {
                        warn!(
                            "Full sync: field rules of {}.{} not declared: {}",
                            database, collection, e
                        );
                    }
                    if let Some(schema) = schema {
                        if let Err(e) = coll.apply_schema(Some(&schema)) {
                            warn!(
                                "Full sync: schema of {}.{} not set: {}",
                                database, collection, e
                            );
                        }
                    }
                }
                SyncMessage::FullSyncAutoIndex {
                    database,
                    collection,
                    enabled,
                } => {
                    self.storage
                        .get_database(&database)
                        .and_then(|db| db.system_collection(&collection))
                        .and_then(|c| c.set_auto_index_override(enabled))
                        .map_err(|e| TransportError::DecodeError(e.to_string()))?;
                }
                SyncMessage::FullSyncVersioning {
                    database,
                    collection,
                    tags,
                } => {
                    if let Ok(coll) = self
                        .storage
                        .get_database(&database)
                        .and_then(|db| db.system_collection(&collection))
                    {
                        if let Err(e) = coll.enable_versioning() {
                            warn!(
                                "Full sync: versioning of {}.{} not enabled: {}",
                                database, collection, e
                            );
                        }
                        for (name, micros) in tags {
                            let _ = coll.create_version_tag(&name, Some(micros));
                        }
                    }
                }
                SyncMessage::FullSyncDefinitions {
                    database,
                    collection,
                    indexes,
                    foreign_keys,
                } => {
                    let Ok(coll) = self
                        .storage
                        .get_database(&database)
                        .and_then(|db| db.system_collection(&collection))
                    else {
                        continue;
                    };
                    for spec in &indexes {
                        match serde_json::from_slice::<crate::storage::IndexSpec>(spec) {
                            Ok(spec) => {
                                if let Err(e) = coll.apply_index_spec(&spec) {
                                    warn!(
                                        "Full sync: index '{}' on {}.{} not created: {}",
                                        spec.name(),
                                        database,
                                        collection,
                                        e
                                    );
                                }
                            }
                            Err(e) => warn!("Full sync: unreadable index definition: {}", e),
                        }
                    }
                    for key in &foreign_keys {
                        match serde_json::from_slice::<crate::storage::foreign_keys::ForeignKey>(
                            key,
                        ) {
                            Ok(key) => {
                                if let Err(e) = coll.apply_foreign_key(&key) {
                                    warn!(
                                        "Full sync: foreign key '{}' on {}.{} not declared: {}",
                                        key.name, database, collection, e
                                    );
                                }
                            }
                            Err(e) => warn!("Full sync: unreadable foreign key: {}", e),
                        }
                    }
                }
                SyncMessage::FullSyncColumnarIncluded => columnar_included = true,
                SyncMessage::FullSyncColumnar {
                    database,
                    collection,
                    part,
                } => {
                    let is_def = matches!(part, super::protocol::ColumnarPart::Definition(_));
                    let db = self.storage.get_database(&database).map_err(|e| {
                        TransportError::IoError(std::io::Error::other(format!(
                            "Full sync: database '{}' unavailable for columnar {}: {}",
                            database, collection, e
                        )))
                    })?;
                    if let Err(e) = super::columnar::apply_full_sync_part(&db, &collection, part) {
                        warn!(
                            "Full sync: columnar collection {}.{}: {}",
                            database, collection, e
                        );
                        return Err(TransportError::IoError(std::io::Error::other(format!(
                            "Full sync: columnar collection {}.{}: {}",
                            database, collection, e
                        ))));
                    }
                    if is_def {
                        full_sync_columnar_defs.push((database, collection));
                    }
                }
                SyncMessage::FullSyncOrigins { origins } => {
                    // Only clear `recovering` once every columnar part in the
                    // full sync has been received and applied.
                    for (database, collection) in full_sync_columnar_defs.drain(..) {
                        if let Ok(db) = self.storage.get_database(&database) {
                            let col = crate::storage::columnar::ColumnarCollection::load(
                                collection.clone(),
                                &db.name,
                                db.db_arc(),
                            )
                            .map_err(|e| {
                                TransportError::IoError(std::io::Error::other(format!(
                                    "Full sync: load columnar {}.{}: {}",
                                    database, collection, e
                                )))
                            })?;
                            col.set_recovering(false).map_err(|e| {
                                TransportError::IoError(std::io::Error::other(format!(
                                    "Full sync: clear recovering on {}.{}: {}",
                                    database, collection, e
                                )))
                            })?;
                        }
                    }
                    for (origin, seq) in &origins {
                        self.state.raise_snapshot_floor(origin, *seq);
                        if columnar_included {
                            self.state.raise_columnar_floor(origin, *seq);
                        }
                    }
                    self.state.persist();
                }
                SyncMessage::FullSyncComplete { final_sequence } => {
                    if !view_defs.is_empty() {
                        return Err(TransportError::DecodeError(
                            "Missing materialized view backing in snapshot".into(),
                        ));
                    }
                    info!("Full sync complete, final sequence: {}", final_sequence);
                    break;
                }
                _ => {
                    warn!("Unexpected message during full sync");
                }
            }
        }

        Ok(())
    }

    /// Periodic prune of the sync log up to the highest sequence safely
    /// confirmed-received by every known peer.
    ///
    /// Decision rules:
    /// - If peers exist but none have ever pulled from us, we cannot know
    ///   what they need — do nothing (defensive).
    /// - If peers exist and have pulled, prune up to `min(sent_sequences)`,
    ///   capped at `current_sequence - retain_buffer`.
    /// - If no peers are configured at all, the log is dead weight — prune
    ///   everything older than `current_sequence - retain_buffer`.
    fn prune_sync_log(&self) {
        let current = self.sync_log.current_sequence();
        let retain = self.config.prune_retain_buffer;
        let upper_bound = current.saturating_sub(retain);
        if upper_bound == 0 {
            return;
        }

        let configured_peers = self.state.get_peers();
        let safe_seq = match self.state.min_sent_sequence() {
            Some(min_sent) => min_sent.min(upper_bound),
            None if configured_peers.is_empty() => upper_bound,
            None => {
                debug!("prune_sync_log: peers configured but none have pulled yet; skipping");
                return;
            }
        };

        // A peer that is permanently offline pins `min_sent_sequence` and the
        // log grows without bound until the disk fills. Pruning past an
        // unacked peer would silently lose its data, so don't — but make the
        // situation loud so an operator removes the dead peer (or runs the
        // manual prune endpoint) before the disk fills.
        const LAG_WARN_THRESHOLD: u64 = 1_000_000;
        let lag = upper_bound.saturating_sub(safe_seq);
        if lag > LAG_WARN_THRESHOLD {
            warn!(
                "Sync log retains {} unpruned entries because at least one peer \
                 has not acknowledged past sequence {} (head {}). If that peer is \
                 permanently gone, remove it from the cluster or prune manually — \
                 the log will otherwise grow until the disk fills.",
                lag, safe_seq, current
            );
        }

        // prune_before(N) deletes entries with sequence < N. We want to KEEP
        // up to and including safe_seq, so we pass safe_seq + 1.
        let mut before = safe_seq.saturating_add(1);
        // Entries kept by age, for a point-in-time restore: nothing younger
        // than that is pruned, whatever the peers have received.
        let keep = super::log::keep_secs();
        if keep > 0 {
            let now = chrono::Utc::now().timestamp_millis() as u64;
            let oldest_kept = now.saturating_sub(keep.saturating_mul(1000));
            before = before.min(self.sync_log.first_sequence_since(oldest_kept));
        }
        match self.sync_log.prune_before(before) {
            Ok(0) => {}
            Ok(n) => {
                info!(
                    "Sync log auto-prune: removed {} entries (kept >= seq {})",
                    n, before
                );
            }
            Err(e) => {
                warn!("Sync log auto-prune failed: {}", e);
            }
        }
    }

    /// Spawn the heartbeat sender (audit A7).
    ///
    /// Each peer gets its heartbeat on a dedicated connection, concurrently
    /// and bounded, so neither a sync round trip nor one unreachable peer can
    /// delay the others past the dead-node timeout.
    fn spawn_heartbeat_task(&mut self) -> tokio::task::JoinHandle<()> {
        let pool = self.pool.clone();
        let state = self.state.clone();
        let storage = self.storage.clone();
        let node_id = self.local_node_id.clone();
        let period = self.config.heartbeat_interval;
        let mut system = std::mem::replace(&mut self.system, sysinfo::System::new());

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let per_peer = period.max(Duration::from_secs(5));
            loop {
                ticker.tick().await;
                let peers = state.get_peers();
                if peers.is_empty() {
                    continue;
                }

                let stats = collect_local_stats(&mut system, &storage);
                let heartbeat = SyncMessage::Heartbeat {
                    node_id: node_id.clone(),
                    sequence: state.current_sequence(),
                    stats,
                };

                let sends = peers.iter().map(|peer| {
                    let pool = &pool;
                    let heartbeat = &heartbeat;
                    async move {
                        match tokio::time::timeout(
                            per_peer,
                            pool.send_heartbeat(&peer.sync_address, heartbeat),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                debug!("Failed to send heartbeat to {}: {}", peer.node_id, e)
                            }
                            Err(_) => {
                                debug!("Heartbeat to {} timed out", peer.node_id);
                                // A frame may be half written; start clean.
                                pool.drop_heartbeat_connection(&peer.sync_address).await;
                            }
                        }
                    }
                });
                futures::future::join_all(sends).await;
            }
        })
    }

    /// Check for dead nodes and remove them
    async fn check_dead_nodes(&self) {
        let dead = self.state.dead_nodes(self.config.dead_node_timeout);

        if dead.is_empty() {
            return;
        }

        for node_id in &dead {
            warn!("Node {} is dead, removing from cluster", node_id);
            // Its sync peer stays: a node taken for dead may only have been
            // paused, or be the one that was (its own clock jumped and it
            // takes everyone else for dead). Pulled again once it answers;
            // removing it cut replication both ways for good
            // (`faults cluster`, writer-freeze). The remove-node API still
            // removes it.

            // Also update cluster manager if present
            if let Some(ref mgr) = self.cluster_manager {
                mgr.state().remove_member(node_id);
            }
        }

        if !self.state.get_peers().is_empty() {
            self.state.persist();
        }

        // The writer node promotes and replaces the copies the dead node
        // held (card #1093); every other node does nothing on its own.
        if let Some(ref coordinator) = self.shard_coordinator {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator.placement_tick().await;
            });
        }
    }

    /// Serve a full sync to a peer.
    ///
    /// Audit P8: each collection is read in fixed-size pages on the blocking
    /// pool and every batch is written as soon as it is full. The old code
    /// scanned a whole collection into memory first, so on a large one the
    /// requester's 30 s read timeout expired before the first batch and the
    /// retry repeated the scan. Audit A6: batches are bounded by encoded
    /// bytes, and each write goes through the size-checked framing.
    async fn serve_full_sync<W>(
        stream: &mut W,
        storage: &StorageEngine,
        sync_log: &super::log::SyncLog,
        state: &SyncState,
        target_node: Option<&str>,
    ) -> Result<(), TransportError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use super::transport::ConnectionPool;

        // Before any document is read: what is written from here on may or
        // may not be in the documents sent, so the requester has to replay
        // it, and replaying a write the documents already hold is harmless.
        let mut origins = state.origin_sequences();
        origins.retain(|(origin, _)| origin != sync_log.node_id());
        origins.push((sync_log.node_id().to_string(), sync_log.own_sequence()));

        // Enumerate databases and collections
        let databases = storage.list_databases();
        let mut total_collections = 0u32;
        let mut total_documents = 0u64;

        for db_name in &databases {
            if let Ok(db) = storage.get_database(db_name) {
                let colls = db.list_collections();
                total_collections += colls.len() as u32;
                for coll_name in &colls {
                    if let Ok(coll) = db.system_collection(coll_name) {
                        total_documents += coll.count() as u64;
                    }
                }
            }
        }

        let start = SyncMessage::FullSyncStart {
            total_databases: databases.len() as u32,
            total_collections,
            total_documents,
        };
        ConnectionPool::write_message(stream, &start).await?;
        ConnectionPool::write_message(stream, &SyncMessage::FullSyncColumnarIncluded).await?;

        for db_name in &databases {
            let db_msg = SyncMessage::FullSyncDatabase {
                name: db_name.clone(),
            };
            ConnectionPool::write_message(stream, &db_msg).await?;

            let Ok(db) = storage.get_database(db_name) else {
                continue;
            };
            let mut names = db.list_collections();
            // The receiver needs a definition before it can create its local backing.
            names.sort_by_key(|name| name != "_views");
            for coll_name in names {
                // Carry the collection's real type and shard config;
                // recreating everything as an untyped document collection
                // silently downgraded blob and timeseries collections on the
                // receiver.
                let (collection_type, shard_config) = match db.system_collection(&coll_name) {
                    Ok(c) => (
                        Some(c.get_type().to_string()),
                        c.get_shard_config().map(|cfg| ShardConfig {
                            num_shards: cfg.num_shards,
                            shard_key: cfg.shard_key.clone(),
                            replication_factor: cfg.replication_factor,
                        }),
                    ),
                    Err(_) => (None, None),
                };
                // Do not send a physical columnar shard to a node that does not
                // hold it in the logical collection's placement table: it would
                // become a stale orphan copy because future shard writes only
                // go to assigned holders.
                if let (Some(target), Some(columnar)) =
                    (target_node, coll_name.strip_prefix("_columnar_"))
                {
                    if let Some((logical_name, shard_id)) =
                        crate::sharding::columnar::parse_physical_shard(columnar)
                    {
                        if let Ok(logical) = crate::storage::columnar::ColumnarCollection::load(
                            logical_name.to_string(),
                            db_name,
                            db.db_arc(),
                        ) {
                            if let Some(sharding) = logical.sharding() {
                                let is_holder =
                                    sharding.assignments.get(&shard_id).is_some_and(|a| {
                                        a.primary_node == target
                                            || a.replica_nodes.iter().any(|r| r == target)
                                    });
                                if !is_holder {
                                    continue;
                                }
                            }
                        }
                    }
                    if crate::storage::columnar::ColumnarCollection::load(
                        columnar.to_string(),
                        db_name,
                        db.db_arc(),
                    )
                    .is_ok_and(|c| c.is_recovering())
                    {
                        warn!(
                            "Full sync: aborting because columnar collection {}.{} is recovering",
                            db_name, columnar
                        );
                        return Err(TransportError::IoError(std::io::Error::other(format!(
                            "Full sync: columnar collection {}.{} is recovering",
                            db_name, columnar
                        ))));
                    }
                }
                let coll_msg = SyncMessage::FullSyncCollection {
                    database: db_name.clone(),
                    name: coll_name.clone(),
                    shard_config,
                    collection_type,
                };
                ConnectionPool::write_message(stream, &coll_msg).await?;

                if is_node_local(&coll_name) {
                    continue;
                }
                // The collection behind a columnar one holds no document:
                // its rows are sent as such.
                if let Some(columnar) = coll_name.strip_prefix("_columnar_") {
                    let col = match crate::storage::columnar::ColumnarCollection::load(
                        columnar.to_string(),
                        db_name,
                        db.db_arc(),
                    ) {
                        Ok(c) => c,
                        Err(crate::error::DbError::CollectionNotFound(_)) => {
                            // Leftover backing collection from a create that crashed
                            // before writing metadata; skip it rather than poisoning full sync.
                            warn!(
                                "Full sync: skipping backing collection {}.{} with no metadata",
                                db_name, coll_name
                            );
                            continue;
                        }
                        Err(e) => {
                            return Err(TransportError::IoError(std::io::Error::other(format!(
                                "Full sync: failed to load columnar collection {}.{}: {}",
                                db_name, columnar, e
                            ))));
                        }
                    };
                    stream_columnar_collection(stream, db_name, columnar, &col).await?;
                    continue;
                }
                if let Ok(coll) = db.system_collection(&coll_name) {
                    let indexes: Vec<Vec<u8>> = coll
                        .index_specs()
                        .iter()
                        .filter_map(|spec| serde_json::to_vec(spec).ok())
                        .collect();
                    let foreign_keys: Vec<Vec<u8>> = coll
                        .foreign_keys()
                        .iter()
                        .filter_map(|key| serde_json::to_vec(key).ok())
                        .collect();
                    if !indexes.is_empty() || !foreign_keys.is_empty() {
                        let definitions = SyncMessage::FullSyncDefinitions {
                            database: db_name.clone(),
                            collection: coll_name.clone(),
                            indexes,
                            foreign_keys,
                        };
                        ConnectionPool::write_message(stream, &definitions).await?;
                    }
                    let rules = coll.field_rules();
                    let schema = coll
                        .get_json_schema()
                        .and_then(|schema| serde_json::to_vec(&schema).ok());
                    if !rules.is_empty() || schema.is_some() {
                        let message = SyncMessage::FullSyncValidation {
                            database: db_name.clone(),
                            collection: coll_name.clone(),
                            rules: serde_json::to_vec(rules.as_ref())
                                .unwrap_or_else(|_| b"[]".to_vec()),
                            schema,
                        };
                        ConnectionPool::write_message(stream, &message).await?;
                    }
                    ConnectionPool::write_message(
                        stream,
                        &SyncMessage::FullSyncAutoIndex {
                            database: db_name.clone(),
                            collection: coll_name.clone(),
                            enabled: coll.auto_index_override(),
                        },
                    )
                    .await?;
                    if coll.is_versioned() {
                        let message = SyncMessage::FullSyncVersioning {
                            database: db_name.clone(),
                            collection: coll_name.clone(),
                            tags: coll.version_tags(),
                        };
                        ConnectionPool::write_message(stream, &message).await?;
                    }
                    let counters = super::counters::full_sync_records(&coll);
                    if !counters.is_empty() {
                        let message = SyncMessage::FullSyncCounters {
                            database: db_name.clone(),
                            collection: coll_name.clone(),
                            counters,
                        };
                        ConnectionPool::write_message(stream, &message).await?;
                    }
                    // A shard's documents go to the nodes that hold it, by
                    // the placement's copy (`/_api/cluster/shard-copy`),
                    // never to every node: a zoned shard would land outside
                    // its zone (card #1130).
                    if !db.is_physical_shard(&coll_name) {
                        stream_collection_documents(stream, db_name, &coll_name, coll, &db).await?;
                    }
                }
            }
        }

        ConnectionPool::write_message(stream, &SyncMessage::FullSyncOrigins { origins }).await?;
        let complete = SyncMessage::FullSyncComplete {
            final_sequence: sync_log.current_sequence(),
        };
        ConnectionPool::write_message(stream, &complete).await
    }

    /// Handle incoming connection
    pub async fn handle_connection(
        mut stream: super::transport::SyncStream,
        _addr: String,
        _pool: Arc<ConnectionPool>,
        state: Arc<SyncState>,
        storage: Arc<StorageEngine>,
        sync_log: Arc<super::log::SyncLog>,
        cluster_manager: Option<Arc<crate::cluster::manager::ClusterManager>>,
    ) -> Result<(), TransportError> {
        use crate::cluster::HybridLogicalClock;
        // An authenticated peer is here to read the log (or to full-sync,
        // which is followed by incremental pulls): it must be written from
        // now on, before anything is served. See `SyncLog::defer_until_needed`.
        sync_log.activate("peer sync connection");
        let hlc = HybridLogicalClock::now(sync_log.node_id());

        loop {
            // Read message header. Waiting for the FIRST byte may block
            // indefinitely (persistent connections legitimately idle between
            // messages), but once a message has started, the rest of the
            // header and the payload must arrive promptly — otherwise a peer
            // sending one byte and stalling holds the connection forever
            // (slowloris on the replication port).
            let mut header = [0u8; 5];
            if tokio::io::AsyncReadExt::read_exact(&mut stream, &mut header[..1])
                .await
                .is_err()
            {
                break;
            }
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut header[1..]),
            )
            .await
            {
                Ok(Ok(_)) => {}
                _ => break,
            }

            let compressed = header[0] == 1;
            let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);

            if len > super::transport::MAX_MESSAGE_SIZE {
                break;
            }

            let mut data = vec![0u8; len as usize];
            match tokio::time::timeout(
                std::time::Duration::from_secs(60),
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut data),
            )
            .await
            {
                Ok(Ok(_)) => {}
                _ => break,
            }

            let payload = if compressed {
                match super::protocol::decompress_checked(&data) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!("Decompression rejected: {}, closing connection", e);
                        break;
                    }
                }
            } else {
                data
            };

            let msg: SyncMessage = match bincode::deserialize(&payload) {
                Ok(m) => m,
                Err(_) => break,
            };

            // Handle message
            match msg {
                SyncMessage::Heartbeat {
                    node_id,
                    sequence,
                    stats,
                } => {
                    // Update sync state heartbeat
                    state.update_heartbeat(&node_id, stats);

                    // Also update cluster state heartbeat so admin UI shows nodes as connected
                    if let Some(ref cm) = cluster_manager {
                        cm.state().update_heartbeat(&node_id, sequence, None);
                    }
                }
                SyncMessage::IncrementalSyncRequest {
                    from_node,
                    after_sequence,
                    max_batch_bytes,
                } => {
                    // Record what this peer has confirmed receipt of: by asking
                    // for entries strictly after `after_sequence`, they prove
                    // they already hold every entry with sequence <= that
                    // value. This is the high-watermark used by prune logic.
                    if !from_node.is_empty() {
                        state.update_sent_sequence(&from_node, after_sequence);
                        // An authenticated request proves liveness as well as a
                        // heartbeat does (audit A7).
                        state.touch_heartbeat(&from_node);
                    }

                    // Audit A6: size the batch by encoded bytes, not by entry
                    // count. The requester's budget is honoured but capped so a
                    // batch always fits a frame.
                    let budget = (max_batch_bytes as usize).clamp(64 * 1024, BATCH_BYTE_BUDGET);
                    let limit = (budget / 1024).max(100);
                    let mut log_entries = sync_log.get_entries_after(after_sequence, limit);
                    complete_last_transaction(&sync_log, &mut log_entries);
                    let current_seq = sync_log.current_sequence();

                    debug!(
                        "IncrementalSyncRequest: from={} after_seq={}, current_seq={}, found {} entries",
                        from_node,
                        after_sequence,
                        current_seq,
                        log_entries.len()
                    );

                    let mut entries: Vec<SyncEntry> = Vec::new();
                    let mut batch_bytes = 0usize;
                    let mut oversized: Option<SyncEntry> = None;
                    let size_of = |entry: &SyncEntry| {
                        bincode::serialized_size(entry)
                            .map(|n| n as usize)
                            .unwrap_or(usize::MAX)
                    };
                    let mut at = 0;
                    while at < log_entries.len() {
                        let log_entry = &log_entries[at];
                        // A transaction's writes travel in one batch, which
                        // may then pass the requester's budget (never a
                        // frame's): the requester applies them as one write
                        // (card #1076). Cut short, or too large for a frame,
                        // they go one by one as any other entries.
                        if let Some(n) = super::protocol::transaction_writes(
                            log_entry.operation,
                            log_entry.data.as_deref(),
                        ) {
                            let end = at + 1 + n;
                            if end <= log_entries.len() {
                                let group: Vec<SyncEntry> = log_entries[at..end]
                                    .iter()
                                    .map(|e| e.to_sync_entry(&hlc))
                                    .collect();
                                let group_bytes = group
                                    .iter()
                                    .map(size_of)
                                    .fold(0usize, usize::saturating_add);
                                if group_bytes <= BATCH_BYTE_BUDGET {
                                    if !entries.is_empty() && batch_bytes + group_bytes > budget {
                                        break;
                                    }
                                    batch_bytes += group_bytes;
                                    entries.extend(group);
                                    at = end;
                                    continue;
                                }
                            }
                        }
                        let entry = log_entry.to_sync_entry(&hlc);
                        let size = size_of(&entry);
                        if size > BATCH_BYTE_BUDGET {
                            // Cannot share a frame with anything. Ship it on
                            // its own, in parts, once it is first in line.
                            if entries.is_empty() {
                                oversized = Some(entry);
                            }
                            break;
                        }
                        if !entries.is_empty() && batch_bytes + size > budget {
                            break;
                        }
                        batch_bytes += size;
                        entries.push(entry);
                        at += 1;
                    }

                    let result = match oversized {
                        Some(entry) => send_entry_in_parts(&mut stream, &entry, current_seq).await,
                        None => {
                            let has_more = !entries.is_empty()
                                && entries.last().map(|e| e.sequence).unwrap_or(0) < current_seq;

                            let response = SyncMessage::SyncBatch {
                                entries,
                                has_more,
                                current_sequence: current_seq,
                                compressed: false,
                            };

                            // Use proper message framing that the client expects
                            super::transport::ConnectionPool::write_message(&mut stream, &response)
                                .await
                        }
                    };
                    if let Err(e) = result {
                        warn!("Failed to send SyncBatch response: {}", e);
                        break;
                    }
                }
                SyncMessage::FullSyncRequest { from_node } => {
                    info!("Full sync request from {}", from_node);
                    if let Err(e) = Self::serve_full_sync(
                        &mut stream,
                        &storage,
                        &sync_log,
                        &state,
                        Some(&from_node),
                    )
                    .await
                    {
                        warn!("Full sync to {} aborted: {}", from_node, e);
                        break;
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }
}

/// Send one replication entry too large for a batch as `SyncEntryPart`s
/// (audit A6). An entry beyond [`MAX_REASSEMBLED_ENTRY_BYTES`] is not sent;
/// a `total_parts == 0` marker tells the requester to log it and move on,
/// which is loud on both nodes rather than wedging replication forever.
async fn send_entry_in_parts<W>(
    stream: &mut W,
    entry: &SyncEntry,
    current_sequence: u64,
) -> Result<(), TransportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use super::transport::ConnectionPool;

    let bytes =
        bincode::serialize(entry).map_err(|e| TransportError::EncodeError(e.to_string()))?;
    if bytes.len() > MAX_REASSEMBLED_ENTRY_BYTES {
        error!(
            "Replication entry {} ({}.{} key {}) is {} bytes, above the {} byte limit; \
             peers will not receive this write",
            entry.sequence,
            entry.database,
            entry.collection,
            entry.document_key,
            bytes.len(),
            MAX_REASSEMBLED_ENTRY_BYTES
        );
        let marker = SyncMessage::SyncEntryPart {
            sequence: entry.sequence,
            part: 0,
            total_parts: 0,
            current_sequence,
            data: Vec::new(),
        };
        return ConnectionPool::write_message(stream, &marker).await;
    }

    let total_parts = bytes.len().div_ceil(ENTRY_PART_BYTES) as u32;
    for (i, chunk) in bytes.chunks(ENTRY_PART_BYTES).enumerate() {
        let part = SyncMessage::SyncEntryPart {
            sequence: entry.sequence,
            part: i as u32,
            total_parts,
            current_sequence,
            data: chunk.to_vec(),
        };
        ConnectionPool::write_message(stream, &part).await?;
    }
    info!(
        "Sent replication entry {} ({} bytes) in {} parts",
        entry.sequence,
        bytes.len(),
        total_parts
    );
    Ok(())
}

/// Collections that stay on the node that wrote them.
///
/// Replication is server-side work between peers that proved the cluster
/// keyfile, so it reads and writes through `system_collection` and carries
/// the credential tier — `_admins`, `_api_keys`, `_roles`, `_user_roles` —
/// which is what gives a joining node the admin account and keeps logins and
/// API keys the same on every node. `_env` is the exception: it holds
/// per-deployment settings and secrets (LLM endpoints, API tokens) that one
/// node's operator sets for that node.
pub(crate) fn apply_view(storage: &StorageEngine, entry: &SyncEntry) -> crate::error::DbResult<()> {
    use crate::error::DbError;
    let database = &entry.database;
    let name = &entry.collection;
    if entry.operation != Operation::DropView {
        let (def, rows) = serde_json::from_slice(
            entry
                .document_data
                .as_deref()
                .ok_or_else(|| DbError::ConflictError("Missing view definition".into()))?,
        )?;
        return publish_replica_view(storage, database, name, def, rows);
    }
    change_replica_view(storage, database, name, &entry.document_key, None)
}

fn publish_replica_view(
    storage: &StorageEngine,
    database: &str,
    name: &str,
    def: serde_json::Value,
    rows: Vec<serde_json::Value>,
) -> crate::error::DbResult<()> {
    change_replica_view(storage, database, name, "", Some((def, rows)))
}

fn change_replica_view(
    storage: &StorageEngine,
    database: &str,
    name: &str,
    drop_token: &str,
    publication: Option<(serde_json::Value, Vec<serde_json::Value>)>,
) -> crate::error::DbResult<()> {
    use crate::error::DbError;
    use serde_json::Value;
    let db = storage.get_database(database)?;
    let full = format!("{database}:{name}");
    let conflict = || DbError::ConflictError(format!("View identity mismatch for {full}"));
    let token = |row: &Value| {
        row.get("view_id")
            .or_else(|| row.get("created_at"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let existing = match db.system_collection("_views").and_then(|v| v.get(name)) {
        Ok(row) => Some(row.to_value()),
        Err(DbError::CollectionNotFound(_) | DbError::DocumentNotFound(_)) => None,
        Err(e) => return Err(e),
    };
    if let Some((def, rows)) = publication {
        if def["type"] != "materialized"
            || def["_key"].as_str() != Some(name)
            || token(&def).is_none()
        {
            return Err(conflict());
        }
        if let Some(old) = existing {
            let target = db.system_collection(name)?;
            if token(&old) != token(&def)
                || old["backing_id"].as_u64() != Some(target.backing_id()?)
            {
                return Err(conflict());
            }
            target.replace_view_rows(rows)?;
        } else {
            if db.system_collection("_views").is_err() {
                db.create_collection("_views".into(), None)?;
            }
            storage.create_materialized_view(&full, rows, def)?;
        }
    } else if let Some(row) = existing {
        if row["type"] != "materialized" || token(&row).as_deref() != Some(drop_token) {
            return Ok(());
        }
        let id = row["backing_id"].as_u64().ok_or_else(conflict)?;
        db.delete_collection_if_current(name, Some(id))?;
    }
    crate::storage::query_cache::invalidate_collection(database, name);
    crate::storage::query_cache::invalidate_collection(database, "_views");
    Ok(())
}

fn is_node_local(collection: &str) -> bool {
    collection == "_env"
}

/// The most writes of one transaction a pull reads past its limit to send
/// them together; a larger one goes in several batches, one by one.
const MAX_TRANSACTION_WRITES: usize = 100_000;

/// When the last entries read for a pull are a transaction cut short by the
/// read's limit, read the rest of it: its writes go in one batch.
fn complete_last_transaction(log: &super::log::SyncLog, entries: &mut Vec<super::log::LogEntry>) {
    let Some(at) = entries
        .iter()
        .rposition(|e| e.operation == Operation::TransactionBegin)
    else {
        return;
    };
    let Some(n) =
        super::protocol::transaction_writes(entries[at].operation, entries[at].data.as_deref())
    else {
        return;
    };
    let missing = (at + 1 + n).saturating_sub(entries.len());
    if missing == 0 || n > MAX_TRANSACTION_WRITES {
        return;
    }
    let last = entries.last().map(|e| e.sequence).unwrap_or(0);
    entries.extend(log.get_entries_after(last, missing));
}

/// Send a columnar collection: its definition, its rows in byte-bounded
/// batches, then its indexes. One that cannot be read aborts the full sync
/// so `FullSyncOrigins` never advances past an incomplete snapshot.
async fn stream_columnar_collection<W>(
    stream: &mut W,
    db_name: &str,
    name: &str,
    col: &crate::storage::columnar::ColumnarCollection,
) -> Result<(), TransportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use super::protocol::ColumnarPart;
    use super::transport::ConnectionPool;

    let message = |part| SyncMessage::FullSyncColumnar {
        database: db_name.to_string(),
        collection: name.to_string(),
        part,
    };
    let unreadable = |e: crate::error::DbError| {
        error!(
            "Full sync: columnar collection {}.{} was NOT sent: {}",
            db_name, name, e
        );
    };
    let (definition, mut batches, indexes) = match (
        super::columnar::full_sync_definition(col),
        super::columnar::RowBatches::of(col),
        super::columnar::full_sync_indexes(col),
    ) {
        (Ok(definition), Ok(batches), Ok(indexes)) => (definition, batches, indexes),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => {
            unreadable(e);
            return Err(TransportError::IoError(std::io::Error::other(format!(
                "Full sync: failed to read columnar collection {}.{}",
                db_name, name
            ))));
        }
    };
    if col.is_recovering() {
        warn!(
            "Full sync: aborting because columnar collection {}.{} is recovering",
            db_name, name
        );
        return Err(TransportError::IoError(std::io::Error::other(format!(
            "Full sync: columnar collection {}.{} is recovering",
            db_name, name
        ))));
    }
    ConnectionPool::write_message(stream, &message(ColumnarPart::Definition(definition))).await?;
    loop {
        let (data, row_count) = match batches.next_batch(BATCH_BYTE_BUDGET) {
            Ok(Some(batch)) => batch,
            Ok(None) => break,
            Err(e) => {
                unreadable(e);
                return Err(TransportError::IoError(std::io::Error::other(format!(
                    "Full sync: failed to read batch of columnar collection {}.{}",
                    db_name, name
                ))));
            }
        };
        let compressed = data.len() > 10 * 1024;
        let data = if compressed {
            lz4_flex::compress_prepend_size(&data)
        } else {
            data
        };
        let rows = ColumnarPart::Rows {
            data,
            compressed,
            row_count,
        };
        ConnectionPool::write_message(stream, &message(rows)).await?;
    }
    if !indexes.is_empty() {
        ConnectionPool::write_message(stream, &message(ColumnarPart::Indexes(indexes))).await?;
    }
    Ok(())
}

/// Stream one collection's documents as byte-bounded `FullSyncDocuments`.
async fn stream_collection_documents<W>(
    stream: &mut W,
    db_name: &str,
    coll_name: &str,
    coll: crate::storage::collection::Collection,
    database: &crate::storage::Database,
) -> Result<(), TransportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use super::protocol::DocumentBatchEncoder;
    use crate::sharding::scan::{scan_page_blocking, ScanCursor};

    let mut batch = DocumentBatchEncoder::new();
    let mut cursor = ScanCursor::start();
    loop {
        let (docs, next) = scan_page_blocking(coll.clone(), cursor, FULL_SYNC_PAGE_SIZE)
            .await
            .map_err(TransportError::EncodeError)?;

        for doc in docs {
            // Not `unwrap_or_default()`: that turned an encoding failure into
            // an empty batch, so a sync reported success having sent nothing.
            let row = doc.to_value();
            if coll_name == "_views" && row["type"] == "materialized" {
                let owner = row["_key"]
                    .as_str()
                    .and_then(|name| database.system_collection(name).ok())
                    .and_then(|coll| coll.backing_id().ok());
                if owner.is_none() || owner != row["backing_id"].as_u64() {
                    return Err(TransportError::EncodeError(
                        "Stale materialized view backing".into(),
                    ));
                }
            }
            let json = DocumentBatchEncoder::encode_one(&row)
                .map_err(|e| TransportError::EncodeError(format!("full sync aborted: {e}")))?;

            // The receiver refuses to decompress more than this, so such a
            // document can never be delivered by full sync.
            if json.len() + 2 > super::protocol::MAX_DECOMPRESSED_SIZE {
                skip_oversized_full_sync_doc(db_name, coll_name, &doc.key, json.len());
                continue;
            }

            if !batch.is_empty() && batch.encoded_len() + json.len() + 1 > BATCH_BYTE_BUDGET {
                send_document_batch(stream, db_name, coll_name, std::mem::take(&mut batch)).await?;
            }

            if json.len() + 2 > BATCH_BYTE_BUDGET {
                // Alone it may still fit once compressed; `write_message`
                // checks the size before writing a byte, so a refusal leaves
                // the stream intact.
                let mut single = DocumentBatchEncoder::new();
                single.push_encoded(&json);
                match send_document_batch(stream, db_name, coll_name, single).await {
                    Ok(()) => {}
                    Err(TransportError::MessageTooLarge(_)) => {
                        skip_oversized_full_sync_doc(db_name, coll_name, &doc.key, json.len());
                    }
                    Err(e) => return Err(e),
                }
                continue;
            }

            batch.push_encoded(&json);
        }

        match next {
            Some(c) => cursor = c,
            None => break,
        }
    }

    if !batch.is_empty() {
        send_document_batch(stream, db_name, coll_name, batch).await?;
    }
    Ok(())
}

fn skip_oversized_full_sync_doc(db_name: &str, coll_name: &str, key: &str, len: usize) {
    error!(
        "Full sync: document {}.{}/{} is {} bytes and cannot fit a sync frame; \
         it was NOT sent to the requesting node",
        db_name, coll_name, key, len
    );
}

async fn send_document_batch<W>(
    stream: &mut W,
    db_name: &str,
    coll_name: &str,
    batch: super::protocol::DocumentBatchEncoder,
) -> Result<(), TransportError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let doc_count = batch.count();
    let data = batch.finish();
    let compress = data.len() > 10 * 1024;
    let final_data = if compress {
        lz4_flex::compress_prepend_size(&data)
    } else {
        data
    };
    let msg = SyncMessage::FullSyncDocuments {
        database: db_name.to_string(),
        collection: coll_name.to_string(),
        data: final_data,
        compressed: compress,
        doc_count,
    };
    super::transport::ConnectionPool::write_message(stream, &msg).await
}

/// Collect local node statistics
fn collect_local_stats(system: &mut sysinfo::System, storage: &StorageEngine) -> NodeStats {
    system.refresh_cpu_usage();
    system.refresh_memory();

    let cpu_usage = system.cpus().first().map(|c| c.cpu_usage()).unwrap_or(0.0);
    let memory_used = system.used_memory();
    let disk_used = 0;

    // Count documents and collections
    let mut document_count = 0u64;
    let mut collections_count = 0u32;

    let dbs = storage.list_databases();
    for db_name in dbs {
        if db_name.starts_with('_') {
            continue; // Skip system databases
        }
        if let Ok(db) = storage.get_database(&db_name) {
            let colls = db.list_collections();
            collections_count = collections_count.saturating_add(colls.len() as u32);
            for coll_name in colls {
                if let Ok(coll) = db.system_collection(&coll_name) {
                    document_count = document_count.saturating_add(coll.count() as u64);
                }
            }
        }
    }

    NodeStats {
        cpu_usage,
        memory_used,
        disk_used,
        document_count,
        collections_count,
    }
}

/// Whether a full sync's snapshot reflects operations of this kind: the
/// documents, and the databases, collections, indexes and foreign keys
/// that exist. Below the floor a full sync left
/// (`SyncState::raise_snapshot_floor`) these are not applied again. Blob
/// chunks are not in a full sync and are still replayed; columnar
/// collections have their own floor (`columnar_in_full_sync`).
/// The new name a `RenameDatabase` entry carries (`{"name": …}`).
pub fn renamed_to(data: Option<&[u8]>) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_slice(data?).ok()?;
    payload.get("name")?.as_str().map(str::to_string)
}

fn in_full_sync(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::Insert
            | Operation::Update
            | Operation::Delete
            | Operation::CreateDatabase
            | Operation::DeleteDatabase
            | Operation::RenameDatabase
            | Operation::PublishView
            | Operation::DropView
            | Operation::CreateCollection
            | Operation::DeleteCollection
            | Operation::TruncateCollection
            | Operation::CreateIndex
            | Operation::DropIndex
            | Operation::CreateForeignKey
            | Operation::DropForeignKey
            | Operation::SetFieldRules
            | Operation::SetSchema
            | Operation::SetVersioning
            | Operation::SetVersionTag
    )
}

/// The operations on columnar collections. A full sync that carries those
/// collections (`SyncMessage::FullSyncColumnarIncluded`) reflects them up
/// to its origins, and below that floor
/// (`SyncState::raise_columnar_floor`) they are not applied again: a
/// replayed drop would take away a collection created again since.
fn columnar_in_full_sync(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::ColumnarInsert
            | Operation::ColumnarDelete
            | Operation::ColumnarCreateCollection
            | Operation::ColumnarDropCollection
            | Operation::ColumnarTruncate
            | Operation::ColumnarCreateIndex
            | Operation::ColumnarDropIndex
            | Operation::ColumnarSetRetention
            | Operation::ColumnarAddColumn
            | Operation::ColumnarDropColumn
            | Operation::ColumnarRenameColumn
    )
}

/// Create a command channel for the sync worker
pub fn create_command_channel() -> (mpsc::Sender<SyncCommand>, mpsc::Receiver<SyncCommand>) {
    mpsc::channel(100)
}

static API_KEY_UPSERT_HOOK: std::sync::OnceLock<fn(&serde_json::Value)> =
    std::sync::OnceLock::new();
static API_KEY_DELETE_HOOK: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Register callbacks invoked when replicated `_system._api_keys` mutations are
/// applied so the server's in-memory API key cache stays in sync without `sync`
/// depending on `server`.
pub fn register_api_key_hooks(on_upsert: fn(&serde_json::Value), on_delete: fn(&str)) {
    let _ = API_KEY_UPSERT_HOOK.set(on_upsert);
    let _ = API_KEY_DELETE_HOOK.set(on_delete);
}

fn notify_api_key_upsert(doc: &serde_json::Value) {
    if let Some(f) = API_KEY_UPSERT_HOOK.get() {
        f(doc);
    }
}

fn notify_api_key_delete(id: &str) {
    if let Some(f) = API_KEY_DELETE_HOOK.get() {
        f(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::log::{LogEntry, SyncLog};
    use serde_json::json;

    /// Below the snapshot's floor, what the snapshot reflects is skipped
    /// and what it does not carry is still replayed.
    #[test]
    fn what_a_full_sync_reflects() {
        for skipped in [
            Operation::Insert,
            Operation::Delete,
            Operation::DeleteCollection,
            Operation::TruncateCollection,
            Operation::DeleteDatabase,
            Operation::RenameDatabase,
            Operation::CreateCollection,
            Operation::DropIndex,
            Operation::DropForeignKey,
            Operation::SetFieldRules,
            Operation::SetSchema,
            Operation::SetVersioning,
            Operation::SetVersionTag,
        ] {
            assert!(in_full_sync(skipped), "{skipped:?}");
        }
        for replayed in [
            Operation::PutBlobChunk,
            Operation::DeleteBlob,
            Operation::ColumnarInsert,
            Operation::ColumnarTruncate,
            Operation::ColumnarDropCollection,
            Operation::ColumnarCreateIndex,
            Operation::ColumnarDropIndex,
        ] {
            assert!(!in_full_sync(replayed), "{replayed:?}");
        }
        // Columnar operations answer to their own floor, which only a full
        // sync that carries columnar collections raises.
        for columnar in [
            Operation::ColumnarInsert,
            Operation::ColumnarDelete,
            Operation::ColumnarCreateCollection,
            Operation::ColumnarDropCollection,
            Operation::ColumnarTruncate,
            Operation::ColumnarCreateIndex,
            Operation::ColumnarDropIndex,
            Operation::ColumnarSetRetention,
            Operation::ColumnarAddColumn,
            Operation::ColumnarDropColumn,
            Operation::ColumnarRenameColumn,
        ] {
            assert!(columnar_in_full_sync(columnar), "{columnar:?}");
        }
        assert!(!columnar_in_full_sync(Operation::Insert));
        assert!(!columnar_in_full_sync(Operation::PutBlobChunk));
    }

    /// A columnar collection is sent whole by a full sync (card #884): a
    /// node that joins has its rows under their ids, its compression and
    /// its indexes, with no log to replay.
    #[tokio::test]
    async fn a_full_sync_sends_columnar_collections() {
        use crate::storage::columnar::{
            AggregateOp, ColumnDef, ColumnFilter, ColumnarCollection, ColumnarIndexType,
            CompressionType,
        };
        use crate::sync::protocol::ColumnarPart;

        let node = |tmp: &tempfile::TempDir| {
            let storage = StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
            storage.initialize().unwrap();
            storage
        };
        let (dir_a, dir_b) = (
            tempfile::TempDir::new().unwrap(),
            tempfile::TempDir::new().unwrap(),
        );
        let (a, b) = (node(&dir_a), node(&dir_b));
        a.create_database("shop".to_string()).unwrap();
        let db = a.get_database("shop").unwrap();
        let columns: Vec<ColumnDef> = serde_json::from_value(json!([
            {"name": "sensor", "data_type": "string", "nullable": false, "indexed": false},
            {"name": "value", "data_type": "float64", "nullable": false, "indexed": false},
        ]))
        .unwrap();
        // No log: made while this node had no peer, so in no log at all.
        crate::sync::columnar::create(&db, None, "metrics", columns, CompressionType::None)
            .unwrap();
        // A block, and a few rows left in the tail. A third of a float does
        // not survive JSON text.
        let rows = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|i| json!({"sensor": format!("s{}", i % 3), "value": i as f64 / 3.0}))
                .collect()
        };
        crate::sync::columnar::insert(&db, None, "metrics", rows(5000)).unwrap();
        crate::sync::columnar::insert(&db, None, "metrics", rows(7)).unwrap();
        crate::sync::columnar::create_index(
            &db,
            None,
            "metrics",
            "sensor",
            ColumnarIndexType::Bitmap,
        )
        .unwrap();

        let log_dir = dir_a.path().join("log");
        let log = SyncLog::new("n1".to_string(), log_dir.to_str().unwrap(), 64).unwrap();
        let state = SyncState::new(Arc::new(a.clone()), "n1".to_string());
        let (mut tx, mut rx) = tokio::io::duplex(1 << 22);
        SyncWorker::serve_full_sync(&mut tx, &a, &log, &state, None)
            .await
            .unwrap();
        drop(tx);

        // What the requesting node does with each message.
        let mut order = Vec::new();
        let mut parts = Vec::new();
        while let Ok(message) = ConnectionPool::read_message(&mut rx).await {
            match message {
                SyncMessage::FullSyncColumnarIncluded => order.push("included"),
                SyncMessage::FullSyncDatabase { name } => {
                    let _ = b.create_database(name);
                }
                SyncMessage::FullSyncCollection {
                    database,
                    name,
                    collection_type,
                    ..
                } => {
                    let _ = b
                        .get_database(&database)
                        .unwrap()
                        .create_collection(name, collection_type);
                }
                SyncMessage::FullSyncDocuments { collection, .. } => {
                    assert_ne!(collection, "_columnar_metrics", "rows are not documents");
                }
                SyncMessage::FullSyncColumnar {
                    database,
                    collection,
                    part,
                } => {
                    assert_eq!(
                        (database.as_str(), collection.as_str()),
                        ("shop", "metrics")
                    );
                    order.push(match part {
                        ColumnarPart::Definition(_) => "definition",
                        ColumnarPart::Rows { .. } => "rows",
                        ColumnarPart::Indexes(_) => "indexes",
                    });
                    parts.push(part);
                }
                SyncMessage::FullSyncOrigins { .. } => order.push("origins"),
                _ => {}
            }
        }
        assert_eq!(order.first(), Some(&"included"));
        assert_eq!(order[1], "definition");
        assert_eq!(&order[order.len() - 2..], ["indexes", "origins"]);
        assert!(order[2..order.len() - 2].iter().all(|o| *o == "rows"));

        let peer = b.get_database("shop").unwrap();
        // Twice: a second full sync finds everything there.
        for _ in 0..2 {
            for part in &parts {
                crate::sync::columnar::apply_full_sync_part(&peer, "metrics", part.clone())
                    .unwrap();
            }
        }
        let load = |storage: &StorageEngine| {
            let db = storage.get_database("shop").unwrap();
            ColumnarCollection::load("metrics".to_string(), "shop", db.db_arc()).unwrap()
        };
        let (on_a, on_b) = (load(&a), load(&b));
        assert_eq!(on_b.count(), 5007);
        assert_eq!(
            on_b.list_row_uuids().unwrap(),
            on_a.list_row_uuids().unwrap()
        );
        assert_eq!(
            on_b.read_columns(&["sensor", "value"], None).unwrap(),
            on_a.read_columns(&["sensor", "value"], None).unwrap(),
            "every value as it was, floats included"
        );
        assert_eq!(
            on_b.aggregate("value", AggregateOp::Sum).unwrap(),
            on_a.aggregate("value", AggregateOp::Sum).unwrap()
        );
        assert_eq!(on_b.metadata().unwrap().compression, CompressionType::None);
        assert_eq!(
            on_b.get_index_type("sensor"),
            Some(ColumnarIndexType::Bitmap)
        );
        let filter = ColumnFilter::Eq("sensor".to_string(), json!("s1"));
        assert_eq!(
            on_b.scan_filtered(&filter, &["value"]).unwrap().len(),
            on_a.scan_filtered(&filter, &["value"]).unwrap().len()
        );
    }

    /// Below the floor a full sync with columnar collections left, their
    /// operations are in the snapshot; a full sync without them leaves no
    /// such floor.
    #[test]
    fn the_columnar_floor_is_apart_from_the_documents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        let state = SyncState::new(Arc::new(storage), "n1".to_string());
        state.raise_snapshot_floor("n2", 10);
        assert!(state.is_duplicate_document("n2", 10));
        assert!(!state.in_columnar_snapshot("n2", 3));
        state.raise_columnar_floor("n2", 6);
        state.raise_columnar_floor("n2", 4);
        assert!(state.in_columnar_snapshot("n2", 6));
        assert!(!state.in_columnar_snapshot("n2", 7));
        assert!(!state.in_columnar_snapshot("n3", 1));
    }

    /// What a full sync sends besides the documents: each collection's
    /// indexes and foreign keys, and how far the serving node had applied
    /// each origin's log, its own included.
    #[tokio::test]
    async fn a_full_sync_sends_definitions_and_origins() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
        storage.initialize().unwrap();
        storage.create_database("shop".to_string()).unwrap();
        let db = storage.get_database("shop").unwrap();
        db.create_collection("customers".to_string(), None).unwrap();
        db.create_collection("orders".to_string(), None).unwrap();
        db.get_collection("customers")
            .unwrap()
            .insert(json!({"_key": "ann"}))
            .unwrap();
        let orders = db.get_collection("orders").unwrap();
        orders
            .create_index(
                "by_status".to_string(),
                vec!["status".to_string()],
                crate::storage::IndexType::Hash,
                false,
            )
            .unwrap();
        orders
            .create_ttl_index("ttl".to_string(), "expires".to_string(), 60)
            .unwrap();
        let key = orders
            .add_foreign_key(crate::storage::collection::references::ForeignKeySpec::new(
                "customer",
                "customers",
                crate::storage::foreign_keys::OnDelete::Cascade,
            ))
            .unwrap();
        orders
            .insert(json!({"_key": "o1", "customer": "ann"}))
            .unwrap();
        orders
            .set_field_rules(
                serde_json::from_value(json!([{"field": "status", "type": "string"}])).unwrap(),
            )
            .unwrap();
        orders
            .set_json_schema(crate::storage::schema::CollectionSchema::new(
                "default".to_string(),
                json!({"type": "object"}),
                crate::storage::schema::SchemaValidationMode::Strict,
            ))
            .unwrap();

        let log = SyncLog::new(
            "n1".to_string(),
            tmp.path().join("log").to_str().unwrap(),
            64,
        )
        .unwrap();
        log.append(LogEntry::new_op(
            "shop",
            "orders",
            Operation::Insert,
            "o1",
            None,
        ));
        log.append(LogEntry::new_op(
            "shop",
            "orders",
            Operation::Insert,
            "o2",
            None,
        ));
        let state = SyncState::new(Arc::new(storage.clone()), "n1".to_string());
        state.update_origin_sequence("n2", 7);

        let (mut tx, mut rx) = tokio::io::duplex(1 << 20);
        SyncWorker::serve_full_sync(&mut tx, &storage, &log, &state, None)
            .await
            .unwrap();
        drop(tx);

        let mut definitions = Vec::new();
        let mut validations = Vec::new();
        let mut origins = None;
        let mut order = Vec::new();
        while let Ok(message) = ConnectionPool::read_message(&mut rx).await {
            match message {
                SyncMessage::FullSyncDefinitions {
                    collection,
                    indexes,
                    foreign_keys,
                    ..
                } => {
                    order.push(format!("definitions of {collection}"));
                    definitions.push((collection, indexes, foreign_keys));
                }
                SyncMessage::FullSyncValidation {
                    collection,
                    rules,
                    schema,
                    ..
                } => {
                    order.push(format!("validation of {collection}"));
                    validations.push((collection, rules, schema));
                }
                SyncMessage::FullSyncDocuments { collection, .. } => {
                    order.push(format!("documents of {collection}"))
                }
                SyncMessage::FullSyncOrigins { origins: sent } => {
                    order.push("origins".to_string());
                    origins = Some(sent);
                }
                SyncMessage::FullSyncComplete { .. } => order.push("complete".to_string()),
                _ => {}
            }
        }

        let (_, indexes, foreign_keys) = definitions
            .iter()
            .find(|(collection, ..)| collection == "orders")
            .expect("the definitions of orders");
        let mut names: Vec<String> = indexes
            .iter()
            .map(|spec| {
                serde_json::from_slice::<crate::storage::IndexSpec>(spec)
                    .unwrap()
                    .name()
                    .to_string()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["by_status", "fk_customer", "ttl"]);
        let sent: crate::storage::foreign_keys::ForeignKey =
            serde_json::from_slice(&foreign_keys[0]).unwrap();
        assert_eq!(sent, key);
        // A collection with nothing declared sends none.
        assert!(!definitions.iter().any(|(c, ..)| c == "customers"));

        // What orders asks of its documents, and nothing for customers.
        assert_eq!(validations.len(), 1);
        let (collection, rules, schema) = &validations[0];
        assert_eq!(collection, "orders");
        let rules: Vec<crate::storage::field_rules::FieldRule> =
            serde_json::from_slice(rules).unwrap();
        assert_eq!(rules[0].field, "status");
        let schema: crate::storage::schema::CollectionSchema =
            serde_json::from_slice(schema.as_ref().unwrap()).unwrap();
        assert!(schema.is_enabled());

        let mut origins = origins.expect("the origins");
        origins.sort();
        assert_eq!(origins, [("n1".to_string(), 2), ("n2".to_string(), 7)]);
        // A collection's definitions before its documents; the origins last.
        let at = |what: &str| order.iter().position(|o| o == what).unwrap();
        assert!(at("definitions of orders") < at("documents of orders"));
        assert!(at("validation of orders") < at("documents of orders"));
        assert_eq!(&order[order.len() - 2..], ["origins", "complete"]);
    }
}

/// A log archive replayed over another node (`SyncWorker::replay`, the
/// point-in-time restore): every operation the log carries, applied
/// through the path a peer's entries take.
#[cfg(test)]
mod replay_tests {
    use super::*;
    use crate::storage::columnar::{
        ColumnDef, ColumnarCollection, ColumnarIndexType, CompressionType,
    };
    use crate::sync::log::{LogEntry, SyncLog};
    use serde_json::{json, Value};

    struct Node {
        storage: Arc<StorageEngine>,
        _tmp: tempfile::TempDir,
    }

    fn node() -> Node {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap();
        storage.initialize().unwrap();
        Node {
            storage: Arc::new(storage),
            _tmp: tmp,
        }
    }

    fn worker(n: &Node, id: &str) -> SyncWorker {
        keyed_worker(n, id, String::new())
    }

    fn keyed_worker(n: &Node, id: &str, keyfile: String) -> SyncWorker {
        let log = Arc::new(
            SyncLog::new(
                id.to_string(),
                n._tmp.path().join("log").to_str().unwrap(),
                64,
            )
            .unwrap(),
        );
        let state = Arc::new(SyncState::new(n.storage.clone(), id.to_string()));
        let pool = Arc::new(ConnectionPool::new(id.to_string(), keyfile));
        let (_tx, rx) = create_command_channel();
        SyncWorker::new(
            n.storage.clone(),
            state,
            pool,
            log,
            SyncConfig::default(),
            rx,
            id.to_string(),
            String::new(),
            "127.0.0.1:0".to_string(),
        )
    }

    fn op(db: &str, coll: &str, operation: Operation, key: &str, data: Option<Value>) -> LogEntry {
        LogEntry::new_op(
            db,
            coll,
            operation,
            key,
            data.map(|d| serde_json::to_vec(&d).unwrap()),
        )
    }

    /// What `log` holds after `after`.
    fn since(log: &SyncLog, after: u64) -> Vec<LogEntry> {
        log.get_entries_after(after, 100_000)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn documents_and_definitions_replay_onto_another_node() {
        let (source, target) = (node(), node());
        let log = SyncLog::new(
            "src".to_string(),
            source._tmp.path().join("srclog").to_str().unwrap(),
            1000,
        )
        .unwrap();
        let w = worker(&target, "dst");

        let index = crate::storage::IndexSpec::Regular {
            name: "by_n".to_string(),
            fields: vec!["n".to_string()],
            index_type: crate::storage::IndexType::Persistent,
            unique: false,
            sparse: false,
        };
        let fk = crate::storage::foreign_keys::ForeignKey {
            name: "to_p".to_string(),
            field: "parent".to_string(),
            by: Default::default(),
            references: "p".to_string(),
            on_delete: Default::default(),
            index: "by_parent".to_string(),
            also: Vec::new(),
        };
        for e in [
            op("d", "", Operation::CreateDatabase, "", None),
            op(
                "d",
                "c",
                Operation::CreateCollection,
                "",
                Some(json!({"type": "document"})),
            ),
            op("d", "p", Operation::CreateCollection, "", None),
            op(
                "d",
                "sh",
                Operation::CreateCollection,
                "",
                Some(
                    json!({"type": "document", "shardConfig": {"num_shards": 2, "shard_key": "k", "replication_factor": 1}}),
                ),
            ),
            op("d", "sh_s0", Operation::CreateCollection, "", None),
            op("d", "doomed", Operation::CreateCollection, "", None),
            op("gone", "", Operation::CreateDatabase, "", None),
            op(
                "d",
                "c",
                Operation::Insert,
                "a",
                Some(json!({"_key": "a", "n": 1})),
            ),
            op(
                "d",
                "c",
                Operation::Insert,
                "b",
                Some(json!({"_key": "b", "n": 2})),
            ),
            op(
                "d",
                "c",
                Operation::Update,
                "b",
                Some(json!({"_key": "b", "n": 3})),
            ),
            // A new database and collection, made by the write itself.
            op(
                "auto",
                "made",
                Operation::Insert,
                "z",
                Some(json!({"_key": "z"})),
            ),
            // A shard's copy and the node's own environment: not replicated.
            op(
                "d",
                "sh_s0",
                Operation::Insert,
                "x",
                Some(json!({"_key": "x"})),
            ),
            op(
                "d",
                "_env",
                Operation::Insert,
                "SECRET",
                Some(json!({"_key": "SECRET"})),
            ),
            op("d", "c", Operation::Delete, "a", None),
            op(
                "d",
                "c",
                Operation::CreateIndex,
                "by_n",
                Some(serde_json::to_value(&index).unwrap()),
            ),
            op(
                "d",
                "c",
                Operation::CreateForeignKey,
                "to_p",
                Some(serde_json::to_value(&fk).unwrap()),
            ),
            op(
                "d",
                "c",
                Operation::SetFieldRules,
                "",
                Some(json!([{"field": "n", "required": true}])),
            ),
            op(
                "d",
                "c",
                Operation::SetSchema,
                "",
                Some(
                    json!({"name": "s", "schema": {"type": "object"}, "validation_mode": "lenient"}),
                ),
            ),
            op(
                "d",
                "c",
                Operation::SetVersioning,
                "",
                Some(json!({"enabled": true})),
            ),
            op(
                "d",
                "c",
                Operation::SetVersionTag,
                "",
                Some(json!({"name": "t1", "micros": 77})),
            ),
            op(
                "d",
                "c",
                Operation::SetVersionTag,
                "",
                Some(json!({"bad": true})),
            ),
            op(
                "d",
                "c",
                Operation::DropCounter,
                "none",
                Some(json!({"epoch": 1})),
            ),
            op("d", "c", Operation::PutBlobChunk, "blob", None),
            // A transaction: its two writes applied as one.
            op(
                "d",
                "",
                Operation::TransactionBegin,
                "",
                Some(json!({"writes": 2})),
            ),
            op(
                "d",
                "c",
                Operation::Insert,
                "t1",
                Some(json!({"_key": "t1", "n": 10})),
            ),
            op(
                "d",
                "p",
                Operation::Insert,
                "t2",
                Some(json!({"_key": "t2"})),
            ),
        ] {
            log.append(e);
        }
        let stage1 = since(&log, 0);
        let last = stage1.last().unwrap().sequence;
        let replayed = w.replay(stage1.clone(), 0, None).await.unwrap();
        assert_eq!(replayed.applied, stage1.len());
        assert_eq!(replayed.last_sequence, Some(last));

        let db = target.storage.get_database("d").unwrap();
        let c = db.get_collection("c").unwrap();
        assert!(c.get("a").is_err());
        assert_eq!(c.get("b").unwrap().to_value()["n"], 3);
        assert_eq!(c.get("t1").unwrap().to_value()["n"], 10);
        assert!(db.get_collection("p").unwrap().get("t2").is_ok());
        assert_eq!(
            db.get_collection("sh")
                .unwrap()
                .get_shard_config()
                .unwrap()
                .shard_key,
            "k"
        );
        // A shard's own collection is the placement's, never replicated.
        assert!(db.get_collection("sh_s0").is_err());
        assert!(
            db.get_collection("_env").is_err()
                || db.get_collection("_env").unwrap().get("SECRET").is_err()
        );
        assert!(target
            .storage
            .get_database("auto")
            .unwrap()
            .get_collection("made")
            .unwrap()
            .get("z")
            .is_ok());
        assert!(c.list_indexes().iter().any(|i| i.name == "by_n"));
        assert_eq!(c.foreign_keys().len(), 1);
        assert_eq!(c.field_rules().len(), 1);
        assert_eq!(c.get_json_schema().unwrap().name, "s");
        assert!(c.is_versioned());
        assert_eq!(c.version_tags(), vec![("t1".to_string(), 77)]);

        // Replayed again: every entry is already applied, nothing changes.
        db.get_collection("c")
            .unwrap()
            .insert(json!({"_key": "a", "n": 99}))
            .unwrap();
        w.replay(stage1.clone(), 0, None).await.unwrap();
        assert_eq!(c.get("a").unwrap().to_value()["n"], 99);
        // What the checkpoint holds, or is stamped after the instant, is not replayed.
        let held = w.replay(stage1.clone(), last, None).await.unwrap();
        assert_eq!((held.applied, held.in_checkpoint), (0, stage1.len()));
        let later = w.replay(stage1.clone(), 0, Some(1)).await.unwrap();
        assert_eq!((later.applied, later.after_instant), (0, stage1.len()));

        // Taken back down.
        let index_ref = crate::storage::IndexRef {
            kind: crate::storage::index::IndexKind::Regular,
            name: "by_n".to_string(),
        };
        // This node's copy of a shard of `sh`: a truncate of `sh` empties it.
        db.create_collection("sh_s0".to_string(), None).unwrap();
        db.get_collection("sh_s0")
            .unwrap()
            .insert(json!({"_key": "local"}))
            .unwrap();
        for e in [
            op(
                "d",
                "c",
                Operation::DropIndex,
                "by_n",
                Some(serde_json::to_value(&index_ref).unwrap()),
            ),
            op("d", "c", Operation::DropForeignKey, "to_p", None),
            op("d", "c", Operation::SetSchema, "", None),
            op(
                "d",
                "c",
                Operation::SetVersionTag,
                "",
                Some(json!({"name": "t1", "deleted": true})),
            ),
            op(
                "d",
                "c",
                Operation::SetVersioning,
                "",
                Some(json!({"enabled": false})),
            ),
            op("d", "sh", Operation::TruncateCollection, "", None),
            op("d", "c", Operation::TruncateCollection, "", None),
            op("d", "doomed", Operation::DeleteCollection, "", None),
            op("gone", "", Operation::DeleteDatabase, "", None),
            op("moving", "", Operation::CreateDatabase, "", None),
            op(
                "moving",
                "",
                Operation::RenameDatabase,
                "",
                Some(json!({"name": "moved"})),
            ),
        ] {
            log.append(e);
        }
        w.replay(since(&log, last), 0, None).await.unwrap();
        assert!(!c.list_indexes().iter().any(|i| i.name == "by_n"));
        assert!(c.foreign_keys().is_empty());
        assert!(c.get_json_schema().is_none());
        assert!(c.version_tags().is_empty());
        assert!(!c.is_versioned());
        assert_eq!(c.count(), 0);
        assert_eq!(db.get_collection("sh_s0").unwrap().count(), 0);
        assert!(db.get_collection("doomed").is_err());
        assert!(target.storage.get_database("gone").is_err());
        assert!(target.storage.get_database("moving").is_err());
        assert!(target.storage.get_database("moved").is_ok());

        // An unreadable index definition stops the replay with the error.
        let bad = last + 1_000;
        let mut broken = op("d", "c", Operation::CreateIndex, "x", Some(json!("nope")));
        broken.sequence = bad;
        broken.node_id = "src".to_string();
        let err = w.replay(vec![broken], 0, None).await.unwrap_err();
        assert!(err.to_string().contains("Invalid index spec"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn columnar_operations_replay_onto_another_node() {
        let (source, target) = (node(), node());
        source.storage.create_database("m".to_string()).unwrap();
        let src = source.storage.get_database("m").unwrap();
        let log = SyncLog::new(
            "src".to_string(),
            source._tmp.path().join("srclog").to_str().unwrap(),
            1000,
        )
        .unwrap();
        let w = worker(&target, "dst");
        let columns: Vec<ColumnDef> = serde_json::from_value(json!([
            {"name": "sensor", "data_type": "string", "nullable": false, "indexed": false},
            {"name": "value", "data_type": "float64", "nullable": false, "indexed": false},
        ]))
        .unwrap();
        crate::sync::columnar::create(&src, Some(&log), "metrics", columns, CompressionType::None)
            .unwrap();
        let ids = crate::sync::columnar::insert(
            &src,
            Some(&log),
            "metrics",
            (0..3)
                .map(|i| json!({"sensor": format!("s{i}"), "value": i as f64}))
                .collect(),
        )
        .unwrap();
        crate::sync::columnar::create_index(
            &src,
            Some(&log),
            "metrics",
            "sensor",
            ColumnarIndexType::Hash,
        )
        .unwrap();
        let unit: ColumnDef = serde_json::from_value(
            json!({"name": "unit", "data_type": "string", "nullable": true, "indexed": false}),
        )
        .unwrap();
        crate::sync::columnar::add_column(&src, Some(&log), "metrics", unit).unwrap();
        crate::sync::columnar::rename_column(&src, Some(&log), "metrics", "unit", "units").unwrap();
        crate::sync::columnar::set_retention(&src, Some(&log), "metrics", Some(3600)).unwrap();
        crate::sync::columnar::delete_rows(&src, Some(&log), "metrics", &ids[..1]).unwrap();

        let stage1 = since(&log, 0);
        let last = stage1.last().unwrap().sequence;
        w.replay(stage1, 0, None).await.unwrap();
        let tdb = target.storage.get_database("m").unwrap();
        let load = || ColumnarCollection::load("metrics".to_string(), "m", tdb.db_arc());
        let col = load().unwrap();
        assert_eq!(col.count(), 2);
        let meta = col.metadata().unwrap();
        let names: Vec<&str> = meta.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["sensor", "value", "units"]);
        assert!(col
            .list_indexes()
            .unwrap()
            .iter()
            .any(|i| i.column == "sensor"));

        crate::sync::columnar::drop_column(&src, Some(&log), "metrics", "units").unwrap();
        crate::sync::columnar::drop_index(&src, Some(&log), "metrics", "sensor").unwrap();
        crate::sync::columnar::truncate(&src, Some(&log), "metrics").unwrap();
        let stage2 = since(&log, last);
        let last = stage2.last().unwrap().sequence;
        w.replay(stage2, 0, None).await.unwrap();
        let col = load().unwrap();
        assert_eq!(col.count(), 0);
        assert_eq!(col.metadata().unwrap().columns.len(), 2);
        assert!(col.list_indexes().unwrap().is_empty());

        crate::sync::columnar::drop(&src, Some(&log), "metrics").unwrap();
        w.replay(since(&log, last), 0, None).await.unwrap();
        assert!(load().is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_sync_over_the_wire_brings_documents_and_definitions() {
        let (source, target) = (node(), node());
        let keyfile = source._tmp.path().join("cluster.key");
        std::fs::write(&keyfile, b"full sync key").unwrap();
        let keyfile = keyfile.to_str().unwrap().to_string();

        // The source: a collection with documents, an index, a foreign key,
        // field rules, a schema, versioning and a tag, and an edge collection.
        source.storage.create_database("d".to_string()).unwrap();
        let db = source.storage.get_database("d").unwrap();
        db.create_collection("_views".into(), None).unwrap();
        source
            .storage
            .create_materialized_view(
                "d:summary",
                vec![json!({"_key":"one"})],
                json!({"_key":"summary","type":"materialized","view_id":"v1"}),
            )
            .unwrap();
        db.create_collection("p".to_string(), None).unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        db.create_collection("e".to_string(), Some("edge".to_string()))
            .unwrap();
        let c = db.get_collection("c").unwrap();
        for i in 0..30 {
            c.insert(json!({"_key": format!("k{i}"), "n": i, "parent": null}))
                .unwrap();
        }
        c.apply_index_spec(&crate::storage::IndexSpec::Regular {
            name: "by_n".to_string(),
            fields: vec!["n".to_string()],
            index_type: crate::storage::IndexType::Persistent,
            unique: false,
            sparse: false,
        })
        .unwrap();
        c.apply_foreign_key(&crate::storage::foreign_keys::ForeignKey {
            name: "to_p".to_string(),
            field: "parent".to_string(),
            by: Default::default(),
            references: "p".to_string(),
            on_delete: Default::default(),
            index: "by_parent".to_string(),
            also: Vec::new(),
        })
        .unwrap();
        c.apply_field_rules(br#"[{"field": "n", "required": true}]"#)
            .unwrap();
        c.apply_schema(Some(
            &br#"{"name": "s", "schema": {"type": "object"}, "validation_mode": "lenient"}"#[..],
        ))
        .unwrap();
        c.enable_versioning().unwrap();
        c.disable_auto_index().unwrap();
        c.create_version_tag("release", Some(1_000)).unwrap();

        let src_log = Arc::new(
            SyncLog::new(
                "src".to_string(),
                source._tmp.path().join("srclog").to_str().unwrap(),
                64,
            )
            .unwrap(),
        );
        let src_state = Arc::new(SyncState::new(source.storage.clone(), "src".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let server = SyncServer::bind(&addr, keyfile.clone(), "src".to_string())
            .await
            .unwrap();
        let storage = source.storage.clone();
        let pool = Arc::new(ConnectionPool::new("src".to_string(), keyfile.clone()));
        tokio::spawn(async move {
            let (stream, peer) = server.accept().await.unwrap();
            let _ = SyncWorker::handle_connection(
                stream, peer, pool, src_state, storage, src_log, None,
            )
            .await;
        });

        let w = keyed_worker(&target, "dst", keyfile);
        w.request_full_sync(&addr).await.unwrap();

        let tdb = target.storage.get_database("d").unwrap();
        let view = tdb.get_collection("summary").unwrap();
        view.get("one").unwrap();
        assert!(view.insert(json!({"_key":"manual"})).is_err());
        let meta = tdb
            .system_collection("_views")
            .unwrap()
            .get("summary")
            .unwrap()
            .to_value();
        assert_eq!(meta["backing_id"], view.backing_id().unwrap());
        let tc = tdb.get_collection("c").unwrap();
        assert_eq!(tc.count(), 30);
        assert_eq!(tc.get("k7").unwrap().to_value()["n"], 7);
        assert_eq!(tdb.get_collection("e").unwrap().get_type(), "edge");
        assert!(tc.list_indexes().iter().any(|i| i.name == "by_n"));
        assert!(tc.foreign_keys().iter().any(|k| k.name == "to_p"));
        assert_eq!(tc.field_rules().len(), 1);
        assert_eq!(tc.get_json_schema().unwrap().name, "s");
        assert!(tc.is_versioned());
        assert_eq!(tc.auto_index_override(), Some(false));
        assert!(tc.version_tags().iter().any(|(n, _)| n == "release"));
    }

    fn key_file(n: &Node) -> String {
        let path = n._tmp.path().join("pull.key");
        std::fs::write(&path, b"pull key").unwrap();
        path.to_str().unwrap().to_string()
    }

    async fn free_address() -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().to_string()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_entry_too_large_for_a_batch_is_pulled_in_parts() {
        let (source, target) = (node(), node());
        let keyfile = key_file(&source);
        let src_log = Arc::new(
            SyncLog::new(
                "src".to_string(),
                source._tmp.path().join("srclog").to_str().unwrap(),
                64,
            )
            .unwrap(),
        );
        // Larger than a batch's byte budget: it goes alone, in parts.
        let big = "x".repeat(BATCH_BYTE_BUDGET + 1024);
        src_log.append(op(
            "d",
            "c",
            Operation::Insert,
            "big",
            Some(json!({"_key": "big", "blob": big})),
        ));
        src_log.append(op(
            "d",
            "c",
            Operation::Insert,
            "small",
            Some(json!({"_key": "small"})),
        ));

        let addr = free_address().await;
        let server = SyncServer::bind(&addr, keyfile.clone(), "src".to_string())
            .await
            .unwrap();
        let (storage, log) = (source.storage.clone(), src_log.clone());
        let src_state = Arc::new(SyncState::new(source.storage.clone(), "src".to_string()));
        let pool = Arc::new(ConnectionPool::new("src".to_string(), keyfile.clone()));
        tokio::spawn(async move {
            let (stream, peer) = server.accept().await.unwrap();
            let _ =
                SyncWorker::handle_connection(stream, peer, pool, src_state, storage, log, None)
                    .await;
        });

        let w = keyed_worker(&target, "dst", keyfile);
        w.pool.connect(&addr).await.unwrap();
        // The large entry first, on its own.
        assert!(w.incremental_sync(&addr).await.unwrap(), "more to come");
        let c = target
            .storage
            .get_database("d")
            .unwrap()
            .get_collection("c")
            .unwrap();
        assert_eq!(
            c.get("big").unwrap().to_value()["blob"]
                .as_str()
                .unwrap()
                .len(),
            BATCH_BYTE_BUDGET + 1024
        );
        assert!(c.get("small").is_err());
        // Then the rest, in a batch.
        w.incremental_sync(&addr).await.unwrap();
        assert!(c.get("small").is_ok());
        assert_eq!(w.state.get_pull_cursor(&addr), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn entry_parts_out_of_turn_are_refused() {
        let target = node();
        let keyfile = key_file(&target);
        let addr = free_address().await;
        let server = SyncServer::bind(&addr, keyfile.clone(), "src".to_string())
            .await
            .unwrap();
        let part = |part: u32, total: u32| SyncMessage::SyncEntryPart {
            sequence: 5,
            part,
            total_parts: total,
            current_sequence: 9,
            data: vec![1, 2, 3],
        };
        // One answer (or two) per request, in this order.
        let script: Vec<Vec<SyncMessage>> = vec![
            vec![part(0, 0)],
            vec![part(1, 2)],
            vec![part(0, 2), part(0, 2)],
            vec![part(0, 2), part(1, 2)],
            vec![SyncMessage::HeartbeatAck {
                node_id: "?".into(),
            }],
        ];
        tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            for answers in script {
                let _ = ConnectionPool::read_message(&mut stream).await.unwrap();
                for m in answers {
                    ConnectionPool::write_message(&mut stream, &m)
                        .await
                        .unwrap();
                }
            }
        });
        let w = keyed_worker(&target, "dst", keyfile);
        w.pool.connect(&addr).await.unwrap();
        // The peer could not ship it: skipped, the cursor moved past it.
        assert!(w.incremental_sync(&addr).await.unwrap());
        assert_eq!(w.state.get_pull_cursor(&addr), 5);
        let e = w.incremental_sync(&addr).await.unwrap_err();
        assert!(e.to_string().contains("unexpected entry part 1/2"), "{e}");
        let e = w.incremental_sync(&addr).await.unwrap_err();
        assert!(e.to_string().contains("arrived out of order"), "{e}");
        // Whole, but not an entry.
        let e = w.incremental_sync(&addr).await.unwrap_err();
        assert!(matches!(e, TransportError::DecodeError(_)), "{e}");
        // Not an answer to a pull.
        assert!(!w.incremental_sync(&addr).await.unwrap());
    }

    #[test]
    fn the_log_is_pruned_only_past_what_every_peer_has() {
        let n = node();
        let mut w = worker(&n, "me");
        w.config.prune_retain_buffer = 10;
        for i in 0..50 {
            w.sync_log.append(op(
                "d",
                "c",
                Operation::Insert,
                &format!("k{i}"),
                Some(json!({})),
            ));
        }
        // A peer that has not pulled yet: nothing goes.
        w.state
            .add_peer("n2".into(), "10.0.0.2:6746".into(), String::new());
        w.prune_sync_log();
        assert_eq!(w.sync_log.oldest_sequence(), Some(1));
        // It has 20: what is past it stays.
        w.state.update_sent_sequence("10.0.0.2:6746", 20);
        w.prune_sync_log();
        assert_eq!(w.sync_log.oldest_sequence(), Some(21));
        // Everything sent: all but the retained ten go.
        w.state.update_sent_sequence("10.0.0.2:6746", 50);
        w.prune_sync_log();
        assert_eq!(w.sync_log.oldest_sequence(), Some(41));
        // A buffer larger than the log: nothing to do.
        w.config.prune_retain_buffer = 1_000;
        w.prune_sync_log();
        assert_eq!(w.sync_log.oldest_sequence(), Some(41));
    }
}

#[cfg(test)]
#[path = "worker_wire_tests.rs"]
mod wire_tests;
