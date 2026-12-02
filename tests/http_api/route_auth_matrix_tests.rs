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
