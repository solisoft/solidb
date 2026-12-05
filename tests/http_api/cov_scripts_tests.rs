//! Scripts and services: their management routes (with the sync-log
//! entries a peer needs), the OpenAPI document of a service, and — with Lua
//! built in — a service's scripts served at `/api/{db}/{service}/{path}` and
//! the REPL.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts};

const D: &str = "/_api/database/d";

fn logged(app: &App, collection: &str) -> Vec<String> {
    app.sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .into_iter()
        .filter(|e| e.collection == collection)
        .map(|e| format!("{:?} {}", e.operation, e.key))
        .collect()
}

fn script(name: &str, path: &str, methods: &[&str], code: &str, service: &str) -> Value {
    json!({"name": name, "path": path, "methods": methods, "code": code, "service": service, "description": format!("{name} script")})
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_and_services_are_managed_and_logged() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    let scripts = format!("{D}/scripts");
    let services = format!("{D}/services");
    app.assert_rows(vec![
        get(&scripts, 200, r#""scripts":[]"#),
        get(&services, 200, r#""services":[]"#),
        post(&scripts, script("evil", "../etc/passwd", &["GET"], "return 1", "shop"), 400, "parent-dir traversal"),
        post(&services, json!({"key": "shop", "name": "Shop", "description": "the shop", "version": "2.1.0"}), 200, r#""key":"shop""#),
        post(&services, json!({"key": "shop", "name": "Again"}), 400, "already exists"),
        post(&scripts, script("hello", "hello", &["GET", "POST", "WS"], "return {hello = 'world'}", "shop"), 200, r#""service":"shop""#),
        post(&scripts, script("user", "users/:id", &["GET"], "return request.params.id", "shop"), 200, ""),
        post(&scripts, script("hello", "hello", &["GET"], "return 1", "shop"), 400, "already exists in this scope"),
        get(&scripts, 200, r#""name":"user""#),
        get(&services, 200, r#""script_count":2"#),
        get(&format!("{services}/shop"), 200, r#""name":"Shop""#),
        get(&format!("{services}/nope"), 404, ""),
        put(&format!("{services}/shop"), json!({"name": "Shop 2", "description": "new", "version": "3.0.0", "enabled": true, "require_auth": false}), 200, "Shop 2"),
        put(&format!("{services}/nope"), json!({"name": "x"}), 404, ""),
        get(&format!("{services}/shop/openapi"), 200, r#""/api/d/shop/users/:id""#),
        get(&format!("{services}/shop/openapi"), 200, r#""version":"3.0.0""#).without(r#""ws""#),
        get(&format!("{services}/nope/openapi"), 404, ""),
    ])
    .await;

    let (_, list) = app.json("GET", &scripts, Value::Null).await;
    let hello_id = list["scripts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "hello")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    app.assert_rows(vec![
        get(
            &format!("{scripts}/{hello_id}"),
            200,
            "return {hello = 'world'}",
        ),
        put(
            &format!("{scripts}/{hello_id}"),
            script(
                "hello",
                "hello",
                &["GET"],
                "return {hello = 'there'}",
                "shop",
            ),
            200,
            "",
        ),
        get(&format!("{scripts}/{hello_id}"), 200, "there"),
        get(&format!("{scripts}/missing"), 404, ""),
        delete(&format!("{scripts}/{hello_id}"), 200, r#""deleted":true"#),
        get(&format!("{scripts}/{hello_id}"), 404, ""),
        // Deleting the service takes its remaining script with it.
        delete(&format!("{services}/shop"), 200, r#""scripts_deleted":1"#),
        get(&scripts, 200, r#""scripts":[]"#),
        delete(&format!("{services}/shop"), 404, ""),
    ])
    .await;

    let s = logged(&app, "_scripts");
    assert!(s.iter().any(|e| e.starts_with("Insert")), "{s:?}");
    assert!(s.iter().any(|e| e.starts_with("Update")), "{s:?}");
    assert!(
        s.iter().any(|e| e == &format!("Delete {hello_id}")),
        "{s:?}"
    );
    let v = logged(&app, "_services");
    assert_eq!(
        v.iter()
            .map(|e| e.split(' ').next().unwrap())
            .collect::<Vec<_>>(),
        vec!["Insert", "Update", "Delete"],
        "{v:?}"
    );
}

#[cfg(not(feature = "lua"))]
#[tokio::test(flavor = "multi_thread")]
async fn without_lua_a_service_and_the_repl_say_so() {
    let app = App::new();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        get(
            "/api/d/shop/hello",
            501,
            "Lua is not built into this binary",
        ),
        post(
            &format!("{D}/repl"),
            json!({"code": "return 1"}),
            501,
            "Lua is not built into this binary",
        ),
    ])
    .await;
}

#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
async fn a_services_scripts_are_served_under_api() {
    let app = App::new();
    app.db("d", &[]).await;
    let scripts = format!("{D}/scripts");
    let services = format!("{D}/services");
    for (method, path, body) in [
        (
            "POST",
            services.clone(),
            json!({"key": "pub", "name": "Public", "require_auth": false}),
        ),
        (
            "POST",
            services.clone(),
            json!({"key": "priv", "name": "Private"}),
        ),
        (
            "POST",
            services.clone(),
            json!({"key": "off", "name": "Off", "enabled": false}),
        ),
        (
            "POST",
            scripts.clone(),
            script(
                "hello",
                "hello",
                &["GET", "POST"],
                "return {hello = 'world', method = request.method}",
                "pub",
            ),
        ),
        (
            "POST",
            scripts.clone(),
            script(
                "user",
                "users/:id",
                &["GET"],
                "return {id = request.params.id, q = request.query.q}",
                "pub",
            ),
        ),
        (
            "POST",
            scripts.clone(),
            script("echo", "echo", &["POST"], "return request.body", "pub"),
        ),
        (
            "POST",
            scripts.clone(),
            script("boom", "boom", &["GET"], "error('kaboom')", "pub"),
        ),
        (
            "POST",
            scripts.clone(),
            script("secret", "s", &["GET"], "return 'ok'", "priv"),
        ),
        (
            "POST",
            scripts.clone(),
            script("off", "x", &["GET"], "return 'never'", "off"),
        ),
    ] {
        let (s, b) = app.call(method, &path, body).await;
        assert_eq!(s, 200, "{path}: {b}");
    }
    app.assert_rows(vec![
        get("/api/d/pub/hello", 200, r#""hello":"world""#).anon(),
        post("/api/d/pub/hello", json!({}), 200, r#""method":"POST""#).anon(),
        get("/api/d/pub/users/42?q=find", 200, r#""id":"42""#).anon(),
        get("/api/d/pub/users/42?q=find", 200, r#""q":"find""#).anon(),
        post("/api/d/pub/echo", json!({"a": [1, 2]}), 200, r#""a":[1,2]"#).anon(),
        get("/api/d/pub/boom", 500, "kaboom").anon(),
        // The method, the path, the service and the database must match.
        Row::new("DELETE", "/api/d/pub/hello", Value::Null, 404, "").anon(),
        get("/api/d/pub/nothing/here", 404, "").anon(),
        get("/api/d/nosuch/hello", 404, "Service 'nosuch' not found").anon(),
        get("/api/nodb/pub/hello", 404, "").anon(),
        get("/api/d/off/x", 400, "Service 'off' is disabled").anon(),
        get("/api/d/off/x", 400, "is disabled").anon(),
        // A private service needs a caller.
        get("/api/d/priv/s", 401, "").anon(),
        get("/api/d/priv/s", 200, "ok"),
    ])
    .await;
}

#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
async fn the_repl_keeps_a_session_and_reports_errors_with_their_line() {
    let app = App::new();
    app.db("d", &[]).await;
    let viewer = app.user("repl_viewer", &["viewer"]);
    let live =
        solidb::server::auth::AuthService::create_livequery_jwt("cov_admin", None, None).unwrap();
    let repl = format!("{D}/repl");
    let (s, v) = app
        .json(
            "POST",
            &repl,
            json!({"code": "x = 41\nprint('set')\nreturn x"}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"], json!(41));
    let session = v["session_id"].as_str().unwrap().to_string();
    app.assert_rows(vec![
        post(
            &repl,
            json!({"code": "return x + 1", "session_id": session}),
            200,
            r#""result":42"#,
        ),
        post(
            &repl,
            json!({"code": "local y = \n\nerror('bad thing')"}),
            200,
            "bad thing",
        ),
        post(
            &repl,
            json!({"code": "return (", "session_id": session}),
            200,
            r#""error""#,
        ),
        post(&repl, json!({"code": "return 1"}), 403, "").by_user(&viewer),
        post(&repl, json!({"code": "return 1"}), 403, "").by_user(&live),
        post(
            "/_api/database/nodb/repl",
            json!({"code": "return 1"}),
            404,
            "",
        ),
    ])
    .await;
}

#[cfg(feature = "lua")]
use crate::cov_harness::Row;

/// A router started over a database that already holds services and
/// scripts warms its caches from them and serves them at once.
#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_router_serves_the_stored_scripts() {
    let app = App::new();
    app.db("d", &[]).await;
    for (path, body) in [
        (
            format!("{D}/services"),
            json!({"key": "warm", "name": "Warm", "require_auth": false}),
        ),
        (
            format!("{D}/scripts"),
            script("w", "ping", &["GET"], "return {pong = true}", "warm"),
        ),
    ] {
        let (s, b) = app.call("POST", &path, body).await;
        assert_eq!(s, 200, "{b}");
    }
    let router = solidb::server::routes::create_router(
        app.engine.clone(),
        None,
        None,
        None,
        None,
        std::sync::Arc::new(solidb::scripting::ScriptStats::default()),
        None,
        None,
        0,
    );
    let resp = tower::ServiceExt::oneshot(
        router,
        axum::http::Request::builder()
            .uri("/api/d/warm/ping")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"pong": true})
    );
}

/// A service written to storage behind the cache's back is found there; a
/// script's headers reach the answer; a `WS` script answers on a socket; a
/// database without services has none to serve.
#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
async fn services_from_storage_headers_and_sockets() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let app = App::new();
    app.db("d", &[]).await;
    app.db("bare", &[]).await;
    let db = app.engine.get_database("d").unwrap();
    db.create_collection("_services".to_string(), None).unwrap();
    db.get_collection("_services")
        .unwrap()
        .insert(json!({
            "_key": "raw", "key": "raw", "name": "Raw", "database": "d",
            "enabled": true, "require_auth": false,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
    for body in [
        script(
            "h",
            "hdr",
            &["GET"],
            "solidb.status(201) solidb.header('X-Made-By', 'lua') return {ok = true}",
            "raw",
        ),
        script(
            "e",
            "echo",
            &["WS"],
            "local ws = solidb.ws ws.send('ready') local m = ws.recv() ws.send('echo:' .. m)",
            "raw",
        ),
    ] {
        let (s, b) = app.call("POST", &format!("{D}/scripts"), body).await;
        assert_eq!(s, 200, "{b}");
    }
    let (s, headers, body) = app.send_full(get("/api/d/raw/hdr", 0, "").anon()).await;
    assert_eq!(s, 201, "{body}");
    assert_eq!(headers.get("x-made-by").unwrap(), "lua");
    assert!(body.contains(r#""ok":true"#), "{body}");
    app.assert_rows(vec![get(
        "/api/bare/any/x",
        404,
        "Service 'any' not found in database 'bare'",
    )
    .anon()])
        .await;

    let addr = app.serve().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/d/raw/echo"))
        .await
        .expect("the WS script upgrades");
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, Message::Text("ready".into()));
    ws.send(Message::Text("hi".into())).await.unwrap();
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(second, Message::Text("echo:hi".into()));
}

/// A REPL error names the line (and column when Lua gives one) it is on.
#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
async fn a_repl_error_names_its_line() {
    let app = App::new();
    app.db("d", &[]).await;
    let (s, v) = app
        .json(
            "POST",
            &format!("{D}/repl"),
            json!({"code": "local a = 1\nlocal b = nil\nreturn b.field"}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["error"]["line"], json!(3), "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("attempt to index a nil value"), "{v}");
}
