//! The changefeed WebSocket past its handshake (card #1184): what a
//! principal may subscribe to, and what a subscriber that leaves
//! mid-stream leaves behind.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use solidb::scripting::ScriptStats;
use solidb::server::auth::AuthService;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::common;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct App {
    addr: std::net::SocketAddr,
    engine: StorageEngine,
    _server: tokio::task::JoinHandle<()>,
    _tmp: TempDir,
}

async fn spawn() -> App {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("other".to_string()).unwrap();
    let db = engine.get_database("_system").unwrap();
    db.create_collection("notes".to_string(), None).unwrap();
    let router = create_router(
        engine.clone(),
        None,
        None,
        None,
        None,
        Arc::new(ScriptStats::default()),
        None,
        None,
        0,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service()).await;
    });
    App {
        addr,
        engine,
        _server: server,
        _tmp: tmp,
    }
}

async fn connect(app: &App, token: &str) -> Ws {
    let url = format!("ws://{}/_api/ws/changefeed?token={token}", app.addr);
    tokio_tungstenite::connect_async(url)
        .await
        .expect("upgrade")
        .0
}

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a frame within 5 s")
            .expect("the connection is open")
            .expect("no WebSocket error");
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).expect("a JSON frame");
        }
    }
}

async fn ask(ws: &mut Ws, request: Value) -> Value {
    ws.send(Message::Text(request.to_string().into()))
        .await
        .unwrap();
    next_json(ws).await
}

/// A subscription or live query needs Read on its database, and never
/// reaches a credential collection, whoever asks (card #1184).
#[tokio::test]
async fn a_subscription_needs_read_on_its_database_and_never_reaches_credentials() {
    let app = spawn().await;
    let viewer = common::seed_user_token(&app.engine, "viewer_user", &["viewer"]);
    let admin = common::seed_user_token(&app.engine, "admin_user", &["admin"]);
    common::seed_user_token(&app.engine, "elsewhere", &["viewer"]);
    let elsewhere = AuthService::create_jwt_with_roles(
        "elsewhere",
        Some(vec!["viewer".to_string()]),
        Some(vec!["other".to_string()]),
    )
    .unwrap();

    let mut ws = connect(&app, &viewer).await;
    let ok = ask(
        &mut ws,
        json!({"type": "subscribe", "collection": "notes", "database": "_system"}),
    )
    .await;
    assert_eq!(ok["type"], "subscribed", "{ok}");

    // A token scoped to another database.
    let mut ws = connect(&app, &elsewhere).await;
    for request in [
        json!({"type": "subscribe", "collection": "notes", "database": "_system", "id": "s"}),
        json!({"type": "live_query", "query": "FOR n IN notes RETURN n", "database": "_system", "id": "q"}),
    ] {
        let refused = ask(&mut ws, request.clone()).await;
        let error = refused["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("denied") || error.contains("ermission"),
            "{request} → {refused}"
        );
        assert_eq!(
            refused["id"], request["id"],
            "the refusal names its request"
        );
    }

    // Credentials: not even an admin subscribes to them.
    for token in [&viewer, &admin] {
        let mut ws = connect(&app, token).await;
        for name in ["_admins", "_api_keys", "_env", "_user_roles"] {
            let refused = ask(
                &mut ws,
                json!({"type": "subscribe", "collection": name, "database": "_system"}),
            )
            .await;
            assert!(
                refused["error"].as_str().is_some_and(|e| e.contains(name)),
                "subscribe {name}: {refused}"
            );
            let refused = ask(
                &mut ws,
                json!({"type": "live_query", "query": format!("FOR d IN {name} RETURN d"), "database": "_system"}),
            )
            .await;
            assert!(
                refused["error"].as_str().is_some_and(|e| e.contains(name)),
                "live_query {name}: {refused}"
            );
        }
    }
}

/// A subscriber that leaves mid-stream takes its forwarders with it, and
/// the others go on receiving (card #1184).
#[tokio::test]
async fn a_subscriber_leaving_mid_stream_leaves_nothing_behind() {
    let app = spawn().await;
    let token = common::seed_user_token(&app.engine, "watcher", &["viewer"]);
    let notes = app
        .engine
        .get_database("_system")
        .unwrap()
        .get_collection("notes")
        .unwrap();
    let before = notes.change_sender.receiver_count();

    let subscribe = json!({"type": "subscribe", "collection": "notes", "database": "_system"});
    let mut staying = connect(&app, &token).await;
    assert_eq!(
        ask(&mut staying, subscribe.clone()).await["type"],
        "subscribed"
    );
    let mut leaving = Vec::new();
    for _ in 0..5 {
        let mut ws = connect(&app, &token).await;
        assert_eq!(ask(&mut ws, subscribe.clone()).await["type"], "subscribed");
        leaving.push(ws);
    }
    assert_eq!(notes.change_sender.receiver_count(), before + 6);

    // A write reaches everyone; then five leave, some mid-stream with
    // events still on their way, some cleanly.
    notes.insert(json!({"_key": "n1"})).unwrap();
    assert_eq!(next_json(&mut staying).await["key"], "n1");
    for i in 0..20 {
        notes.insert(json!({"_key": format!("burst{i}")})).unwrap();
    }
    for (i, mut ws) in leaving.into_iter().enumerate() {
        if i % 2 == 0 {
            let _ = ws.close(None).await;
        }
        drop(ws);
    }
    // Their forwarders go once the server sees them gone.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        // A change wakes the forwarders of a quiet subscription.
        notes.insert(json!({})).unwrap();
        if notes.change_sender.receiver_count() == before + 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} receivers left, {} expected",
            notes.change_sender.receiver_count(),
            before + 1
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The one that stayed still gets every change, in order.
    let mut seen = Vec::new();
    while seen.len() < 20 {
        let event = next_json(&mut staying).await;
        if let Some(key) = event["key"].as_str().filter(|k| k.starts_with("burst")) {
            seen.push(key.to_string());
        }
    }
    let want: Vec<String> = (0..20).map(|i| format!("burst{i}")).collect();
    assert_eq!(seen, want);
}

/// Resident memory of this process, in bytes (Linux).
fn rss() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    pages * 4096
}

/// Many subscribers that never read cost a bounded amount of memory, do
/// not hold the writers back, and do not keep a reading subscriber from
/// the stream (card #1186): each stage between a collection and a socket
/// is a bounded channel (broadcast 100, subscription 1,000, connection
/// 1,000), and a subscriber that falls behind loses events, told how many.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_subscribers_cost_bounded_memory() {
    let app = spawn().await;
    let token = common::seed_user_token(&app.engine, "slow", &["viewer"]);
    let notes = app
        .engine
        .get_database("_system")
        .unwrap()
        .get_collection("notes")
        .unwrap();
    let subscribe = json!({"type": "subscribe", "collection": "notes", "database": "_system"});
    let mut slow = Vec::new();
    for _ in 0..40 {
        let mut ws = connect(&app, &token).await;
        assert_eq!(ask(&mut ws, subscribe.clone()).await["type"], "subscribed");
        slow.push(ws);
    }
    let mut fast = connect(&app, &token).await;
    assert_eq!(
        ask(&mut fast, subscribe.clone()).await["type"],
        "subscribed"
    );
    let reader = tokio::spawn(async move {
        loop {
            let event = next_json(&mut fast).await;
            if event["key"] == "last" {
                return;
            }
        }
    });

    let before = rss();
    let started = std::time::Instant::now();
    let writer = notes.clone();
    tokio::task::spawn_blocking(move || {
        for i in 0..200_000 {
            writer
                .insert(json!({"_key": format!("n{i}"), "text": "a few words of a note"}))
                .unwrap();
        }
        writer.insert(json!({"_key": "last"})).unwrap();
    })
    .await
    .unwrap();
    let took = started.elapsed();
    let grew = rss().saturating_sub(before);
    // Unbounded, 40 subscribers x 200,000 events would hold about 4 GB;
    // bounded, a few thousand events each. The process is shared with the
    // other tests of the harness, hence the margin.
    assert!(grew < 1 << 30, "resident memory grew by {} MB", grew >> 20);
    assert!(
        took < Duration::from_secs(60),
        "200,000 writes took {took:?}"
    );
    tokio::time::timeout(Duration::from_secs(20), reader)
        .await
        .expect("the reading subscriber gets the last write")
        .unwrap();
    // A slow subscriber that reads at last is told it fell behind.
    let mut lagged = false;
    for _ in 0..3_000 {
        let event = next_json(&mut slow[0]).await;
        if event.get("missed").is_some() || event["type"] == "lagged" {
            lagged = true;
            break;
        }
    }
    assert!(lagged, "a subscriber that fell behind is told so");
    drop(slow);
}
