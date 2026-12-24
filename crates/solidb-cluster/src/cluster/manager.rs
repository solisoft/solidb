use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tracing::{error, info, warn};

use super::node::Node;
use super::state::{ClusterState, NodeStatus};
use super::stats::NodeBasicStats;
use super::stats_gate::StatsGate;
use super::transport::{ClusterMessage, Transport};

/// How long a collection whose counters never move may go without a fresh
/// engine reading in the heartbeat totals.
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
    /// Every node this one has known, with its API address: the electorate.
    /// A node taken for dead leaves the members, not this: it still counts
    /// in the majority, and is reached when it comes back (as the writer,
    /// say). Only `forget_node` (the remove-node API) shrinks it.
    known: std::sync::Mutex<HashMap<String, String>>,
    /// Started on an empty data directory with peers, and its first full
    /// sync not done: it has neither the data nor the indexes yet (a unique
    /// index arrives after its collection's documents), so it takes no
    /// client write.
    joining: std::sync::atomic::AtomicBool,
    /// Set once when this node boots from an empty data directory, so shard
    /// recovery refills it from surviving replicas instead of having replicas
    /// overwrite themselves from an empty primary.
    started_empty: std::sync::atomic::AtomicBool,
    /// Durable marker file for `started_empty`, so a second restart
    /// mid-recovery does not treat a partially refilled node as healthy.
    started_empty_marker: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// The fences on this node's own commits whose documents were read
    /// back, each with `late_commits` as it was before the log was scanned.
    taken_back: std::sync::Mutex<HashMap<(String, u64), u64>>,
    /// Not before then: a document could not be taken back, and each pass
    /// reads the log again.
    take_back_after: std::sync::Mutex<Option<std::time::Instant>>,
    /// Commits logged after this node lost the term they were checked for.
    late_commits: std::sync::atomic::AtomicU64,
}

/// How long after a document could not be taken back it is tried again.
const TAKE_BACK_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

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
            known: std::sync::Mutex::new(HashMap::new()),
            joining: std::sync::atomic::AtomicBool::new(false),
            started_empty: std::sync::atomic::AtomicBool::new(false),
            started_empty_marker: std::sync::Mutex::new(None),
            local_node,
            state,
            transport,
            replication_log,
            taken_back: Default::default(),
            take_back_after: Default::default(),
            late_commits: Default::default(),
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

    /// Configure the durable marker file for `started_empty` and restore
    /// the flag if a previous recovery did not finish before restart.
    pub fn set_started_empty_marker(&self, path: std::path::PathBuf) {
        let exists = path.exists();
        *self
            .started_empty_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(path);
        if exists {
            self.started_empty
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// This node starts empty and has its data to receive (see `joining`).
    pub fn set_joining(&self, joining: bool) {
        self.joining
            .store(joining, std::sync::atomic::Ordering::SeqCst);
        if joining {
            self.started_empty
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(path) = self
                .started_empty_marker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                if let Ok(f) = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(path)
                {
                    let _ = f.sync_all();
                }
            }
        } else {
            info!("joined: this node has its data and takes writes");
        }
    }

    /// Whether this node booted from an empty data directory and has not yet
    /// completed its initial shard recovery pass.
    pub fn started_empty(&self) -> bool {
        self.started_empty.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clear `started_empty` once initial shard recovery has completed.
    pub fn clear_started_empty(&self) {
        self.started_empty
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(path) = self
            .started_empty_marker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Whether this node is still receiving its first full sync.
    pub fn is_joining(&self) -> bool {
        self.joining.load(std::sync::atomic::Ordering::SeqCst)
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
        (self.known_nodes().len() + 1).max(
            self.configured_peers
                .load(std::sync::atomic::Ordering::Relaxed)
                + 1,
        )
    }

    /// The other nodes of the cluster as far as this one ever knew, with
    /// their API addresses (see `known`).
    pub fn known_nodes(&self) -> Vec<(String, String)> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        for m in self.state.get_all_members() {
            if m.node.id != self.local_node.id {
                let entry = known.entry(m.node.id).or_default();
                if !m.node.api_address.is_empty() {
                    *entry = m.node.api_address;
                }
            }
        }
        if let Some((sync, _)) = self.sync.get() {
            for p in sync.get_peers() {
                if p.node_id != self.local_node.id {
                    let entry = known.entry(p.node_id).or_default();
                    if entry.is_empty() {
                        *entry = p.http_address;
                    }
                }
            }
        }
        known
            .iter()
            .map(|(id, a)| (id.clone(), a.clone()))
            .collect()
    }

    /// A node removed from the cluster on purpose (`remove-node`), by its
    /// id or one of its addresses: it no longer counts in the majority.
    pub fn forget_node(&self, id_or_address: &str) {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let member_id = self
            .state
            .get_all_members()
            .into_iter()
            .find(|m| m.node.address == id_or_address || m.node.api_address == id_or_address)
            .map(|m| m.node.id);
        known.retain(|id, address| {
            id != id_or_address && address != id_or_address && Some(id) != member_id.as_ref()
        });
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
        // What the full sync this node started from held counts as
        // applied: those entries are skipped when pulled, and a new writer
        // waited 15 s for a position it already had (`faults shards`).
        if let Some((sync, _)) = self.sync.get() {
            for (origin, floor) in sync.snapshot_floors() {
                let a = applied.entry(origin).or_default();
                *a = (*a).max(floor);
            }
        }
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
                .known_nodes()
                .into_iter()
                .filter(|(_, address)| !address.is_empty())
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
            let took = asked.elapsed();
            if took > super::election::TICK {
                tracing::debug!(
                    "writer election: a round ({}) took {:?}, {} answer(s) of {} peer(s)",
                    if req.renew { "renewal" } else { "candidacy" },
                    took,
                    answers.len(),
                    peers.len()
                );
            }
            self.election.on_answers(
                &req,
                asked,
                &answers,
                size,
                &self.applied_positions(),
                std::time::Instant::now(),
            );
        }
        self.take_back_fenced(secret).await;
        let behind = self
            .election
            .catch_up(&self.applied_positions(), std::time::Instant::now());
        if !behind.is_empty() {
            if let Some((_, commands)) = self.sync.get() {
                let _ = commands.try_send(crate::sync::worker::SyncCommand::SyncNow);
            }
        }
    }

    /// This node's replication log, if it keeps one.
    pub fn replication_log(&self) -> Option<Arc<crate::sync::log::SyncLog>> {
        self.replication_log.clone()
    }

    /// The term this node commits under while it is the writer (stamped on
    /// its commits' `TransactionBegin`, card #1086).
    pub fn term_if_writer(&self) -> Option<u64> {
        self.election
            .term_if_writer(self.cluster_size(), std::time::Instant::now())
    }

    /// A commit of `term` was logged. When this node no longer writes under
    /// that term (paused between its check and its log), the commit may be
    /// past a fence whose documents were already taken back: have them
    /// looked for again. Called once the commit is in the log.
    pub fn note_late_commit(&self, term: u64) {
        if self.term_if_writer() != Some(term) {
            self.late_commits
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether `origin`'s commit of `term` at `seq` was set aside.
    pub fn is_fenced(&self, origin: &str, term: u64, seq: u64) -> bool {
        self.election.is_fenced(origin, term, seq)
    }

    /// Whether this node can tell set-aside commits from the others yet.
    pub fn knows_fences(&self) -> bool {
        self.cluster_size() <= 1 || self.election.knows_fences()
    }

    /// Give up the writer's lease: this node's commits no longer reach a
    /// majority (card #1231). Returns the term stepped down from.
    pub fn step_down(&self) -> Option<u64> {
        self.election.step_down(std::time::Instant::now())
    }

    /// Give up the writer's lease only if still leading `expected`.
    pub fn step_down_if_term(&self, expected: Option<u64>) -> Option<u64> {
        self.election
            .step_down_if_term(expected, std::time::Instant::now())
    }

    /// A peer gave up its lease for `req.term`: release its promise so a
    /// successor can be elected without waiting for `PROMISE`.
    pub fn election_release(&self, req: &super::election::LeaseRelease) {
        self.election.on_release(req, std::time::Instant::now());
    }

    /// Best-effort notification to peers after stepping down voluntarily.
    /// Older nodes return 404 and fall back to waiting out `PROMISE`.
    pub async fn notify_step_down(&self, term: u64, secret: &str) {
        let req = super::election::LeaseRelease {
            term,
            candidate: self.local_node.id.clone(),
        };
        let peers: Vec<String> = self
            .known_nodes()
            .into_iter()
            .map(|(_, address)| address)
            .filter(|address| !address.is_empty())
            .collect();
        let client = crate::storage::http_client::get_http_client();
        let sends = peers.into_iter().map(|address| {
            let url = super::http::peer_url(&address, "/_api/cluster/writer-release");
            let req = &req;
            let client = client.clone();
            async move {
                let _ = client
                    .post(url)
                    .header("X-Cluster-Secret", secret)
                    .header("X-Shard-Direct", "true")
                    .json(req)
                    .timeout(super::election::TICK * 2)
                    .send()
                    .await;
            }
        });
        futures::future::join_all(sends).await;
    }

    /// Have this node pull from its peers now.
    pub fn sync_now(&self) {
        if let Some((_, commands)) = self.sync.get() {
            let _ = commands.try_send(crate::sync::worker::SyncCommand::SyncNow);
        }
    }

    /// Wait until a majority of the cluster, this node included, holds
    /// this node's log up to `position` (card #1086): the peers are asked
    /// to pull at once, and what each has pulled is what it asked for
    /// after. A commit acknowledged then survives the writer, and is in
    /// what elects the next one. Whether it got there within `wait`.
    pub async fn await_majority(
        &self,
        position: u64,
        secret: &str,
        wait: std::time::Duration,
    ) -> bool {
        let size = self.cluster_size();
        if size <= 1 {
            return true;
        }
        let needed = size / 2;
        let Some((state, _)) = self.sync.get() else {
            return false;
        };
        let peers: Vec<(String, String)> = self
            .known_nodes()
            .into_iter()
            .filter(|(_, address)| !address.is_empty())
            .collect();
        let held = |state: &crate::sync::state::SyncState| {
            peers
                .iter()
                .filter(|(id, _)| state.get_sent_sequence(id) >= position)
                .count()
        };
        if held(state) >= needed {
            return true;
        }
        let client = crate::storage::http_client::get_http_client();
        for (_, address) in &peers {
            let request = client
                .post(super::http::peer_url(address, "/_api/cluster/sync-now"))
                .header("X-Cluster-Secret", secret)
                .header("X-Shard-Direct", "true")
                .timeout(std::time::Duration::from_secs(2));
            tokio::spawn(async move {
                let _ = request.send().await;
            });
        }
        let deadline = tokio::time::Instant::now() + wait;
        let mut asked = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            if held(state) >= needed {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            // A pull already under way may have missed the commit.
            if now.duration_since(asked) >= std::time::Duration::from_millis(20) {
                asked = now;
                for (_, address) in &peers {
                    let request = client
                        .post(super::http::peer_url(address, "/_api/cluster/sync-now"))
                        .header("X-Cluster-Secret", secret)
                        .header("X-Shard-Direct", "true")
                        .timeout(std::time::Duration::from_secs(2));
                    tokio::spawn(async move {
                        let _ = request.send().await;
                    });
                }
            }
        }
    }

    /// The writer set aside commits of this node (card #1086): it
    /// committed them as a writer that then lost its place, before a
    /// majority had them, and nobody else applies them. Read back from the
    /// writer every document they wrote, and store it here as the cluster
    /// has it. Once per fence and run, and again after a commit that was
    /// logged late ([`Self::note_late_commit`]).
    async fn take_back_fenced(&self, secret: &str) {
        let fences = self.election.own_fences();
        if fences.is_empty() {
            return;
        }
        let after = *self
            .take_back_after
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if after.is_some_and(|t| std::time::Instant::now() < t) {
            return;
        }
        let Some(leader) = self
            .election
            .known_leader()
            .filter(|l| *l != self.local_node.id)
        else {
            return;
        };
        let Some(address) = self.get_node_api_address(&leader) else {
            return;
        };
        let (Some(log), Some(storage)) = (&self.replication_log, &self.storage) else {
            return;
        };
        for fence in fences {
            let id = (fence.origin.clone(), fence.term);
            // Read before the log is: a commit logged after this scan has
            // moved it, and is looked for at the next tick.
            let late = self.late_commits.load(std::sync::atomic::Ordering::Acquire);
            if self
                .taken_back
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                == Some(&late)
            {
                continue;
            }
            // The set-aside commits are the last ones of that term: near
            // the end of the log.
            let entries = log.tail(200_000);
            // Each document with the revisions those commits gave it.
            let mut keys: BTreeMap<(String, String, String), HashSet<String>> = BTreeMap::new();
            let mut i = 0;
            while i < entries.len() {
                let e = &entries[i];
                let own = e.node_id == self.local_node.id;
                let seq = e.origin_sequence.unwrap_or(e.sequence);
                let term = crate::sync::protocol::transaction_term(e.operation, e.data.as_deref());
                let writes =
                    crate::sync::protocol::transaction_writes(e.operation, e.data.as_deref());
                if let (true, Some(term), Some(n)) = (own, term, writes) {
                    if term <= fence.term && seq > fence.through {
                        for w in entries.iter().skip(i + 1).take(n) {
                            let id = (w.database.clone(), w.collection.clone(), w.key.clone());
                            let rev = w
                                .data
                                .as_deref()
                                .and_then(|d| serde_json::from_slice::<serde_json::Value>(d).ok())
                                .and_then(|d| Some(d.get("_rev")?.as_str()?.to_string()));
                            keys.entry(id).or_default().extend(rev);
                        }
                    }
                    i += 1 + n;
                    continue;
                }
                i += 1;
            }
            let lock = crate::sync::worker::origin_lock(&leader);
            let _held = lock.lock().await;
            let client = crate::storage::http_client::get_http_client();
            let mut restored = 0usize;
            let mut failed = false;
            for ((db, coll, key), revs) in &keys {
                let path = format!("/_api/database/{db}/document/{coll}/{key}");
                let Ok(answer) = client
                    .get(super::http::peer_url(&address, &path))
                    .header("X-Cluster-Secret", secret)
                    .header("X-Shard-Direct", "true")
                    .timeout(std::time::Duration::from_secs(5))
                    .send()
                    .await
                else {
                    return; // tried again next tick
                };
                let status = answer.status();
                let document = if status.is_success() {
                    match answer.json::<serde_json::Value>().await {
                        Ok(d) => Some(d),
                        Err(_) => return,
                    }
                } else if status == reqwest::StatusCode::NOT_FOUND {
                    None
                } else {
                    return;
                };
                let Ok(collection) = storage.get_collection(&format!("{db}:{coll}")) else {
                    continue;
                };
                let (own_key, revs) = (key.clone(), revs.clone());
                let written = tokio::task::spawn_blocking(move || {
                    crate::storage::foreign_keys::unchecked(|| match document {
                        Some(d) => collection
                            .restore_replicated(&own_key, d, &revs)
                            .map(|_| ()),
                        None => collection.remove_set_aside(&own_key, &revs).map(|_| ()),
                    })
                })
                .await;
                // One that fails does not hold back the others; left as it
                // was, it would differ from the cluster's for good, so the
                // fence is gone through again later.
                let error = match written {
                    Ok(Ok(())) => {
                        restored += 1;
                        continue;
                    }
                    Ok(Err(e)) => e.to_string(),
                    Err(e) => e.to_string(),
                };
                warn!("writer node: {db}:{coll}/{key} not taken back yet: {error}");
                failed = true;
            }
            if failed {
                *self
                    .take_back_after
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some(std::time::Instant::now() + TAKE_BACK_RETRY);
                continue;
            }
            self.taken_back
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, late);
            info!(
                "writer node: took back {} document(s) of the commits set aside on this node \
                 (term {}, after {}) from {}",
                restored, fence.term, fence.through, leader
            );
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

    /// The zone of every node this one knows (`--zone`), itself included;
    /// a node without one is left out (card #1130).
    pub fn node_zones(&self) -> std::collections::HashMap<String, String> {
        let mut out: std::collections::HashMap<String, String> = self
            .state
            .get_all_members()
            .into_iter()
            .filter_map(|m| m.node.zone.map(|z| (m.node.id, z)))
            .collect();
        if let Some(z) = &self.local_node.zone {
            out.insert(self.local_node.id.clone(), z.clone());
        }
        out
    }

    pub fn local_node_id(&self) -> String {
        self.local_node.id.clone()
    }

    /// Get the local node's replication address (for when node isn't in member list yet)
    pub fn get_local_address(&self) -> String {
        self.local_node.address.clone()
    }

    /// Get the HTTP API address for a node (used for scatter-gather queries)
    pub fn get_node_api_address(&self, node_id: &str) -> Option<String> {
        self.state
            .get_member(node_id)
            .map(|m| m.node.api_address)
            .filter(|a| !a.is_empty())
            .or_else(|| {
                // Taken for dead and back, as the writer say (see `known`).
                self.known_nodes()
                    .into_iter()
                    .find(|(id, a)| id == node_id && !a.is_empty())
                    .map(|(_, a)| a)
            })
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

    pub async fn start(&self) {
        info!("Starting ClusterManager for node {}", self.local_node.id);

        // Heartbeat Loop
        let transport = self.transport.clone();
        let state = self.state.clone();
        let local_node_id = self.local_node.id.clone();
        let storage_opt = self.storage.clone();
        let replication_log = self.replication_log.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            // Per-collection gate so a heartbeat only re-reads the engine for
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

                            // `stats()` was 10 engine property lookups; across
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

                // Spawn blocking task for engine writes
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
                                                    let shard_id = crate::sharding::router::ShardRouter::route_zoned(
                                                        doc_key,
                                                        shard_config.num_shards,
                                                        shard_config.zones.as_ref(),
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
                    } else if let Some(enabled) = entry
                        .document_data
                        .as_deref()
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
                        .and_then(|m| m["autoIndex"].as_bool())
                    {
                        db.system_collection(&entry.collection)?
                            .set_auto_index_override(Some(enabled))?;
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
                                            zones: shard_config_val.get("zones").and_then(|v| {
                                                serde_json::from_value(v.clone()).ok()
                                            }),
                                        };
                                    let _ = coll.set_shard_config(&config);
                                }
                            }
                        }
                    }
                }
                // Written in batches by `handle_sync_message`, never here.
                Operation::Insert | Operation::Update => {}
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
                            crate::storage::change_hook::quietly(|| {
                                collection.delete(&entry.document_key)
                            })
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
                Operation::PublishView | Operation::DropView => {
                    crate::sync::worker::apply_view(storage, entry)?
                }
                Operation::RenameDatabase => {
                    // Ignore error if already renamed (idempotency)
                    if let Some(to) =
                        crate::sync::worker::renamed_to(entry.document_data.as_deref())
                    {
                        let _ = storage.rename_database(&entry.database, &to);
                    }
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

/// What a peer's `ClusterMessage` does to this node: membership messages
/// change the member list, and a `Replication` batch is applied to storage
/// operation by operation.
#[cfg(test)]
mod message_tests {
    use super::*;
    use crate::cluster::transport::TcpTransport;
    use crate::storage::engine::StorageEngine;
    use crate::sync::{Operation, SyncEntry, SyncMessage};
    use serde_json::{json, Value};

    struct Fixture {
        manager: ClusterManager,
        storage: Arc<StorageEngine>,
        _tmp: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        let node = Node::new(
            "local".to_string(),
            "127.0.0.1:1".to_string(),
            "127.0.0.1:2".to_string(),
        );
        let manager = ClusterManager::new(
            node,
            ClusterState::new("local".to_string()),
            Arc::new(TcpTransport::new(String::new(), None)),
            None,
            Some(storage.clone()),
        );
        Fixture {
            manager,
            storage,
            _tmp: tmp,
        }
    }

    fn entry(
        origin: &str,
        seq: u64,
        database: &str,
        collection: &str,
        operation: Operation,
        key: &str,
        data: Option<Value>,
    ) -> SyncEntry {
        SyncEntry::new(
            seq,
            origin.to_string(),
            seq,
            1_700_000_000_000 + seq,
            0,
            database.to_string(),
            collection.to_string(),
            operation,
            key.to_string(),
            data.map(|d| serde_json::to_vec(&d).unwrap()),
            None,
        )
    }

    async fn apply(m: &ClusterManager, entries: Vec<SyncEntry>) {
        m.handle_message(ClusterMessage::Replication(SyncMessage::SyncBatch {
            entries,
            has_more: false,
            current_sequence: 0,
            compressed: false,
        }))
        .await;
    }

    #[tokio::test]
    async fn a_replication_batch_applies_every_kind_of_operation() {
        let f = fixture();
        let m = &f.manager;
        let e = |seq, coll: &str, op, key: &str, data| entry("peer", seq, "d", coll, op, key, data);

        // Schema first: databases and collections, one of them sharded.
        apply(
            m,
            vec![
                e(1, "", Operation::CreateDatabase, "", None),
                entry("peer", 2, "gone", "", Operation::CreateDatabase, "", None),
                e(3, "c", Operation::CreateCollection, "", Some(json!({"type": "document"}))),
                e(4, "edges", Operation::CreateCollection, "", Some(json!({"type": "edge"}))),
                e(
                    5,
                    "sh",
                    Operation::CreateCollection,
                    "",
                    Some(json!({"shardConfig": {"num_shards": 2, "shard_key": "_key", "replication_factor": 1}})),
                ),
                e(6, "sh_s0", Operation::CreateCollection, "", None),
                e(7, "sh_s1", Operation::CreateCollection, "", None),
                e(8, "doomed", Operation::CreateCollection, "", None),
                // Already there: taken as done.
                e(9, "c", Operation::CreateCollection, "", None),
            ],
        )
        .await;
        let db = f.storage.get_database("d").unwrap();
        assert!(f.storage.get_database("gone").is_ok());
        assert_eq!(db.get_collection("edges").unwrap().get_type(), "edge");
        let sharded = db.get_collection("sh").unwrap().get_shard_config().unwrap();
        assert_eq!(sharded.num_shards, 2);
        assert_eq!(sharded.shard_key, "_key");

        // Documents: applied in one batch per collection; an entry this
        // node wrote itself, or one already seen, is skipped.
        apply(
            m,
            vec![
                e(
                    10,
                    "c",
                    Operation::Insert,
                    "a",
                    Some(json!({"_key": "a", "n": 1})),
                ),
                e(
                    11,
                    "c",
                    Operation::Insert,
                    "b",
                    Some(json!({"_key": "b", "n": 2})),
                ),
                e(
                    13,
                    "sh_s0",
                    Operation::Insert,
                    "x",
                    Some(json!({"_key": "x"})),
                ),
                e(
                    14,
                    "sh_s1",
                    Operation::Insert,
                    "y",
                    Some(json!({"_key": "y"})),
                ),
                entry(
                    "local",
                    99,
                    "d",
                    "c",
                    Operation::Insert,
                    "mine",
                    Some(json!({"_key": "mine"})),
                ),
                e(
                    5,
                    "c",
                    Operation::Insert,
                    "old",
                    Some(json!({"_key": "old"})),
                ),
            ],
        )
        .await;
        let c = db.get_collection("c").unwrap();
        assert_eq!(c.get("a").unwrap().to_value()["n"], 1);
        assert_eq!(c.get("b").unwrap().to_value()["n"], 2);
        assert!(
            c.get("mine").is_err(),
            "an entry of this node's own is not applied"
        );
        assert!(
            c.get("old").is_err(),
            "an entry already seen is not applied"
        );
        assert_eq!(db.get_collection("sh_s0").unwrap().count(), 1);

        // Definitions on the collection.
        let index = crate::storage::IndexSpec::Regular {
            name: "by_n".to_string(),
            fields: vec!["n".to_string()],
            index_type: crate::storage::IndexType::Persistent,
            unique: false,
            sparse: false,
        };
        let fk = crate::storage::foreign_keys::ForeignKey {
            name: "to_edges".to_string(),
            field: "parent".to_string(),
            by: Default::default(),
            references: "edges".to_string(),
            on_delete: Default::default(),
            index: "by_parent".to_string(),
            also: Vec::new(),
        };
        apply(
            m,
            vec![
                e(20, "c", Operation::Delete, "a", None),
                // Deleting what is not there is not an error.
                e(21, "c", Operation::Delete, "never", None),
                e(22, "c", Operation::CreateIndex, "by_n", Some(serde_json::to_value(&index).unwrap())),
                e(23, "c", Operation::CreateForeignKey, "to_edges", Some(serde_json::to_value(&fk).unwrap())),
                e(24, "c", Operation::SetFieldRules, "", Some(json!([{"field": "n", "required": true}]))),
                e(
                    25,
                    "c",
                    Operation::SetSchema,
                    "",
                    Some(json!({"name": "s", "schema": {"type": "object"}, "validation_mode": "strict"})),
                ),
                e(26, "c", Operation::SetVersioning, "", Some(json!({"enabled": true}))),
                e(27, "c", Operation::SetVersionTag, "", Some(json!({"name": "v1", "micros": 123}))),
                // A bad payload is logged, and the batch goes on.
                e(28, "c", Operation::SetVersionTag, "", Some(json!({"nope": 1}))),
                e(29, "c", Operation::DropCounter, "nothing", Some(json!({"epoch": 1}))),
                // Blobs replicate elsewhere: nothing happens here.
                e(30, "c", Operation::PutBlobChunk, "blob", None),
                // Naming a collection this node does not hold: nothing to do.
                e(31, "nowhere", Operation::CreateIndex, "by_n", Some(serde_json::to_value(&index).unwrap())),
                e(32, "c", Operation::Update, "b", Some(json!({"_key": "b", "n": 3}))),
            ],
        )
        .await;
        assert!(c.get("a").is_err());
        assert_eq!(c.get("b").unwrap().to_value()["n"], 3);
        assert!(c.list_indexes().iter().any(|i| i.name == "by_n"));
        assert!(c.foreign_keys().iter().any(|k| k.name == "to_edges"));
        assert_eq!(c.field_rules().len(), 1);
        assert_eq!(c.get_json_schema().unwrap().name, "s");
        assert!(c.is_versioned());
        assert_eq!(c.version_tags(), vec![("v1".to_string(), 123)]);

        // And taken back down.
        let index_ref = crate::storage::IndexRef {
            kind: crate::storage::index::IndexKind::Regular,
            name: "by_n".to_string(),
        };
        apply(
            m,
            vec![
                e(
                    40,
                    "c",
                    Operation::DropIndex,
                    "by_n",
                    Some(serde_json::to_value(&index_ref).unwrap()),
                ),
                e(41, "c", Operation::DropForeignKey, "to_edges", None),
                e(42, "c", Operation::SetSchema, "", None),
                e(
                    43,
                    "c",
                    Operation::SetVersionTag,
                    "",
                    Some(json!({"name": "v1", "deleted": true})),
                ),
                e(
                    44,
                    "c",
                    Operation::SetVersioning,
                    "",
                    Some(json!({"enabled": false})),
                ),
                e(45, "sh", Operation::TruncateCollection, "", None),
                e(46, "c", Operation::TruncateCollection, "", None),
                e(47, "doomed", Operation::DeleteCollection, "", None),
                entry("peer", 48, "gone", "", Operation::DeleteDatabase, "", None),
                e(
                    49,
                    "c",
                    Operation::DropIndex,
                    "x",
                    Some(json!("not an index ref")),
                ),
                entry(
                    "peer",
                    50,
                    "moving",
                    "",
                    Operation::CreateDatabase,
                    "",
                    None,
                ),
                entry(
                    "peer",
                    51,
                    "moving",
                    "",
                    Operation::RenameDatabase,
                    "",
                    Some(json!({"name": "moved"})),
                ),
            ],
        )
        .await;
        assert!(f.storage.get_database("moving").is_err());
        assert!(f.storage.get_database("moved").is_ok());
        assert!(!c.list_indexes().iter().any(|i| i.name == "by_n"));
        assert!(c.foreign_keys().is_empty());
        assert!(c.get_json_schema().is_none());
        assert!(c.version_tags().is_empty());
        assert!(!c.is_versioned());
        assert_eq!(c.count(), 0);
        assert_eq!(db.get_collection("sh_s0").unwrap().count(), 0);
        assert_eq!(db.get_collection("sh_s1").unwrap().count(), 0);
        assert!(db.get_collection("doomed").is_err());
        assert!(f.storage.get_database("gone").is_err());

        // A batch with nothing new in it changes nothing.
        apply(m, vec![]).await;
        apply(
            m,
            vec![e(
                1,
                "c",
                Operation::Insert,
                "late",
                Some(json!({"_key": "late"})),
            )],
        )
        .await;
        assert!(c.get("late").is_err());
    }

    #[tokio::test]
    async fn a_batch_without_storage_is_dropped() {
        let node = Node::new("n".to_string(), String::new(), String::new());
        let m = ClusterManager::new(
            node,
            ClusterState::new("n".to_string()),
            Arc::new(TcpTransport::new(String::new(), None)),
            None,
            None,
        );
        apply(
            &m,
            vec![entry(
                "peer",
                1,
                "d",
                "c",
                Operation::CreateDatabase,
                "",
                None,
            )],
        )
        .await;
        // Seen, even though there was nowhere to apply it.
        assert!(!m
            .state
            .check_and_update_origin_sequence("peer".to_string(), 1));
    }

    #[tokio::test]
    async fn membership_messages_change_the_member_list() {
        let f = fixture();
        let m = &f.manager;
        let peer = Node::new(
            "p1".to_string(),
            // Nobody listens there: the answer to the join fails, logged.
            "127.0.0.1:9".to_string(),
            "127.0.0.1:10".to_string(),
        );
        m.handle_message(ClusterMessage::JoinRequest(peer.clone()))
            .await;
        assert!(m.state.get_member("p1").is_some());
        assert_eq!(
            m.get_node_api_address("p1").as_deref(),
            Some("127.0.0.1:10")
        );
        assert!(m.is_node_healthy("p1"));
        assert!(m.get_healthy_nodes().contains(&"p1".to_string()));

        m.handle_message(ClusterMessage::Heartbeat {
            from: "p1".to_string(),
            sequence: 7,
            stats: None,
        })
        .await;
        assert_eq!(m.state.get_member("p1").unwrap().last_sequence, 7);

        // A join answer names the cluster's other nodes; the local one is skipped.
        let p2 = Node::new("p2".to_string(), "127.0.0.1:11".to_string(), String::new());
        m.handle_message(ClusterMessage::JoinResponse {
            success: true,
            peers: vec![p2, m.local_node.clone()],
        })
        .await;
        assert!(m.state.get_member("p2").is_some());
        // A refused join adds nobody.
        let p3 = Node::new("p3".to_string(), String::new(), String::new());
        m.handle_message(ClusterMessage::JoinResponse {
            success: false,
            peers: vec![p3],
        })
        .await;
        assert!(m.state.get_member("p3").is_none());

        // Marked dead: no longer healthy, still known with its address.
        m.state.mark_status("p2", NodeStatus::Dead);
        assert!(!m.is_node_healthy("p2"));
        assert!(!m.get_healthy_nodes().contains(&"p2".to_string()));
        assert!(!m.is_node_healthy("unknown"));

        // The electorate: both peers, and this node.
        assert_eq!(m.cluster_size(), 3);
        m.handle_message(ClusterMessage::Leave {
            from: "p1".to_string(),
        })
        .await;
        assert!(m.state.get_member("p1").is_none());
        // Still known (the electorate), with its API address.
        assert_eq!(
            m.get_node_api_address("p1").as_deref(),
            Some("127.0.0.1:10")
        );
        m.forget_node("p1");
        assert!(m.get_node_api_address("p1").is_none());
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;
    use crate::cluster::transport::{open_cluster_message, TcpTransport};
    use crate::storage::engine::StorageEngine;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    const SECRET: &str = "heartbeat-test-secret-of-at-least-32-bytes";

    /// A started manager sends each live peer a signed heartbeat carrying
    /// its log position and what its collections hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_manager_sends_its_peers_a_signed_heartbeat() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        storage.create_database("d".to_string()).unwrap();
        let db = storage.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        for i in 0..3 {
            db.get_collection("c")
                .unwrap()
                .insert(serde_json::json!({"_key": format!("k{i}")}))
                .unwrap();
        }
        let log = Arc::new(
            crate::sync::log::SyncLog::new(
                "me".to_string(),
                tmp.path().join("log").to_str().unwrap(),
                16,
            )
            .unwrap(),
        );
        log.append(crate::sync::log::LogEntry::new_op(
            "d",
            "",
            crate::sync::Operation::CreateDatabase,
            "",
            None,
        ));

        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap().to_string();
        let state = ClusterState::new("me".to_string());
        state.add_member(
            Node::new("p".to_string(), peer_addr.clone(), peer_addr),
            NodeStatus::Active,
        );
        let manager = ClusterManager::new(
            Node::new(
                "me".to_string(),
                "127.0.0.1:1".to_string(),
                "127.0.0.1:2".to_string(),
            ),
            state,
            Arc::new(TcpTransport::new(
                "127.0.0.1:1".to_string(),
                Some(SECRET.to_string()),
            )),
            Some(log.clone()),
            Some(storage.clone()),
        );
        manager.start().await;

        // The first round runs at once.
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), peer.accept())
            .await
            .expect("a heartbeat within 10 s")
            .unwrap();
        let mut data = Vec::new();
        stream.read_to_end(&mut data).await.unwrap();
        match open_cluster_message(&data, Some(SECRET)).unwrap() {
            ClusterMessage::Heartbeat {
                from,
                sequence,
                stats,
            } => {
                assert_eq!(from, "me");
                assert_eq!(sequence, log.current_sequence());
                let stats = stats.expect("a node with storage sends its stats");
                assert!(stats.memory_used_mb > 0, "{stats:?}");
            }
            other => panic!("{other:?}"),
        }
        // Signed: a peer with another secret refuses it.
        assert!(
            open_cluster_message(&data, Some("another-secret-of-at-least-32-bytes!!")).is_err()
        );
    }

    /// Documents of a sharded collection replicated through the cluster
    /// bus are kept only on the nodes that hold their shard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replicated_documents_of_a_sharded_collection_stay_on_their_shards_nodes() {
        use crate::sharding::router::ShardRouter;
        use crate::sync::{Operation, SyncEntry, SyncMessage};

        let tmp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        storage.create_database("d".to_string()).unwrap();
        let db = storage.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        db.get_collection("c")
            .unwrap()
            .set_shard_config(&crate::sharding::coordinator::CollectionShardConfig {
                num_shards: 2,
                shard_key: "_key".to_string(),
                replication_factor: 1,
                zones: None,
            })
            .unwrap();
        let me = Node::new(
            "me".to_string(),
            "127.0.0.1:1".to_string(),
            "127.0.0.1:2".to_string(),
        );
        let state = ClusterState::new("me".to_string());
        state.add_member(me.clone(), NodeStatus::Active);
        state.add_member(
            Node::new(
                "p".to_string(),
                "127.0.0.1:9".to_string(),
                "127.0.0.1:10".to_string(),
            ),
            NodeStatus::Active,
        );
        let manager = ClusterManager::new(
            me,
            state,
            Arc::new(TcpTransport::new(String::new(), None)),
            None,
            Some(storage.clone()),
        );

        let keys: Vec<String> = (0..20).map(|i| format!("k{i}")).collect();
        let entries = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                SyncEntry::new(
                    i as u64 + 1,
                    "p".to_string(),
                    i as u64 + 1,
                    1_700_000_000_000,
                    0,
                    "d".to_string(),
                    "c".to_string(),
                    Operation::Insert,
                    k.clone(),
                    Some(serde_json::to_vec(&serde_json::json!({"_key": k})).unwrap()),
                    None,
                )
            })
            .collect();
        manager
            .handle_message(ClusterMessage::Replication(SyncMessage::SyncBatch {
                entries,
                has_more: false,
                current_sequence: 0,
                compressed: false,
            }))
            .await;

        // This node is the first of the two by address.
        let mine: Vec<&String> = keys
            .iter()
            .filter(|k| ShardRouter::is_shard_replica(ShardRouter::route(k, 2), 0, 1, 2))
            .collect();
        assert!(!mine.is_empty() && mine.len() < keys.len(), "{mine:?}");
        let coll = db.get_collection("c").unwrap();
        for k in &keys {
            assert_eq!(
                coll.get(k).is_ok(),
                mine.contains(&k),
                "{k} kept on this node"
            );
        }
    }
}
