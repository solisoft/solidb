//! Every route of `routes.rs` refuses an anonymous request, and the routes
//! that do not are a reviewed list (card #1184).
//!
//! The route table is read from the source itself, so a route added to the
//! authenticated part is checked without anyone writing a test for it, and
//! a route added to the public part fails this test until it is added to
//! `PUBLIC` below, on purpose and with its reason.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const ROUTES: &str = include_str!("../../src/server/routes.rs");

/// Routes outside the authentication middleware, and why.
const PUBLIC: &[(&str, &str)] = &[
    ("/auth/login", "where a token is obtained"),
    ("/_api/health", "node monitoring, answers no data"),
    (
        "/_api/cluster/cleanup",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_api/cluster/reshard",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_internal/blob/replicate/{db}/{collection}/{key}",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_internal/blob/replicate/{db}/{collection}/{key}/chunk/{chunk_idx}",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_internal/blob/stats",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_internal/blob/upload/{db}/{collection}",
        "cluster-internal, checks the cluster secret",
    ),
    (
        "/_api/cluster/status/ws",
        "WebSocket, token in the query string",
    ),
    (
        "/_api/ws/changefeed",
        "WebSocket, token in the query string",
    ),
    ("/api/{db}/{service}", "Lua services, each script decides"),
    (
        "/api/{db}/{service}/{*path}",
        "Lua services, each script decides",
    ),
    (
        "/metrics",
        "authenticates the scrape itself (SOLIDB_METRICS_TOKEN)",
    ),
];

/// `(path, method)` of every `.route(…)` call in `section`, comments left
/// out (a route commented out is not served).
fn routes_in(section: &str) -> Vec<(String, String)> {
    let code: String = section
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let section = code.as_str();
    let mut out = Vec::new();
    let bytes = section.as_bytes();
    let mut from = 0;
    while let Some(at) = section[from..].find(".route(") {
        let start = from + at + ".route(".len();
        // The call's text, up to its matching parenthesis.
        let mut depth = 1;
        let mut end = start;
        let mut in_string = false;
        while depth > 0 {
            match bytes[end] {
                b'"' => in_string = !in_string,
                b'(' if !in_string => depth += 1,
                b')' if !in_string => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        let call = &section[start..end - 1];
        from = end;
        let Some(path) = call.split('"').nth(1) else {
            continue;
        };
        // Strip comments, then look for method routers: `get(`, `.post(`.
        let code: String = call
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        for method in ["get", "post", "put", "delete", "patch"] {
            let found = code.match_indices(&format!("{method}(")).any(|(i, _)| {
                i == 0
                    || !code.as_bytes()[i - 1].is_ascii_alphanumeric()
                        && code.as_bytes()[i - 1] != b'_'
            });
            if found {
                out.push((path.to_string(), method.to_uppercase()));
            }
        }
    }
    out
}

fn sections() -> (&'static str, &'static str) {
    let protected_start = ROUTES
        .find("let api_routes = Router::new()")
        .expect("api_routes");
    let public_start = ROUTES
        .find("// Combine with public routes")
        .expect("public routes");
    let public_end = ROUTES[public_start..]
        .find(".merge(api_routes)")
        .map(|i| public_start + i)
        .expect("merge");
    (
        &ROUTES[protected_start..public_start],
        &ROUTES[public_start..public_end],
    )
}

/// A concrete URI for a route pattern.
fn concrete(path: &str) -> String {
    path.split('/')
        .map(|part| match part {
            p if p.starts_with("{*") => "a/b".to_string(),
            "{db}" | "{database}" => "_system".to_string(),
            p if p.starts_with('{') => "x".to_string(),
            p => p.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn app() -> (axum::Router, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let router = create_router(
        engine,
        None,
        None,
        None,
        None,
        Arc::new(ScriptStats::default()),
        None,
        None,
        0,
    );
    (router, tmp)
}

async fn anonymous(app: &axum::Router, method: &str, uri: &str) -> StatusCode {
    anonymous_with(app, method, uri, "{}").await
}

async fn anonymous_with(app: &axum::Router, method: &str, uri: &str, body: &str) -> StatusCode {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

#[test]
fn the_route_table_is_read() {
    let (protected, public) = sections();
    let protected = routes_in(protected);
    let public = routes_in(public);
    // A parse that found little would make the tests below pass vacuously.
    assert!(
        protected.len() > 150,
        "{} protected routes",
        protected.len()
    );
    assert!(protected
        .iter()
        .any(|(p, m)| p == "/_api/database/{db}/cursor" && m == "POST"));
    assert!(public
        .iter()
        .any(|(p, m)| p == "/auth/login" && m == "POST"));
}

#[test]
fn the_public_routes_are_the_reviewed_ones() {
    let (_, public) = sections();
    let found: BTreeSet<String> = routes_in(public).into_iter().map(|(p, _)| p).collect();
    let reviewed: BTreeSet<String> = PUBLIC.iter().map(|(p, _)| p.to_string()).collect();
    assert_eq!(
        found, reviewed,
        "a route was added to or removed from the unauthenticated part of routes.rs: \
         review it and update PUBLIC"
    );
}

#[tokio::test]
async fn every_authenticated_route_refuses_an_anonymous_request() {
    let (app, _tmp) = app();
    let (protected, _) = sections();
    let mut let_through = Vec::new();
    for (path, method) in routes_in(protected) {
        let uri = concrete(&path);
        let status = anonymous(&app, &method, &uri).await;
        if status != StatusCode::UNAUTHORIZED {
            let_through.push(format!("{method} {path} ({uri}) -> {status}"));
        }
    }
    assert!(
        let_through.is_empty(),
        "routes behind the auth middleware that did not answer 401 to an anonymous request:\n{}",
        let_through.join("\n")
    );
}

/// The cluster-internal routes check the cluster secret in their handlers,
/// after the body is read: a request without it is refused whatever its
/// body (400 for a missing secret, 422 for a body of the wrong shape, 500
/// when the node has no keyfile), never served.
#[tokio::test]
async fn cluster_internal_routes_refuse_a_request_without_the_secret() {
    let (app, _tmp) = app();
    for (path, method) in [
        ("/_api/cluster/cleanup", "POST"),
        ("/_api/cluster/reshard", "POST"),
        ("/_internal/blob/replicate/{db}/{collection}/{key}", "POST"),
        (
            "/_internal/blob/replicate/{db}/{collection}/{key}/chunk/{chunk_idx}",
            "GET",
        ),
        ("/_internal/blob/stats", "GET"),
        ("/_internal/blob/upload/{db}/{collection}", "POST"),
    ] {
        for body in ["{}", "[]", ""] {
            let status = anonymous_with(&app, method, &concrete(path), body).await;
            assert!(
                !status.is_success(),
                "{method} {path} without the cluster secret, body {body:?} -> {status}"
            );
        }
    }
}

/// Malformed input is the client's mistake: every authenticated route,
/// called by an admin with a body that is broken JSON, the wrong shape or
/// empty, answers 4xx, never 5xx. A 5xx here means a handler failed on what
/// it should have refused.
#[tokio::test]
async fn malformed_input_is_answered_4xx_not_5xx() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let app = create_router(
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
    let token = crate::common::seed_user_token(&engine, "adm", &["admin"]);
    let (protected, _) = sections();
    let mut server_errors = Vec::new();
    for (path, method) in routes_in(protected) {
        if method == "GET" || method == "DELETE" {
            continue;
        }
        let uri = concrete(&path);
        for body in ["{", "[]", "null", "{\"a\": [1, {\"b\": \"\\u0000\"}]}", ""] {
            let request = Request::builder()
                .method(method.as_str())
                .uri(&uri)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let status = app.clone().oneshot(request).await.unwrap().status();
            if status.is_server_error() {
                server_errors.push(format!("{method} {path} body {body:?} -> {status}"));
            }
        }
    }
    assert!(
        server_errors.is_empty(),
        "{} answers were 5xx:\n{}",
        server_errors.len(),
        server_errors.join("\n")
    );
}

/// The least a principal needs to be served by a route: the viewer,
/// editor or admin role, or nothing a user can hold (cluster-internal).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Read,
    Write,
    Admin,
    Cluster,
}

/// Routes outside `/_api/database/{db}`: each handler checks its own
/// rights, so each is listed, with a body it reads (an incomplete one
/// is refused by the JSON extractor before any check of rights).
const GLOBAL: &[(&str, &str, Level, &str)] = &[
    ("GET", "/_api/auth/api-keys", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/auth/api-keys",
        Level::Admin,
        r#"{"name":"k"}"#,
    ),
    (
        "DELETE",
        "/_api/auth/api-keys/{key_id}",
        Level::Admin,
        r#"{}"#,
    ),
    ("GET", "/_api/auth/me", Level::Read, r#"{}"#),
    ("GET", "/_api/auth/me/permissions", Level::Read, r#"{}"#),
    (
        "PUT",
        "/_api/auth/password",
        Level::Read,
        r#"{"current_password":"a","new_password":"bbbbbbbbbbbb"}"#,
    ),
    ("GET", "/_api/auth/roles", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/auth/roles",
        Level::Admin,
        r#"{"name":"r","permissions":[]}"#,
    ),
    ("DELETE", "/_api/auth/roles/{name}", Level::Admin, r#"{}"#),
    ("GET", "/_api/auth/roles/{name}", Level::Admin, r#"{}"#),
    ("PUT", "/_api/auth/roles/{name}", Level::Admin, r#"{}"#),
    ("GET", "/_api/auth/users", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/auth/users",
        Level::Admin,
        r#"{"username":"u2","password":"pppppppppppp"}"#,
    ),
    (
        "DELETE",
        "/_api/auth/users/{username}",
        Level::Admin,
        r#"{}"#,
    ),
    (
        "PUT",
        "/_api/auth/users/{username}/password",
        Level::Admin,
        r#"{"password":"pppppppppppp"}"#,
    ),
    (
        "GET",
        "/_api/auth/users/{username}/roles",
        Level::Admin,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/auth/users/{username}/roles",
        Level::Admin,
        r#"{"role":"admin"}"#,
    ),
    (
        "DELETE",
        "/_api/auth/users/{username}/roles/{role}",
        Level::Admin,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/backup",
        Level::Admin,
        r#"{"path":"/nonexistent/solidb-backup"}"#,
    ),
    (
        "POST",
        "/_api/backup/log",
        Level::Admin,
        r#"{"path":"/nonexistent/solidb-log"}"#,
    ),
    (
        "POST",
        "/_api/blob/{db}/{collection}",
        Level::Write,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/blob/{db}/{collection}/upload",
        Level::Write,
        r#"{}"#,
    ),
    (
        "DELETE",
        "/_api/blob/{db}/{collection}/upload/{upload_id}/abort",
        Level::Write,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/blob/{db}/{collection}/upload/{upload_id}/complete",
        Level::Write,
        r#"{}"#,
    ),
    (
        "GET",
        "/_api/blob/{db}/{collection}/upload/{upload_id}/status",
        Level::Read,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/blob/{db}/{collection}/upload/{upload_id}/{chunk_index}",
        Level::Write,
        r#"{}"#,
    ),
    (
        "GET",
        "/_api/blob/{db}/{collection}/{key}",
        Level::Read,
        r#"{}"#,
    ),
    (
        "GET",
        "/_api/cluster/blob-distribution",
        Level::Admin,
        r#"{}"#,
    ),
    (
        "POST",
        "/_api/cluster/blob-rebalance",
        Level::Admin,
        r#"{}"#,
    ),
    ("GET", "/_api/cluster/info", Level::Admin, r#"{}"#),
    ("POST", "/_api/cluster/rebalance", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/cluster/remove-node",
        Level::Admin,
        r#"{"node_address":"x:1"}"#,
    ),
    (
        "POST",
        "/_api/cluster/shard-copy",
        Level::Cluster,
        r#"{"database":"_system","collection":"c","shard":0,"target":"x:1","source":"x:2"}"#,
    ),
    ("GET", "/_api/cluster/shard-tables", Level::Cluster, r#"{}"#),
    (
        "POST",
        "/_api/cluster/shard-tables",
        Level::Cluster,
        r#"[]"#,
    ),
    ("GET", "/_api/cluster/status", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/cluster/sync-log/prune",
        Level::Admin,
        r#"{"before_sequence":1}"#,
    ),
    ("GET", "/_api/cluster/sync-log/stats", Level::Admin, r#"{}"#),
    ("POST", "/_api/cluster/sync-now", Level::Cluster, r#"{}"#),
    (
        "POST",
        "/_api/cluster/unique-claim",
        Level::Cluster,
        r#"{"collection":"c","database":"_system","index":"i","value":"x","key":"k","term":1,"document":"k"}"#,
    ),
    (
        "POST",
        "/_api/cluster/writer-lease",
        Level::Cluster,
        r#"{"term":1,"node":"n","candidate":"n","renew":false}"#,
    ),
    (
        "POST",
        "/_api/cluster/writer-release",
        Level::Cluster,
        r#"{"term":1,"candidate":"n"}"#,
    ),
    ("DELETE", "/_api/cursor/{id}", Level::Read, r#"{}"#),
    ("PUT", "/_api/cursor/{id}", Level::Read, r#"{}"#),
    ("POST", "/_api/database", Level::Admin, r#"{"name":"zz"}"#),
    ("DELETE", "/_api/database/{name}", Level::Admin, r#"{}"#),
    (
        "PUT",
        "/_api/database/{name}/rename",
        Level::Admin,
        r#"{"name":"zz2"}"#,
    ),
    ("GET", "/_api/databases", Level::Read, r#"{}"#),
    ("GET", "/_api/livequery/token", Level::Read, r#"{}"#),
    ("GET", "/_api/scripts/stats", Level::Admin, r#"{}"#),
    (
        "POST",
        "/_api/sql/translate",
        Level::Read,
        r#"{"query":"SELECT * FROM c"}"#,
    ),
    // The offline sync protocol: any principal reaches it, then the
    // session's API key decides (`api_key is required`).
    ("POST", "/_api/sync/ack", Level::Read, r#"{}"#),
    ("GET", "/_api/sync/conflicts", Level::Read, r#"{}"#),
    ("POST", "/_api/sync/pull", Level::Read, r#"{}"#),
    ("POST", "/_api/sync/push", Level::Read, r#"{}"#),
    ("POST", "/_api/sync/resolve", Level::Read, r#"{}"#),
    ("POST", "/_api/sync/session", Level::Read, r#"{}"#),
];

/// Routes of a database whose right is not the default (GET: Read,
/// anything else: Write), as `authz_middleware::required_action` and
/// the handlers decide it.
const DB_EXCEPTIONS: &[(&str, &str, Level)] = &[
    (
        "DELETE",
        "/_api/database/{db}/materialized-view/{name}",
        Level::Admin,
    ),
    (
        "DELETE",
        "/_api/database/{db}/collection/{name}",
        Level::Admin,
    ),
    (
        "POST",
        "/_api/database/{db}/collection/{name}/counters",
        Level::Admin,
    ),
    (
        "DELETE",
        "/_api/database/{db}/collection/{name}/counters/{field}",
        Level::Admin,
    ),
    (
        "PUT",
        "/_api/database/{db}/collection/{name}/counters/{field}/next",
        Level::Admin,
    ),
    (
        "PUT",
        "/_api/database/{db}/collection/{name}/counters/{field}/node",
        Level::Admin,
    ),
    (
        "POST",
        "/_api/database/{db}/collection/{name}/foreign-keys/check",
        Level::Read,
    ),
    (
        "PUT",
        "/_api/database/{db}/collection/{name}/truncate",
        Level::Admin,
    ),
    (
        "DELETE",
        "/_api/database/{db}/columnar/{collection}",
        Level::Admin,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/aggregate",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/columns",
        Level::Admin,
    ),
    (
        "DELETE",
        "/_api/database/{db}/columnar/{collection}/columns/{column}",
        Level::Admin,
    ),
    (
        "PUT",
        "/_api/database/{db}/columnar/{collection}/columns/{column}",
        Level::Admin,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/fold",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/indexes/check",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/query",
        Level::Read,
    ),
    (
        "PUT",
        "/_api/database/{db}/columnar/{collection}/retention",
        Level::Admin,
    ),
    (
        "DELETE",
        "/_api/database/{db}/columnar/{collection}/tags/{tag}",
        Level::Admin,
    ),
    (
        "POST",
        "/_api/database/{db}/columnar/{collection}/tags/{tag}/restore",
        Level::Admin,
    ),
    (
        "PUT",
        "/_api/database/{db}/columnar/{collection}/truncate",
        Level::Admin,
    ),
    ("POST", "/_api/database/{db}/cursor", Level::Read),
    (
        "POST",
        "/_api/database/{db}/document/{collection}/_verify",
        Level::Cluster,
    ),
    ("GET", "/_api/database/{db}/env", Level::Admin),
    ("DELETE", "/_api/database/{db}/env/{key}", Level::Admin),
    ("POST", "/_api/database/{db}/explain", Level::Read),
    (
        "POST",
        "/_api/database/{db}/geo/{collection}/{field}/near",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/geo/{collection}/{field}/within",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/graph/community/search",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/hybrid/{collection}/search",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/index/{collection}/check",
        Level::Read,
    ),
    ("GET", "/_api/database/{db}/query/current", Level::Read),
    ("GET", "/_api/database/{db}/query/advisor", Level::Read),
    ("DELETE", "/_api/database/{db}/query/{id}", Level::Write),
    ("POST", "/_api/database/{db}/nl", Level::Read),
    ("POST", "/_api/database/{db}/repl", Level::Admin),
    ("POST", "/_api/database/{db}/scripts", Level::Admin),
    (
        "DELETE",
        "/_api/database/{db}/scripts/{script_id}",
        Level::Admin,
    ),
    (
        "PUT",
        "/_api/database/{db}/scripts/{script_id}",
        Level::Admin,
    ),
    ("POST", "/_api/database/{db}/services", Level::Admin),
    // A trigger runs its script as `_system`/admin (card #1286).
    ("POST", "/_api/database/{db}/triggers", Level::Admin),
    ("PUT", "/_api/database/{db}/triggers/{id}", Level::Admin),
    ("DELETE", "/_api/database/{db}/triggers/{id}", Level::Admin),
    (
        "POST",
        "/_api/database/{db}/triggers/{id}/toggle",
        Level::Admin,
    ),
    ("DELETE", "/_api/database/{db}/services/{key}", Level::Admin),
    ("PUT", "/_api/database/{db}/services/{key}", Level::Admin),
    ("POST", "/_api/database/{db}/sql", Level::Read),
    (
        "POST",
        "/_api/database/{db}/transaction/{tx_id}/query",
        Level::Read,
    ),
    (
        "POST",
        "/_api/database/{db}/vector/{collection}/{index}/search",
        Level::Read,
    ),
];

/// Every authenticated route serves the role its table says, and no less
/// (card #1184): a viewer is refused what needs Write, an editor what needs
/// Admin, and a route no user may call refuses even an admin. An editor
/// whose token is scoped to another database is refused every route of
/// this one. A route of a database follows the default (GET: Read,
/// anything else: Write) unless `DB_EXCEPTIONS` names it; every other
/// route must be in `GLOBAL`, so a new one fails here until its right is
/// reviewed. WebSocket routes are left to their own tests.
#[tokio::test]
async fn every_route_serves_the_role_its_table_says() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let app = create_router(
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
    let viewer = crate::common::seed_user_token(&engine, "v", &["viewer"]);
    let editor = crate::common::seed_user_token(&engine, "e", &["editor"]);
    let admin = crate::common::seed_user_token(&engine, "a", &["admin"]);
    crate::common::seed_user_token(&engine, "elsewhere", &["editor"]);
    let elsewhere = solidb::server::auth::AuthService::create_jwt_with_roles(
        "elsewhere",
        Some(vec!["editor".to_string()]),
        Some(vec!["other".to_string()]),
    )
    .unwrap();

    let (protected, _) = sections();
    let routes = routes_in(protected);
    let mut wrong = Vec::new();
    for (path, method) in &routes {
        if path.contains("/ws") {
            continue;
        }
        let in_db = path.starts_with("/_api/database/{db}");
        let (want, body) = if in_db {
            let listed = DB_EXCEPTIONS
                .iter()
                .find(|(m, p, _)| m == method && p == path)
                .map(|(_, _, level)| *level);
            let default = if method == "GET" {
                Level::Read
            } else {
                Level::Write
            };
            (listed.unwrap_or(default), "{}")
        } else {
            match GLOBAL.iter().find(|(m, p, _, _)| m == method && p == path) {
                Some((_, _, level, body)) => (*level, *body),
                None => {
                    wrong.push(format!(
                        "{method} {path}: not in GLOBAL, its right not reviewed"
                    ));
                    continue;
                }
            }
        };
        let uri = concrete(path);
        let send = |token: String| {
            let app = app.clone();
            let request = Request::builder()
                .method(method.as_str())
                .uri(&uri)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            async move { app.oneshot(request).await.unwrap().status() }
        };
        let mut got = Level::Cluster;
        for (level, token) in [
            (Level::Read, &viewer),
            (Level::Write, &editor),
            (Level::Admin, &admin),
        ] {
            if send(token.clone()).await != StatusCode::FORBIDDEN {
                got = level;
                break;
            }
        }
        if got != want {
            wrong.push(format!(
                "{method} {path}: served from {got:?}, the table says {want:?}"
            ));
        }
        if in_db && send(elsewhere.clone()).await != StatusCode::FORBIDDEN {
            wrong.push(format!(
                "{method} {path}: served to an editor of another database"
            ));
        }
    }
    // No entry for a route that is gone.
    for (m, p, _) in DB_EXCEPTIONS {
        if !routes.iter().any(|(path, method)| path == p && method == m) {
            wrong.push(format!("DB_EXCEPTIONS names {m} {p}, which is not a route"));
        }
    }
    for (m, p, _, _) in GLOBAL {
        if !routes.iter().any(|(path, method)| path == p && method == m) {
            wrong.push(format!("GLOBAL names {m} {p}, which is not a route"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} route(s):\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
