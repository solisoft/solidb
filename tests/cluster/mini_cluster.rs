//! Several nodes in one process: each its own storage, cluster manager,
//! shard coordinator and HTTP API on 127.0.0.1, every node a member of
//! every other's cluster state. No election or sync worker runs; the
//! members' heartbeats are refreshed every second (`keep_members_alive`),
//! so a member stays healthy however long a test takes on a slow machine
//! (it counts as dead 30 s after its last heartbeat, and stands for
//! election only within 5 s of it), unless a test marks it dead.

#![allow(dead_code)]

use solidb::cluster::manager::ClusterManager;
use solidb::cluster::node::Node;
use solidb::cluster::state::{ClusterState, NodeStatus};
use solidb::cluster::transport::TcpTransport;
use solidb::cluster::ClusterConfig;
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::sharding::coordinator::{CollectionShardConfig, ShardCoordinator, ShardTable};
use solidb::storage::StorageEngine;
use solidb::sync::log::SyncLog;
use std::sync::Arc;
use tempfile::TempDir;

pub const SECRET: &str = "mini-cluster-secret";

pub struct TestNode {
    pub id: String,
    /// `127.0.0.1:port` of its HTTP API.
    pub api: String,
    pub storage: Arc<StorageEngine>,
    pub manager: Arc<ClusterManager>,
    pub coord: Arc<ShardCoordinator>,
    pub log: Arc<SyncLog>,
    _tmp: TempDir,
}

impl TestNode {
    pub fn db(&self, name: &str) -> solidb::storage::Database {
        self.storage.get_database(name).unwrap()
    }

    /// The document `key` of the physical collection `coll` here, if any.
    pub fn doc(&self, database: &str, coll: &str, key: &str) -> Option<serde_json::Value> {
        self.storage
            .get_database(database)
            .ok()?
            .get_collection(coll)
            .ok()?
            .get(key)
            .ok()
            .map(|d| d.to_value())
    }

    pub fn count(&self, database: &str, coll: &str) -> Option<usize> {
        self.storage
            .get_database(database)
            .ok()?
            .get_collection(coll)
            .ok()
            .map(|c| c.count())
    }
}

/// Refresh every member's heartbeat each second, for as long as the
/// test's runtime lives. A status a test set (`Dead`, `Leaving`) stays.
fn keep_members_alive(state: &ClusterState) {
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            for m in state.get_all_members() {
                state.update_heartbeat(&m.node.id, m.last_sequence, None);
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
}

/// An address nothing listens on.
pub async fn dead_address() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap().to_string();
    drop(l);
    a
}

/// `n` nodes named `n0`, `n1`, … that know each other, their APIs serving.
pub async fn start(n: usize) -> Vec<TestNode> {
    let mut listeners = Vec::new();
    for _ in 0..n {
        listeners.push(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    }
    let addresses: Vec<String> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let mut nodes = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let id = format!("n{i}");
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_str().unwrap().to_string();
        let config = ClusterConfig {
            node_id: id.clone(),
            peers: vec![],
            replication_port: 0,
            keyfile: Some(SECRET.to_string()),
        };
        let engine = StorageEngine::with_cluster_config(&dir, config).unwrap();
        engine.initialize().unwrap();
        let storage = Arc::new(engine.clone());
        let log = Arc::new(SyncLog::new(id.clone(), &dir, 1000).unwrap());
        let state = ClusterState::new(id.clone());
        for (j, address) in addresses.iter().enumerate() {
            if j != i {
                state.add_member(
                    Node::new(format!("n{j}"), address.clone(), address.clone()),
                    NodeStatus::Active,
                );
            }
        }
        let local = Node::new(id.clone(), addresses[i].clone(), addresses[i].clone());
        keep_members_alive(&state);
        let manager = Arc::new(ClusterManager::new(
            local,
            state,
            Arc::new(TcpTransport::new(
                addresses[i].clone(),
                Some(SECRET.to_string()),
            )),
            Some(log.clone()),
            Some(storage.clone()),
        ));
        let coord = Arc::new(ShardCoordinator::new(
            storage.clone(),
            Some(manager.clone()),
            Some(log.clone()),
        ));
        let blobs = solidb::sharding::BlobRebalanceWorker::new(
            storage.clone(),
            coord.clone(),
            Some(manager.clone()),
            Arc::new(Default::default()),
        );
        let router = create_router(
            engine,
            Some(manager.clone()),
            Some(log.clone()),
            Some(coord.clone()),
            None,
            Arc::new(ScriptStats::default()),
            None,
            Some(Arc::new(blobs)),
            0,
        );
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        nodes.push(TestNode {
            id,
            api: addresses[i].clone(),
            storage,
            manager,
            coord,
            log,
            _tmp: tmp,
        });
    }
    nodes
}

pub fn config(num_shards: u16, replication_factor: u16, shard_key: &str) -> CollectionShardConfig {
    CollectionShardConfig {
        num_shards,
        shard_key: shard_key.to_string(),
        replication_factor,
        zones: None,
    }
}

/// `database.collection` sharded on every node, its table worked out by
/// the first node and given to the others, its shards created where the
/// table puts them.
pub async fn shard(
    nodes: &[TestNode],
    database: &str,
    collection: &str,
    cfg: &CollectionShardConfig,
    kind: Option<&str>,
) -> ShardTable {
    for n in nodes {
        let _ = n.storage.create_database(database.to_string());
        let db = n.db(database);
        db.create_collection(collection.to_string(), kind.map(str::to_string))
            .unwrap();
        db.get_collection(collection)
            .unwrap()
            .set_shard_config(cfg)
            .unwrap();
    }
    let table = nodes[0]
        .coord
        .init_collection(database, collection, cfg)
        .unwrap();
    publish(nodes, &table);
    nodes[0]
        .coord
        .create_shards(database, collection)
        .await
        .unwrap();
    table
}

/// Every node takes `table` as its own.
pub fn publish(nodes: &[TestNode], table: &ShardTable) {
    for n in nodes {
        n.coord.update_shard_table_cache(table.clone());
    }
}

/// A key of `table` whose shard has `primary` as its primary, as
/// `prefix<i>` for the first `i` that does.
pub fn key_with_primary(table: &ShardTable, primary: &str, prefix: &str) -> String {
    (0..100_000)
        .map(|i| format!("{prefix}{i}"))
        .find(|k| {
            let s = solidb::sharding::router::ShardRouter::route(k, table.num_shards);
            table.assignments[&s].primary_node == primary
        })
        .expect("a key for that primary")
}

/// The physical collection a key goes to.
pub fn physical(table: &ShardTable, key: &str) -> String {
    format!(
        "{}_s{}",
        table.collection,
        solidb::sharding::router::ShardRouter::route(key, table.num_shards)
    )
}

/// The node of `nodes` called `id`.
pub fn node<'a>(nodes: &'a [TestNode], id: &str) -> &'a TestNode {
    nodes.iter().find(|n| n.id == id).unwrap()
}
