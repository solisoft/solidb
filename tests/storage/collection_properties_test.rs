//! Collection Properties Tests
//!
//! Verifies updating collection properties (replication, sharding) and enforcement of constraints.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common;

fn create_test_app() -> (axum::Router, TempDir, String) {
    let tmp_dir = TempDir::new().expect("Failed to create temp dir");
    let engine = StorageEngine::new(tmp_dir.path().to_str().unwrap())
        .expect("Failed to create storage engine");
    engine
        .initialize()
        .expect("Failed to initialize storage engine");

    let script_stats = Arc::new(ScriptStats::default());

    // No coordinator -> 1 healthy node assumed
    let router = create_router(
        engine.clone(),
        None,
        None,
        None,
        None,
        script_stats,
        None,
        None,
        0,
    );

    // Create a JWT token for authentication
    // A real `_admins` row, not just a signed token: the auth middleware
    // refuses a JWT whose subject is not a user, which is how deleting a user
    // revokes their outstanding tokens. Seeded after `create_router`, which
    // runs `AuthService::init` and only creates the default `admin` while
    // `_admins` is still empty.
    let token = common::seed_user_token(&engine, "test_admin", &["admin"]);

    (router, tmp_dir, token)
}

fn auth_header(token: &str) -> String {
    format!("Bearer {}", token)
}

async fn response_json(response: axum::response::Response) -> Value {
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn test_update_replication_factor_refused_shards_kept() {
    let (app, _tmp, token) = create_test_app();

    // 1. Create DB and Collection
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "prop_db" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/prop_db/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "test_col" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // 2. RF=5 on one node cannot be placed: refused, never lowered without
    // a word (card #1095).
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/prop_db/collection/test_col/properties")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "replication_factor": 5,
                        "num_shards": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // 3. More shards than nodes are fine: several shards per node
    // (card #1095, 8 asked on 3 nodes used to give 3).
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/prop_db/collection/test_col/properties")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "num_shards": 2 }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["shardConfig"]["num_shards"], 2);
}

#[tokio::test]
async fn test_update_collection_type() {
    let (app, _tmp, token) = create_test_app();

    // 1. Setup
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "type_db" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/type_db/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "edge_col" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // 2. Update Type to "edge" (Wait, default is document?)
    // Actually create collection defaults to document.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/type_db/collection/edge_col/properties")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "type": "edge"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // 3. Verify via Get (Sharding endpoint return type)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/type_db/collection/edge_col/sharding")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let json = response_json(response).await;
    assert_eq!(json["type"], "edge");
}
