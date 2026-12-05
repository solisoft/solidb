//! WebSocket scripts (`solidb.ws`) driven end to end: an axum route upgrades
//! the connection and hands it to `ScriptEngine::execute_ws`, and a
//! tokio-tungstenite client talks to the script. Covers send / recv /
//! recv_any / close, channels and presence through the `ChannelManager`, a
//! failing script, and the `ChannelManager` API on its own.

use crate::support::{self, Env, DB};
use axum::extract::ws::WebSocketUpgrade;
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use solidb::scripting::{ChannelManager, ScriptEngine, ScriptUser};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub(crate) type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Serve `code` as a WebSocket script; returns the URL and a receiver for
/// each connection's `execute_ws` outcome.
pub(crate) async fn serve(
    engine: ScriptEngine,
    code: &str,
) -> (String, mpsc::UnboundedReceiver<Result<(), String>>) {
    let script = support::script("ws", code);
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/ws",
        get(move |ws: WebSocketUpgrade| {
            let engine = engine.clone();
            let script = script.clone();
            let tx = tx.clone();
            async move {
                ws.on_upgrade(move |socket| async move {
                    let mut ctx = support::context(ScriptUser::anonymous(), None);
                    ctx.is_websocket = true;
                    let r = engine.execute_ws(&script, DB, &ctx, socket).await;
                    let _ = tx.send(r.map_err(|e| format!("{e:?}")));
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{addr}/ws"), rx)
}

pub(crate) async fn connect(url: &str) -> Client {
    let (client, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("ws connect");
    client
}

/// The next text frame, skipping pings and pongs.
pub(crate) async fn next_text(client: &mut Client) -> String {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), client.next())
            .await
            .expect("timed out waiting for a frame")
            .expect("stream ended")
            .expect("frame error");
        match msg {
            Message::Text(t) => return t.to_string(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

pub(crate) async fn outcome(
    rx: &mut mpsc::UnboundedReceiver<Result<(), String>>,
) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("script did not finish")
        .expect("no outcome")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_recv_recv_any_and_client_close() {
    let env = Env::new();
    let (url, mut done) = serve(
        env.plain.clone(),
        r#"
        local ws = solidb.ws
        ws.send("hello " .. tostring(request.is_websocket))
        local m = ws.recv()
        ws.send("echo:" .. m)
        local b = ws.recv()
        ws.send("bin:" .. b)
        local any = ws.recv_any(5000)
        ws.send("any:" .. any[1] .. ":" .. any[2])
        local anyb = ws.recv_any(5000)
        ws.send("anybin:" .. anyb[1] .. ":" .. anyb[2])
        local t = ws.recv_any(50)
        ws.send("timeout:" .. tostring(t))
        -- long enough for the busy-loop hook to fire a few times
        local s = 0
        for i = 1, 300000 do s = s + i end
        ws.send("sum:" .. s)
        local closed = ws.recv()
        if closed ~= nil then error("expected nil after close, got " .. tostring(closed)) end
        "#,
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "hello true");
    c.send(Message::text("ping1")).await.unwrap();
    assert_eq!(next_text(&mut c).await, "echo:ping1");
    // A ping in between is skipped by recv.
    c.send(Message::Ping(vec![1].into())).await.unwrap();
    c.send(Message::binary(b"bin1".to_vec())).await.unwrap();
    assert_eq!(next_text(&mut c).await, "bin:bin1");
    c.send(Message::text("x")).await.unwrap();
    assert_eq!(next_text(&mut c).await, "any:x:ws");
    c.send(Message::binary(b"y".to_vec())).await.unwrap();
    assert_eq!(next_text(&mut c).await, "anybin:y:ws");
    assert_eq!(next_text(&mut c).await, "timeout:nil");
    assert_eq!(
        next_text(&mut c).await,
        format!("sum:{}", 300000u64 * 300001 / 2)
    );
    c.close(None).await.unwrap();
    assert_eq!(outcome(&mut done).await, Ok(()));
    assert!(env.stats.total_ws_connections.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn channels_and_presence() {
    let env = Env::new();
    let cm = Arc::new(ChannelManager::new());
    let (url, mut done) = serve(
        env.plain.clone().with_channel_manager(cm.clone()),
        r#"
        local ws = solidb.ws
        ws.channel.subscribe("room")
        local subs = ws.channel.list()
        ws.channel.broadcast("room", { text = "hi", n = 1 })
        local ev = ws.recv_any(2000)
        ws.presence.join("room", { name = "ann" })
        local pev = ws.recv_any(2000)
        local plist = ws.presence.list("room")
        ws.presence.leave("room")
        local lev = ws.recv_any(2000)
        local plist2 = ws.presence.list("room")
        ws.channel.unsubscribe("room")
        local subs2 = ws.channel.list()
        local bad_ok, bad_err = pcall(ws.channel.broadcast, "nowhere", 1)
        ws.send(json.encode({
            subs = subs, kind = ev[2], channel = ev[1].channel, data = ev[1].data,
            has_sender = ev[1].sender_id ~= nil, ts = ev[1].timestamp > 0,
            pkind = pev[2], ptype = pev[1].event_type, puser = pev[1].user_info.name,
            pconn = pev[1].connection_id ~= nil, pchan = pev[1].channel,
            plist_n = #plist, plist_user = plist[1].user_info.name, plist_joined = plist[1].joined_at > 0,
            ltype = lev[1].event_type, plist2 = #plist2, subs2 = #subs2,
            bad_ok = bad_ok, bad_err = tostring(bad_err),
        }))
        ws.recv()
        "#,
    )
    .await;
    let mut c = connect(&url).await;
    let report: Value = serde_json::from_str(&next_text(&mut c).await).unwrap();
    assert_eq!(report["subs"], json!(["room"]));
    assert_eq!(report["kind"], "channel");
    assert_eq!(report["channel"], "room");
    assert_eq!(report["data"], json!({ "text": "hi", "n": 1 }));
    assert_eq!(report["has_sender"], true);
    assert_eq!(report["ts"], true);
    assert_eq!(report["pkind"], "presence");
    assert_eq!(report["ptype"], "join");
    assert_eq!(report["puser"], "ann");
    assert_eq!(report["pconn"], true);
    assert_eq!(report["pchan"], "room");
    assert_eq!(report["plist_n"], 1);
    assert_eq!(report["plist_user"], "ann");
    assert_eq!(report["plist_joined"], true);
    assert_eq!(report["ltype"], "leave");
    assert_eq!(report["plist2"], 0);
    assert_eq!(report["subs2"], 0);
    assert_eq!(report["bad_ok"], false);
    assert!(
        report["bad_err"]
            .as_str()
            .unwrap()
            .contains("Broadcast error"),
        "{report}"
    );
    c.close(None).await.unwrap();
    assert_eq!(outcome(&mut done).await, Ok(()));
    // The connection was unregistered when the script ended.
    assert_eq!(cm.stats.active_connections.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_script_reports_to_the_client_and_close_from_the_script() {
    let env = Env::new();
    let (url, mut done) = serve(
        env.plain.clone(),
        r#"solidb.ws.send("before") error("ws boom")"#,
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "before");
    let err_frame = next_text(&mut c).await;
    assert!(
        err_frame.starts_with("Lua Error:") && err_frame.contains("ws boom"),
        "{err_frame}"
    );
    let r = outcome(&mut done).await;
    assert!(r.as_ref().unwrap_err().contains("ws boom"), "{r:?}");

    // No channel manager: no `channel` / `presence`; ws.close() closes.
    let (url, mut done) = serve(
        env.plain.clone(),
        r#"
        solidb.ws.send("nochan:" .. tostring(solidb.ws.channel == nil and solidb.ws.presence == nil))
        solidb.ws.close()
        "#,
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "nochan:true");
    let closed = loop {
        match tokio::time::timeout(Duration::from_secs(10), c.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break true,
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(other)) => panic!("unexpected {other:?}"),
        }
    };
    assert!(closed);
    assert_eq!(outcome(&mut done).await, Ok(()));
}

#[tokio::test]
async fn channel_manager_api() {
    let cm = ChannelManager::default();
    let (a, mut a_rx) = cm.register_connection("db1");
    let (b, _b_rx) = cm.register_connection("db1");
    let (other, _o_rx) = cm.register_connection("db2");

    // Unknown connection / channel.
    let ghost = "ghost".to_string();
    let err = cm.subscribe(&ghost, "c").unwrap_err();
    assert!(err.to_string().contains("ghost"), "{err}");
    let err = cm
        .broadcast("db1", "nochannel", json!(1), None)
        .unwrap_err();
    assert!(err.to_string().contains("nochannel"), "{err}");
    assert!(format!("{err:?}").contains("nochannel"));
    assert!(cm.broadcast_from(&ghost, "c", json!(1)).is_err());
    cm.unsubscribe(&ghost, "c");
    cm.presence_leave(&ghost, "c");
    assert!(cm.presence_join(&ghost, "c", json!({})).is_err());

    cm.subscribe(&a, "news").unwrap();
    cm.subscribe(&other, "news").unwrap();
    assert_eq!(cm.list_subscriptions(&a), vec!["news".to_string()]);
    assert!(cm.list_subscriptions(&ghost).is_empty());
    // Same channel name in another database is another channel.
    assert_eq!(
        cm.broadcast("db1", "news", json!({ "v": 1 }), Some(&b))
            .unwrap(),
        1
    );
    match a_rx.recv().await.unwrap() {
        solidb::scripting::channel_manager::ChannelEvent::Message(m) => {
            assert_eq!(m.data, json!({ "v": 1 }));
            assert_eq!(m.sender_id.as_deref(), Some(b.as_str()));
        }
        other => panic!("{other:?}"),
    }
    assert!(cm.get_event_sender(&a).is_some());
    assert!(cm.get_event_sender(&ghost).is_none());

    // Presence without a subscription still lists, and leaving twice is a no-op.
    cm.presence_join(&b, "lobby", json!({ "n": "b" })).unwrap();
    assert_eq!(cm.presence_list("db1", "lobby").len(), 1);
    assert!(cm.presence_list("db2", "lobby").is_empty());
    cm.presence_leave(&b, "lobby");
    cm.presence_leave(&b, "lobby");
    assert!(cm.presence_list("db1", "lobby").is_empty());
    cm.unsubscribe(&a, "news");
    cm.unsubscribe(&a, "news");
    assert!(cm.list_subscriptions(&a).is_empty());

    for t in [
        solidb::scripting::channel_manager::PresenceEventType::Join,
        solidb::scripting::channel_manager::PresenceEventType::Leave,
        solidb::scripting::channel_manager::PresenceEventType::Update,
    ] {
        assert!(["join", "leave", "update"].contains(&t.to_string().as_str()));
    }
    cm.unregister_connection(&a);
    cm.unregister_connection(&b);
    cm.unregister_connection(&other);
    cm.unregister_connection(&ghost);
    assert_eq!(cm.stats.active_connections.load(Ordering::SeqCst), 0);
}
