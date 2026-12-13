//! A driver transaction opened on a node that is not the writer runs on the
//! writer (card #1074, `driver::handlers::tx_remote`): two nodes in one
//! process, a writer elected between them, and a driver connection to the
//! other one.

use serde_json::{json, Value};
use solidb::cluster::manager::ClusterManager;
use solidb::cluster::node::Node;
use solidb::cluster::state::{ClusterState, NodeStatus};
use solidb::cluster::transport::TcpTransport;
use solidb::cluster::ClusterConfig;
use solidb::driver::handlers::DriverHandler;
use solidb::driver::protocol::{
    decode_message, encode_command, Command, DriverError, IsolationLevel, Response, DRIVER_MAGIC,
};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::sharding::coordinator::ShardCoordinator;
use solidb::storage::StorageEngine;
use solidb::sync::log::SyncLog;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SECRET: &str = "driver-remote-tx-secret";
const PASSWORD: &str = "driver-remote-tx-password";
const DB: &str = "bank";

struct TestNode {
    addr: String,
    storage: Arc<StorageEngine>,
    manager: Arc<ClusterManager>,
    coord: Arc<ShardCoordinator>,
    _tmp: TempDir,
}

/// Two nodes, `n0` and `n1`, that know each other, their HTTP APIs
/// serving; each has the database `bank` with a collection `accounts`.
async fn start() -> Vec<TestNode> {
    std::env::set_var("SOLIDB_ADMIN_PASSWORD", PASSWORD);
    let mut listeners = Vec::new();
    for _ in 0..2 {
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
        solidb::server::auth::AuthService::init(&engine, None, &dir).unwrap();
        engine.create_database(DB.to_string()).unwrap();
        engine
            .get_database(DB)
            .unwrap()
            .create_collection("accounts".to_string(), None)
            .unwrap();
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
        // Heartbeats refreshed every second: a member stands for election
        // only within 5 s of its last one, however slow the machine.
        let alive = state.clone();
        tokio::spawn(async move {
            loop {
                for m in alive.get_all_members() {
                    alive.update_heartbeat(&m.node.id, m.last_sequence, None);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        let local = Node::new(id.clone(), addresses[i].clone(), addresses[i].clone());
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
        let router = create_router(
            engine,
            Some(manager.clone()),
            Some(log.clone()),
            Some(coord.clone()),
            None,
            Arc::new(ScriptStats::default()),
            None,
            None,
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
            addr: addresses[i].clone(),
            storage,
            manager,
            coord,
            _tmp: tmp,
        });
    }
    nodes
}

/// A driver server on `node`, answering on a local port.
async fn driver_on(node: &TestNode) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let storage = node.storage.clone();
    let coord = node.coord.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, peer)) = listener.accept().await else {
                return;
            };
            let storage = storage.clone();
            let coord = coord.clone();
            tokio::spawn(async move {
                let mut magic = [0u8; 14];
                if stream.read_exact(&mut magic).await.is_err() {
                    return;
                }
                let mut handler =
                    DriverHandler::new(storage, None).with_shard_coordinator(Some(coord));
                handler.handle_connection(stream, peer.to_string()).await;
            });
        }
    });
    addr
}

struct Conn(TcpStream);

impl Conn {
    async fn admin(addr: &str) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(DRIVER_MAGIC).await.unwrap();
        let mut c = Conn(stream);
        let r = c
            .send(Command::Auth {
                database: DB.to_string(),
                username: "admin".to_string(),
                password: PASSWORD.to_string(),
                api_key: None,
            })
            .await;
        assert!(matches!(r, Response::Ok { .. }), "{r:?}");
        c
    }

    async fn send(&mut self, command: Command) -> Response {
        self.0
            .write_all(&encode_command(&command).unwrap())
            .await
            .unwrap();
        let mut len = [0u8; 4];
        self.0.read_exact(&mut len).await.unwrap();
        let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
        self.0.read_exact(&mut payload).await.unwrap();
        decode_message(&payload).unwrap()
    }

    async fn begin(&mut self) -> Response {
        self.send(Command::BeginTransaction {
            database: DB.to_string(),
            isolation_level: IsolationLevel::default(),
        })
        .await
    }

    async fn in_tx(&mut self, tx: &str, command: Command) -> Response {
        self.send(Command::TransactionCommand {
            tx_id: tx.to_string(),
            command: Box::new(command),
        })
        .await
    }
}

fn insert(key: &str, document: Value) -> Command {
    Command::Insert {
        database: DB.to_string(),
        collection: "accounts".to_string(),
        key: Some(key.to_string()),
        document,
    }
}

fn doc(node: &TestNode, key: &str) -> Option<Value> {
    node.storage
        .get_database(DB)
        .unwrap()
        .get_collection("accounts")
        .unwrap()
        .get(key)
        .ok()
        .map(|d| d.data)
}

/// The writer's answer to a commit no majority holds yet.
fn no_majority(r: &Response) -> bool {
    matches!(r, Response::Error {
        error: DriverError::TransactionError(m),
    } if m.starts_with("COMMIT_UNKNOWN: ") && m.contains("stored on the writer node") && m.contains("no majority"))
}

fn tx_id(r: Response) -> String {
    match r {
        Response::Ok {
            tx_id: Some(id), ..
        } => id,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_on_the_other_node_runs_on_the_writer() {
    let nodes = start().await;
    let addr = driver_on(&nodes[1]).await;
    let mut c = Conn::admin(&addr).await;

    // Before any writer is elected there is nowhere to run it.
    match c.begin().await {
        Response::Error {
            error: DriverError::TransactionError(m),
        } => assert!(m.contains("no writer node"), "{m}"),
        other => panic!("{other:?}"),
    }

    elect(&nodes).await;

    // A document already on the writer, for the refusals below.
    nodes[0]
        .storage
        .get_database(DB)
        .unwrap()
        .get_collection("accounts")
        .unwrap()
        .insert(json!({"_key": "alice", "balance": 100}))
        .unwrap();
    let update = |key: &str, document: Value| Command::Update {
        database: DB.to_string(),
        collection: "accounts".to_string(),
        key: key.to_string(),
        document,
        merge: true,
    };
    let query = |sdbql: &str| Command::Query {
        database: DB.to_string(),
        sdbql: sdbql.to_string(),
        bind_vars: None,
        cache: false,
    };

    // Staged on the writer, then rolled back: nothing lands anywhere.
    let tx = tx_id(c.begin().await);
    match c.in_tx(&tx, insert("bob", json!({"balance": 5}))).await {
        Response::Ok { data: Some(d), .. } => assert_eq!(d["_key"], "bob", "{d}"),
        other => panic!("{other:?}"),
    }
    let r = c.in_tx(&tx, update("alice", json!({"balance": 1}))).await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    let r = c
        .in_tx(
            &tx,
            Command::Delete {
                database: DB.to_string(),
                collection: "accounts".to_string(),
                key: "alice".to_string(),
            },
        )
        .await;
    assert!(matches!(r, Response::Ok { data: None, .. }), "{r:?}");
    match c.in_tx(&tx, query("RETURN 40 + 2")).await {
        Response::Ok { data: Some(d), .. } => assert_eq!(d, json!([42])),
        other => panic!("{other:?}"),
    }
    // Only document writes and queries go to the writer.
    match c.in_tx(&tx, Command::Ping).await {
        Response::Error {
            error: DriverError::TransactionError(m),
        } => assert!(m.contains("only Insert"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(doc(&nodes[0], "bob"), None);
    let r = c
        .send(Command::RollbackTransaction { tx_id: tx.clone() })
        .await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    assert_eq!(doc(&nodes[0], "bob"), None);
    assert_eq!(doc(&nodes[0], "alice").unwrap()["balance"], 100);
    // The transaction is no longer this connection's: a second rollback is
    // a local one, for a transaction it does not have.
    let r = c.send(Command::RollbackTransaction { tx_id: tx }).await;
    assert!(matches!(r, Response::Error { .. }), "{r:?}");

    // What the writer refuses comes back: a query it cannot parse.
    let tx = tx_id(c.begin().await);
    let r = c.in_tx(&tx, query("FOR x IN")).await;
    assert!(matches!(r, Response::Error { .. }), "{r:?}");
    c.send(Command::RollbackTransaction { tx_id: tx }).await;

    // A whole transaction in one round trip: its failing step rolls it
    // back on the writer and names itself.
    let r = c
        .send(Command::RunTransaction {
            database: DB.to_string(),
            isolation_level: IsolationLevel::Serializable,
            steps: vec![
                solidb::driver::protocol::TransactionStep {
                    command: insert("carol", json!({"balance": 1})),
                    require_rows: false,
                },
                solidb::driver::protocol::TransactionStep {
                    command: query("FOR x IN"),
                    require_rows: false,
                },
            ],
        })
        .await;
    match r {
        Response::Error { error } => assert!(error.to_string().contains("step 1"), "{error}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(doc(&nodes[0], "carol"), None);

    // Last, a commit. The writer stores it, then waits for a majority to
    // hold it; no sync worker runs here, so n1 never pulls it, and the
    // writer's answer says so (after which it may step down: this is the
    // test's last transaction).
    let tx = tx_id(c.begin().await);
    let r = c.in_tx(&tx, insert("dave", json!({"balance": 7}))).await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    let r = c.in_tx(&tx, update("alice", json!({"balance": 93}))).await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    let r = c.send(Command::CommitTransaction { tx_id: tx }).await;
    assert!(no_majority(&r), "{r:?}");
    assert_eq!(doc(&nodes[0], "dave").unwrap()["balance"], 7);
    assert_eq!(doc(&nodes[0], "alice").unwrap()["balance"], 93);
}

async fn elect(nodes: &[TestNode]) {
    // Elect: both nodes run the election rounds, n0 stands first.
    for node in nodes {
        let manager = node.manager.clone();
        tokio::spawn(async move {
            loop {
                manager.election_tick(SECRET).await;
                tokio::time::sleep(solidb::cluster::election::TICK).await;
            }
        });
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let w0 = nodes[0].manager.writer();
        let w1 = nodes[1].manager.writer();
        if matches!(&w1, solidb::cluster::election::Writer::Node(n) if n == "n0")
            && matches!(&w0, solidb::cluster::election::Writer::Node(n) if n == "n0")
        {
            break;
        }
        assert!(Instant::now() < deadline, "no writer: {w0:?} / {w1:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn forwarded_http_commit_distinguishes_local_success_from_majority() {
    let nodes = start().await;
    elect(&nodes).await;
    let client = reqwest::Client::new();
    let post = |path: String, body: Value| {
        client
            .post(format!(
                "http://{}/_api/database/{DB}/transaction/{path}",
                nodes[1].addr
            ))
            .basic_auth("admin", Some(PASSWORD))
            .json(&body)
            .send()
    };
    let begin: Value = post("begin".into(), json!({"isolation_level":"serializable"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tx = begin["id"].as_str().unwrap_or_else(|| panic!("{begin}"));
    assert_eq!(begin["isolationLevel"], "Serializable");
    let staged = post(
        format!("{tx}/query"),
        json!({"query":"INSERT {_key:'op1',balance:7} INTO accounts"}),
    )
    .await
    .unwrap();
    assert!(staged.status().is_success(), "{:?}", staged.text().await);
    let response = post(format!("{tx}/commit"), json!({})).await.unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status.as_u16(), 504, "{body}");
    assert_eq!(body["commitOutcome"], "unknown");
    assert_eq!(body["localCommitted"], true);
    assert_eq!(doc(&nodes[0], "op1").unwrap()["balance"], 7);
    assert_eq!(doc(&nodes[1], "op1"), None);
}
