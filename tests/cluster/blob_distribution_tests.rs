//! Blob Distribution and Replication Tests
//!
//! Tests for the blob storage and replication endpoints.
//! Verifies:
//! - Blob upload handling (multipart)
//! - Blob chunk retrieval
//! - Internal replication handlers
//! - Blob distribution API
//! - Blob rebalance API

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use solidb::cluster::ClusterConfig;
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common;

const TEST_CLUSTER_SECRET: &str = "test-cluster-secret";

fn create_test_app() -> (axum::Router, TempDir, String) {
    let tmp_dir = TempDir::new().expect("Failed to create temp dir");
    let cluster_config = ClusterConfig {
        node_id: "test-node".to_string(),
        peers: vec![],
        replication_port: 6746,
        keyfile: Some(TEST_CLUSTER_SECRET.to_string()),
    };
    let engine =
        StorageEngine::with_cluster_config(tmp_dir.path().to_str().unwrap(), cluster_config)
            .expect("Failed to create storage engine");
    engine
        .initialize()
        .expect("Failed to initialize storage engine");

    let script_stats = Arc::new(ScriptStats::default());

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

fn create_multipart_body(boundary: &str, parts: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, data) in parts {
        body.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{}\"\r\n\r\n", name).as_bytes(),
        );
        body.extend_from_slice(&data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{}--\r\n", boundary).as_bytes());
    body
}

#[tokio::test]
async fn test_upload_and_retrieve_blob() {
    let (app, _tmp, token) = create_test_app();
    let boundary = "------------------------Boundary123";

    // 1. Create DB and Blob Collection
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "blob_db" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/blob_db/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "images", "type": "blob" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // 2. Upload Blob (Internal Endpoint)
    // We simulate an internal upload which normally comes from ShardCoordinator
    // POST /_internal/blob/upload/:db/:collection

    let metadata = json!({ "_key": "test_image.png", "content_type": "image/png" }).to_string();
    let chunk_data = b"Hello Blob World".to_vec();

    let parts = vec![
        ("metadata", metadata.into_bytes()),
        ("chunk_0", chunk_data.clone()),
    ];

    let body_bytes = create_multipart_body(boundary, parts);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_internal/blob/upload/blob_db/images")
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .header("X-Cluster-Secret", TEST_CLUSTER_SECRET)
                .body(Body::from(body_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["_key"], "test_image.png");

    // 3. Retrieve Blob Chunk
    // GET /_internal/blob/replicate/:db/:collection/:key/chunk/:chunk_idx

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_internal/blob/replicate/blob_db/images/test_image.png/chunk/0")
                .header("X-Cluster-Secret", TEST_CLUSTER_SECRET)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(body, chunk_data.as_slice());
}

#[tokio::test]
async fn test_blob_replication_endpoint() {
    let (app, _tmp, token) = create_test_app();
    let boundary = "------------------------BoundaryReplication";

    // Setup
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "rep_db" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/rep_db/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "files", "type": "blob" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // POST /_internal/blob/replicate/:db/:collection/:key
    let metadata = json!({ "_key": "file1", "size": 100 }).to_string();
    let chunk0 = vec![0u8; 10];
    let chunk1 = vec![1u8; 10];

    let parts = vec![
        ("metadata", metadata.into_bytes()),
        ("chunk_0", chunk0.clone()),
        ("chunk_1", chunk1.clone()),
    ];

    let body_bytes = create_multipart_body(boundary, parts);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_internal/blob/replicate/rep_db/files/file1")
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .header("X-Cluster-Secret", TEST_CLUSTER_SECRET)
                .body(Body::from(body_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Check Status
    let json = response_json(response).await;
    assert_eq!(json["chunks_received"], 2);
}

#[tokio::test]
async fn test_blob_distribution_endpoint_not_in_cluster_mode() {
    let (app, _tmp, token) = create_test_app();

    // Without cluster mode (no BlobRebalanceWorker), should return error
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/cluster/blob-distribution")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_blob_rebalance_endpoint_not_in_cluster_mode() {
    let (app, _tmp, token) = create_test_app();

    // Without cluster mode (no BlobRebalanceWorker), should return error
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/cluster/blob-rebalance")
                .header("Authorization", auth_header(&token))
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "force": false }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_blob_distribution_with_data() {
    let (app, _tmp, token) = create_test_app();

    // Create database and blob collection
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "test_blob_dist" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/test_blob_dist/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "documents", "type": "blob" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Upload some blob data via internal endpoint
    let boundary = "------------------------BlobDistTest";
    let metadata = json!({ "_key": "doc1", "size": 100 }).to_string();
    let chunk_data = b"This is test blob content for distribution testing".to_vec();

    let parts = vec![
        ("metadata", metadata.into_bytes()),
        ("chunk_0", chunk_data.clone()),
    ];
    let body_bytes = create_multipart_body(boundary, parts);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_internal/blob/upload/test_blob_dist/documents")
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .header("X-Cluster-Secret", TEST_CLUSTER_SECRET)
                .body(Body::from(body_bytes))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_blob_rebalance_check_without_force() {
    let (app, _tmp, token) = create_test_app();

    // Create database and blob collection
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "test_rebalance" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/test_rebalance/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "assets", "type": "blob" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Attempt to rebalance check - should fail without cluster mode
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/cluster/blob-rebalance")
                .header("Authorization", auth_header(&token))
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "force": false }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should get internal server error because blob rebalance worker is not available
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_cluster_status_endpoint_exists() {
    let (app, _tmp, token) = create_test_app();

    // Test that cluster status endpoint exists (should work without cluster mode)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/cluster/status")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return OK (even if not in cluster mode, returns local info)
    assert_eq!(response.status(), StatusCode::OK);

    let json = response_json(response).await;
    assert!(json.get("node_id").is_some());
    assert!(json.get("status").is_some());
}

#[tokio::test]
async fn test_cluster_info_endpoint_exists() {
    let (app, _tmp, token) = create_test_app();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/cluster/info")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let json = response_json(response).await;
    assert!(json.get("node_id").is_some());
    assert!(json.get("is_cluster_mode").is_some());
}

#[tokio::test]
async fn test_blob_distribution_requires_auth() {
    let (app, _tmp, _token) = create_test_app();

    // Test without auth header - should fail
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/cluster/blob-distribution")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return 401 Unauthorized
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_blob_rebalance_requires_auth() {
    let (app, _tmp, _token) = create_test_app();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/cluster/blob-rebalance")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({ "force": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return 401 Unauthorized
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
