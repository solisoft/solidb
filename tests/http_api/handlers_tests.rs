//! Server Handlers Tests
//!
//! Comprehensive tests for server/handlers.rs including:
//! - Database CRUD operations
//! - Collection CRUD operations
//! - Document CRUD operations
//! - Query execution
//! - Index management
//! - Error handling
//! - Edge cases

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
use tower::ServiceExt; // for oneshot

use crate::common;

fn create_test_app() -> (TempDir, axum::Router, String) {
    let tmp_dir = TempDir::new().expect("Failed to create temp dir");
    let engine = StorageEngine::new(tmp_dir.path().to_str().unwrap())
        .expect("Failed to create storage engine");
    engine
        .initialize()
        .expect("Failed to initialize storage engine");

    let script_stats = Arc::new(ScriptStats::default());

    let router = create_router(
        engine.clone(),
        None, // ClusterManager
        None, // SyncLog
        None, // ShardCoordinator
        None, // QueueWorker
        script_stats,
        None, // StreamManager
        None, // BlobRebalanceWorker
        0,    // port
    );

    // A real `_admins` row, not just a signed token: the auth middleware
    // refuses a JWT whose subject is not a user, which is how deleting a user
    // revokes their outstanding tokens. Seeded after `create_router`, which
    // runs `AuthService::init` and only creates the default `admin` while
    // `_admins` is still empty.
    let token = common::seed_user_token(&engine, "test_admin", &["admin"]);

    (tmp_dir, router, token)
}

fn auth_header(token: &str) -> String {
    format!("Bearer {}", token)
}

async fn response_json(response: axum::response::Response) -> Value {
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap_or(json!({"error": "Invalid JSON"}))
}

async fn setup_db_and_collection(app: &axum::Router, token: &str, db_name: &str, coll_name: &str) {
    // Create DB
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(token))
                .body(Body::from(json!({ "name": db_name }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Create Collection
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/_api/database/{}/collection", db_name))
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(token))
                .body(Body::from(json!({ "name": coll_name }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
}

// ============================================================================
// Database Handler Tests
// ============================================================================

#[tokio::test]
async fn test_create_database() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "newdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["name"], "newdb");
}

#[tokio::test]
async fn test_create_duplicate_database() {
    let (_tmp, app, token) = create_test_app();

    // Create first
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "dupdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Create duplicate
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "dupdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return conflict
    assert_eq!(response.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn test_list_databases() {
    let (_tmp, app, token) = create_test_app();

    // Create some DBs
    for name in ["db1", "db2", "db3"] {
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_api/database")
                    .header("Content-Type", "application/json")
                    .header("Authorization", auth_header(&token))
                    .body(Body::from(json!({ "name": name }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/databases")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    let dbs = json["databases"].as_array().unwrap();
    assert!(dbs.len() >= 3);
}

#[tokio::test]
async fn test_delete_database() {
    let (_tmp, app, token) = create_test_app();

    // Create DB
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "todelete" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Delete DB
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/_api/database/todelete")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify deleted
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/databases")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json = response_json(response).await;
    let dbs: Vec<&str> = json["databases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!dbs.contains(&"todelete"));
}

#[tokio::test]
async fn test_delete_nonexistent_database() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/_api/database/nonexistent")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ============================================================================
// Collection Handler Tests
// ============================================================================

#[tokio::test]
async fn test_create_collection() {
    let (_tmp, app, token) = create_test_app();

    // Create DB first
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "testdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/testdb/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "users" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["name"], "users");
}

#[tokio::test]
async fn test_create_edge_collection() {
    let (_tmp, app, token) = create_test_app();

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "graphdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/graphdb/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "edges", "type": "edge" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    // Edge collections are created successfully
}

#[tokio::test]
async fn test_list_collections() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "mydb", "col1").await;

    // Add another collection
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/mydb/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "col2" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    // Correct endpoint is GET /_api/database/{db}/collection (not /collections)
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/mydb/collection")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    let collections = json["collections"].as_array().unwrap();
    assert!(collections.len() >= 2);
}

#[tokio::test]
async fn test_delete_collection() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "deldb", "todel").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/_api/database/deldb/collection/todel")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn test_collection_in_nonexistent_db() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/nodb/collection")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "col" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_truncate_collection() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "truncdb", "data").await;

    // Insert some documents
    for i in 0..5 {
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_api/database/truncdb/document/data")
                    .header("Content-Type", "application/json")
                    .header("Authorization", auth_header(&token))
                    .body(Body::from(json!({ "num": i }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    // Truncate
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/truncdb/collection/data/truncate")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify count is 0
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/truncdb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "query": "FOR d IN data RETURN d" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let json = response_json(response).await;
    assert_eq!(json["result"].as_array().unwrap().len(), 0);
}

// ============================================================================
// Document Handler Tests
// ============================================================================

#[tokio::test]
async fn test_insert_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "docdb", "items").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/docdb/document/items")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "Widget", "price": 19.99 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert!(json["_key"].is_string());
}

#[tokio::test]
async fn test_insert_document_with_key() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "docdb", "items").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/docdb/document/items")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "_key": "myitem", "name": "Custom" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["_key"], "myitem");
}

#[tokio::test]
async fn test_insert_document_auto_creates_collection() {
    let (_tmp, app, token) = create_test_app();

    // Create the DB but NOT the collection — exercise the auto-create branch.
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "autodb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/autodb/document/widgets")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "Widget" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert!(json["_key"].is_string());

    // Confirm the collection now shows up in the listing.
    let list = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/autodb/collection")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let listing = response_json(list).await;
    let names: Vec<String> = listing["collections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"widgets".to_string()), "got: {:?}", names);
}

#[tokio::test]
async fn test_get_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "getdb", "items").await;

    // Insert
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/getdb/document/items")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "_key": "doc1", "value": 42 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Get
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/getdb/document/items/doc1")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["value"], 42);
}

#[tokio::test]
async fn test_get_nonexistent_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "getdb", "items").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/getdb/document/items/nonexistent")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_update_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "updb", "items").await;

    // Insert
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/updb/document/items")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "_key": "doc1", "value": 1 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Update (PUT, not PATCH)
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/_api/database/updb/document/items/doc1")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "value": 100, "extra": "field" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/updb/document/items/doc1")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json = response_json(response).await;
    assert_eq!(json["value"], 100);
}

#[tokio::test]
async fn test_delete_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "deldb", "items").await;

    // Insert
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/deldb/document/items")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "_key": "todelete", "val": 1 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Delete
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/_api/database/deldb/document/items/todelete")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify deleted
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/deldb/document/items/todelete")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ============================================================================
// Query Handler Tests
// ============================================================================

#[tokio::test]
async fn test_simple_return_query() {
    let (_tmp, app, token) = create_test_app();

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "qdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/qdb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "query": "RETURN 1 + 2 + 3" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["result"][0], 6.0);
}

#[tokio::test]
async fn test_query_with_collection() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "qdb", "users").await;

    // Insert data
    for name in ["Alice", "Bob", "Charlie"] {
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_api/database/qdb/document/users")
                    .header("Content-Type", "application/json")
                    .header("Authorization", auth_header(&token))
                    .body(Body::from(json!({ "name": name }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/qdb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "query": "FOR u IN users RETURN u.name" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    let results = json["result"].as_array().unwrap();
    assert_eq!(results.len(), 3);
}

#[tokio::test]
async fn test_query_with_bind_vars() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "qdb", "users").await;

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/qdb/document/users")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "name": "TestUser", "age": 30 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/qdb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "query": "FOR u IN users FILTER u.name == @name RETURN u.age",
                        "bindVars": { "name": "TestUser" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["result"][0], 30);
}

#[tokio::test]
async fn test_query_parse_error() {
    let (_tmp, app, token) = create_test_app();

    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({ "name": "qdb" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/qdb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "query": "NOT VALID SDBQL" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_explain_query() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "edb", "users").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/edb/explain")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({ "query": "FOR u IN users RETURN u" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert!(json["collections"].is_array());
    assert!(json["timing"].is_object());
}

// ============================================================================
// Index Handler Tests
// ============================================================================

#[tokio::test]
async fn test_create_index() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "idb", "users").await;

    // Correct endpoint: /_api/database/{db}/index/{collection}
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/idb/index/users")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "name": "email_idx",
                        "fields": ["email"],
                        "unique": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["name"], "email_idx");
}

#[tokio::test]
async fn test_list_indexes() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "idb", "users").await;

    // Create index first using correct endpoint
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/idb/index/users")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "name": "test_idx",
                        "fields": ["name"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Correct endpoint: GET /_api/database/{db}/index/{collection}
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/idb/index/users")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    let indexes = json["indexes"].as_array().unwrap();
    assert!(!indexes.is_empty());
}

// ============================================================================
// Edge Cases and Error Handling
// ============================================================================

#[tokio::test]
async fn test_invalid_json_body() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from("not valid json"))
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return 422 or 400 for invalid JSON
    assert!(
        response.status() == StatusCode::UNPROCESSABLE_ENTITY
            || response.status() == StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn test_missing_required_field() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(json!({}).to_string())) // Missing "name" field
                .unwrap(),
        )
        .await
        .unwrap();

    // Should return 422 or 400 for missing field
    assert!(
        response.status() == StatusCode::UNPROCESSABLE_ENTITY
            || response.status() == StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn test_health_check() {
    let (_tmp, app, token) = create_test_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/health")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    assert_eq!(json["status"], "ok");
}

#[tokio::test]
async fn test_unicode_in_documents() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "unidb", "data").await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/unidb/document/data")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "_key": "unicode",
                        "jp": "日本語",
                        "emoji": "🎉",
                        "special": "O'Brien \"quotes\""
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify retrieval
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/unidb/document/data/unicode")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let json = response_json(response).await;
    assert_eq!(json["jp"], "日本語");
    assert_eq!(json["emoji"], "🎉");
}

#[tokio::test]
async fn test_large_document() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "largedb", "data").await;

    // Create a document with a large array
    let large_array: Vec<i32> = (0..1000).collect();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/largedb/document/data")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "_key": "large",
                        "data": large_array
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/_api/database/largedb/document/data/large")
                .header("Authorization", auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let json = response_json(response).await;
    assert_eq!(json["data"].as_array().unwrap().len(), 1000);
}

#[tokio::test]
async fn test_batch_query_response_metadata() {
    let (_tmp, app, token) = create_test_app();

    setup_db_and_collection(&app, &token, "metadb", "items").await;

    // Insert several documents
    for i in 0..10 {
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_api/database/metadb/document/items")
                    .header("Content-Type", "application/json")
                    .header("Authorization", auth_header(&token))
                    .body(Body::from(json!({ "num": i }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
    }

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/_api/database/metadb/cursor")
                .header("Content-Type", "application/json")
                .header("Authorization", auth_header(&token))
                .body(Body::from(
                    json!({
                        "query": "FOR i IN items RETURN i",
                        "batchSize": 5
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = response_json(response).await;
    // Check that response has expected metadata
    assert!(json.get("result").is_some());
}
