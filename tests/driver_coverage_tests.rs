//! The driver protocol, command by command, over a real connection.
//!
//! Each test starts a server on a local port (a `DriverHandler` per
//! connection, with a replication log) and talks to it with raw frames, so
//! every command the protocol has is reached the way a client reaches it:
//! encoded, read off the socket, authorized, dispatched and answered. What
//! each answer says is checked, and so is what landed in storage and in the
//! replication log.

use serde_json::{json, Value};
use solidb::driver::handlers::DriverHandler;
use solidb::driver::protocol::{
    decode_message, encode_command, Command, DriverError, IsolationLevel, Response,
    TransactionStep, DRIVER_MAGIC,
};
use solidb::storage::StorageEngine;
use solidb::sync::log::SyncLog;
use solidb::sync::Operation;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PASSWORD: &str = "driver-coverage-password";
const DB: &str = "app";

struct Server {
    addr: String,
    engine: Arc<StorageEngine>,
    log: Arc<SyncLog>,
    _tmp: TempDir,
}

/// A server with database `app` holding an empty collection `docs`, the
/// admin's password set, and a replication log every connection writes to.
async fn serve() -> Server {
    std::env::set_var("SOLIDB_ADMIN_PASSWORD", PASSWORD);
    let tmp = TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let engine = Arc::new(StorageEngine::new(data.to_str().unwrap()).unwrap());
    engine.create_database("_system".to_string()).unwrap();
    solidb::server::auth::AuthService::init(&engine, None, data.to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    engine
        .get_database(DB)
        .unwrap()
        .create_collection("docs".to_string(), None)
        .unwrap();
    let log_dir = tmp.path().join("log");
    let log = Arc::new(SyncLog::new("n1".to_string(), log_dir.to_str().unwrap(), 64).unwrap());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let storage = engine.clone();
    let replication = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, peer)) = listener.accept().await else {
                return;
            };
            let storage = storage.clone();
            let replication = replication.clone();
            tokio::spawn(async move {
                let mut magic = [0u8; 14];
                if stream.read_exact(&mut magic).await.is_err() {
                    return;
                }
                let mut handler = DriverHandler::new(storage, Some(replication));
                handler.handle_connection(stream, peer.to_string()).await;
            });
        }
    });
    Server {
        addr,
        engine,
        log,
        _tmp: tmp,
    }
}

/// One driver connection, spoken to in raw frames.
struct Conn {
    stream: TcpStream,
}

impl Conn {
    async fn open(addr: &str) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(DRIVER_MAGIC).await.unwrap();
        Self { stream }
    }

    /// A connection authenticated as the admin on `app`.
    async fn admin(addr: &str) -> Self {
        let mut c = Self::open(addr).await;
        let r = c.auth(DB, "admin", PASSWORD).await;
        assert!(matches!(r, Response::Ok { .. }), "{r:?}");
        c
    }

    async fn auth(&mut self, database: &str, username: &str, password: &str) -> Response {
        self.send(Command::Auth {
            database: database.to_string(),
            username: username.to_string(),
            password: password.to_string(),
            api_key: None,
        })
        .await
    }

    async fn send_frame(&mut self, frame: &[u8]) -> Option<Response> {
        self.stream.write_all(frame).await.ok()?;
        self.read().await
    }

    async fn read(&mut self) -> Option<Response> {
        let mut len = [0u8; 4];
        self.stream.read_exact(&mut len).await.ok()?;
        let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
        self.stream.read_exact(&mut payload).await.ok()?;
        Some(decode_message::<Response>(&payload).unwrap())
    }

    async fn send(&mut self, command: Command) -> Response {
        let frame = encode_command(&command).unwrap();
        self.send_frame(&frame)
            .await
            .expect("the server closed the connection")
    }

    /// The data of an `Ok` answer (`null` when it has none).
    async fn ok(&mut self, command: Command) -> Value {
        let what = format!("{command:?}");
        match self.send(command).await {
            Response::Ok { data, .. } => data.unwrap_or(Value::Null),
            other => panic!("{what} answered {other:?}"),
        }
    }

    /// The count of an `Ok` answer.
    async fn count(&mut self, command: Command) -> usize {
        let what = format!("{command:?}");
        match self.send(command).await {
            Response::Ok { count: Some(n), .. } => n,
            other => panic!("{what} answered {other:?}"),
        }
    }

    /// The error of an answer that must be one.
    async fn err(&mut self, command: Command) -> DriverError {
        let what = format!("{command:?}");
        match self.send(command).await {
            Response::Error { error } => error,
            other => panic!("{what} should have failed, answered {other:?}"),
        }
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

/// Whether the log holds an entry for `op` on `database`/`collection`,
/// waiting up to 5 s for it (appends may be batched).
fn logged(log: &SyncLog, database: &str, collection: &str, op: Operation) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = log
            .get_entries_after(0, 100_000)
            .into_iter()
            .any(|e| e.database == database && e.collection == collection && e.operation == op);
        if found || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn coll(server: &Server, name: &str) -> solidb::storage::Collection {
    server
        .engine
        .get_database(DB)
        .unwrap()
        .get_collection(name)
        .unwrap()
}

// ============================================================================
// Databases and collections
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn databases_are_created_listed_and_dropped_and_logged() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    c.ok(Command::CreateDatabase { name: s("extra") }).await;
    let dbs = c.ok(Command::ListDatabases).await;
    let names: Vec<&str> = dbs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(names.contains(&"extra") && names.contains(&DB), "{names:?}");
    assert!(logged(&server.log, "extra", "", Operation::CreateDatabase));

    // A second create of the same name is refused.
    let e = c.err(Command::CreateDatabase { name: s("extra") }).await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    c.ok(Command::DeleteDatabase { name: s("extra") }).await;
    assert!(server.engine.get_database("extra").is_err());
    assert!(logged(&server.log, "extra", "", Operation::DeleteDatabase));
    let e = c.err(Command::DeleteDatabase { name: s("extra") }).await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn collections_are_created_listed_counted_and_dropped() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    c.ok(Command::CreateCollection {
        database: s(DB),
        name: s("links"),
        collection_type: Some(s("edge")),
    })
    .await;
    assert!(logged(
        &server.log,
        DB,
        "links",
        Operation::CreateCollection
    ));
    let e = c
        .err(Command::CreateCollection {
            database: s("nope"),
            name: s("x"),
            collection_type: None,
        })
        .await;
    assert!(e.to_string().contains("nope"), "{e}");

    // A credential collection exists but is never listed.
    server
        .engine
        .get_database(DB)
        .unwrap()
        .get_or_create_system_collection("_env")
        .unwrap();
    let listed = c.ok(Command::ListCollections { database: s(DB) }).await;
    let mut names: Vec<String> = serde_json::from_value(listed).unwrap();
    names.sort();
    assert_eq!(names, ["docs", "links"]);
    let e = c
        .err(Command::ListCollections {
            database: s("nope"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    coll(&server, "docs").insert(json!({"_key": "a"})).unwrap();
    let stats = c
        .ok(Command::CollectionStats {
            database: s(DB),
            name: s("docs"),
        })
        .await;
    assert_eq!(stats["document_count"], 1, "{stats}");
    for (database, name) in [(DB, "missing"), ("nope", "docs")] {
        let e = c
            .err(Command::CollectionStats {
                database: s(database),
                name: s(name),
            })
            .await;
        assert!(matches!(e, DriverError::DatabaseError(_)));
    }

    c.ok(Command::DeleteCollection {
        database: s(DB),
        name: s("links"),
    })
    .await;
    assert!(server
        .engine
        .get_database(DB)
        .unwrap()
        .get_collection("links")
        .is_err());
    assert!(logged(
        &server.log,
        DB,
        "links",
        Operation::DeleteCollection
    ));
    for (database, name) in [(DB, "links"), ("nope", "links")] {
        let e = c
            .err(Command::DeleteCollection {
                database: s(database),
                name: s(name),
            })
            .await;
        assert!(matches!(e, DriverError::DatabaseError(_)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_maintenance_commands() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let docs = coll(&server, "docs");
    for i in 0..3 {
        docs.insert(json!({"_key": format!("k{i}"), "n": i}))
            .unwrap();
    }
    let at = |name: &str| (s(DB), s(name));

    // Export answers every document; import adds a batch and logs it.
    let (database, collection) = at("docs");
    let exported = c
        .ok(Command::ExportCollection {
            database,
            collection,
        })
        .await;
    let mut keys: Vec<&str> = exported
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["_key"].as_str().unwrap())
        .collect();
    keys.sort();
    assert_eq!(keys, ["k0", "k1", "k2"]);
    let (database, collection) = at("docs");
    let n = c
        .count(Command::ImportCollection {
            database,
            collection,
            documents: vec![
                json!({"_key": "i1", "n": 10}),
                json!({"_key": "i2", "n": 11}),
            ],
        })
        .await;
    assert_eq!(n, 2);
    assert_eq!(docs.get("i2").unwrap().data["n"], 11);
    assert!(logged(&server.log, DB, "docs", Operation::Insert));
    let (database, collection) = at("docs");
    let e = c
        .err(Command::ImportCollection {
            database,
            collection,
            documents: vec![json!({"_key": "i1"})],
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    // Recount, compact and the sharding of a plain collection.
    let (database, collection) = at("docs");
    assert_eq!(
        c.count(Command::RecountCollection {
            database,
            collection
        })
        .await,
        5
    );
    let (database, collection) = at("docs");
    c.ok(Command::CompactCollection {
        database,
        collection,
    })
    .await;
    assert_eq!(docs.count(), 5);
    let (database, collection) = at("docs");
    assert_eq!(
        c.ok(Command::GetCollectionSharding {
            database,
            collection
        })
        .await,
        Value::Null
    );
    // Repair needs a shard coordinator, which this server has none of.
    let (database, collection) = at("docs");
    let e = c
        .err(Command::RepairCollection {
            database,
            collection,
        })
        .await;
    assert!(e.to_string().contains("coordinator"), "{e}");

    // Every one of them on a collection that does not exist.
    for command in [
        Command::ExportCollection {
            database: s(DB),
            collection: s("missing"),
        },
        Command::ImportCollection {
            database: s(DB),
            collection: s("missing"),
            documents: vec![],
        },
        Command::RecountCollection {
            database: s(DB),
            collection: s("missing"),
        },
        Command::CompactCollection {
            database: s(DB),
            collection: s("missing"),
        },
        Command::TruncateCollection {
            database: s(DB),
            collection: s("missing"),
        },
        Command::GetCollectionSharding {
            database: s(DB),
            collection: s("missing"),
        },
        Command::PruneCollection {
            database: s(DB),
            collection: s("missing"),
            older_than: Some(s("2000-01-01T00:00:00Z")),
        },
        Command::GetCollectionSchema {
            database: s(DB),
            collection: s("missing"),
        },
        Command::SetCollectionSchema {
            database: s(DB),
            collection: s("missing"),
            schema: json!({}),
        },
        Command::DeleteCollectionSchema {
            database: s(DB),
            collection: s("missing"),
        },
        Command::GetFieldRules {
            database: s(DB),
            collection: s("missing"),
        },
        Command::SetFieldRules {
            database: s(DB),
            collection: s("missing"),
            rules: vec![],
        },
        Command::RebuildIndexes {
            database: s(DB),
            collection: s("missing"),
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("missing"), "{e}");
    }

    // A truncate empties it, and is logged for the peers.
    let (database, collection) = at("docs");
    c.ok(Command::TruncateCollection {
        database,
        collection,
    })
    .await;
    assert_eq!(docs.count(), 0);
    assert!(logged(
        &server.log,
        DB,
        "docs",
        Operation::TruncateCollection
    ));

    // An empty collection exports as an empty array.
    let (database, collection) = at("docs");
    assert_eq!(
        c.ok(Command::ExportCollection {
            database,
            collection
        })
        .await,
        json!([])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn schemas_and_field_rules_are_set_read_and_removed() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    assert_eq!(
        c.ok(Command::GetCollectionSchema {
            database: s(DB),
            collection: s("docs"),
        })
        .await,
        Value::Null
    );
    let e = c
        .err(Command::SetCollectionSchema {
            database: s(DB),
            collection: s("docs"),
            schema: json!("not a schema"),
        })
        .await;
    assert!(e.to_string().contains("Invalid schema"), "{e}");
    c.ok(Command::SetCollectionSchema {
        database: s(DB),
        collection: s("docs"),
        schema: json!({
            "name": "docs-v1",
            "validation_mode": "strict",
            "schema": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }
        }),
    })
    .await;
    let schema = c
        .ok(Command::GetCollectionSchema {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(schema.to_string().contains("required"), "{schema}");
    // The schema is enforced on a driver insert.
    let e = c
        .err(Command::Insert {
            database: s(DB),
            collection: s("docs"),
            key: None,
            document: json!({"other": 1}),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    c.ok(Command::DeleteCollectionSchema {
        database: s(DB),
        collection: s("docs"),
    })
    .await;
    assert_eq!(
        c.ok(Command::GetCollectionSchema {
            database: s(DB),
            collection: s("docs"),
        })
        .await,
        Value::Null
    );
    c.ok(Command::Insert {
        database: s(DB),
        collection: s("docs"),
        key: None,
        document: json!({"other": 1}),
    })
    .await;

    // Field rules.
    let rules: Vec<solidb::storage::field_rules::FieldRule> =
        serde_json::from_value(json!([{"field": "age", "type": "number", "min": 0}])).unwrap();
    let set = c
        .ok(Command::SetFieldRules {
            database: s(DB),
            collection: s("docs"),
            rules,
        })
        .await;
    assert_eq!(set["rules"][0]["field"], "age", "{set}");
    let got = c
        .ok(Command::GetFieldRules {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert_eq!(got["rules"].as_array().unwrap().len(), 1, "{got}");
    let e = c
        .err(Command::Insert {
            database: s(DB),
            collection: s("docs"),
            key: None,
            document: json!({"age": -3}),
        })
        .await;
    assert!(e.to_string().contains("age"), "{e}");
}

// ============================================================================
// Columnar collections
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn columnar_collections_over_the_driver() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let cc = |name: &str| (s(DB), s(name));

    let e = c
        .err(Command::CreateColumnar {
            database: s(DB),
            name: s("m"),
            columns: vec![json!({"name": "x"})],
        })
        .await;
    assert!(e.to_string().contains("Invalid column definition"), "{e}");
    let e = c
        .err(Command::CreateColumnar {
            database: s("nope"),
            name: s("m"),
            columns: vec![],
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    c.ok(Command::CreateColumnar {
        database: s(DB),
        name: s("m"),
        columns: vec![
            json!({"name": "host", "data_type": "string", "nullable": false}),
            json!({"name": "cpu", "data_type": "float64", "nullable": false}),
        ],
    })
    .await;
    let listed = c.ok(Command::ListColumnar { database: s(DB) }).await;
    assert!(listed.to_string().contains("\"m\""), "{listed}");
    let e = c
        .err(Command::ListColumnar {
            database: s("nope"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    let (database, collection) = cc("m");
    let info = c
        .ok(Command::GetColumnar {
            database,
            collection,
        })
        .await;
    assert!(info.to_string().contains("cpu"), "{info}");
    let (database, collection) = cc("missing");
    c.err(Command::GetColumnar {
        database,
        collection,
    })
    .await;

    let (database, collection) = cc("m");
    let n = c
        .count(Command::InsertColumnar {
            database,
            collection,
            rows: vec![
                json!({"host": "a", "cpu": 1.0}),
                json!({"host": "a", "cpu": 3.0}),
                json!({"host": "b", "cpu": 5.0}),
            ],
        })
        .await;
    assert_eq!(n, 3);
    let (database, collection) = cc("missing");
    c.err(Command::InsertColumnar {
        database,
        collection,
        rows: vec![json!({"host": "a"})],
    })
    .await;

    // Aggregates: plain, filtered, grouped, and the malformed ones.
    let (database, collection) = cc("m");
    let agg = c
        .ok(Command::AggregateColumnar {
            database,
            collection,
            aggregations: vec![json!({"column": "cpu", "op": "SUM"})],
            group_by: None,
            filter: None,
        })
        .await;
    assert_eq!(agg[0]["cpu_sum"].as_f64(), Some(9.0), "{agg}");
    let (database, collection) = cc("m");
    let agg = c
        .ok(Command::AggregateColumnar {
            database,
            collection,
            aggregations: vec![json!({"column": "cpu", "op": "MAX"})],
            group_by: None,
            filter: Some(json!({"column": "host", "op": "EQ", "value": "a"}).to_string()),
        })
        .await;
    assert_eq!(agg[0]["cpu_max"].as_f64(), Some(3.0), "{agg}");
    let (database, collection) = cc("m");
    let grouped = c
        .ok(Command::AggregateColumnar {
            database,
            collection,
            aggregations: vec![json!({"column": "cpu", "op": "COUNT"})],
            group_by: Some(vec![s("host")]),
            filter: None,
        })
        .await;
    assert_eq!(grouped.as_array().unwrap().len(), 2, "{grouped}");
    let (database, collection) = cc("m");
    let e = c
        .err(Command::AggregateColumnar {
            database,
            collection,
            aggregations: vec![json!({"column": "cpu", "op": "MEDIAN"})],
            group_by: None,
            filter: None,
        })
        .await;
    assert!(e.to_string().contains("MEDIAN"), "{e}");
    let (database, collection) = cc("missing");
    c.err(Command::AggregateColumnar {
        database,
        collection,
        aggregations: vec![],
        group_by: None,
        filter: None,
    })
    .await;

    // Row queries: projected, filtered, ordered, paged.
    let (database, collection) = cc("m");
    let rows = c
        .ok(Command::QueryColumnar {
            database,
            collection,
            columns: Some(vec![s("cpu")]),
            filter: Some(json!({"column": "cpu", "op": "GT", "value": 1.5}).to_string()),
            order_by: Some(s("cpu")),
            limit: Some(1),
            offset: Some(1),
        })
        .await;
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["cpu"].as_f64(), Some(5.0), "{rows:?}");
    let (database, collection) = cc("m");
    let all = c
        .ok(Command::QueryColumnar {
            database,
            collection,
            columns: None,
            filter: Some(s("  ")),
            order_by: None,
            limit: Some(0),
            offset: None,
        })
        .await;
    assert_eq!(all.as_array().unwrap().len(), 3, "{all}");
    let (database, collection) = cc("m");
    let e = c
        .err(Command::QueryColumnar {
            database,
            collection,
            columns: None,
            filter: Some(s("{not json")),
            order_by: None,
            limit: None,
            offset: None,
        })
        .await;
    assert!(e.to_string().contains("Invalid filter JSON"), "{e}");

    // Indexes on a column.
    let (database, collection) = cc("m");
    c.ok(Command::CreateColumnarIndex {
        database,
        collection,
        column: s("host"),
    })
    .await;
    let (database, collection) = cc("m");
    let indexes = c
        .ok(Command::ListColumnarIndexes {
            database,
            collection,
        })
        .await;
    assert!(indexes.to_string().contains("host"), "{indexes}");
    let (database, collection) = cc("m");
    c.ok(Command::DeleteColumnarIndex {
        database,
        collection,
        column: s("host"),
    })
    .await;
    let (database, collection) = cc("m");
    let indexes = c
        .ok(Command::ListColumnarIndexes {
            database,
            collection,
        })
        .await;
    assert!(!indexes.to_string().contains("host"), "{indexes}");
    let (database, collection) = cc("missing");
    c.err(Command::CreateColumnarIndex {
        database,
        collection,
        column: s("host"),
    })
    .await;
    let (database, collection) = cc("missing");
    c.err(Command::ListColumnarIndexes {
        database,
        collection,
    })
    .await;
    let (database, collection) = cc("m");
    c.err(Command::DeleteColumnarIndex {
        database,
        collection,
        column: s("host"),
    })
    .await;

    // Column changes.
    let (database, collection) = cc("m");
    c.ok(Command::AddColumnarColumn {
        database,
        collection,
        column: json!({"name": "mem", "data_type": "int64", "nullable": false}),
    })
    .await;
    let (database, collection) = cc("m");
    let e = c
        .err(Command::AddColumnarColumn {
            database,
            collection,
            column: json!({"bad": true}),
        })
        .await;
    assert!(e.to_string().contains("Invalid column definition"), "{e}");
    let (database, collection) = cc("m");
    c.ok(Command::RenameColumnarColumn {
        database,
        collection,
        column: s("mem"),
        name: s("memory"),
    })
    .await;
    let (database, collection) = cc("m");
    let info = c
        .ok(Command::GetColumnar {
            database,
            collection,
        })
        .await;
    assert!(info.to_string().contains("memory"), "{info}");
    let (database, collection) = cc("m");
    c.ok(Command::DropColumnarColumn {
        database,
        collection,
        column: s("memory"),
    })
    .await;
    let (database, collection) = cc("m");
    let e = c
        .err(Command::DropColumnarColumn {
            database,
            collection,
            column: s("memory"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    // Retention, compaction.
    let (database, collection) = cc("m");
    c.ok(Command::SetColumnarRetention {
        database,
        collection,
        seconds: Some(3600),
    })
    .await;
    let (database, collection) = cc("missing");
    c.err(Command::SetColumnarRetention {
        database,
        collection,
        seconds: None,
    })
    .await;
    let (database, collection) = cc("m");
    let compacted = c
        .ok(Command::CompactColumnar {
            database,
            collection,
        })
        .await;
    assert!(compacted.get("blocks_before").is_some(), "{compacted}");
    let (database, collection) = cc("missing");
    c.err(Command::CompactColumnar {
        database,
        collection,
    })
    .await;

    // Row deletes: by filter, by ids, and neither.
    let (database, collection) = cc("m");
    let n = c
        .count(Command::DeleteColumnarRows {
            database,
            collection,
            ids: None,
            filter: Some(json!({"column": "host", "op": "EQ", "value": "b"}).to_string()),
        })
        .await;
    assert_eq!(n, 1);
    let (database, collection) = cc("m");
    let e = c
        .err(Command::DeleteColumnarRows {
            database,
            collection,
            ids: None,
            filter: Some(s("{oops")),
        })
        .await;
    assert!(e.to_string().contains("Invalid filter JSON"), "{e}");
    let (database, collection) = cc("m");
    let e = c
        .err(Command::DeleteColumnarRows {
            database,
            collection,
            ids: None,
            filter: None,
        })
        .await;
    assert!(e.to_string().contains("either 'ids' or 'filter'"), "{e}");
    // The driver answers a count, not the ids: take them from a direct insert.
    let ids = solidb::sync::columnar::insert(
        &server.engine.get_database(DB).unwrap(),
        None,
        "m",
        vec![json!({"host": "c", "cpu": 7.0})],
    )
    .unwrap();
    assert_eq!(ids.len(), 1);
    let (database, collection) = cc("m");
    let n = c
        .count(Command::DeleteColumnarRows {
            database,
            collection,
            ids: Some(vec![ids[0].clone()]),
            filter: None,
        })
        .await;
    assert_eq!(n, 1);

    // Truncate, then drop.
    let (database, collection) = cc("m");
    c.ok(Command::TruncateColumnar {
        database,
        collection,
    })
    .await;
    let (database, collection) = cc("m");
    let rows = c
        .ok(Command::QueryColumnar {
            database,
            collection,
            columns: None,
            filter: None,
            order_by: None,
            limit: None,
            offset: None,
        })
        .await;
    assert_eq!(rows, json!([]));
    let (database, collection) = cc("missing");
    c.err(Command::TruncateColumnar {
        database,
        collection,
    })
    .await;
    let (database, collection) = cc("m");
    c.ok(Command::DeleteColumnar {
        database,
        collection,
    })
    .await;
    let (database, collection) = cc("m");
    c.err(Command::DeleteColumnar {
        database,
        collection,
    })
    .await;
    let e = c
        .err(Command::DeleteColumnar {
            database: s("nope"),
            collection: s("m"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
}

// ============================================================================
// Indexes
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn persistent_and_fulltext_indexes_are_created_listed_and_dropped() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let docs = coll(&server, "docs");
    docs.insert(json!({"_key": "a", "email": "a@x", "body": "quick brown fox"}))
        .unwrap();

    let built = c
        .ok(Command::CreateIndex {
            database: s(DB),
            collection: s("docs"),
            name: s("by_email"),
            fields: vec![s("email")],
            unique: true,
            sparse: false,
        })
        .await;
    assert!(built.is_object(), "{built}");
    let e = c
        .err(Command::CreateIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("x"),
            fields: vec![s("email")],
            unique: false,
            sparse: false,
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");
    let listed = c
        .ok(Command::ListIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(listed.to_string().contains("by_email"), "{listed}");
    let e = c
        .err(Command::ListIndexes {
            database: s(DB),
            collection: s("missing"),
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");

    // The unique index refuses a duplicate over the driver.
    let e = c
        .err(Command::Insert {
            database: s(DB),
            collection: s("docs"),
            key: Some(s("b")),
            document: json!({"email": "a@x"}),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    let report = c
        .ok(Command::CheckIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(report.is_object(), "{report}");
    let e = c
        .err(Command::CheckIndexes {
            database: s(DB),
            collection: s("missing"),
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");

    let rebuilt = c
        .ok(Command::RebuildIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(!rebuilt.is_null(), "{rebuilt}");

    // DeleteIndex finds each kind by name: persistent, fulltext, geo, TTL.
    docs.create_fulltext_index(s("ft_body"), vec![s("body")], None)
        .unwrap();
    for name in ["by_email", "ft_body"] {
        c.ok(Command::DeleteIndex {
            database: s(DB),
            collection: s("docs"),
            name: s(name),
        })
        .await;
    }
    assert!(docs.list_fulltext_indexes().is_empty());
    c.ok(Command::CreateGeoIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("geo"),
        field: s("loc"),
    })
    .await;
    c.ok(Command::CreateTtlIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("ttl"),
        field: s("at"),
        expire_after_seconds: 60,
    })
    .await;
    for name in ["geo", "ttl"] {
        c.ok(Command::DeleteIndex {
            database: s(DB),
            collection: s("docs"),
            name: s(name),
        })
        .await;
    }
    assert!(docs.list_geo_indexes().is_empty());
    assert!(docs.list_ttl_indexes().is_empty());
    let e = c
        .err(Command::DeleteIndex {
            database: s(DB),
            collection: s("docs"),
            name: s("nothing"),
        })
        .await;
    assert!(e.to_string().contains("'nothing' not found"), "{e}");
    let e = c
        .err(Command::DeleteIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("x"),
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn geo_and_ttl_indexes_answer_their_queries() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let docs = coll(&server, "docs");
    for (key, lat, lon) in [
        ("paris", 48.85, 2.35),
        ("lyon", 45.76, 4.84),
        ("nyc", 40.71, -74.0),
    ] {
        docs.insert(json!({"_key": key, "loc": {"lat": lat, "lon": lon}}))
            .unwrap();
    }
    let near = |radius: Option<f64>, limit: Option<i32>| Command::GeoNear {
        database: s(DB),
        collection: s("docs"),
        field: s("loc"),
        latitude: 48.85,
        longitude: 2.35,
        radius,
        limit,
    };
    // Without the index there is nothing to answer from.
    let e = c.err(near(None, None)).await;
    assert!(e.to_string().contains("Geo index not found"), "{e}");
    let e = c
        .err(Command::GeoWithin {
            database: s(DB),
            collection: s("docs"),
            field: s("loc"),
            polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)],
        })
        .await;
    assert!(e.to_string().contains("Geo index not found"), "{e}");

    c.ok(Command::CreateGeoIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("geo"),
        field: s("loc"),
    })
    .await;
    let e = c
        .err(Command::CreateGeoIndex {
            database: s(DB),
            collection: s("docs"),
            name: s("geo"),
            field: s("loc"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    let listed = c
        .ok(Command::ListGeoIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(listed.to_string().contains("geo"), "{listed}");

    let nearest = c.ok(near(None, Some(2))).await;
    let text = nearest.to_string();
    assert_eq!(nearest.as_array().unwrap().len(), 2, "{text}");
    assert!(text.contains("paris") && text.contains("lyon"), "{text}");
    // Within 1000 km of Paris: Paris and Lyon, cut to one by the limit.
    let within = c.ok(near(Some(1_000_000.0), Some(1))).await;
    assert_eq!(within.as_array().unwrap().len(), 1, "{within}");
    assert!(within.to_string().contains("paris"), "{within}");
    let within = c.ok(near(Some(1_000_000.0), None)).await;
    assert_eq!(within.as_array().unwrap().len(), 2, "{within}");

    // A polygon around France.
    let france = vec![(41.0, -5.0), (51.5, -5.0), (51.5, 9.0), (41.0, 9.0)];
    let inside = c
        .ok(Command::GeoWithin {
            database: s(DB),
            collection: s("docs"),
            field: s("loc"),
            polygon: france,
        })
        .await;
    let text = inside.to_string();
    assert_eq!(inside.as_array().unwrap().len(), 2, "{text}");
    assert!(!text.contains("nyc"), "{text}");
    let e = c
        .err(Command::GeoWithin {
            database: s(DB),
            collection: s("docs"),
            field: s("loc"),
            polygon: vec![(0.0, 0.0); 10_001],
        })
        .await;
    assert!(e.to_string().contains("the limit is 10000"), "{e}");
    let e = c
        .err(Command::GeoWithin {
            database: s(DB),
            collection: s("docs"),
            field: s("loc"),
            polygon: vec![(0.0, 0.0), (f64::NAN, 1.0), (1.0, 1.0)],
        })
        .await;
    assert!(e.to_string().contains("finite"), "{e}");

    c.ok(Command::DeleteGeoIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("geo"),
    })
    .await;
    let e = c
        .err(Command::DeleteGeoIndex {
            database: s(DB),
            collection: s("docs"),
            name: s("geo"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    // TTL indexes.
    c.ok(Command::CreateTtlIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("expiry"),
        field: s("created"),
        expire_after_seconds: 3600,
    })
    .await;
    let e = c
        .err(Command::CreateTtlIndex {
            database: s(DB),
            collection: s("docs"),
            name: s("expiry"),
            field: s("created"),
            expire_after_seconds: 3600,
        })
        .await;
    assert!(e.to_string().contains("already exists"), "{e}");
    let listed = c
        .ok(Command::ListTtlIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(listed.to_string().contains("expiry"), "{listed}");
    c.ok(Command::DeleteTtlIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("expiry"),
    })
    .await;
    c.err(Command::DeleteTtlIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("expiry"),
    })
    .await;

    // Each of them on a collection that does not exist.
    for command in [
        Command::CreateGeoIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("g"),
            field: s("loc"),
        },
        Command::ListGeoIndexes {
            database: s(DB),
            collection: s("missing"),
        },
        Command::DeleteGeoIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("g"),
        },
        Command::GeoNear {
            database: s(DB),
            collection: s("missing"),
            field: s("loc"),
            latitude: 0.0,
            longitude: 0.0,
            radius: None,
            limit: None,
        },
        Command::GeoWithin {
            database: s(DB),
            collection: s("missing"),
            field: s("loc"),
            polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)],
        },
        Command::CreateTtlIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("t"),
            field: s("at"),
            expire_after_seconds: 1,
        },
        Command::ListTtlIndexes {
            database: s(DB),
            collection: s("missing"),
        },
        Command::DeleteTtlIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("t"),
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("missing"), "{e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn vector_indexes_search_quantize_and_mix_with_text() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let docs = coll(&server, "docs");
    for i in 0..30 {
        let kind = if i % 2 == 0 { "even" } else { "odd" };
        docs.insert(json!({
            "_key": format!("v{i}"),
            "kind": kind,
            "text": if i == 3 { "rare unicorn" } else { "common words" },
            "emb": [1.0, i as f32 * 0.1, 0.5],
        }))
        .unwrap();
    }
    let create = |name: &str, metric: Option<&str>| Command::CreateVectorIndex {
        database: s(DB),
        collection: s("docs"),
        name: s(name),
        field: s("emb"),
        dimensions: 3,
        metric: metric.map(s),
        ef_construction: Some(64),
        m: Some(8),
    };
    c.ok(create("vec", Some("cosine"))).await;
    let e = c.err(create("vec", None)).await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    // An unknown metric falls back to the default rather than failing.
    c.ok(create("vec2", Some("no-such-metric"))).await;
    let listed = c
        .ok(Command::ListVectorIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    let text = listed.to_string();
    assert!(text.contains("vec") && text.contains("vec2"), "{text}");

    let search = |filter: Option<&str>, limit: Option<i32>| Command::VectorSearch {
        database: s(DB),
        collection: s("docs"),
        index_name: s("vec"),
        vector: vec![1.0, 0.0, 0.5],
        limit,
        ef_search: Some(50),
        filter: filter.map(s),
    };
    let found = c.ok(search(None, Some(3))).await;
    let rows = found.as_array().unwrap();
    assert_eq!(rows.len(), 3, "{found}");
    assert!(found.to_string().contains("v0"), "{found}");
    let filtered = c.ok(search(Some(r#"{"kind": "odd"}"#), Some(4))).await;
    let rows = filtered.as_array().unwrap();
    assert_eq!(rows.len(), 4, "{filtered}");
    for row in rows {
        assert_eq!(row["document"]["kind"], "odd", "{row}");
        assert!(row["doc_key"].as_str().is_some(), "{row}");
    }
    let e = c.err(search(Some("[1, 2]"), None)).await;
    assert!(e.to_string().contains("JSON object"), "{e}");
    // A blank filter is no filter.
    let blank = c.ok(search(Some("   "), None)).await;
    assert_eq!(blank.as_array().unwrap().len(), 10, "{blank}");
    let e = c
        .err(Command::VectorSearch {
            database: s(DB),
            collection: s("docs"),
            index_name: s("nope"),
            vector: vec![1.0, 0.0, 0.5],
            limit: None,
            ef_search: None,
            filter: Some(s(r#"{"kind": "odd"}"#)),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    let e = c
        .err(Command::VectorSearch {
            database: s(DB),
            collection: s("docs"),
            index_name: s("nope"),
            vector: vec![1.0, 0.0, 0.5],
            limit: None,
            ef_search: None,
            filter: None,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    // Quantize then dequantize; the search still answers.
    c.ok(Command::QuantizeVectorIndex {
        database: s(DB),
        collection: s("docs"),
        index_name: s("vec"),
    })
    .await;
    assert_eq!(
        c.ok(search(None, Some(2))).await.as_array().unwrap().len(),
        2
    );
    c.ok(Command::DequantizeVectorIndex {
        database: s(DB),
        collection: s("docs"),
        index_name: s("vec"),
    })
    .await;
    for command in [
        Command::QuantizeVectorIndex {
            database: s(DB),
            collection: s("docs"),
            index_name: s("nope"),
        },
        Command::DequantizeVectorIndex {
            database: s(DB),
            collection: s("docs"),
            index_name: s("nope"),
        },
    ] {
        let e = c.err(command).await;
        assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    }

    // Hybrid search needs a fulltext index on the field.
    docs.create_fulltext_index(s("ft"), vec![s("text")], None)
        .unwrap();
    let hybrid = |fusion: Option<&str>| Command::HybridSearch {
        database: s(DB),
        collection: s("docs"),
        vector: vec![1.0, 0.3, 0.5],
        text_query: s("unicorn"),
        vector_index: s("vec"),
        fulltext_field: s("text"),
        vector_weight: Some(0.5),
        text_weight: Some(0.5),
        limit: Some(5),
        fusion: fusion.map(s),
    };
    let e = c.err(hybrid(Some("average"))).await;
    assert!(e.to_string().contains("Invalid fusion method"), "{e}");
    for fusion in [None, Some("rrf"), Some("weighted")] {
        let found = c.ok(hybrid(fusion)).await;
        let rows = found.as_array().unwrap();
        assert!(!rows.is_empty() && rows.len() <= 5, "{found}");
        assert!(found.to_string().contains("v3"), "{fusion:?}: {found}");
    }
    let e = c
        .err(Command::HybridSearch {
            database: s(DB),
            collection: s("docs"),
            vector: vec![1.0, 0.3, 0.5],
            text_query: s("unicorn"),
            vector_index: s("nope"),
            fulltext_field: s("text"),
            vector_weight: None,
            text_weight: None,
            limit: None,
            fusion: None,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    c.ok(Command::DeleteVectorIndex {
        database: s(DB),
        collection: s("docs"),
        name: s("vec2"),
    })
    .await;
    let listed = c
        .ok(Command::ListVectorIndexes {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(!listed.to_string().contains("vec2"), "{listed}");

    for command in [
        create("x", None),
        Command::CreateVectorIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("x"),
            field: s("emb"),
            dimensions: 3,
            metric: None,
            ef_construction: None,
            m: None,
        },
        Command::ListVectorIndexes {
            database: s(DB),
            collection: s("missing"),
        },
        Command::DeleteVectorIndex {
            database: s(DB),
            collection: s("missing"),
            name: s("x"),
        },
        Command::VectorSearch {
            database: s(DB),
            collection: s("missing"),
            index_name: s("x"),
            vector: vec![],
            limit: None,
            ef_search: None,
            filter: None,
        },
        Command::QuantizeVectorIndex {
            database: s(DB),
            collection: s("missing"),
            index_name: s("x"),
        },
        Command::DequantizeVectorIndex {
            database: s(DB),
            collection: s("missing"),
            index_name: s("x"),
        },
        Command::HybridSearch {
            database: s(DB),
            collection: s("missing"),
            vector: vec![],
            text_query: s("q"),
            vector_index: s("x"),
            fulltext_field: s("text"),
            vector_weight: None,
            text_weight: None,
            limit: None,
            fusion: None,
        },
    ]
    .into_iter()
    .skip(1)
    {
        let e = c.err(command).await;
        assert!(e.to_string().contains("missing"), "{e}");
    }
}

// ============================================================================
// Foreign keys and counters
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn foreign_keys_and_counters_over_the_driver() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    server
        .engine
        .get_database(DB)
        .unwrap()
        .create_collection("orders".to_string(), None)
        .unwrap();
    coll(&server, "docs").insert(json!({"_key": "u1"})).unwrap();
    coll(&server, "orders")
        .insert(json!({"_key": "o1", "user": "u1"}))
        .unwrap();
    coll(&server, "orders")
        .insert(json!({"_key": "o2", "user": "ghost"}))
        .unwrap();

    // Checking before declaring finds the orphan.
    let orphans = c
        .ok(Command::CheckForeignKey {
            database: s(DB),
            collection: s("orders"),
            field: s("user"),
            references: s("docs"),
            by: None,
        })
        .await;
    assert!(orphans.to_string().contains("o2"), "{orphans}");
    // Declaring refuses while the orphan is there.
    let declare = || Command::CreateForeignKey {
        database: s(DB),
        collection: s("orders"),
        field: s("user"),
        references: s("docs"),
        on_delete: Some(s("restrict")),
        by: None,
        name: Some(s("fk_user")),
    };
    let e = c.err(declare()).await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    coll(&server, "orders").delete("o2").unwrap();
    let key = c.ok(declare()).await;
    assert_eq!(key["name"], "fk_user", "{key}");
    assert!(logged(
        &server.log,
        DB,
        "orders",
        Operation::CreateForeignKey
    ));
    let listed = c
        .ok(Command::ListForeignKeys {
            database: s(DB),
            collection: s("orders"),
        })
        .await;
    assert_eq!(listed["foreign_keys"][0]["name"], "fk_user", "{listed}");
    let referenced = c
        .ok(Command::ListForeignKeys {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    assert!(
        referenced["referenced_by"].to_string().contains("orders"),
        "{referenced}"
    );
    // An unknown on_delete is refused before anything is read.
    let e = c
        .err(Command::CreateForeignKey {
            database: s(DB),
            collection: s("orders"),
            field: s("user"),
            references: s("docs"),
            on_delete: Some(s("explode")),
            by: None,
            name: None,
        })
        .await;
    assert!(e.to_string().contains("Invalid foreign key"), "{e}");
    let e = c
        .err(Command::CheckForeignKey {
            database: s(DB),
            collection: s("missing"),
            field: s("user"),
            references: s("docs"),
            by: None,
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");
    c.ok(Command::DeleteForeignKey {
        database: s(DB),
        collection: s("orders"),
        name: s("fk_user"),
    })
    .await;
    assert!(logged(&server.log, DB, "orders", Operation::DropForeignKey));
    let e = c
        .err(Command::DeleteForeignKey {
            database: s(DB),
            collection: s("orders"),
            name: s("fk_user"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    for command in [
        Command::ListForeignKeys {
            database: s(DB),
            collection: s("missing"),
        },
        Command::DeleteForeignKey {
            database: s(DB),
            collection: s("missing"),
            name: s("x"),
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("missing"), "{e}");
    }

    // Counters: declared, forced over, listed, on a collection that is not.
    let counter: solidb::storage::collection::counters::CounterSpec =
        serde_json::from_value(json!({"field": "number", "prefix": "INV-"})).unwrap();
    c.ok(Command::CreateCounter {
        database: s(DB),
        collection: s("orders"),
        counter,
    })
    .await;
    // Forcing it over to this node, which already numbers it, is refused.
    let e = c
        .err(Command::MoveCounter {
            database: s(DB),
            collection: s("orders"),
            field: s("number"),
            node: None,
            force: true,
        })
        .await;
    assert!(e.to_string().contains("already numbered here"), "{e}");
    let listed = c
        .ok(Command::ListCounters {
            database: s(DB),
            collection: s("orders"),
        })
        .await;
    assert!(listed["counters"].to_string().contains("INV-"), "{listed}");
    let e = c
        .err(Command::ListCounters {
            database: s(DB),
            collection: s("missing"),
        })
        .await;
    assert!(e.to_string().contains("missing"), "{e}");
    let e = c
        .err(Command::DeleteCounter {
            database: s(DB),
            collection: s("orders"),
            field: s("nothing"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
}

// ============================================================================
// Scripts, triggers, environment variables
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn scripts_are_stored_listed_updated_and_deleted() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    let listed = c.ok(Command::ListScripts { database: s(DB) }).await;
    assert_eq!(listed, json!({"scripts": []}));
    let created = c
        .ok(Command::CreateScript {
            database: s(DB),
            name: s("hello"),
            path: s("/hello"),
            methods: vec![s("GET")],
            code: s("return 1"),
            description: Some(s("says hello")),
            collection: Some(s("docs")),
        })
        .await;
    assert_eq!(created["name"], "hello", "{created}");
    let id = created["_key"].as_str().unwrap().to_string();
    let listed = c.ok(Command::ListScripts { database: s(DB) }).await;
    assert_eq!(listed["scripts"].as_array().unwrap().len(), 1, "{listed}");
    let got = c
        .ok(Command::GetScript {
            database: s(DB),
            script_id: id.clone(),
        })
        .await;
    assert_eq!(got["code"], "return 1");

    let updated = c
        .ok(Command::UpdateScript {
            database: s(DB),
            script_id: id.clone(),
            name: Some(s("hi")),
            path: Some(s("/hi")),
            methods: Some(vec![s("POST")]),
            code: Some(s("return 2")),
            description: Some(s("says hi")),
        })
        .await;
    assert_eq!(updated["name"], "hi", "{updated}");
    assert_eq!(updated["path"], "/hi");
    assert_eq!(updated["methods"], json!(["POST"]));
    assert_eq!(updated["code"], "return 2");
    assert_eq!(updated["description"], "says hi");
    assert_eq!(updated["collection"], "docs");
    let e = c
        .err(Command::UpdateScript {
            database: s(DB),
            script_id: s("nope"),
            name: None,
            path: None,
            methods: None,
            code: None,
            description: None,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    let stats = c.ok(Command::GetScriptStats).await;
    assert!(
        stats["message"].as_str().unwrap().contains("HTTP"),
        "{stats}"
    );

    c.ok(Command::DeleteScript {
        database: s(DB),
        script_id: id.clone(),
    })
    .await;
    let e = c
        .err(Command::GetScript {
            database: s(DB),
            script_id: id.clone(),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    let e = c
        .err(Command::DeleteScript {
            database: s(DB),
            script_id: id,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    // A database without scripts, and one that does not exist.
    server.engine.create_database("empty".to_string()).unwrap();
    for command in [
        Command::GetScript {
            database: s("empty"),
            script_id: s("x"),
        },
        Command::UpdateScript {
            database: s("empty"),
            script_id: s("x"),
            name: None,
            path: None,
            methods: None,
            code: None,
            description: None,
        },
        Command::DeleteScript {
            database: s("empty"),
            script_id: s("x"),
        },
    ] {
        c.err(command).await;
    }
    assert_eq!(
        c.ok(Command::ListScripts {
            database: s("empty")
        })
        .await,
        json!({"scripts": []})
    );
    for command in [
        Command::ListScripts {
            database: s("nope"),
        },
        Command::CreateScript {
            database: s("nope"),
            name: s("x"),
            path: s("/x"),
            methods: vec![],
            code: s(""),
            description: None,
            collection: None,
        },
        Command::GetScript {
            database: s("nope"),
            script_id: s("x"),
        },
        Command::UpdateScript {
            database: s("nope"),
            script_id: s("x"),
            name: None,
            path: None,
            methods: None,
            code: None,
            description: None,
        },
        Command::DeleteScript {
            database: s("nope"),
            script_id: s("x"),
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("nope"), "{e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn triggers_are_stored_filtered_toggled_and_deleted() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    assert_eq!(
        c.ok(Command::ListTriggers { database: s(DB) }).await,
        json!({"triggers": []})
    );
    assert_eq!(
        c.ok(Command::ListCollectionTriggers {
            database: s(DB),
            collection: s("docs"),
        })
        .await,
        json!({"triggers": []})
    );
    let create = |name: &str, collection: &str| Command::CreateTrigger {
        database: s(DB),
        name: s(name),
        collection: s(collection),
        events: vec![s("insert")],
        script_path: s("/on-insert"),
        filter: None,
        queue: None,
        priority: None,
        max_retries: None,
        enabled: true,
    };
    let t1 = c.ok(create("t1", "docs")).await;
    assert_eq!(t1["queue"], "default", "{t1}");
    assert_eq!(t1["priority"], 0);
    assert_eq!(t1["max_retries"], 3);
    assert_eq!(t1["enabled"], true);
    let id = t1["_key"].as_str().unwrap().to_string();
    c.ok(create("t2", "other")).await;

    let all = c.ok(Command::ListTriggers { database: s(DB) }).await;
    assert_eq!(all["triggers"].as_array().unwrap().len(), 2, "{all}");
    let on_docs = c
        .ok(Command::ListCollectionTriggers {
            database: s(DB),
            collection: s("docs"),
        })
        .await;
    let on_docs = on_docs["triggers"].as_array().unwrap();
    assert_eq!(on_docs.len(), 1);
    assert_eq!(on_docs[0]["name"], "t1");

    let got = c
        .ok(Command::GetTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        })
        .await;
    assert_eq!(got["script_path"], "/on-insert");
    let updated = c
        .ok(Command::UpdateTrigger {
            database: s(DB),
            trigger_id: id.clone(),
            name: Some(s("t1b")),
            events: Some(vec![s("update"), s("delete")]),
            script_path: Some(s("/on-change")),
            filter: Some(s("doc.n > 1")),
            queue: Some(s("slow")),
            priority: Some(7),
            max_retries: Some(1),
            enabled: Some(false),
        })
        .await;
    assert_eq!(updated["name"], "t1b", "{updated}");
    assert_eq!(updated["events"], json!(["update", "delete"]));
    assert_eq!(updated["script_path"], "/on-change");
    assert_eq!(updated["filter"], "doc.n > 1");
    assert_eq!(updated["queue"], "slow");
    assert_eq!(updated["priority"], 7);
    assert_eq!(updated["max_retries"], 1);
    assert_eq!(updated["enabled"], false);

    let toggled = c
        .ok(Command::ToggleTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        })
        .await;
    assert_eq!(toggled["enabled"], true, "{toggled}");
    let toggled = c
        .ok(Command::ToggleTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        })
        .await;
    assert_eq!(toggled["enabled"], false);

    c.ok(Command::DeleteTrigger {
        database: s(DB),
        trigger_id: id.clone(),
    })
    .await;
    for command in [
        Command::GetTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        },
        Command::DeleteTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        },
        Command::ToggleTrigger {
            database: s(DB),
            trigger_id: id.clone(),
        },
        Command::UpdateTrigger {
            database: s(DB),
            trigger_id: id.clone(),
            name: None,
            events: None,
            script_path: None,
            filter: None,
            queue: None,
            priority: None,
            max_retries: None,
            enabled: None,
        },
    ] {
        let e = c.err(command).await;
        assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    }

    // A database without triggers, and one that does not exist.
    server.engine.create_database("empty".to_string()).unwrap();
    for database in ["empty", "nope"] {
        for command in [
            Command::GetTrigger {
                database: s(database),
                trigger_id: s("x"),
            },
            Command::DeleteTrigger {
                database: s(database),
                trigger_id: s("x"),
            },
            Command::ToggleTrigger {
                database: s(database),
                trigger_id: s("x"),
            },
            Command::UpdateTrigger {
                database: s(database),
                trigger_id: s("x"),
                name: None,
                events: None,
                script_path: None,
                filter: None,
                queue: None,
                priority: None,
                max_retries: None,
                enabled: None,
            },
        ] {
            c.err(command).await;
        }
    }
    assert_eq!(
        c.ok(Command::ListTriggers {
            database: s("empty")
        })
        .await,
        json!({"triggers": []})
    );
    assert_eq!(
        c.ok(Command::ListCollectionTriggers {
            database: s("empty"),
            collection: s("docs"),
        })
        .await,
        json!({"triggers": []})
    );
    for command in [
        Command::ListTriggers {
            database: s("nope"),
        },
        Command::ListCollectionTriggers {
            database: s("nope"),
            collection: s("docs"),
        },
        Command::CreateTrigger {
            database: s("nope"),
            name: s("t"),
            collection: s("docs"),
            events: vec![],
            script_path: s("/x"),
            filter: None,
            queue: None,
            priority: None,
            max_retries: None,
            enabled: true,
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("nope"), "{e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_variables_are_set_replaced_listed_and_deleted() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    assert_eq!(
        c.ok(Command::ListEnvVars { database: s(DB) }).await,
        json!({"variables": {}})
    );
    // Deleting from a database that never had one.
    let e = c
        .err(Command::DeleteEnvVar {
            database: s(DB),
            key: s("API"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    for value in ["one", "two"] {
        c.ok(Command::SetEnvVar {
            database: s(DB),
            key: s("API"),
            value: s(value),
        })
        .await;
    }
    c.ok(Command::SetEnvVar {
        database: s(DB),
        key: s("OTHER"),
        value: s("x"),
    })
    .await;
    let vars = c.ok(Command::ListEnvVars { database: s(DB) }).await;
    assert_eq!(vars, json!({"variables": {"API": "two", "OTHER": "x"}}));
    c.ok(Command::DeleteEnvVar {
        database: s(DB),
        key: s("API"),
    })
    .await;
    let vars = c.ok(Command::ListEnvVars { database: s(DB) }).await;
    assert_eq!(vars, json!({"variables": {"OTHER": "x"}}));
    let e = c
        .err(Command::DeleteEnvVar {
            database: s(DB),
            key: s("API"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    for command in [
        Command::ListEnvVars {
            database: s("nope"),
        },
        Command::SetEnvVar {
            database: s("nope"),
            key: s("k"),
            value: s("v"),
        },
        Command::DeleteEnvVar {
            database: s("nope"),
            key: s("k"),
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("nope"), "{e}");
    }
}

// ============================================================================
// Roles, users, API keys, authentication
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn roles_are_created_read_updated_and_deleted() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    let created = c
        .ok(Command::CreateRole {
            name: s("auditor"),
            permissions: vec![s("read:app")],
        })
        .await;
    assert_eq!(created["_key"], "auditor", "{created}");
    assert_eq!(created["is_builtin"], false);
    let e = c
        .err(Command::CreateRole {
            name: s("broken"),
            permissions: vec![s("read:")],
        })
        .await;
    assert!(e.to_string().contains("Invalid permission"), "{e}");
    let roles = c.ok(Command::ListRoles).await;
    let names: Vec<&str> = roles["roles"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["_key"].as_str())
        .collect();
    assert!(names.contains(&"auditor"), "{names:?}");

    let got = c.ok(Command::GetRole { name: s("auditor") }).await;
    assert_eq!(got["permissions"].as_array().unwrap().len(), 1, "{got}");
    let e = c.err(Command::GetRole { name: s("nobody") }).await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    let updated = c
        .ok(Command::UpdateRole {
            name: s("auditor"),
            permissions: vec![s("read:app"), s("write:app")],
        })
        .await;
    assert_eq!(
        updated["permissions"].as_array().unwrap().len(),
        2,
        "{updated}"
    );
    assert!(updated["updated_at"].is_string());
    let e = c
        .err(Command::UpdateRole {
            name: s("auditor"),
            permissions: vec![s(":")],
        })
        .await;
    assert!(e.to_string().contains("Invalid permission"), "{e}");
    let e = c
        .err(Command::UpdateRole {
            name: s("nobody"),
            permissions: vec![],
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));

    for builtin in ["admin", "editor", "viewer"] {
        let e = c.err(Command::DeleteRole { name: s(builtin) }).await;
        assert!(e.to_string().contains("built-in"), "{e}");
    }
    c.ok(Command::DeleteRole { name: s("auditor") }).await;
    let e = c.err(Command::DeleteRole { name: s("auditor") }).await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn users_get_roles_log_in_and_lose_them() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    let created = c
        .ok(Command::CreateUser {
            username: s("reader"),
            password: s("reader-pass"),
            roles: vec![],
        })
        .await;
    assert_eq!(created["username"], "reader", "{created}");
    assert!(created.get("password_hash").is_none(), "{created}");
    let e = c
        .err(Command::CreateUser {
            username: s("reader"),
            password: s("again"),
            roles: vec![],
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    let users = c.ok(Command::ListUsers).await;
    let users = users["users"].as_array().unwrap();
    assert!(users.iter().any(|u| u["_key"] == "reader"), "{users:?}");
    assert!(users.iter().all(|u| u.get("password_hash").is_none()));

    // Without a role the user cannot even authenticate on the database.
    let mut r = Conn::open(&server.addr).await;
    let denied = r.auth(DB, "reader", "reader-pass").await;
    assert!(
        matches!(
            &denied,
            Response::Error {
                error: DriverError::AuthError(_)
            }
        ),
        "{denied:?}"
    );

    let assigned = c
        .ok(Command::AssignRole {
            username: s("reader"),
            role: s("viewer"),
            database: Some(s(DB)),
        })
        .await;
    assert_eq!(assigned["role"], "viewer", "{assigned}");
    for (role, database) in [
        ("viewer", Some(DB)),
        ("ghost-role", None),
        ("viewer", Some("nope")),
    ] {
        let e = c
            .err(Command::AssignRole {
                username: s("reader"),
                role: s(role),
                database: database.map(s),
            })
            .await;
        assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    }
    let roles = c
        .ok(Command::GetUserRoles {
            username: s("reader"),
        })
        .await;
    assert_eq!(roles["roles"][0]["role"], "viewer", "{roles}");

    // Now it reads, and is refused every write.
    let ok = r.auth(DB, "reader", "reader-pass").await;
    assert!(matches!(ok, Response::Ok { .. }), "{ok:?}");
    let current = r.ok(Command::GetCurrentUser).await;
    assert_eq!(current["database"], DB);
    let perms = r.ok(Command::GetCurrentUserPermissions).await;
    assert!(perms["message"].is_string(), "{perms}");
    let listed = r.ok(Command::ListCollections { database: s(DB) }).await;
    assert!(listed.to_string().contains("docs"), "{listed}");
    let e = r
        .err(Command::Insert {
            database: s(DB),
            collection: s("docs"),
            key: None,
            document: json!({"n": 1}),
        })
        .await;
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");
    // A query that writes is refused as well, though Query only needs Read.
    let e = r
        .err(Command::Query {
            database: s(DB),
            sdbql: s("INSERT {n: 1} INTO docs"),
            bind_vars: None,
            cache: true,
        })
        .await;
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");
    assert_eq!(coll(&server, "docs").count(), 0);
    // Another database is out of reach.
    let e = r
        .err(Command::ListCollections {
            database: s("_system"),
        })
        .await;
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");

    c.ok(Command::RevokeRole {
        username: s("reader"),
        role: s("viewer"),
    })
    .await;
    let roles = c
        .ok(Command::GetUserRoles {
            username: s("reader"),
        })
        .await;
    assert_eq!(roles, json!({"roles": []}));
    assert!(logged(
        &server.log,
        "_system",
        "_user_roles",
        Operation::Delete
    ));

    let e = c
        .err(Command::DeleteUser {
            username: s("admin"),
        })
        .await;
    assert!(e.to_string().contains("Cannot delete admin"), "{e}");
    c.ok(Command::DeleteUser {
        username: s("reader"),
    })
    .await;
    let e = c
        .err(Command::DeleteUser {
            username: s("reader"),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn api_keys_authenticate_until_deleted_or_expired() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    let e = c
        .err(Command::CreateApiKey {
            name: s("empty"),
            permissions: vec![],
            expires_at: None,
        })
        .await;
    assert!(e.to_string().contains("at least one role"), "{e}");
    let key = c
        .ok(Command::CreateApiKey {
            name: s("ci"),
            permissions: vec![s("admin")],
            expires_at: None,
        })
        .await;
    let raw = key["key"].as_str().unwrap().to_string();
    let id = key["_key"].as_str().unwrap().to_string();
    assert!(key.get("key_hash").is_none(), "{key}");
    // Expiry given in milliseconds, and in the past.
    let expired = c
        .ok(Command::CreateApiKey {
            name: s("old"),
            permissions: vec![s("admin")],
            expires_at: Some(1_000_000_000_000_000),
        })
        .await;
    let expired_raw = expired["key"].as_str().unwrap().to_string();
    let past = c
        .ok(Command::CreateApiKey {
            name: s("past"),
            permissions: vec![s("admin")],
            expires_at: Some(1_000_000_000),
        })
        .await;
    assert!(
        past["expires_at"].as_str().unwrap().starts_with("2001-"),
        "{past}"
    );
    let past_raw = past["key"].as_str().unwrap().to_string();

    let keys = c.ok(Command::ListApiKeys).await;
    let keys = keys["api_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert!(keys.iter().all(|k| k.get("key").is_none()));

    let with_key = |key: &str| Command::Auth {
        database: s(DB),
        username: String::new(),
        password: String::new(),
        api_key: Some(key.to_string()),
    };
    let mut k = Conn::open(&server.addr).await;
    let ok = k.send(with_key(&raw)).await;
    assert!(matches!(ok, Response::Ok { .. }), "{ok:?}");
    let listed = k.ok(Command::ListCollections { database: s(DB) }).await;
    assert!(listed.to_string().contains("docs"));
    // A key with a far-future expiry in milliseconds still works.
    let ok = Conn::open(&server.addr)
        .await
        .send(with_key(&expired_raw))
        .await;
    assert!(matches!(ok, Response::Ok { .. }), "{ok:?}");
    let e = match Conn::open(&server.addr)
        .await
        .send(with_key(&past_raw))
        .await
    {
        Response::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(e.to_string().contains("expired"), "{e}");
    let e = match Conn::open(&server.addr)
        .await
        .send(with_key("sdb_not_a_real_key"))
        .await
    {
        Response::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(e.to_string().contains("Invalid API key"), "{e}");

    c.ok(Command::DeleteApiKey { key_id: id.clone() }).await;
    let e = c.err(Command::DeleteApiKey { key_id: id }).await;
    assert!(matches!(e, DriverError::DatabaseError(_)));
    let e = match Conn::open(&server.addr).await.send(with_key(&raw)).await {
        Response::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn authentication_refusals() {
    let server = serve().await;
    let mut c = Conn::open(&server.addr).await;

    // Nothing but Ping and Auth before authenticating.
    assert!(matches!(c.send(Command::Ping).await, Response::Pong { .. }));
    let e = c.err(Command::ListDatabases).await;
    assert!(e.to_string().contains("Authentication required"), "{e}");
    let e = c
        .err(Command::Batch {
            commands: vec![Command::Ping],
        })
        .await;
    assert!(e.to_string().contains("Authentication required"), "{e}");

    let e = match c.auth("nope", "admin", PASSWORD).await {
        Response::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(e.to_string().contains("Database not found"), "{e}");
    for (user, password) in [
        ("no-such-user-cov", "whatever"),
        ("api-key:abc", "whatever"),
        ("__cluster_internal__", "whatever"),
    ] {
        let e = match c.auth(DB, user, password).await {
            Response::Error { error } => error,
            other => panic!("{other:?}"),
        };
        assert!(e.to_string().contains("Invalid credentials"), "{user}: {e}");
    }
    // A wrong password for a real user (not the admin: failures are rate
    // limited per user and the other tests log in as the admin).
    let mut a = Conn::admin(&server.addr).await;
    a.ok(Command::CreateUser {
        username: s("wrong-pass-user"),
        password: s("right"),
        roles: vec![s("admin")],
    })
    .await;
    let e = match c.auth(DB, "wrong-pass-user", "wrong").await {
        Response::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(e.to_string().contains("Invalid credentials"), "{e}");

    // Once in, an Auth inside a Batch is refused, the rest runs.
    let ok = c.auth(DB, "admin", PASSWORD).await;
    assert!(matches!(ok, Response::Ok { .. }), "{ok:?}");
    match c
        .send(Command::Batch {
            commands: vec![
                Command::Auth {
                    database: s(DB),
                    username: s("admin"),
                    password: s(PASSWORD),
                    api_key: None,
                },
                Command::Ping,
                Command::ListCollections { database: s(DB) },
            ],
        })
        .await
    {
        Response::Batch { responses } => {
            assert_eq!(responses.len(), 3);
            assert!(
                matches!(&responses[0], Response::Error { error } if error.to_string().contains("not allowed inside a Batch")),
                "{:?}",
                responses[0]
            );
            assert!(matches!(responses[1], Response::Pong { .. }));
            assert!(matches!(responses[2], Response::Ok { .. }));
        }
        other => panic!("{other:?}"),
    }

    // The cluster commands need the HTTP API.
    for command in [
        Command::ClusterStatus,
        Command::ClusterInfo,
        Command::ClusterRemoveNode { node_id: s("n2") },
        Command::ClusterRebalance,
        Command::ClusterCleanup,
        Command::ClusterReshard {
            database: s(DB),
            shards: 3,
        },
    ] {
        let e = c.err(command).await;
        assert!(e.to_string().contains("require HTTP API"), "{e}");
    }
}

// ============================================================================
// The connection itself
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn bad_frames_are_answered_and_oversized_ones_close_the_connection() {
    let server = serve().await;

    // A payload that is not a command: answered with an error, and the
    // connection goes on.
    let mut c = Conn::open(&server.addr).await;
    let garbage = [0u8, 0, 0, 3, 0xc1, 0xc1, 0xc1];
    match c.send_frame(&garbage).await {
        Some(Response::Error {
            error: DriverError::ProtocolError(_),
        }) => {}
        other => panic!("{other:?}"),
    }
    assert!(matches!(c.send(Command::Ping).await, Response::Pong { .. }));

    // Before authentication a frame over 64 KiB is refused and the
    // connection closed.
    let mut c = Conn::open(&server.addr).await;
    let len = (65 * 1024u32).to_be_bytes();
    match c.send_frame(&len).await {
        Some(Response::Error {
            error: DriverError::MessageTooLarge,
        }) => {}
        other => panic!("{other:?}"),
    }
    assert!(c.read().await.is_none(), "the connection stayed open");

    // After it, the 16 MiB cap.
    let mut c = Conn::admin(&server.addr).await;
    let len = (16 * 1024 * 1024u32 + 1).to_be_bytes();
    match c.send_frame(&len).await {
        Some(Response::Error {
            error: DriverError::MessageTooLarge,
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_connection_rolls_back_its_open_transaction() {
    let server = serve().await;
    let docs = coll(&server, "docs");
    let mut c = Conn::admin(&server.addr).await;
    let tx = match c
        .send(Command::BeginTransaction {
            database: s(DB),
            isolation_level: IsolationLevel::default(),
        })
        .await
    {
        Response::Ok {
            tx_id: Some(id), ..
        } => id,
        other => panic!("{other:?}"),
    };
    c.ok(Command::TransactionCommand {
        tx_id: tx.clone(),
        command: Box::new(Command::Insert {
            database: s(DB),
            collection: s("docs"),
            key: Some(s("staged")),
            document: json!({"n": 1}),
        }),
    })
    .await;
    // The connection goes away mid-transaction.
    drop(c);
    // Its transaction is gone: a commit from another connection does not
    // find it, and nothing was applied.
    let mut other = Conn::admin(&server.addr).await;
    let e = other
        .err(Command::CommitTransaction { tx_id: tx.clone() })
        .await;
    assert!(e.to_string().contains("not found"), "{e}");
    assert!(docs.get("staged").is_err());
    let e = other.err(Command::RollbackTransaction { tx_id: tx }).await;
    assert!(matches!(e, DriverError::TransactionError(_)), "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn transactions_refuse_what_cannot_be_staged() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;

    let e = c
        .err(Command::BeginTransaction {
            database: s("nope"),
            isolation_level: IsolationLevel::default(),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
    let e = c
        .err(Command::TransactionCommand {
            tx_id: s("tx:404"),
            command: Box::new(Command::Ping),
        })
        .await;
    assert!(matches!(e, DriverError::TransactionError(_)), "{e:?}");

    // RunTransaction checks every step before beginning.
    let step = |command: Command| TransactionStep {
        command,
        require_rows: false,
    };
    let e = c
        .err(Command::RunTransaction {
            database: s(DB),
            isolation_level: IsolationLevel::default(),
            steps: vec![step(Command::Ping)],
        })
        .await;
    assert!(e.to_string().contains("step 0"), "{e}");
    let e = c
        .err(Command::RunTransaction {
            database: s(DB),
            isolation_level: IsolationLevel::default(),
            steps: vec![
                step(Command::Insert {
                    database: s(DB),
                    collection: s("docs"),
                    key: Some(s("a")),
                    document: json!({}),
                }),
                step(Command::Insert {
                    database: s("other"),
                    collection: s("docs"),
                    key: Some(s("b")),
                    document: json!({}),
                }),
            ],
        })
        .await;
    assert!(e.to_string().contains("step 1"), "{e}");
    // A step that fails names itself, and nothing lands.
    let e = c
        .err(Command::RunTransaction {
            database: s(DB),
            isolation_level: IsolationLevel::default(),
            steps: vec![
                step(Command::Insert {
                    database: s(DB),
                    collection: s("docs"),
                    key: Some(s("a")),
                    document: json!({}),
                }),
                step(Command::Query {
                    database: s(DB),
                    sdbql: s("FOR d IN"),
                    bind_vars: None,
                    cache: false,
                }),
            ],
        })
        .await;
    assert!(e.to_string().contains("step 1"), "{e}");
    assert!(coll(&server, "docs").get("a").is_err());
    // require_rows on an empty read stops it, rolled back.
    let stopped = c
        .ok(Command::RunTransaction {
            database: s(DB),
            isolation_level: IsolationLevel::default(),
            steps: vec![
                step(Command::Insert {
                    database: s(DB),
                    collection: s("docs"),
                    key: Some(s("a")),
                    document: json!({}),
                }),
                TransactionStep {
                    command: Command::Query {
                        database: s(DB),
                        sdbql: s("FOR d IN docs FILTER d.n == 99 RETURN d"),
                        bind_vars: None,
                        cache: false,
                    },
                    require_rows: true,
                },
            ],
        })
        .await;
    assert_eq!(stopped, json!({"committed": false, "stopped_at": 1}));
    assert!(coll(&server, "docs").get("a").is_err());
}

// ============================================================================
// Queries, graphs
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn queries_explain_cache_and_write() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    for i in 0..5 {
        coll(&server, "docs")
            .insert(json!({"_key": format!("k{i}"), "n": i}))
            .unwrap();
    }
    let query = |sdbql: &str, cache: bool| Command::Query {
        database: s(DB),
        sdbql: s(sdbql),
        bind_vars: Some(HashMap::from([(s("min"), json!(2))])),
        cache,
    };
    // The same cached read twice: the second is answered from the cache.
    let text = "FOR d IN docs FILTER d.n >= @min SORT d.n RETURN d.n";
    let first = c.ok(query(text, true)).await;
    assert_eq!(first, json!([2, 3, 4]));
    let second = c.ok(query(text, true)).await;
    assert_eq!(second, first);

    // A write through a query lands and is logged.
    let wrote = c
        .ok(query(
            "INSERT {_key: 'q', n: @min} INTO docs RETURN NEW._key",
            false,
        ))
        .await;
    assert_eq!(wrote, json!(["q"]));
    assert_eq!(coll(&server, "docs").get("q").unwrap().data["n"], 2);
    // The cached read sees it.
    let third = c.ok(query(text, true)).await;
    assert_eq!(third, json!([2, 2, 3, 4]));

    let e = c.err(query("FOR d IN", false)).await;
    assert!(e.to_string().contains("Parse error"), "{e}");
    let e = c.err(query("RETURN 1 / @nope", false)).await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    // Explain: the plan of a query, its parse error.
    let plan = c
        .ok(Command::Explain {
            database: s(DB),
            sdbql: s(text),
            bind_vars: Some(HashMap::from([(s("min"), json!(2))])),
        })
        .await;
    assert!(plan.is_object(), "{plan}");
    let plan = c
        .ok(Command::Explain {
            database: s(DB),
            sdbql: s("FOR d IN docs RETURN d"),
            bind_vars: None,
        })
        .await;
    assert!(plan.to_string().contains("docs"), "{plan}");
    let e = c
        .err(Command::Explain {
            database: s(DB),
            sdbql: s("FOR d IN"),
            bind_vars: None,
        })
        .await;
    assert!(e.to_string().contains("Parse error"), "{e}");
    let e = c
        .err(Command::Explain {
            database: s(DB),
            sdbql: s("FOR d IN no_such_collection RETURN d"),
            bind_vars: None,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    // The paged listing of documents.
    let page = c
        .ok(Command::List {
            database: s(DB),
            collection: s("docs"),
            limit: Some(2),
            offset: Some(1),
        })
        .await;
    assert_eq!(page.as_array().unwrap().len(), 2, "{page}");
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_commands_walk_edges_and_rank_by_vector() {
    let server = serve().await;
    let mut c = Conn::admin(&server.addr).await;
    let db = server.engine.get_database(DB).unwrap();
    db.create_collection("people".to_string(), None).unwrap();
    db.create_collection("knows".to_string(), Some("edge".to_string()))
        .unwrap();
    let people = db.get_collection("people").unwrap();
    for (key, emb) in [("a", [1.0, 0.0]), ("b", [0.9, 0.1]), ("c", [0.0, 1.0])] {
        people
            .insert(json!({"_key": key, "name": key, "emb": emb}))
            .unwrap();
    }
    let knows = db.get_collection("knows").unwrap();
    knows
        .insert(json!({"_from": "people/a", "_to": "people/b"}))
        .unwrap();
    knows
        .insert(json!({"_from": "people/b", "_to": "people/c"}))
        .unwrap();

    let found = c
        .ok(Command::GraphNeighbors {
            database: s(DB),
            edge_collection: s("knows"),
            seeds: json!(["people/a"]),
            options: None,
        })
        .await;
    assert!(found["count"].as_u64().unwrap() >= 1, "{found}");
    assert!(found["results"].to_string().contains("people/b"), "{found}");
    let e = c
        .err(Command::GraphNeighbors {
            database: s(DB),
            edge_collection: s("knows"),
            seeds: json!("people/a"),
            options: None,
        })
        .await;
    assert!(e.to_string().contains("seeds must be an array"), "{e}");

    people
        .create_vector_index(solidb::storage::VectorIndexConfig::new(
            s("emb_idx"),
            s("emb"),
            2,
        ))
        .unwrap();
    let rag = c
        .ok(Command::GraphRag {
            database: s(DB),
            seed_collection: s("people"),
            vector_index: s("emb_idx"),
            edge_collection: s("knows"),
            query_vector: vec![1.0, 0.0],
            options: None,
        })
        .await;
    assert!(rag["count"].as_u64().unwrap() >= 1, "{rag}");
    assert!(rag["results"].to_string().contains("people/"), "{rag}");
    let e = c
        .err(Command::GraphRag {
            database: s(DB),
            seed_collection: s("people"),
            vector_index: s("no_idx"),
            edge_collection: s("knows"),
            query_vector: vec![1.0, 0.0],
            options: None,
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");

    // No community summaries built: nothing to find, not an error.
    let communities = c
        .ok(Command::CommunitySearch {
            database: s(DB),
            query_text: s("anything"),
            options: None,
        })
        .await;
    assert_eq!(communities, json!({"results": [], "count": 0}));
    let e = c
        .err(Command::CommunitySearch {
            database: s(DB),
            query_text: s("anything"),
            options: Some(json!({"no_such_option": 1})),
        })
        .await;
    assert!(matches!(e, DriverError::DatabaseError(_)), "{e:?}");
}

// ============================================================================
// The Rust client over the same connection
// ============================================================================

async fn client(server: &Server) -> solidb_client::SoliDBClient {
    solidb_client::SoliDBClientBuilder::new(&server.addr)
        .auth(DB, "admin", PASSWORD)
        .pool_size(2)
        .timeout_ms(5_000)
        .build()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_manages_databases_collections_and_documents() {
    let server = serve().await;
    let mut c = client(&server).await;
    assert!(c.ping().await.unwrap() > 0);

    c.create_database("tmpdb").await.unwrap();
    assert!(c.list_databases().await.unwrap().contains(&s("tmpdb")));
    c.delete_database("tmpdb").await.unwrap();
    assert!(!c.list_databases().await.unwrap().contains(&s("tmpdb")));
    assert!(c.delete_database("tmpdb").await.is_err());

    c.create_collection(DB, "notes", None).await.unwrap();
    c.create_collection(DB, "edges", Some("edge"))
        .await
        .unwrap();
    let mut names = c.list_collections(DB).await.unwrap();
    names.sort();
    assert_eq!(names, ["docs", "edges", "notes"]);
    c.delete_collection(DB, "edges").await.unwrap();
    assert!(c.delete_collection(DB, "edges").await.is_err());

    let doc = c
        .insert(DB, "notes", Some("n1"), json!({"text": "hi", "n": 1}))
        .await
        .unwrap();
    assert_eq!(doc["_key"], "n1");
    let got = c.get(DB, "notes", "n1").await.unwrap();
    assert_eq!(got["text"], "hi");
    assert!(c.get(DB, "notes", "nope").await.is_err());
    let updated = c
        .update(DB, "notes", "n1", json!({"n": 2}), true)
        .await
        .unwrap();
    assert_eq!(updated["n"], 2);
    let n = c
        .bulk_insert(
            DB,
            "notes",
            vec![json!({"_key": "n2"}), json!({"_key": "n3"})],
        )
        .await
        .unwrap();
    assert_eq!(n, 2);
    let e = c
        .bulk_insert(DB, "missing", vec![json!({})])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("missing"), "{e}");
    let (page, _) = c.list(DB, "notes", Some(2), Some(0)).await.unwrap();
    assert_eq!(page.len(), 2);
    let stats = c.collection_stats(DB, "notes").await.unwrap();
    assert_eq!(stats["document_count"], 3, "{stats}");
    c.delete(DB, "notes", "n1").await.unwrap();
    assert!(c.delete(DB, "notes", "n1").await.is_err());

    // Several commands in one frame, each answered.
    let answers = c
        .batch(vec![
            solidb_client::Command::Ping,
            solidb_client::Command::ListCollections { database: s(DB) },
        ])
        .await
        .unwrap();
    assert_eq!(answers.len(), 2);
    assert!(matches!(answers[0], solidb_client::Response::Pong { .. }));
    assert!(matches!(answers[1], solidb_client::Response::Ok { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_queries_explains_and_runs_transactions() {
    let server = serve().await;
    let mut c = client(&server).await;
    for i in 0..4 {
        c.insert(DB, "docs", Some(&format!("k{i}")), json!({"n": i}))
            .await
            .unwrap();
    }
    let rows = c
        .query(
            DB,
            "FOR d IN docs FILTER d.n >= @min SORT d.n RETURN d.n",
            Some(HashMap::from([(s("min"), json!(2))])),
        )
        .await
        .unwrap();
    assert_eq!(rows, vec![json!(2), json!(3)]);
    #[derive(serde::Deserialize)]
    struct Row {
        n: i64,
    }
    let typed: Vec<Row> = c
        .query_as(DB, "FOR d IN docs SORT d.n RETURN {n: d.n}", None, false)
        .await
        .unwrap();
    assert_eq!(typed.iter().map(|r| r.n).collect::<Vec<_>>(), [0, 1, 2, 3]);
    let e = c.query(DB, "FOR d IN", None).await.unwrap_err();
    assert!(e.to_string().contains("Parse error"), "{e}");
    let e = c
        .query_as::<Row>(DB, "FOR d IN", None, false)
        .await
        .err()
        .unwrap();
    assert!(e.to_string().contains("Parse error"), "{e}");
    let plan = c
        .explain(
            DB,
            "FOR d IN docs FILTER d.n == @n RETURN d",
            Some(HashMap::from([(s("n"), json!(1))])),
        )
        .await
        .unwrap();
    assert!(plan.to_string().contains("docs"), "{plan}");
    assert!(c.explain(DB, "FOR", None).await.is_err());

    // A whole transaction in one round trip: committed, then stopped.
    let outcome = c
        .run_transaction(
            DB,
            vec![
                solidb_client::TransactionStep::insert(DB, "docs", Some("t1"), json!({"n": 10})),
                solidb_client::TransactionStep::update(DB, "docs", "k0", json!({"n": 100})),
                solidb_client::TransactionStep::delete(DB, "docs", "k1"),
                solidb_client::TransactionStep::query(
                    DB,
                    "FOR d IN docs FILTER d._key == 'k2' RETURN d.n",
                    None,
                ),
            ],
        )
        .await
        .unwrap();
    match outcome {
        solidb_client::TransactionOutcome::Committed(results) => {
            assert_eq!(results.len(), 4);
            assert_eq!(results[3], json!([2]));
        }
        other => panic!("{other:?}"),
    }
    let docs = coll(&server, "docs");
    assert_eq!(docs.get("t1").unwrap().data["n"], 10);
    assert_eq!(docs.get("k0").unwrap().data["n"], 100);
    assert!(docs.get("k1").is_err());
    let outcome = c
        .run_transaction(
            DB,
            vec![
                solidb_client::TransactionStep::insert(DB, "docs", Some("t2"), json!({})),
                solidb_client::TransactionStep::query(
                    DB,
                    "FOR d IN docs FILTER d.n == -1 RETURN d",
                    None,
                )
                .require_rows(),
            ],
        )
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            solidb_client::TransactionOutcome::Stopped { step: 1 }
        ),
        "{outcome:?}"
    );
    assert!(docs.get("t2").is_err());
    let e = c
        .run_transaction(
            "other",
            vec![solidb_client::TransactionStep::delete(DB, "docs", "k2")],
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("step 0"), "{e}");

    assert_eq!(c.transaction_id(), None);
    c.begin_transaction(DB, None).await.unwrap();
    let id = c.transaction_id().unwrap().to_string();
    assert!(id.starts_with("tx:"), "{id}");
    c.rollback().await.unwrap();
    assert_eq!(c.transaction_id(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_manages_indexes_keys_rules_and_counters() {
    let server = serve().await;
    let mut c = client(&server).await;
    let db = server.engine.get_database(DB).unwrap();
    db.create_collection("orders".to_string(), None).unwrap();
    c.insert(
        DB,
        "docs",
        Some("u1"),
        json!({"email": "a@x", "body": "red apple", "emb": [1.0, 0.0]}),
    )
    .await
    .unwrap();

    c.create_index(DB, "docs", "by_email", vec![s("email")], true, false)
        .await
        .unwrap();
    assert!(c
        .create_index(DB, "missing", "x", vec![s("email")], false, false)
        .await
        .is_err());
    let indexes = c.list_indexes(DB, "docs").await.unwrap();
    assert!(serde_json::to_string(&indexes)
        .unwrap()
        .contains("by_email"));
    assert!(c.list_indexes(DB, "missing").await.is_err());
    let report = c.check_indexes(DB, "docs").await.unwrap();
    assert!(report.is_object(), "{report}");
    assert!(c.check_indexes(DB, "missing").await.is_err());
    c.delete_index(DB, "docs", "by_email").await.unwrap();
    assert!(c.delete_index(DB, "docs", "by_email").await.is_err());

    // Foreign keys.
    c.insert(DB, "orders", Some("o1"), json!({"user": "u1"}))
        .await
        .unwrap();
    let orphans = c
        .check_foreign_key(DB, "orders", "user", "docs")
        .await
        .unwrap();
    assert_eq!(orphans, json!({"count": 0, "sample": []}));
    let key = c
        .create_foreign_key(DB, "orders", "user", "docs", Some("cascade"))
        .await
        .unwrap();
    let name = key["name"].as_str().unwrap().to_string();
    let listed = c.list_foreign_keys(DB, "orders").await.unwrap();
    assert_eq!(listed["foreign_keys"][0]["name"], name.as_str());
    assert!(c
        .create_foreign_key(DB, "orders", "user", "docs", Some("nonsense"))
        .await
        .is_err());
    c.delete_foreign_key(DB, "orders", &name).await.unwrap();
    assert!(c.delete_foreign_key(DB, "orders", &name).await.is_err());
    assert!(c.list_foreign_keys(DB, "missing").await.is_err());
    assert!(c
        .check_foreign_key(DB, "missing", "user", "docs")
        .await
        .is_err());

    // Field rules.
    let set = c
        .set_field_rules(
            DB,
            "orders",
            vec![json!({"field": "user", "required": true})],
        )
        .await
        .unwrap();
    assert_eq!(set["rules"][0]["field"], "user", "{set}");
    let got = c.get_field_rules(DB, "orders").await.unwrap();
    assert_eq!(got["rules"][0]["required"], true, "{got}");
    assert!(c
        .insert(DB, "orders", None, json!({"other": 1}))
        .await
        .is_err());
    assert!(c.get_field_rules(DB, "missing").await.is_err());
    assert!(c
        .set_field_rules(DB, "orders", vec![json!({"nofield": 1})])
        .await
        .is_err());

    // Counters.
    let made = c
        .create_counter(
            DB,
            "orders",
            "number",
            json!({"prefix": "N-", "padding": 3}),
        )
        .await
        .unwrap();
    assert_eq!(made["field"], "number", "{made}");
    let numbered = c
        .insert(DB, "orders", None, json!({"user": "u1"}))
        .await
        .unwrap();
    assert_eq!(numbered["number"], "N-001", "{numbered}");
    let listed = c.list_counters(DB, "orders").await.unwrap();
    assert!(
        listed["counters"].to_string().contains("number"),
        "{listed}"
    );
    let next = c
        .set_counter_next(DB, "orders", "number", 50)
        .await
        .unwrap();
    assert!(next.to_string().contains("50"), "{next}");
    let numbered = c
        .insert(DB, "orders", None, json!({"user": "u1"}))
        .await
        .unwrap();
    assert_eq!(numbered["number"], "N-050", "{numbered}");
    // Handed to another node: this one numbers no more, and cannot take it
    // back by force without a node name of its own.
    let moved = c
        .move_counter(DB, "orders", "number", Some("elsewhere"))
        .await
        .unwrap();
    assert!(moved.to_string().contains("elsewhere"), "{moved}");
    assert!(c
        .insert(DB, "orders", None, json!({"user": "u1"}))
        .await
        .is_err());
    let e = c
        .take_over_counter(DB, "orders", "number")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("needs a name"), "{e}");
    assert!(c
        .create_counter(DB, "orders", "number", json!(5))
        .await
        .is_err());
    c.delete_counter(DB, "orders", "number").await.unwrap();
    assert!(c.delete_counter(DB, "orders", "number").await.is_err());
    assert!(c.list_counters(DB, "missing").await.is_err());
    assert!(c.set_counter_next(DB, "missing", "n", 1).await.is_err());

    // Hybrid search.
    let docs = coll(&server, "docs");
    docs.create_vector_index(solidb::storage::VectorIndexConfig::new(
        s("emb_idx"),
        s("emb"),
        2,
    ))
    .unwrap();
    docs.create_fulltext_index(s("ft"), vec![s("body")], None)
        .unwrap();
    let hits = c
        .hybrid_search(
            DB,
            "docs",
            vec![1.0, 0.0],
            "apple",
            "emb_idx",
            "body",
            None,
            None,
            Some(3),
            Some(s("rrf")),
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["doc_key"], "u1", "{hits:?}");
    assert!(c
        .hybrid_search(
            DB,
            "docs",
            vec![1.0, 0.0],
            "apple",
            "emb_idx",
            "body",
            None,
            None,
            None,
            Some(s("bad"))
        )
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_authenticates_with_an_api_key() {
    let server = serve().await;
    let mut admin = Conn::admin(&server.addr).await;
    let key = admin
        .ok(Command::CreateApiKey {
            name: s("client"),
            permissions: vec![s("admin")],
            expires_at: None,
        })
        .await;
    let raw = key["key"].as_str().unwrap().to_string();

    let mut c = solidb_client::SoliDBClientBuilder::new(&server.addr)
        .auth_with_api_key(DB, &raw)
        .pool_size(3)
        .build()
        .await
        .unwrap();
    // Every pooled connection is authenticated.
    for _ in 0..3 {
        assert_eq!(c.list_collections(DB).await.unwrap(), ["docs"]);
    }
    let e = solidb_client::SoliDBClientBuilder::new(&server.addr)
        .auth_with_api_key(DB, "sdb_wrong")
        .build()
        .await
        .err()
        .unwrap();
    assert!(
        matches!(e, solidb_client::DriverError::AuthError(_)),
        "{e:?}"
    );
    let e = solidb_client::SoliDBClientBuilder::new(&server.addr)
        .auth(DB, "admin", "not-the-password-x")
        .build()
        .await
        .err()
        .unwrap();
    assert!(
        matches!(e, solidb_client::DriverError::AuthError(_)),
        "{e:?}"
    );
    // Nothing listens there.
    let e = solidb_client::SoliDBClient::connect("127.0.0.1:1")
        .await
        .err()
        .unwrap();
    assert!(
        matches!(e, solidb_client::DriverError::ConnectionError(_)),
        "{e:?}"
    );
}
