//! What a reshard asks the other nodes: whether the documents it moved are
//! there (their local copy goes on that answer), to move those of a removed
//! shard, and to drop the shards they no longer hold.

use super::cleanup::broadcast_cleanup_orphaned_shards;
use super::migration::verify_migrated_documents;
use super::rebalance::{
    broadcast_reshard_removed_shards, check_recent_resharding, mark_reshard_completed,
};
use super::{CollectionShardConfig, ShardAssignment, ShardTable};
use crate::cluster::manager::ClusterManager;
use crate::cluster::node::Node;
use crate::cluster::state::{ClusterState, NodeStatus};
use crate::cluster::transport::TcpTransport;
use crate::storage::StorageEngine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use tempfile::TempDir;

type Requests = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A peer that answers every request with `status` and `body`, and keeps
/// the path, the cluster secret and the body of each.
async fn peer(status: u16, body: Value) -> (String, Requests) {
    let requests = Requests::default();
    let kept = requests.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, sent: axum::Json<Value>| {
            let secret = headers["X-Cluster-Secret"].to_str().unwrap().to_string();
            kept.lock()
                .unwrap()
                .push((uri.path().to_string(), secret, sent.0));
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            async move { (status, axum::Json(body)) }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, requests)
}

/// An address nothing listens on.
async fn closed() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().to_string()
}

fn cluster(me: &str, peers: &[(&str, &str)]) -> Arc<ClusterManager> {
    let state = ClusterState::new("me".to_string());
    for (id, addr) in peers {
        let node = Node::new(id.to_string(), String::new(), addr.to_string());
        state.add_member(node, NodeStatus::Active);
    }
    Arc::new(ClusterManager::new(
        Node::new("me".to_string(), String::new(), me.to_string()),
        state,
        Arc::new(TcpTransport::new(String::new(), None)),
        None,
        None,
    ))
}

fn storage() -> (Arc<StorageEngine>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let storage = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    storage.create_database("d".to_string()).unwrap();
    (Arc::new(storage), tmp)
}

fn on(primary: &str) -> HashMap<u16, ShardAssignment> {
    let assignment = ShardAssignment {
        shard_id: 0,
        primary_node: primary.to_string(),
        replica_nodes: vec![],
    };
    HashMap::from([(0, assignment)])
}

/// The keys of `a`, `b` confirmed when shard 0 is on `primary`.
async fn verified(
    storage: &StorageEngine,
    primary: &str,
    cluster: Option<&Arc<ClusterManager>>,
) -> Vec<String> {
    let config = CollectionShardConfig {
        num_shards: 1,
        replication_factor: 1,
        shard_key: "_key".to_string(),
        zones: None,
    };
    let keys = ["a".to_string(), "b".to_string()];
    let mut found = verify_migrated_documents(
        storage,
        "d",
        "c",
        &keys,
        &config,
        &on(primary),
        "me",
        cluster,
    )
    .await;
    found.sort();
    found
}

#[tokio::test]
async fn a_moved_document_is_confirmed_only_by_the_node_that_has_it() {
    let (storage, _tmp) = storage();
    let (has_a, asked) = peer(200, json!({"found": ["a"], "missing": ["b"]})).await;
    let (refuses, _) = peer(500, json!({"found": ["a", "b"]})).await;
    let (garbled, _) = peer(200, json!("no")).await;
    let down = closed().await;
    let cluster = cluster(
        "",
        &[
            ("has_a", &has_a),
            ("refuses", &refuses),
            ("garbled", &garbled),
            ("down", &down),
        ],
    );

    assert_eq!(verified(&storage, "has_a", Some(&cluster)).await, ["a"]);
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "/_api/database/d/document/c_s0/_verify");
    assert_eq!(asked[0].2, json!({"keys": ["a", "b"]}));

    // No answer that names the document: its local copy has to stay.
    for node in ["refuses", "garbled", "down", "unknown"] {
        let found = verified(&storage, node, Some(&cluster)).await;
        assert!(found.is_empty(), "{node}: {found:?}");
    }
}

#[tokio::test]
async fn a_document_moved_to_a_local_shard_is_looked_up_there() {
    let (storage, _tmp) = storage();
    let cluster = cluster("", &[]);
    let db = storage.get_database("d").unwrap();
    db.create_collection("c_s0".to_string(), None).unwrap();
    let shard = db.get_collection("c_s0").unwrap();
    shard.insert(json!({"_key": "b"})).unwrap();
    assert_eq!(verified(&storage, "me", Some(&cluster)).await, ["b"]);
}

#[tokio::test]
async fn the_nodes_are_told_of_each_removed_shard() {
    let (ok, told) = peer(200, json!({})).await;
    let (refuses, refused) = peer(503, json!({})).await;
    let down = closed().await;
    // One node that refuses and one that is down do not stop the others.
    let cluster = cluster(&ok, &[("refuses", &refuses), ("down", &down)]);
    broadcast_reshard_removed_shards(&Some(cluster), "s3cret", "d", "c", 4, 2)
        .await
        .unwrap();
    for requests in [told, refused] {
        let requests = requests.lock().unwrap().clone();
        let removed: Vec<_> = requests
            .iter()
            .map(|(path, secret, body)| {
                assert_eq!(path, "/_api/cluster/reshard");
                assert_eq!(secret, "s3cret");
                assert_eq!(
                    (&body["database"], &body["collection"]),
                    (&json!("d"), &json!("c"))
                );
                body["removed_shard_id"].as_u64().unwrap()
            })
            .collect();
        assert_eq!(removed, [2, 3]);
    }
    broadcast_reshard_removed_shards(&None, "", "d", "c", 4, 2)
        .await
        .unwrap();
}

#[tokio::test]
async fn cleanup_drops_the_shards_held_elsewhere_and_tells_the_other_nodes() {
    let (storage, _tmp) = storage();
    let db = storage.get_database("d").unwrap();
    for name in ["c", "c_s0", "c_s1", "c_s12", "c_s012", "c_s13", "free_s0"] {
        db.create_collection(name.to_string(), None).unwrap();
    }
    let mut assignments = on("me");
    for shard_id in 1..13 {
        assignments.insert(
            shard_id,
            ShardAssignment {
                shard_id,
                primary_node: "other".to_string(),
                replica_nodes: vec![],
            },
        );
    }
    let table = ShardTable {
        database: "d".to_string(),
        collection: "c".to_string(),
        num_shards: 13,
        replication_factor: 1,
        shard_key: "_key".to_string(),
        assignments,
        version: 0,
        syncing: HashMap::new(),
        frozen: false,
        zones: None,
    };
    let (other, told) = peer(200, json!({})).await;
    let (refuses, _) = peer(500, json!({})).await;
    let down = closed().await;
    let peers = [
        ("other", other.as_str()),
        ("refuses", refuses.as_str()),
        ("down", down.as_str()),
    ];
    let cluster = Some(cluster("", &peers));
    let shards = |version| {
        let table = ShardTable {
            version,
            ..table.clone()
        };
        RwLock::new(HashMap::from([("d.c".to_string(), table)]))
    };
    let local = || {
        let mut names = db.list_collections();
        names.retain(|n| n.contains("_s"));
        names.sort();
        names
    };

    // A table no authority published removes nothing (card #1093).
    broadcast_cleanup_orphaned_shards(&storage, &None, &shards(0), "me", "s3cret")
        .await
        .unwrap();
    assert_eq!(
        local(),
        ["c_s0", "c_s012", "c_s1", "c_s12", "c_s13", "free_s0"]
    );

    broadcast_cleanup_orphaned_shards(&storage, &cluster, &shards(1), "me", "s3cret")
        .await
        .unwrap();
    assert_eq!(local(), ["c_s0", "c_s012", "c_s13", "free_s0"]);
    let told = told.lock().unwrap().clone();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].0, "/_api/cluster/cleanup");
    assert_eq!(told[0].1, "s3cret");
    assert_eq!(told[0].2[0]["collection"], "c");
}

#[test]
fn healing_waits_during_and_just_after_a_reshard() {
    let last = RwLock::new(None);
    assert!(check_recent_resharding(&AtomicBool::new(true), &last));
    let idle = AtomicBool::new(false);
    assert!(!check_recent_resharding(&idle, &last));
    mark_reshard_completed(&last);
    assert!(check_recent_resharding(&idle, &last));
}
