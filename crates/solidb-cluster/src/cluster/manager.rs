use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{error, info};

use super::health::HealthMonitor;
use super::node::Node;
use super::state::{ClusterState, NodeStatus};
use super::stats::NodeBasicStats;
use super::stats_gate::StatsGate;
use super::transport::{ClusterMessage, Transport};

/// How long a collection whose counters never move may go without a fresh
/// RocksDB reading in the heartbeat totals.
const HEARTBEAT_FULL_REFRESH: std::time::Duration = std::time::Duration::from_secs(300);

/// The per-collection figures the heartbeat totals, cached between sweeps.
#[derive(Clone, Copy, Default)]
struct CollectionUsage {
    chunk_count: u64,
    file_count: u64,
    sst_size: u64,
    memtable_size: u64,
    live_size: u64,
}

pub struct ClusterManager {
    local_node: Node,
    state: ClusterState,
    transport: Arc<dyn Transport>,
    health_monitor: Option<HealthMonitor>,
    replication_log: Option<Arc<crate::sync::log::SyncLog>>,
    storage: Option<Arc<crate::storage::engine::StorageEngine>>,
    /// What the sync worker has applied, and a way to have it pull now:
    /// a commit taken by the writer node waits on them (card #1074).
    sync: std::sync::OnceLock<(
        Arc<crate::sync::state::SyncState>,
        tokio::sync::mpsc::Sender<crate::sync::worker::SyncCommand>,
    )>,
    /// Who the writer is (cards #1079–#1081).
    election: super::election::Election,
    /// How many peers the node was started with (`--peer`): it belongs to
    /// a cluster before it has heard from any of them.
    configured_peers: std::sync::atomic::AtomicUsize,
}

impl ClusterManager {
    pub fn new(
        local_node: Node,
        state: ClusterState,
        transport: Arc<dyn Transport>,
        replication_log: Option<Arc<crate::sync::log::SyncLog>>,
        storage: Option<Arc<crate::storage::engine::StorageEngine>>,
    ) -> Self {
        // Add local node to state
        state.add_member(local_node.clone(), NodeStatus::Active);

        let election =
            super::election::Election::new(local_node.id.clone(), std::time::Instant::now());
        Self {
            election,
            configured_peers: std::sync::atomic::AtomicUsize::new(0),
            local_node,
            state,
            transport,
            health_monitor: None,
            replication_log,
            storage,
            sync: std::sync::OnceLock::new(),
        }
    }

    /// Give the manager the sync worker's state and command channel (once).
    pub fn attach_sync(
        &self,
        state: Arc<crate::sync::state::SyncState>,
        commands: tokio::sync::mpsc::Sender<crate::sync::worker::SyncCommand>,
    ) {
        let _ = self.sync.set((state, commands));
    }

    /// The node was started with `n` peers: it belongs to a cluster.
    pub fn set_configured_peers(&self, n: usize) {
        self.configured_peers
            .store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many nodes the cluster has, as far as this one knows: its
    /// members, the peers it ever replicated with, the peers it was started
    /// with. A majority of it elects the writer.
    pub fn cluster_size(&self) -> usize {
        let mut ids: HashSet<String> = self
            .state
            .get_all_members()
            .into_iter()
            .map(|m| m.node.id)
            .collect();
        if let Some((sync, _)) = self.sync.get() {
            ids.extend(sync.get_peers().into_iter().map(|p| p.node_id));
        }
        ids.insert(self.local_node.id.clone());
        ids.len().max(
            self.configured_peers
                .load(std::sync::atomic::Ordering::Relaxed)
                + 1,
        )
    }

    /// The node that takes every transaction of the cluster and checks its
    /// unique values (cards #1074, #1075): the holder of a lease a
    /// majority granted (`cluster::election`).
    pub fn writer(&self) -> super::election::Writer {
        self.election
            .writer(self.cluster_size(), std::time::Instant::now())
    }

    /// How many live nodes have an id lower than this one: the order in
    /// which nodes stand for election.
    fn election_rank(&self) -> usize {
        let now = chrono::Utc::now().timestamp_millis() as u64;
        self.state
            .get_all_members()
            .into_iter()
            .filter(|m| {
                m.node.id < self.local_node.id
                    && !matches!(m.status, NodeStatus::Dead | NodeStatus::Leaving)
                    && now.saturating_sub(m.last_heartbeat) <= 5_000
            })
            .count()
    }

    /// How far this node has applied each origin's log, its own log's head
    /// under its own id.
    pub fn applied_positions(&self) -> HashMap<String, u64> {
        let mut applied: HashMap<String, u64> = self
            .sync
            .get()
            .map(|(sync, _)| sync.origin_sequences().into_iter().collect())
            .unwrap_or_default();
        if let Some(log) = &self.replication_log {
            applied.insert(self.local_node.id.clone(), log.own_sequence());
        }
        applied
    }

    /// Another node asks for this one's vote, or renews its lease.
    pub fn election_request(
        &self,
        req: &super::election::LeaseRequest,
    ) -> super::election::LeaseAnswer {
        self.election
            .on_request(req, std::time::Instant::now(), self.applied_positions())
    }

    /// One round of the election: renew the lease or stand for it, and,
    /// newly elected, pull until caught up. Every
    /// [`super::election::TICK`], from `server::writer_election`.
    pub async fn election_tick(&self, secret: &str) {
        let size = self.cluster_size();
        let now = std::time::Instant::now();
        if let Some(req) = self.election.plan(size, self.election_rank(), now) {
            let asked = std::time::Instant::now();
            let peers: Vec<(String, String)> = self
                .state
                .get_all_members()
                .into_iter()
                .filter(|m| m.node.id != self.local_node.id && !m.node.api_address.is_empty())
                .map(|m| (m.node.id, m.node.api_address))
                .collect();
            let client = crate::storage::http_client::get_http_client();
            let asks = peers.iter().map(|(_, address)| {
                let url = super::http::peer_url(address, "/_api/cluster/writer-lease");
                let req = &req;
                let client = client.clone();
                async move {
                    let r = client
                        .post(url)
                        .header("X-Cluster-Secret", secret)
                        .header("X-Shard-Direct", "true")
                        .json(req)
                        .timeout(super::election::TICK * 2)
                        .send()
                        .await
                        .ok()?;
                    if !r.status().is_success() {
                        return None;
                    }
                    r.json::<super::election::LeaseAnswer>().await.ok()
                }
            });
            let answers: Vec<super::election::LeaseAnswer> = futures::future::join_all(asks)
                .await
                .into_iter()
                .flatten()
                .collect();
            self.election.on_answers(
                &req,
                asked,
                &answers,
                size,
                &self.applied_positions(),
                std::time::Instant::now(),
            );
        }
        let behind = self
            .election
            .catch_up(&self.applied_positions(), std::time::Instant::now());
        if !behind.is_empty() {
            if let Some((_, commands)) = self.sync.get() {
                let _ = commands.try_send(crate::sync::worker::SyncCommand::SyncNow);
            }
        }
    }

    /// Wait until this node has applied `origin`'s log up to `sequence`,
    /// asking the sync worker to pull at once, for at most `wait`. Whether
    /// it got there.
    pub async fn await_applied(
        &self,
        origin: &str,
        sequence: u64,
        wait: std::time::Duration,
    ) -> bool {
        let Some((state, commands)) = self.sync.get() else {
            return false;
        };
        let deadline = tokio::time::Instant::now() + wait;
        let mut asked = tokio::time::Instant::now() - std::time::Duration::from_secs(1);
        loop {
            if state.applied_from(origin) >= sequence {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            // Ask for a pull, and again every 5 ms while waiting: one
            // asked while a pull was under way may end before the commit.
            if now.duration_since(asked) >= std::time::Duration::from_millis(5) {
                let _ = commands.try_send(crate::sync::worker::SyncCommand::SyncNow);
                asked = now;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    pub fn set_replication_log(&mut self, log: Arc<crate::sync::log::SyncLog>) {
        self.replication_log = Some(log);
    }

    pub fn local_node_id(&self) -> String {
        self.local_node.id.clone()
    }

    /// Get the local node's replication address (for when node isn't in member list yet)
    pub fn get_local_address(&self) -> String {
        self.local_node.address.clone()
    }

    pub fn get_node_address(&self, node_id: &str) -> Option<String> {
        self.state.get_member(node_id).map(|m| m.node.address)
    }

    /// Get the HTTP API address for a node (used for scatter-gather queries)
    pub fn get_node_api_address(&self, node_id: &str) -> Option<String> {
        self.state.get_member(node_id).map(|m| m.node.api_address)
    }

    pub fn state(&self) -> &ClusterState {
        &self.state
    }

    /// Check if a node is considered healthy based on heartbeat timeout
    /// Default timeout: 30 seconds
    pub fn is_node_healthy(&self, node_id: &str) -> bool {
        // Local node is always healthy
        if node_id == self.local_node.id {
            return true;
        }

        if let Some(member) = self.state.get_member(node_id) {
            // Check status
            if member.status == NodeStatus::Dead
                || member.status == NodeStatus::Leaving
                || member.status == NodeStatus::Syncing
                || member.status == NodeStatus::Joining
                || member.status == NodeStatus::Suspected
            {
                return false;
            }

            // Check heartbeat timeout (30 seconds)
            let now = chrono::Utc::now().timestamp_millis() as u64;
            let timeout_ms = 30_000; // 30 seconds
            now - member.last_heartbeat <= timeout_ms
        } else {
            // Unknown node is considered unhealthy
            false
        }
    }

    /// Get all healthy node IDs
    pub fn get_healthy_nodes(&self) -> Vec<String> {
        let local_id = self.local_node.id.clone();

        self.state
            .get_all_members()
            .into_iter()
            .filter(|m| {
                // Local node is always considered healthy
                if m.node.id == local_id {
                    return true;
                }

                if m.status == NodeStatus::Dead
                    || m.status == NodeStatus::Leaving
                    || m.status == NodeStatus::Syncing
                    || m.status == NodeStatus::Joining
                    || m.status == NodeStatus::Suspected
                {
                    return false;
                }
                let now = chrono::Utc::now().timestamp_millis() as u64;
                let timeout_ms = 30_000;
                now - m.last_heartbeat <= timeout_ms
            })
            .map(|m| m.node.id)
            .collect()
    }

    pub fn set_health_monitor(&mut self, monitor: HealthMonitor) {
        self.health_monitor = Some(monitor);
    }

    pub async fn start(&self) {
        info!("Starting ClusterManager for node {}", self.local_node.id);

        // Start health monitor if configured
        if let Some(_monitor) = &self.health_monitor {
            // In a real impl, we'd spawn this. For now, since monitor.start consumes self,
            // we need to handle ownership or cloning.
            // tokio::spawn(async move { monitor.start().await });
            // For this stubs we just leave it for now
        }

        // Heartbeat Loop
        let transport = self.transport.clone();
        let state = self.state.clone();
        let local_node_id = self.local_node.id.clone();
        let storage_opt = self.storage.clone();
        let replication_log = self.replication_log.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            // Per-collection gate so a heartbeat only re-reads RocksDB for
            // collections that actually moved. See `stats_gate`.
            let gate: StatsGate<CollectionUsage> = StatsGate::new(HEARTBEAT_FULL_REFRESH);
            // Kept across ticks: a process's CPU share is the change between
            // two refreshes, so a fresh `System` each time would read 0.
            let mut sys = sysinfo::System::new();

            loop {
                interval.tick().await;

                // 1. Peers first. These stats exist only to be sent to peers,
                //    and gathering them walks every collection in the
                //    instance. A standalone node has nobody to tell, so it
                //    must not pay for them.
                let peers: Vec<_> = state
                    .active_nodes()
                    .into_iter()
                    .filter(|peer| peer.id != local_node_id)
                    .collect();
                if peers.is_empty() {
                    continue;
                }

                // 2. Collect Local Stats
                let stats = if let Some(storage) = &storage_opt {
                    let mut total_chunk_count = 0;
                    let mut total_file_count = 0;
                    let mut storage_bytes = 0;
                    let mut total_memtable_size = 0;
                    let mut total_live_size = 0;
                    let mut live: HashSet<String> = HashSet::new();

                    // One pass over the CF list, not one per database. Driven
                    // from the registry so column families left behind by an
                    // interrupted database drop are not read as databases.
                    let grouped = storage.collections_grouped();
                    for db_name in storage.list_databases() {
                        let Ok(db) = storage.get_database(&db_name) else {
                            continue;
                        };
                        let Some(coll_names) = grouped.get(&db_name) else {
                            continue;
                        };
                        for coll_name in coll_names {
                            let Ok(coll) = db.system_collection(coll_name) else {
                                continue;
                            };

                            let key = format!("{}:{}", db_name, coll_name);
                            let counts = (coll.count(), coll.chunk_count());
                            live.insert(key.clone());

                            // `stats()` is 10 RocksDB property lookups; across
                            // a few thousand collections every 5s that is the
                            // bulk of an idle node's CPU. Reuse the last
                            // reading while the collection is unchanged —
                            // sizes that drift without a count change (a
                            // compaction, a memtable flush) are picked up by
                            // the periodic refresh.
                            let usage = if gate.needs_refresh(&key, counts) {
                                let s = coll.stats();
                                let usage = CollectionUsage {
                                    chunk_count: s.chunk_count as u64,
                                    file_count: s.disk_usage.num_sst_files,
                                    sst_size: s.disk_usage.sst_files_size,
                                    memtable_size: s.disk_usage.memtable_size,
                                    live_size: s.disk_usage.live_data_size,
                                };
                                gate.record(&key, counts, usage);
                                usage
                            } else {
                                gate.cached(&key).unwrap_or_default()
                            };

                            total_chunk_count += usage.chunk_count;
                            total_file_count += usage.file_count;
                            storage_bytes += usage.sst_size;
                            total_memtable_size += usage.memtable_size;
                            total_live_size += usage.live_size;
                        }
                    }

                    gate.retain(&live);

                    let sysinfo = crate::cluster::stats::collect_sysinfo(&mut sys);

                    Some(NodeBasicStats {
                        total_chunk_count,
                        total_file_count,
                        storage_bytes,
                        total_memtable_size,
                        total_live_size,
                        cpu_usage_percent: sysinfo.cpu_usage_percent,
                        memory_used_mb: sysinfo.memory_used_bytes / (1024 * 1024),
                    })
                } else {
                    None
                };

                let current_seq = if let Some(log) = &replication_log {
                    log.current_sequence()
                } else {
                    0
                };

                // 3. Send Heartbeat
                for peer in peers {
                    let msg = ClusterMessage::Heartbeat {
                        from: local_node_id.clone(),
                        sequence: current_seq,
                        stats: stats.clone(),
                    };

                    // We don't await strictly or handle error to prevent blocking loop
                    let _ = transport.send(&peer.address, msg).await;
                }
            }
        });
    }

    pub async fn join_cluster(&self, seed_node: &str) -> anyhow::Result<()> {
        info!("Attempting to join cluster via seed {}", seed_node);
        let msg = ClusterMessage::JoinRequest(self.local_node.clone());
        self.transport.send(seed_node, msg).await?;
        Ok(())
    }

    pub async fn handle_message(&self, msg: ClusterMessage) {
        match msg {
            ClusterMessage::JoinRequest(node) => {
                info!("Node {} wants to join", node.id);
                self.state.add_member(node.clone(), NodeStatus::Active);

                // Respond with current peers
                let peers = self.state.active_nodes();
                let response = ClusterMessage::JoinResponse {
                    success: true,
                    peers,
                };

                // Logged, not discarded. This used to be `let _ = …`, and it is
                // the only thing that tells the joiner who else is in the
                // cluster: a failure here leaves a node that joined
                // successfully from the seed's point of view and knows nobody
                // from its own. That asymmetry looks like a working cluster
                // until someone reads the new node's own view.
                if let Err(e) = self.transport.send(&node.address, response).await {
                    error!(
                        "Could not answer {}'s join at {}: {}. It is a member here, and it \
                         does not know that — it will keep its own node list empty until it \
                         retries.",
                        node.id, node.address, e
                    );
                }
            }
            ClusterMessage::JoinResponse { success, peers } => {
                if success {
                    info!(
                        "Successfully joined cluster. Received {} peers.",
                        peers.len()
                    );
                    for peer in peers {
                        if peer.id != self.local_node.id {
                            let is_new = self.state.add_member(peer.clone(), NodeStatus::Active);
                            if is_new {
                                info!("Discovered new peer via JoinResponse: {}. Initiating handshake.", peer.id);
                                // Send JoinRequest to this new peer to ensure they know us
                                let transport = self.transport.clone();
                                let local_node = self.local_node.clone();
                                let peer_addr = peer.address.clone();
                                tokio::spawn(async move {
                                    let join_msg = ClusterMessage::JoinRequest(local_node);
                                    if let Err(e) = transport.send(&peer_addr, join_msg).await {
                                        error!(
                                            "Failed to handshake with new peer {}: {}",
                                            peer_addr, e
                                        );
                                    }
                                });
                            }
                        }
                    }
                }
            }
            ClusterMessage::Heartbeat {
                from,
                sequence,
                stats,
            } => {
                // trace!("Received heartbeat from {} seq {}", from, sequence);
                // self.state.update_heartbeat(&from, sequence);
                // Using trace! for heartbeats
                tracing::trace!(
                    "Received heartbeat from {} seq {} stats {:?}",
                    from,
                    sequence,
                    stats
                );
                self.state.update_heartbeat(&from, sequence, stats);
            }
            ClusterMessage::Leave { from } => {
                info!("Node {} is leaving", from);
                self.state.remove_member(&from);
            }
            ClusterMessage::Replication(sync_msg) => {
                self.handle_sync_message(sync_msg).await;
            }
        }
    }

    async fn handle_sync_message(&self, msg: crate::sync::SyncMessage) {
        use crate::sync::{Operation, SyncMessage};
        use std::collections::HashMap;

        if let SyncMessage::SyncBatch { entries, .. } = msg {
            let total_entries = entries.len();
            if total_entries == 0 {
                return;
            }

            tracing::debug!("Received {} sync entries", total_entries);

            // Filter entries (loop detection)
            let mut valid_entries = Vec::with_capacity(total_entries);
            for entry in entries {
                // Loop Detection: If we originated this entry, ignore it.
                if entry.origin_node == self.local_node.id {
                    continue;
                }

                // Cycle Detection via sequence
                if !self.state.check_and_update_origin_sequence(
                    entry.origin_node.clone(),
                    entry.origin_sequence,
                ) {
                    continue;
                }
                valid_entries.push(entry);
            }

            if valid_entries.is_empty() {
                return;
            }

            // Group entries by (database, collection) for batched application
            let mut insert_update_groups: HashMap<
                (String, String),
                Vec<(String, serde_json::Value)>,
            > = HashMap::new();
            // Versions stamped at the origin's time (card #998).
            let mut stamps: HashMap<String, u64> = HashMap::new();
            let mut other_entries = Vec::new();

            for entry in &valid_entries {
                match entry.operation {
                    Operation::Insert | Operation::Update => {
                        if let Some(data) = &entry.document_data {
                            if let Ok(doc_value) = serde_json::from_slice::<serde_json::Value>(data)
                            {
                                let key = (entry.database.clone(), entry.collection.clone());
                                stamps.insert(
                                    entry.document_key.clone(),
                                    crate::storage::collection::versioning::origin_micros(
                                        entry.hlc_ts,
                                        entry.hlc_count,
                                    ),
                                );
                                insert_update_groups
                                    .entry(key)
                                    .or_default()
                                    .push((entry.document_key.clone(), doc_value));
                            }
                        }
                    }
                    _ => {
                        other_entries.push(entry.clone());
                    }
                }
            }

            // Apply batched inserts/updates
            if let Some(storage) = &self.storage {
                let storage = storage.clone();
                let insert_update_groups = insert_update_groups;

                // Compute node topology
                let mut all_nodes: Vec<String> = self
                    .state
                    .get_all_members()
                    .iter()
                    .map(|m| m.node.address.clone())
                    .collect();
                all_nodes.sort();
                let my_addr = self.local_node.address.clone();
                let my_index = all_nodes.iter().position(|n| n == &my_addr);
                let num_nodes = all_nodes.len();

                // Spawn blocking task for RocksDB writes
                let result = tokio::task::spawn_blocking(move || {
                    for ((db_name, coll_name), docs) in insert_update_groups {
                        if let Ok(db) = storage.get_database(&db_name) {
                            if let Ok(collection) = db.get_collection(&coll_name) {
                                // SHARD-AWARE FILTERING
                                let docs_to_apply = if let Some(shard_config) = collection.get_shard_config() {
                                    if shard_config.num_shards > 0 && num_nodes > 0 {
                                        if let Some(my_idx) = my_index {
                                            let filtered: Vec<(String, serde_json::Value)> = docs
                                                .into_iter()
                                                .filter(|(doc_key, _)| {
                                                    let shard_id = crate::sharding::router::ShardRouter::route(
                                                        doc_key,
                                                        shard_config.num_shards,
                                                    );
                                                    crate::sharding::router::ShardRouter::is_shard_replica(
                                                        shard_id,
                                                        my_idx,
                                                        shard_config.replication_factor,
                                                        num_nodes,
                                                    )
                                                })
                                                .collect();
                                            filtered
                                        } else {
                                            docs
                                        }
                                    } else {
                                        docs
                                    }
                                } else {
                                    docs
                                };

                                if docs_to_apply.is_empty() {
                                    continue;
                                }

                                let doc_count = docs_to_apply.len();
                                let group_stamps = docs_to_apply
                                    .iter()
                                    .filter_map(|(k, _)| stamps.get(k).map(|ts| (k.clone(), *ts)))
                                    .collect();
                                let _ = crate::storage::collection::versioning::at_origin(group_stamps, || {
                                    crate::storage::foreign_keys::unchecked(|| collection.upsert_replicated(docs_to_apply))
                                });
                                tracing::debug!("Batch upserted {} docs to {}/{}", doc_count, db_name, coll_name);
                            }
                        }
                    }
                }).await;

                if let Err(e) = result {
                    error!("Blocking task panicked: {}", e);
                }

                // Apply non-insert/update operations
                for entry in other_entries {
                    if let Err(e) = self.apply_sync_entry(&entry) {
                        error!("Failed to apply sync entry: {}", e);
                    }
                }
            }

            info!("Applied {} sync entries", valid_entries.len());
        }
    }

    fn apply_sync_entry(&self, entry: &crate::sync::SyncEntry) -> anyhow::Result<()> {
        use crate::sync::Operation;
        if let Some(storage) = &self.storage {
            match entry.operation {
                Operation::CreateCollection => {
                    let db = storage.get_database(&entry.database)?;

                    // Extract collection type from metadata
                    let collection_type = if let Some(data) = &entry.document_data {
                        let metadata: serde_json::Value =
                            serde_json::from_slice(data).unwrap_or_default();
                        metadata
                            .get("type")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    } else {
                        None
                    };

                    // Create the collection
                    if let Err(e) =
                        db.create_collection(entry.collection.clone(), collection_type.clone())
                    {
                        // Ignore if already exists (idempotency)
                        if !e.to_string().contains("already exists") {
                            return Err(anyhow::anyhow!("Create collection failed: {}", e));
                        }
                    }

                    // Apply shard config if present
                    if let Some(data) = &entry.document_data {
                        let metadata: serde_json::Value =
                            serde_json::from_slice(data).unwrap_or_default();

                        // Set collection type
                        if let Some(ctype) = collection_type {
                            if let Ok(coll) = db.get_collection(&entry.collection) {
                                let _ = coll.set_type(&ctype);
                            }
                        }

                        // Set shard config
                        if let Some(shard_config_val) = metadata.get("shardConfig") {
                            if !shard_config_val.is_null() {
                                if let Ok(coll) = db.get_collection(&entry.collection) {
                                    let config =
                                        crate::sharding::coordinator::CollectionShardConfig {
                                            num_shards: shard_config_val
                                                .get("num_shards")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(1)
                                                as u16,
                                            shard_key: shard_config_val
                                                .get("shard_key")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("_key")
                                                .to_string(),
                                            replication_factor: shard_config_val
                                                .get("replication_factor")
                                                .and_then(|v| v.as_u64())
                                                .unwrap_or(1)
                                                as u16,
                                        };
                                    let _ = coll.set_shard_config(&config);
                                }
                            }
                        }
                    }
                }
                Operation::Insert | Operation::Update => {
                    let db = storage.get_database(&entry.database)?;
                    let collection = db.get_collection(&entry.collection)?;
                    if let Some(data) = &entry.document_data {
                        let doc_value: serde_json::Value = serde_json::from_slice(data)?;
                        let stamp = std::collections::HashMap::from([(
                            entry.document_key.clone(),
                            crate::storage::collection::versioning::origin_micros(
                                entry.hlc_ts,
                                entry.hlc_count,
                            ),
                        )]);
                        crate::storage::collection::versioning::at_origin(stamp, || {
                            crate::storage::foreign_keys::unchecked(|| {
                                collection.insert_or_replace(doc_value)
                            })
                        })?;
                    }
                }
                Operation::Delete => {
                    let db = storage.get_database(&entry.database)?;
                    let collection = db.get_collection(&entry.collection)?;
                    // Ignore error if doc doesn't exist (idempotency)
                    let stamp = std::collections::HashMap::from([(
                        entry.document_key.clone(),
                        crate::storage::collection::versioning::origin_micros(
                            entry.hlc_ts,
                            entry.hlc_count,
                        ),
                    )]);
                    let _ = crate::storage::collection::versioning::at_origin(stamp, || {
                        crate::storage::foreign_keys::unchecked(|| {
                            collection.delete(&entry.document_key)
                        })
                    });
                }
                Operation::DeleteCollection => {
                    let db = storage.get_database(&entry.database)?;
                    // Ignore error if collection doesn't exist (idempotency)
                    let _ = crate::storage::foreign_keys::unchecked(|| {
                        db.delete_collection(&entry.collection)
                    });
                }
                Operation::TruncateCollection => {
                    let db = storage.get_database(&entry.database)?;
                    if let Ok(collection) = db.get_collection(&entry.collection) {
                        // Check if sharded and truncate physical shards
                        if let Some(shard_config) = collection.get_shard_config() {
                            if shard_config.num_shards > 0 {
                                tracing::info!(
                                    "TRUNCATE: Truncating {} shards for {}.{}",
                                    shard_config.num_shards,
                                    entry.database,
                                    entry.collection
                                );
                                for shard_id in 0..shard_config.num_shards {
                                    let physical_name =
                                        format!("{}_s{}", entry.collection, shard_id);
                                    if let Ok(shard_coll) = db.get_collection(&physical_name) {
                                        let _ = crate::storage::foreign_keys::unchecked(|| {
                                            shard_coll.truncate()
                                        });
                                    }
                                }
                            }
                        }

                        let _ = crate::storage::foreign_keys::unchecked(|| collection.truncate());
                    }
                }
                Operation::CreateDatabase => {
                    // Ignore error if database already exists (idempotency)
                    let _ = storage.create_database(entry.database.clone());
                }
                Operation::DeleteDatabase => {
                    // Ignore error if database doesn't exist (idempotency)
                    let _ = storage.delete_database(&entry.database);
                }
                Operation::CreateIndex => {
                    // Index definitions replicate like any other schema change.
                    // The entry may name a physical shard this node does not
                    // hold, in which case there is nothing to do here.
                    if let Some(data) = &entry.document_data {
                        let spec: crate::storage::IndexSpec = serde_json::from_slice(data)?;
                        if let Ok(db) = storage.get_database(&entry.database) {
                            if let Ok(coll) = db.get_collection(&entry.collection) {
                                if let Err(e) = coll.apply_index_spec(&spec) {
                                    tracing::warn!(
                                        "Failed to apply replicated index '{}' on {}.{}: {}",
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
                    if let Some(data) = &entry.document_data {
                        let key: crate::storage::foreign_keys::ForeignKey =
                            serde_json::from_slice(data)?;
                        if let Ok(db) = storage.get_database(&entry.database) {
                            if let Ok(coll) = db.get_collection(&entry.collection) {
                                if let Err(e) = coll.apply_foreign_key(&key) {
                                    tracing::warn!(
                                        "Failed to apply replicated foreign key '{}' on {}.{}: {}",
                                        key.name,
                                        entry.database,
                                        entry.collection,
                                        e
                                    );
                                }
                            }
                        }
                    }
                }
                Operation::PutCounter | Operation::DropCounter => {
                    if let Ok(db) = storage.get_database(&entry.database) {
                        if let Ok(coll) = db.get_collection(&entry.collection) {
                            if let Err(e) = crate::sync::counters::apply(
                                &coll,
                                entry.operation,
                                &entry.document_key,
                                entry.document_data.as_deref(),
                            ) {
                                tracing::warn!(
                                    "Failed to apply replicated counter '{}' on {}.{}: {}",
                                    entry.document_key,
                                    entry.database,
                                    entry.collection,
                                    e
                                );
                            }
                        }
                    }
                }
                Operation::SetFieldRules
                | Operation::SetSchema
                | Operation::SetVersioning
                | Operation::SetVersionTag => {
                    if let Ok(db) = storage.get_database(&entry.database) {
                        if let Ok(coll) = db.get_collection(&entry.collection) {
                            let applied = match entry.operation {
                                Operation::SetFieldRules => coll.apply_field_rules(
                                    entry.document_data.as_deref().unwrap_or(b"[]"),
                                ),
                                Operation::SetSchema => {
                                    coll.apply_schema(entry.document_data.as_deref())
                                }
                                Operation::SetVersionTag => {
                                    coll.apply_version_tag(entry.document_data.as_deref())
                                }
                                _ => coll.apply_versioning(entry.document_data.as_deref()),
                            };
                            if let Err(e) = applied {
                                tracing::warn!(
                                    "Failed to apply replicated {:?} on {}.{}: {}",
                                    entry.operation,
                                    entry.database,
                                    entry.collection,
                                    e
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
                    if let Ok(db) = storage.get_database(&entry.database) {
                        if let Ok(coll) = db.get_collection(&entry.collection) {
                            if let Err(e) = coll.apply_foreign_key_drop(&entry.document_key) {
                                tracing::warn!(
                                    "Failed to apply replicated foreign key drop '{}' on {}.{}: {}",
                                    entry.document_key,
                                    entry.database,
                                    entry.collection,
                                    e
                                );
                            }
                        }
                    }
                }
                Operation::DropIndex => {
                    if let Some(data) = &entry.document_data {
                        let index_ref: crate::storage::IndexRef = serde_json::from_slice(data)?;
                        if let Ok(db) = storage.get_database(&entry.database) {
                            if let Ok(coll) = db.get_collection(&entry.collection) {
                                if let Err(e) =
                                    coll.apply_index_drop(index_ref.kind, &index_ref.name)
                                {
                                    tracing::warn!(
                                        "Failed to apply replicated index drop '{}' on {}.{}: {}",
                                        index_ref.name,
                                        entry.database,
                                        entry.collection,
                                        e
                                    );
                                }
                            }
                        }
                    }
                }
                _ => {
                    // PutBlobChunk / DeleteBlob: blobs replicate out-of-band via
                    // `sync::blob_replication`, not through this log.
                    tracing::debug!("Unhandled sync operation: {:?}", entry.operation);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use crate::cluster::election::Writer;
    use crate::cluster::transport::TcpTransport;

    fn manager(local: &str) -> ClusterManager {
        let node = Node::new(local.to_string(), String::new(), String::new());
        ClusterManager::new(
            node,
            ClusterState::new(local.to_string()),
            Arc::new(TcpTransport::new(String::new(), None)),
            None,
            None,
        )
    }

    /// Card #1079: a node started with peers belongs to a cluster before
    /// it has heard from any: there is no writer yet, not "itself, alone".
    #[test]
    fn a_node_with_peers_is_never_alone() {
        let m = manager("n3");
        assert_eq!(m.writer(), Writer::Alone);
        m.set_configured_peers(1);
        assert_eq!(m.cluster_size(), 2);
        assert_eq!(m.writer(), Writer::Unknown);
        m.state.add_member(
            Node::new("n1".into(), String::new(), String::new()),
            NodeStatus::Active,
        );
        m.state.add_member(
            Node::new("n2".into(), String::new(), String::new()),
            NodeStatus::Active,
        );
        assert_eq!(m.cluster_size(), 3);
        assert_eq!(m.writer(), Writer::Unknown);
    }
}
