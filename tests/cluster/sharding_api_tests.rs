//! Sharding API Tests
//!
//! Verifies sharding configuration and status endpoints.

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

    // No cluster manager or coordinator for basic API tests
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
async fn test_get_sharding_not_sharded() {
    let (app, _tmp, token) = create_test_app();

    // 1. Create DB and Collection
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "shard_db" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/shard_db/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "normal_col" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // 2. Get Sharding Details
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/shard_db/collection/normal_col/sharding")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;

    assert_eq!(json["sharded"], false);
    assert!(json["shards"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_enable_sharding() {
    let (app, _tmp, token) = create_test_app();

    // Setup
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "shard_db_2" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/shard_db_2/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "sharded_col" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // 3. Update Properties to Enable Sharding
    // Without a coordinator, we might be limited in what we can set (capped to 1 node likely)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/shard_db_2/collection/sharded_col/properties")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "num_shards": 1,
                        "replication_factor": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    // The Update endpoint returns 'shardConfig' object, not 'sharded' boolean
    assert!(json["shardConfig"]["num_shards"].as_u64().unwrap() >= 1);

    // 4. Verify via Sharding Details
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/shard_db_2/collection/sharded_col/sharding")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;

    assert_eq!(json["sharded"], true);
    let shards = json["shards"].as_array().unwrap();
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0]["shard_id"], 0);
    assert_eq!(shards[0]["status"], "healthy"); // Local fallback logic
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn truncate_requires_every_assigned_shard() {
    use crate::mini_cluster::{config, publish, shard, start, SECRET};
    let nodes = start(2).await;
    let a = &nodes[0];
    let cfg = config(2, 1, "_key");
    let mut table = shard(&nodes, "d", "items", &cfg, None).await;
    let url = format!("http://{}/_api/database/d/collection/items/truncate", a.api);
    let send = || {
        reqwest::Client::new()
            .put(&url)
            .header("X-Cluster-Secret", SECRET)
            .header("X-Shard-Direct", "true")
            .send()
    };
    for i in 0..8 {
        a.coord
            .insert(
                "d",
                "items",
                &cfg,
                serde_json::json!({"_key":i.to_string()}),
            )
            .await
            .unwrap();
    }
    let response = send().await.unwrap();
    assert!(response.status().is_success(), "{response:?}");
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["deleted"],
        8
    );
    table.version += 1;
    table.assignments.get_mut(&1).unwrap().primary_node = "absent".into();
    publish(&nodes, &table);
    let result = send().await;
    if let Ok(response) = result {
        if response.status().is_success() {
            assert!(
                response.bytes().await.is_err(),
                "a missing shard cannot be a success"
            );
        }
    }
}
