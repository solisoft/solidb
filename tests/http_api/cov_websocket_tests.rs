//! The WebSocket routes end to end: live queries (first result, re-run on
//! a change, and every refusal), subscriptions (by collection, by query, by
//! key, HTMX framing, a sharded collection), the monitoring and cluster
//! status sockets, and the Origin check.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::cov_harness::{App, Opts};

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn connect(addr: std::net::SocketAddr, path: &str) -> Ws {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .expect("ws connect");
    ws
}

/// Upgrade and return the refusal status, `None` when it upgraded.
pub(crate) async fn refused(
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Option<u16> {
    match tokio_tungstenite::connect_async(req).await {
        Ok(_) => None,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Some(resp.status().as_u16()),
        Err(e) => panic!("unexpected ws error: {e:?}"),
    }
}

pub(crate) async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// The next text frame, as JSON when it is JSON, within five seconds.
pub(crate) async fn next_text(ws: &mut Ws) -> String {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a frame within 5 s")
            .expect("open socket")
            .expect("frame");
        match msg {
            Message::Text(t) => return t.to_string(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

pub(crate) async fn next_json(ws: &mut Ws) -> Value {
    let t = next_text(ws).await;
    serde_json::from_str(&t).unwrap_or_else(|_| panic!("not JSON: {t}"))
}

/// Frames until one contains `needle` (others skipped), within five seconds.
pub(crate) async fn until(ws: &mut Ws, needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no frame with {needle}"
        );
        let t = next_text(ws).await;
        if t.contains(needle) {
            return t;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_query_answers_then_reruns_on_a_change() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert("d", "c", &[json!({"_key": "a"})]).await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;

    send(&mut ws, json!({"type": "live_query", "database": "d", "id": "q1", "query": "FOR d IN c SORT d._key RETURN d._key"})).await;
    let sub = next_json(&mut ws).await;
    assert_eq!(sub["type"], "subscribed", "{sub}");
    assert_eq!(sub["mode"], "live_query");
    assert_eq!(sub["id"], "q1");
    let first = next_json(&mut ws).await;
    assert_eq!(first["type"], "query_result", "{first}");
    assert_eq!(first["result"], json!(["a"]));
    assert_eq!(first["id"], "q1");

    // A burst of writes is answered by a re-run that sees them.
    app.insert("d", "c", &[json!({"_key": "b"}), json!({"_key": "c"})])
        .await;
    let rerun = until(&mut ws, r#""c""#).await;
    let rerun: Value = serde_json::from_str(&rerun).unwrap();
    assert_eq!(rerun["result"], json!(["a", "b", "c"]));
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn live_queries_that_cannot_run_are_refused_with_a_reason() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;

    send(&mut ws, json!({"type": "live_query", "database": "d"})).await;
    assert!(next_text(&mut ws)
        .await
        .contains("Missing 'query' field for live_query"));
    send(
        &mut ws,
        json!({"type": "live_query", "database": "d", "query": "FOR d IN"}),
    )
    .await;
    assert!(next_text(&mut ws).await.contains("Invalid SDBQL query"));
    send(
        &mut ws,
        json!({"type": "live_query", "database": "d", "query": "RETURN 1"}),
    )
    .await;
    assert!(next_text(&mut ws)
        .await
        .contains("must reference at least one collection"));
    send(&mut ws, json!({"type": "live_query", "database": "_system", "id": "p", "query": "FOR u IN _admins RETURN u"})).await;
    let protected = next_json(&mut ws).await;
    assert_eq!(protected["id"], "p", "{protected}");
    assert!(protected["error"].is_string(), "{protected}");
    // A write is subscribed, then refused at its first run.
    send(&mut ws, json!({"type": "live_query", "database": "d", "id": "w", "query": "FOR d IN c REMOVE d IN c"})).await;
    assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    let err = next_json(&mut ws).await;
    assert_eq!(err["type"], "error", "{err}");
    assert!(err["error"]
        .as_str()
        .unwrap()
        .contains("Live queries are read-only"));
    assert_eq!(err["id"], "w");
    // Not a request at all.
    send(&mut ws, json!({"type": "dance"})).await;
    assert!(next_text(&mut ws)
        .await
        .contains("Invalid subscription request or unknown type"));
    ws.send(Message::Text("not json".into())).await.unwrap();
    assert!(next_text(&mut ws)
        .await
        .contains("Invalid subscription request"));
    // Pings and binary frames are not requests: no answer, the socket
    // stays open.
    ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
    ws.send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "c"}),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_principal_without_read_gets_an_error_not_a_feed() {
    let app = App::new();
    app.db("d", &["c"]).await;
    // A user with no role at all.
    let nobody = app.user("ws_nobody", &[]);
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={nobody}")).await;
    send(
        &mut ws,
        json!({"type": "live_query", "database": "d", "id": "x", "query": "FOR d IN c RETURN d"}),
    )
    .await;
    let e = next_json(&mut ws).await;
    assert_eq!(e["id"], "x", "{e}");
    assert!(e["error"].is_string(), "{e}");
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "c", "id": "y"}),
    )
    .await;
    let e = next_json(&mut ws).await;
    assert_eq!(e["id"], "y", "{e}");
    assert!(e["error"].is_string(), "{e}");
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_by_query_key_and_htmx() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;

    // The collection is taken from the query.
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "query": "FOR x IN c RETURN x", "key": "k2"}),
    )
    .await;
    let sub = next_json(&mut ws).await;
    assert_eq!(sub, json!({"type": "subscribed", "collection": "c"}));
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "query": "RETURN 1"}),
    )
    .await;
    assert!(next_text(&mut ws)
        .await
        .contains("Collection required for subscribe mode"));
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "query": "FOR"}),
    )
    .await;
    assert!(next_text(&mut ws).await.contains("Collection required"));
    send(&mut ws, json!({"type": "subscribe", "database": "d"})).await;
    assert!(next_text(&mut ws).await.contains("Collection required"));
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "ghost"}),
    )
    .await;
    assert!(next_text(&mut ws)
        .await
        .contains("Collection 'ghost' not found"));

    // Only the key asked for comes through.
    app.insert(
        "d",
        "c",
        &[json!({"_key": "k1"}), json!({"_key": "k2", "v": 2})],
    )
    .await;
    let ev = next_json(&mut ws).await;
    assert_eq!(ev["key"], "k2", "{ev}");
    assert_eq!(ev["collection"], "c");
    ws.close(None).await.ok();

    // HTMX framing: HTML fragments instead of JSON.
    let mut hx = connect(
        addr,
        &format!("/_api/ws/changefeed?token={}&htmx=true", app.token),
    )
    .await;
    send(
        &mut hx,
        json!({"type": "subscribe", "database": "d", "collection": "c"}),
    )
    .await;
    assert!(next_text(&mut hx).await.contains("Connected: c"));
    app.insert("d", "c", &[json!({"_key": "k3"})]).await;
    let frag = next_text(&mut hx).await;
    assert!(frag.contains("INSERT") && frag.contains("k3"), "{frag}");
    app.call("PUT", "/_api/database/d/document/c/k3", json!({"v": 1}))
        .await;
    assert!(next_text(&mut hx).await.contains("UPDATE"));
    app.call("DELETE", "/_api/database/d/document/c/k3", Value::Null)
        .await;
    assert!(next_text(&mut hx).await.contains("DELETE"));
    hx.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_collection_feeds_from_its_shards() {
    let app = App::with(Opts {
        keyfile: true,
        coordinator: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "s"}),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    send(&mut ws, json!({"type": "live_query", "database": "d", "query": "FOR x IN s COLLECT WITH COUNT INTO n RETURN n", "local": true})).await;
    assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    let first = until(&mut ws, "query_result").await;
    assert!(first.contains("[0]"), "{first}");
    app.insert("d", "s", &[json!({"_key": "z1"})]).await;
    // The insert reaches the subscription from the shard it landed in, and
    // the live query re-runs.
    // Independent subscriptions can deliver either frame first.
    let (mut change, mut result) = (false, false);
    for _ in 0..16 {
        let frame = next_text(&mut ws).await;
        change |= frame.contains(r#""key":"z1""#);
        result |= frame.contains("query_result") && frame.contains("[1]");
        if change && result {
            break;
        }
    }
    assert!(change && result, "change={change}, query_result={result}");
    ws.close(None).await.ok();

    // A cluster-internal connection needs no token.
    let mut req = format!("ws://{addr}/_api/ws/changefeed?token=")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "X-Cluster-Secret",
        crate::cov_harness::SECRET.parse().unwrap(),
    );
    let (mut peer, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    send(
        &mut peer,
        json!({"type": "subscribe", "database": "d", "collection": "s", "local": true}),
    )
    .await;
    assert_eq!(next_json(&mut peer).await["type"], "subscribed");
    // A peer is sent the change event itself, the form its
    // `forward_remote_changes` reads.
    app.insert("d", "s", &[json!({"_key": "z2"})]).await;
    let ev = until(&mut peer, "z2").await;
    let ev: Value = serde_json::from_str(&ev).unwrap();
    assert_eq!(ev["key"], "z2", "{ev}");
    assert!(
        ev.get("type").is_some() && ev.get("operation").is_none(),
        "{ev}"
    );
    peer.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_monitoring_and_cluster_sockets_are_for_admins() {
    let app = App::with(Opts {
        keyfile: true,
        sync_log: true,
        manager: true,
        ..Default::default()
    });
    let viewer = app.user("ws_viewer", &["viewer"]);
    let addr = app.serve().await;

    let mut mon = connect(addr, &format!("/_api/monitoring/ws?token={}", app.token)).await;
    let stats = next_json(&mut mon).await;
    assert!(stats["num_cpus"].as_u64().unwrap() > 0, "{stats}");
    assert_eq!(stats["pid"], json!(std::process::id()));
    mon.close(None).await.ok();

    let mut cl = connect(
        addr,
        &format!("/_api/cluster/status/ws?token={}", app.token),
    )
    .await;
    let status = next_json(&mut cl).await;
    assert!(status.is_object(), "{status}");
    cl.send(Message::Ping(vec![9].into())).await.unwrap();
    cl.close(None).await.ok();

    for path in ["/_api/monitoring/ws", "/_api/cluster/status/ws"] {
        let req = format!("ws://{addr}{path}?token={viewer}")
            .into_client_request()
            .unwrap();
        assert_eq!(refused(req).await, Some(403), "{path} as a viewer");
        let req = format!("ws://{addr}{path}?token=garbage")
            .into_client_request()
            .unwrap();
        assert_eq!(refused(req).await, Some(401), "{path} with a bad token");
        // A browser from another origin, with no allow-list configured.
        let mut req = format!("ws://{addr}{path}?token={}", app.token)
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("Origin", "https://evil.example".parse().unwrap());
        assert_eq!(refused(req).await, Some(403), "{path} from another origin");
    }
    let mut req = format!("ws://{addr}/_api/ws/changefeed?token={}", app.token)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Origin", "https://evil.example".parse().unwrap());
    assert_eq!(refused(req).await, Some(403));

    // A live-query token opens the changefeed, and nothing else.
    let live = solidb::server::auth::AuthService::create_livequery_jwt(
        "cov_admin",
        Some(vec!["admin".into()]),
        None,
    )
    .unwrap();
    let req = format!("ws://{addr}/_api/monitoring/ws?token={live}")
        .into_client_request()
        .unwrap();
    assert_eq!(refused(req).await, Some(403));
    let req = format!("ws://{addr}/_api/cluster/status/ws?token={live}")
        .into_client_request()
        .unwrap();
    assert_eq!(refused(req).await, Some(401));
    let req = format!("ws://{addr}/_api/ws/changefeed?token={live}")
        .into_client_request()
        .unwrap();
    assert_eq!(refused(req).await, None);
}
