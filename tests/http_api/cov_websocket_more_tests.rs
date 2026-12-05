//! More of the changefeed socket: the per-connection subscription limit, a
//! columnar collection's feed, a truncate in HTMX framing, a row policy
//! deciding what a non-admin is shown, an API key's live-query token, and an open socket closed once its credential is
//! gone (on a paused clock, so the minute between checks passes at once).

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::cov_harness::App;
use crate::cov_websocket_tests::{connect, next_json, next_text, refused, send, until, Ws};

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_holds_at_most_64_subscriptions() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;
    for _ in 0..64 {
        send(
            &mut ws,
            json!({"type": "subscribe", "database": "d", "collection": "c"}),
        )
        .await;
    }
    for _ in 0..64 {
        assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    }
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "c"}),
    )
    .await;
    assert!(next_text(&mut ws)
        .await
        .contains("Subscription limit reached (64 per connection)"));
    send(
        &mut ws,
        json!({"type": "live_query", "database": "d", "query": "FOR x IN c RETURN x"}),
    )
    .await;
    assert!(next_text(&mut ws)
        .await
        .contains("Subscription limit reached"));
    // A pong is a heartbeat answer, not a request.
    ws.send(Message::Pong(vec![1].into())).await.unwrap();
    send(&mut ws, json!({"type": "nonsense"})).await;
    assert!(next_text(&mut ws).await.contains("unknown type"));
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_columnar_collection_and_a_truncate_are_fed() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.call(
        "POST",
        "/_api/database/d/columnar",
        json!({"name": "m", "columns": [{"name": "v", "type": "int64", "nullable": true}]}),
    )
    .await;
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={}", app.token)).await;
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "m"}),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["collection"], "m");
    app.call(
        "POST",
        "/_api/database/d/columnar/m/insert",
        json!({"rows": [{"v": 1}]}),
    )
    .await;
    let ev = next_json(&mut ws).await;
    assert_eq!(ev["collection"], "m", "{ev}");
    ws.close(None).await.ok();

    // The collection is named by a query whose FOR follows a LET.
    let mut hx = connect(
        addr,
        &format!("/_api/ws/changefeed?token={}&htmx=true", app.token),
    )
    .await;
    send(
        &mut hx,
        json!({"type": "subscribe", "database": "d", "query": "LET k = 1 FOR x IN c RETURN x"}),
    )
    .await;
    assert!(next_text(&mut hx).await.contains("Connected: c"));
    app.insert("d", "c", &[json!({"_key": "t1"})]).await;
    assert!(until(&mut hx, "INSERT").await.contains("t1"));
    let (s, _) = app
        .call("PUT", "/_api/database/d/collection/c/truncate", Value::Null)
        .await;
    assert_eq!(s, 200);
    until(&mut hx, "TRUNCATE").await;
    hx.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_policy_decides_what_a_non_admin_is_fed() {
    let app = App::new();
    app.db("d", &["notes"]).await;
    app.engine
        .get_database("d")
        .unwrap()
        .get_collection("notes")
        .unwrap()
        .set_row_policy(Some("doc.owner == CURRENT_USER"))
        .unwrap();
    let alice = app.user("ws_alice", &["editor"]);
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={alice}")).await;
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "notes"}),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["type"], "subscribed");
    app.insert(
        "d",
        "notes",
        &[
            json!({"_key": "theirs", "owner": "ws_bob"}),
            json!({"_key": "mine", "owner": "ws_alice"}),
        ],
    )
    .await;
    // Bob's note is not announced; Alice's is.
    let ev = next_json(&mut ws).await;
    assert_eq!(ev["key"], "mine", "{ev}");
    // A delete is judged on the document it removed (when the event carries
    // it); either way Bob's never shows, and the feed goes on.
    app.call(
        "DELETE",
        "/_api/database/d/document/notes/theirs",
        Value::Null,
    )
    .await;
    app.call(
        "DELETE",
        "/_api/database/d/document/notes/mine",
        Value::Null,
    )
    .await;
    app.insert(
        "d",
        "notes",
        &[json!({"_key": "after", "owner": "ws_alice"})],
    )
    .await;
    let seen = until(&mut ws, r#""key":"after""#).await;
    assert!(!seen.contains("theirs"), "{seen}");
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_keys_live_query_token_opens_the_changefeed() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let (s, v) = app
        .json(
            "POST",
            "/_api/auth/api-keys",
            json!({"name": "feed-key", "roles": ["admin"]}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let raw = v["key"].as_str().unwrap().to_string();
    let (s, b) = app
        .send(
            crate::cov_harness::get("/_api/livequery/token", 0, "")
                .anon()
                .h("X-API-Key", &raw),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    let live = serde_json::from_str::<Value>(&b).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let addr = app.serve().await;
    let req = format!("ws://{addr}/_api/ws/changefeed?token={live}")
        .into_client_request()
        .unwrap();
    assert_eq!(refused(req).await, None, "the key's token was refused");
}

// ---------------------------------------------------------------------------
// An open socket re-checks its credential every minute. The clock is paused
// (current-thread runtime): it jumps to the next timer whenever nothing else
// can run, so the minute passes at once.

async fn next_frame(ws: &mut Ws) -> String {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(600), ws.next())
            .await
            .expect("a frame")
            .expect("open")
            .expect("frame");
        if let Message::Text(t) = msg {
            return t.to_string();
        }
    }
}

/// Frames until the socket says the session ended. Its last frames may race
/// the heartbeat: the client answers a ping on its next read, and that write
/// fails once the server has closed, before the text it already sent is
/// handed over. Then the audit line says why the server closed it.
async fn until_closed_for(ws: &mut Ws, user: &str) {
    loop {
        match tokio::time::timeout(Duration::from_secs(600), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) if t.contains("Session no longer valid") => {
                assert!(t.contains(r#""type":"error""#), "{t}");
                return;
            }
            Ok(Some(Ok(_))) => {}
            Ok(_) => {
                assert!(
                    crate::cov_harness::logged(&["audit", "closing WebSocket", user]),
                    "the socket of {user} ended with no reason logged"
                );
                return;
            }
            Err(_) => panic!("the socket of {user} stayed open"),
        }
    }
}

fn delete_user(app: &App, name: &str) {
    app.engine
        .get_database("_system")
        .unwrap()
        .system_collection("_admins")
        .unwrap()
        .delete(name)
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_changefeed_closes_once_its_user_is_deleted() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let token = app.user("reval_feed", &["admin"]);
    let addr = app.serve().await;
    let mut ws = connect(addr, &format!("/_api/ws/changefeed?token={token}")).await;
    send(
        &mut ws,
        json!({"type": "subscribe", "database": "d", "collection": "c"}),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&next_frame(&mut ws).await).unwrap()["type"],
        "subscribed"
    );
    // A first check passes while the user exists (reading meanwhile, so the
    // heartbeat pings are answered).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(61);
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => break,
            Ok(Some(Ok(Message::Text(t)))) => {
                assert!(!t.contains("Session no longer valid"), "{t}")
            }
            Ok(Some(Ok(_))) => {}
            other => panic!("the socket ended early: {other:?}"),
        }
    }
    delete_user(&app, "reval_feed");
    until_closed_for(&mut ws, "reval_feed").await;
}

#[tokio::test(start_paused = true)]
async fn the_monitoring_and_cluster_sockets_close_once_their_user_is_deleted() {
    let app = App::with(crate::cov_harness::Opts {
        manager: true,
        ..Default::default()
    });
    let mon_token = app.user("reval_mon", &["admin"]);
    let cl_token = app.user("reval_cl", &["admin"]);
    let addr = app.serve().await;
    let mut mon = connect(addr, &format!("/_api/monitoring/ws?token={mon_token}")).await;
    let mut cl = connect(addr, &format!("/_api/cluster/status/ws?token={cl_token}")).await;
    assert!(next_frame(&mut mon).await.contains("num_cpus"));
    assert!(next_frame(&mut cl).await.starts_with('{'));
    delete_user(&app, "reval_mon");
    delete_user(&app, "reval_cl");
    until_closed_for(&mut mon, "reval_mon").await;
    until_closed_for(&mut cl, "reval_cl").await;
}
