//! Sync workers running as a node runs them (`SyncWorker::run`): their own
//! listening port, the keyfile handshake, the pull loop, a full sync, the
//! heartbeats and the shutdown, between nodes in this process.

use super::*;
use crate::sync::log::{LogEntry, SyncLog};
use serde_json::json;

struct Node {
    storage: Arc<StorageEngine>,
    log: Arc<SyncLog>,
    commands: mpsc::Sender<SyncCommand>,
    addr: String,
    done: tokio::task::JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

/// A free local address.
async fn free_address() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().to_string()
}

/// Wait (at most 15 s) for `check`.
async fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A node called `id` whose sync worker listens on a port of its own.
async fn start(id: &str, keyfile: &str) -> Node {
    let tmp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().join("data").to_str().unwrap()).unwrap());
    storage.initialize().unwrap();
    let log = Arc::new(
        SyncLog::new(
            id.to_string(),
            tmp.path().join("log").to_str().unwrap(),
            1000,
        )
        .unwrap(),
    );
    let state = Arc::new(SyncState::new(storage.clone(), id.to_string()));
    let pool = Arc::new(ConnectionPool::new(id.to_string(), keyfile.to_string()));
    let (commands, rx) = create_command_channel();
    let addr = free_address().await;
    let config = SyncConfig {
        heartbeat_interval: Duration::from_millis(100),
        dead_node_timeout: Duration::from_secs(5),
        sync_interval: Duration::from_millis(100),
        prune_interval: Some(Duration::from_millis(200)),
        ..SyncConfig::default()
    };
    let worker = SyncWorker::new(
        storage.clone(),
        state,
        pool,
        log.clone(),
        config,
        rx,
        id.to_string(),
        keyfile.to_string(),
        addr.clone(),
    );
    let done = tokio::spawn(worker.run());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while tokio::net::TcpStream::connect(&addr).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "{id} never listened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Node {
        storage,
        log,
        commands,
        addr,
        done,
        _tmp: tmp,
    }
}

fn doc(n: &Node, key: &str) -> Option<serde_json::Value> {
    n.storage
        .get_database("d")
        .ok()?
        .get_collection("c")
        .ok()?
        .get(key)
        .ok()
        .map(|d| d.to_value())
}

/// Write `key` on `n` and log it, as a handler does.
fn write(n: &Node, key: &str, value: i64) {
    let document = json!({"_key": key, "v": value});
    n.storage
        .get_database("d")
        .unwrap()
        .get_collection("c")
        .unwrap()
        .upsert_batch(vec![(key.to_string(), document.clone())])
        .unwrap();
    n.log.append(LogEntry::new_op(
        "d",
        "c",
        Operation::Insert,
        key,
        Some(serde_json::to_vec(&document).unwrap()),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workers_pull_each_others_writes_full_sync_and_shut_down() {
    let keys = tempfile::TempDir::new().unwrap();
    let keyfile = keys.path().join("cluster.key");
    std::fs::write(&keyfile, b"wire-test cluster key").unwrap();
    let keyfile = keyfile.to_str().unwrap().to_string();

    let a = start("a", &keyfile).await;
    let b = start("b", &keyfile).await;

    // `a` creates the database and collection, logged, then writes.
    a.storage.create_database("d".to_string()).unwrap();
    a.log.append(LogEntry::new_op(
        "d",
        "",
        Operation::CreateDatabase,
        "",
        None,
    ));
    a.storage
        .get_database("d")
        .unwrap()
        .create_collection("c".to_string(), None)
        .unwrap();
    a.log.append(LogEntry::new_op(
        "d",
        "c",
        Operation::CreateCollection,
        "",
        Some(serde_json::to_vec(&json!({"type": "document"})).unwrap()),
    ));
    for i in 0..5 {
        write(&a, &format!("k{i}"), i);
    }

    // `b` learns of `a` and pulls what it logged.
    b.commands
        .send(SyncCommand::AddPeer {
            node_id: "a".to_string(),
            sync_addr: a.addr.clone(),
            http_addr: String::new(),
        })
        .await
        .unwrap();
    eventually("b holds a's five writes", || {
        (0..5).all(|i| doc(&b, &format!("k{i}")).is_some())
    })
    .await;
    assert_eq!(doc(&b, "k3").unwrap()["v"], 3);

    // A later write follows on the next round; an immediate one too.
    write(&a, "later", 42);
    b.commands.send(SyncCommand::SyncNow).await.unwrap();
    eventually("b holds the later write", || {
        doc(&b, "later").is_some_and(|d| d["v"] == 42)
    })
    .await;

    // A document `a` holds but never logged reaches a node only through a
    // full sync, which copies the collections themselves.
    a.storage
        .get_database("d")
        .unwrap()
        .get_collection("c")
        .unwrap()
        .insert(json!({"_key": "unlogged", "v": 7}))
        .unwrap();
    let c = start("c", &keyfile).await;
    c.commands
        .send(SyncCommand::RequestFullSync {
            peer_addr: a.addr.clone(),
        })
        .await
        .unwrap();
    eventually("c holds a's collection, unlogged document included", || {
        doc(&c, "unlogged").is_some() && (0..5).all(|i| doc(&c, &format!("k{i}")).is_some())
    })
    .await;
    assert!(doc(&b, "unlogged").is_none(), "a pull carries only the log");

    // A peer that goes away is forgotten; the others stop when asked, and
    // keep the peers they knew.
    b.commands
        .send(SyncCommand::AddPeer {
            node_id: "ghost".to_string(),
            sync_addr: free_address().await,
            http_addr: String::new(),
        })
        .await
        .unwrap();
    b.commands
        .send(SyncCommand::RemovePeer {
            node_id: "ghost".to_string(),
        })
        .await
        .unwrap();
    for n in [&a, &b, &c] {
        n.commands.send(SyncCommand::Shutdown).await.unwrap();
    }
    for n in [a, b, c] {
        tokio::time::timeout(Duration::from_secs(15), n.done)
            .await
            .expect("the worker stops on Shutdown")
            .unwrap();
        let peers: Vec<String> = SyncState::new(n.storage.clone(), "x".to_string())
            .get_peers()
            .into_iter()
            .map(|p| p.node_id)
            .collect();
        assert!(!peers.contains(&"ghost".to_string()), "{peers:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_whose_port_is_taken_does_not_start() {
    let keys = tempfile::TempDir::new().unwrap();
    let keyfile = keys.path().join("k");
    std::fs::write(&keyfile, b"key").unwrap();
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let tmp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    let log = Arc::new(
        SyncLog::new(
            "z".to_string(),
            tmp.path().join("log").to_str().unwrap(),
            10,
        )
        .unwrap(),
    );
    let (_tx, rx) = create_command_channel();
    let worker = SyncWorker::new(
        storage.clone(),
        Arc::new(SyncState::new(storage, "z".to_string())),
        Arc::new(ConnectionPool::new(
            "z".to_string(),
            keyfile.to_str().unwrap().to_string(),
        )),
        log,
        SyncConfig::default(),
        rx,
        "z".to_string(),
        keyfile.to_str().unwrap().to_string(),
        addr,
    );
    // `run` returns at once instead of serving.
    tokio::time::timeout(Duration::from_secs(5), worker.run())
        .await
        .expect("run gives up when it cannot listen");
    drop(taken);
}
