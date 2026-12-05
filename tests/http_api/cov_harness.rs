#![allow(dead_code)]

//! Shared fixture for the table-driven HTTP contract tests (`cov_*_tests`).
//!
//! A test builds an [`App`] (a router over a fresh data directory, an admin
//! token, and optionally the cluster pieces a single node can hold: a
//! keyfile, a sync log, a shard coordinator, a cluster manager), then runs a
//! list of [`Row`]s through [`App::check`]. Each row is one request with the
//! status it must answer and a fragment its body must contain; every row
//! runs, in order, and the test lists every row that did not answer as
//! written.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::Value;
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common;

pub const SECRET: &str = "cov-cluster-secret";

/// `(a CPU-measuring test runs, Apps alive)`. The tests of
/// `query_cancel_tests` measure the whole process's CPU: they wait until no
/// `App` is alive and hold new ones off while they run ([`quiet`]).
static GATE: std::sync::Mutex<(bool, usize)> = std::sync::Mutex::new((false, 0));

fn gate() -> std::sync::MutexGuard<'static, (bool, usize)> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by a test that measures the process's CPU: no `App` runs meanwhile.
pub struct Quiet;

impl Drop for Quiet {
    fn drop(&mut self) {
        gate().0 = false;
    }
}

/// The server's log, as a subscriber installed for the whole test binary
/// sees it: every event of `solidb` (the server crate) down to TRACE, the
/// `audit` target, and WARN and above from the other crates. Kept: the
/// audit events and WARN and above, last first-in-first-out 20 000, as
/// `"LEVEL target: message field=value …"`. Tests assert on them (an audit
/// line is part of what a refusal must leave behind).
static LOG: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

struct Capture;

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.insert_str(0, &format!("{value:?} "));
        } else {
            self.0.push_str(&format!("{}={:?} ", field.name(), value));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let meta = event.metadata();
        if meta.target() != "audit" && *meta.level() > tracing::Level::WARN {
            return;
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        let line = format!(
            "{} {}: {}",
            meta.level(),
            meta.target(),
            fields.0.trim_end()
        );
        let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
        if log.len() >= 20_000 {
            log.pop_front();
        }
        log.push_back(line);
    }
}

fn install_log_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::Layer as _;
        let filter = tracing_subscriber::filter::Targets::new()
            .with_target("solidb", tracing::Level::TRACE)
            .with_target("audit", tracing::Level::TRACE)
            .with_default(tracing::Level::WARN);
        let subscriber = tracing_subscriber::registry().with(Capture.with_filter(filter));
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

/// Whether the server logged a line containing every one of `fragments`.
pub fn logged(fragments: &[&str]) -> bool {
    LOG.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|l| fragments.iter().all(|f| l.contains(f)))
}

pub fn quiet() -> Quiet {
    loop {
        {
            let mut g = gate();
            if !g.0 && g.1 == 0 {
                g.0 = true;
                return Quiet;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// An `App`'s place in the gate, released when the `App` is dropped.
struct Running;

impl Running {
    fn enter() -> Running {
        loop {
            {
                let mut g = gate();
                if !g.0 {
                    g.1 += 1;
                    return Running;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        gate().1 -= 1;
    }
}

#[derive(Default, Clone, Copy)]
pub struct Opts {
    /// A cluster keyfile: requests with `X-Shard-Direct` and this secret act
    /// as the cluster's own identity.
    pub keyfile: bool,
    /// A sync log handed to the router.
    pub sync_log: bool,
    /// A single-node shard coordinator handed to the router.
    pub coordinator: bool,
    /// A cluster manager (no peers) handed to the router.
    pub manager: bool,
    /// A blob rebalance worker (needs `coordinator`).
    pub blob_worker: bool,
}

pub struct App {
    pub tmp: TempDir,
    pub engine: StorageEngine,
    pub router: axum::Router,
    pub token: String,
    pub coordinator: Option<Arc<solidb::sharding::ShardCoordinator>>,
    pub sync_log: Option<Arc<solidb::sync::log::SyncLog>>,
    pub manager: Option<Arc<solidb::cluster::manager::ClusterManager>>,
    _running: Running,
}

impl App {
    pub fn new() -> App {
        App::with(Opts::default())
    }

    pub fn clustered() -> App {
        App::with(Opts {
            keyfile: true,
            sync_log: true,
            coordinator: true,
            manager: true,
            blob_worker: true,
        })
    }

    pub fn with(opts: Opts) -> App {
        install_log_capture();
        let running = Running::enter();
        let tmp = TempDir::new().expect("temp dir");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let engine = if opts.keyfile {
            StorageEngine::with_cluster_config(
                data.to_str().unwrap(),
                solidb::cluster::ClusterConfig {
                    node_id: "n1".to_string(),
                    peers: vec![],
                    replication_port: 0,
                    keyfile: Some(SECRET.to_string()),
                },
            )
            .expect("engine")
        } else {
            StorageEngine::new(data.to_str().unwrap()).expect("engine")
        };
        engine.initialize().expect("initialize");

        let sync_log = if opts.sync_log {
            let dir = tmp.path().join("log");
            Some(Arc::new(
                solidb::sync::log::SyncLog::new("n1".to_string(), dir.to_str().unwrap(), 64)
                    .expect("sync log"),
            ))
        } else {
            None
        };
        let manager = if opts.manager {
            let node = solidb::cluster::node::Node::new(
                "n1".to_string(),
                "127.0.0.1:1".to_string(),
                "127.0.0.1:2".to_string(),
            );
            let state = solidb::cluster::state::ClusterState::new("n1".to_string());
            let transport = Arc::new(solidb::cluster::transport::TcpTransport::new(
                "127.0.0.1:1".to_string(),
                Some(SECRET.to_string()),
            ));
            Some(Arc::new(solidb::cluster::manager::ClusterManager::new(
                node,
                state,
                transport,
                sync_log.clone(),
                Some(Arc::new(engine.clone())),
            )))
        } else {
            None
        };
        let coordinator = if opts.coordinator {
            Some(Arc::new(solidb::sharding::ShardCoordinator::new(
                Arc::new(engine.clone()),
                manager.clone(),
                sync_log.clone(),
            )))
        } else {
            None
        };

        let blob_worker = match (&coordinator, opts.blob_worker) {
            (Some(c), true) => Some(Arc::new(solidb::sharding::BlobRebalanceWorker::new(
                Arc::new(engine.clone()),
                c.clone(),
                manager.clone(),
                Arc::new(solidb::sharding::RebalanceConfig::default()),
            ))),
            _ => None,
        };
        let router = create_router(
            engine.clone(),
            manager.clone(),
            sync_log.clone(),
            coordinator.clone(),
            None,
            Arc::new(ScriptStats::default()),
            None,
            blob_worker,
            0,
        );
        let token = common::seed_user_token(&engine, "cov_admin", &["admin"]);
        App {
            tmp,
            engine,
            router,
            token,
            coordinator,
            sync_log,
            manager,
            _running: running,
        }
    }

    /// Serve the router on an ephemeral port of the loopback (for the
    /// WebSocket routes, and for a node another one calls).
    pub async fn serve(&self) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = self.router.clone();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        addr
    }

    /// A token for a user with exactly `roles`.
    pub fn user(&self, name: &str, roles: &[&str]) -> String {
        common::seed_user_token(&self.engine, name, roles)
    }

    /// One request as the admin; the body is sent as JSON unless it is
    /// `Value::Null`. Returns the status and the body text.
    pub async fn call(&self, method: &str, path: &str, body: Value) -> (u16, String) {
        self.send(Row::new(method, path, body, 0, "")).await
    }

    /// `call`, the body parsed as JSON (`Null` when it is not JSON).
    pub async fn json(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let (s, t) = self.call(method, path, body).await;
        (s, serde_json::from_str(&t).unwrap_or(Value::Null))
    }

    pub async fn send(&self, row: Row) -> (u16, String) {
        let (status, _, body) = self.send_full(row).await;
        (status, body)
    }

    /// `send`, with the response headers.
    pub async fn send_full(&self, row: Row) -> (u16, axum::http::HeaderMap, String) {
        let mut b = Request::builder()
            .method(row.method.as_str())
            .uri(&row.path);
        let token = row.token.clone().unwrap_or_else(|| self.token.clone());
        if !token.is_empty() {
            b = b.header("Authorization", format!("Bearer {}", token));
        }
        for (k, v) in &row.headers {
            b = b.header(k.as_str(), v.as_str());
        }
        let body = match (&row.raw, &row.body) {
            (Some(raw), _) => Body::from(raw.clone()),
            (None, Value::Null) => Body::empty(),
            (None, v) => {
                if !row
                    .headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                {
                    b = b.header("Content-Type", "application/json");
                }
                Body::from(v.to_string())
            }
        };
        let resp = self
            .router
            .clone()
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, String::from_utf8_lossy(&bytes).to_string())
    }

    /// Run every row in order; return one line per row that did not answer
    /// as written.
    pub async fn check(&self, rows: Vec<Row>) -> Vec<String> {
        let mut wrong = Vec::new();
        for row in rows {
            let label = format!("{} {}", row.method, row.path);
            let (want_status, want_frag, absent) =
                (row.status, row.frag.clone(), row.absent.clone());
            let (status, body) = self.send(row).await;
            let short: String = body.chars().take(400).collect();
            if status != want_status {
                wrong.push(format!(
                    "{label}\n    want {want_status}\n    got  {status} {short}"
                ));
            } else if !body.contains(&want_frag) {
                wrong.push(format!(
                    "{label}\n    want body with {want_frag:?}\n    got  {status} {short}"
                ));
            } else if let Some(a) = absent {
                if body.contains(&a) {
                    wrong.push(format!(
                        "{label}\n    want body without {a:?}\n    got  {status} {short}"
                    ));
                }
            }
        }
        wrong
    }

    /// `check` and fail the test with every wrong row.
    pub async fn assert_rows(&self, rows: Vec<Row>) {
        let wrong = self.check(rows).await;
        assert!(
            wrong.is_empty(),
            "{} row(s) wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    /// A database with the given document collections.
    pub async fn db(&self, db: &str, collections: &[&str]) {
        let (s, b) = self
            .call("POST", "/_api/database", serde_json::json!({ "name": db }))
            .await;
        assert!(s == 200 || s == 201, "create db {db}: {s} {b}");
        for c in collections {
            let (s, b) = self
                .call(
                    "POST",
                    &format!("/_api/database/{db}/collection"),
                    serde_json::json!({ "name": c }),
                )
                .await;
            assert!(s == 200 || s == 201, "create collection {c}: {s} {b}");
        }
    }

    /// Insert documents through the API.
    pub async fn insert(&self, db: &str, coll: &str, docs: &[Value]) {
        for d in docs {
            let (s, b) = self
                .call(
                    "POST",
                    &format!("/_api/database/{db}/document/{coll}"),
                    d.clone(),
                )
                .await;
            assert!(s == 200 || s == 201, "insert into {coll}: {s} {b}");
        }
    }

    /// Run an SDBQL query and return its `result` array.
    pub async fn query(&self, db: &str, q: &str) -> Vec<Value> {
        let (s, v) = self
            .json(
                "POST",
                &format!("/_api/database/{db}/cursor"),
                serde_json::json!({ "query": q }),
            )
            .await;
        assert_eq!(s, 200, "query {q}: {v}");
        v["result"].as_array().cloned().unwrap_or_default()
    }
}

pub struct Row {
    pub method: String,
    pub path: String,
    pub body: Value,
    pub raw: Option<Vec<u8>>,
    pub status: u16,
    pub frag: String,
    pub absent: Option<String>,
    pub headers: Vec<(String, String)>,
    /// `Some("")` sends no Authorization header; `None` sends the admin's.
    pub token: Option<String>,
}

impl Row {
    pub fn new(method: &str, path: &str, body: Value, status: u16, frag: &str) -> Row {
        Row {
            method: method.to_string(),
            path: path.to_string(),
            body,
            raw: None,
            status,
            frag: frag.to_string(),
            absent: None,
            headers: Vec::new(),
            token: None,
        }
    }

    pub fn h(mut self, k: &str, v: &str) -> Row {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    /// Sent as the cluster's own identity (`X-Shard-Direct` + secret).
    pub fn internal(self) -> Row {
        self.h("X-Shard-Direct", "true")
            .h("X-Cluster-Secret", SECRET)
    }

    pub fn by_user(mut self, token: &str) -> Row {
        self.token = Some(token.to_string());
        self
    }

    pub fn anon(mut self) -> Row {
        self.token = Some(String::new());
        self
    }

    pub fn raw(mut self, bytes: impl Into<Vec<u8>>) -> Row {
        self.raw = Some(bytes.into());
        self
    }

    pub fn without(mut self, frag: &str) -> Row {
        self.absent = Some(frag.to_string());
        self
    }
}

/// Row shorthands.
pub fn get(path: &str, status: u16, frag: &str) -> Row {
    Row::new("GET", path, Value::Null, status, frag)
}
pub fn post(path: &str, body: Value, status: u16, frag: &str) -> Row {
    Row::new("POST", path, body, status, frag)
}
pub fn put(path: &str, body: Value, status: u16, frag: &str) -> Row {
    Row::new("PUT", path, body, status, frag)
}
pub fn patch(path: &str, body: Value, status: u16, frag: &str) -> Row {
    Row::new("PATCH", path, body, status, frag)
}
pub fn delete(path: &str, status: u16, frag: &str) -> Row {
    Row::new("DELETE", path, Value::Null, status, frag)
}

pub fn ok_status(s: StatusCode) -> u16 {
    s.as_u16()
}

pub const BOUNDARY: &str = "covboundary7f3a";

/// A `multipart/form-data` body: `(field name, file name, content type,
/// bytes)` per part.
/// One part of a multipart body: name, file name, content type, bytes.
pub type Part<'a> = (&'a str, Option<&'a str>, Option<&'a str>, &'a [u8]);

pub fn multipart(parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, file, ctype, bytes) in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        let mut disp = format!("Content-Disposition: form-data; name=\"{name}\"");
        if let Some(f) = file {
            disp.push_str(&format!("; filename=\"{f}\""));
        }
        body.extend_from_slice(disp.as_bytes());
        body.extend_from_slice(b"\r\n");
        if let Some(c) = ctype {
            body.extend_from_slice(format!("Content-Type: {c}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// A POST of a multipart body built by [`multipart`].
pub fn upload(path: &str, body: Vec<u8>, status: u16, frag: &str) -> Row {
    Row::new("POST", path, Value::Null, status, frag)
        .raw(body)
        .h(
            "Content-Type",
            &format!("multipart/form-data; boundary={BOUNDARY}"),
        )
}
