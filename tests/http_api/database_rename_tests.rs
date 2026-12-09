//! `PUT /_api/database/{name}/rename` (card #1334): global admins only, and
//! the grants naming the database follow it to its new name.

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use serde_json::{json, Value};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common;

struct App {
    router: axum::Router,
    admin: String,
    alice: String,
    user: String,
    engine: StorageEngine,
    _tmp: TempDir,
}

fn app() -> App {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    for db in ["tenant_a", "tenant_b"] {
        engine.create_database(db.to_string()).unwrap();
        engine
            .get_database(db)
            .unwrap()
            .create_collection("items".to_string(), None)
            .unwrap();
    }
    let router = create_router(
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
    let admin = common::seed_user_token(&engine, "root_user", &["admin"]);
    let user = format!("alice_{}", uuid::Uuid::new_v4().simple());
    let alice = common::seed_user_token(&engine, &user, &[]);
    App {
        router,
        admin,
        alice,
        user,
        engine,
        _tmp: tmp,
    }
}

async fn send(
    app: &App,
    auth: (&str, &str),
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(auth.0, auth.1);
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .router
        .clone()
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call(
    app: &App,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let bearer = format!("Bearer {}", token);
    send(
        app,
        (header::AUTHORIZATION.as_str(), &bearer),
        method,
        uri,
        body,
    )
    .await
}

async fn rename(app: &App, token: &str, from: &str, to: &str) -> (StatusCode, Value) {
    call(
        app,
        token,
        "PUT",
        &format!("/_api/database/{from}/rename"),
        Some(json!({"name": to})),
    )
    .await
}

async fn databases(app: &App) -> Vec<String> {
    let (_, body) = call(app, &app.admin, "GET", "/_api/databases", None).await;
    serde_json::from_value(body["databases"].clone()).unwrap()
}

#[tokio::test]
async fn an_admin_renames_a_database_and_its_documents_come_along() {
    let app = app();
    let (status, _) = call(
        &app,
        &app.admin,
        "POST",
        "/_api/database/tenant_a/document/items",
        Some(json!({"_key": "one", "v": 1})),
    )
    .await;
    assert!(status.is_success());

    let (status, body) = rename(&app, &app.admin, "tenant_a", "tenant_c").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "tenant_c");
    assert_eq!(body["previous_name"], "tenant_a");

    let dbs = databases(&app).await;
    assert!(dbs.contains(&"tenant_c".to_string()));
    assert!(!dbs.contains(&"tenant_a".to_string()));

    let (status, doc) = call(
        &app,
        &app.admin,
        "GET",
        "/_api/database/tenant_c/document/items/one",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["v"], 1);
    let (status, _) = call(
        &app,
        &app.admin,
        "GET",
        "/_api/database/tenant_a/document/items/one",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn refused_renames_say_why() {
    let app = app();
    assert_eq!(
        rename(&app, &app.admin, "tenant_a", "tenant_b").await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        rename(&app, &app.admin, "missing", "x").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        rename(&app, &app.admin, "_system", "sys").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        rename(&app, &app.admin, "tenant_a", "").await.0,
        StatusCode::BAD_REQUEST
    );

    // A sharded collection pins its database's name.
    let (status, _) = call(
        &app,
        &app.admin,
        "POST",
        "/_api/database/tenant_b/collection",
        Some(json!({"name": "s", "numShards": 2})),
    )
    .await;
    assert!(status.is_success());
    let (status, body) = rename(&app, &app.admin, "tenant_b", "tenant_z").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(databases(&app).await.contains(&"tenant_b".to_string()));
}

// solidb-restore creates a blob collection, then sets its type with
// `PUT .../properties`; that stored a config of 0 shards, and the rename
// took the collection for a sharded one.
#[tokio::test]
async fn a_restored_blob_collection_does_not_pin_its_database() {
    let app = app();
    let (status, _) = call(
        &app,
        &app.admin,
        "POST",
        "/_api/database/tenant_a/collection",
        Some(json!({"name": "files", "type": "blob"})),
    )
    .await;
    assert!(status.is_success());
    let (status, body) = call(
        &app,
        &app.admin,
        "PUT",
        "/_api/database/tenant_a/collection/files/properties",
        Some(json!({"type": "blob"})),
    )
    .await;
    assert!(status.is_success(), "{body}");
    let files = app
        .engine
        .get_database("tenant_a")
        .unwrap()
        .get_collection("files")
        .unwrap();
    assert!(files.get_shard_config().is_none());

    let (status, body) = rename(&app, &app.admin, "tenant_a", "tenant_c").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A database restored before the fix still carries the 0-shard config.
    files_with_empty_config(&app, "tenant_b");
    let (status, body) = rename(&app, &app.admin, "tenant_b", "tenant_d").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn files_with_empty_config(app: &App, db: &str) {
    let db = app.engine.get_database(db).unwrap();
    db.create_collection("files".to_string(), Some("blob".to_string()))
        .unwrap();
    db.get_collection("files")
        .unwrap()
        .set_shard_config(&Default::default())
        .unwrap();
}

#[tokio::test]
async fn only_a_global_admin_renames() {
    let app = app();
    // An admin limited to the database itself may not move it elsewhere.
    let (status, _) = call(
        &app,
        &app.admin,
        "POST",
        &format!("/_api/auth/users/{}/roles", app.user),
        Some(json!({"role": "admin", "database": "tenant_a"})),
    )
    .await;
    assert!(status.is_success());
    assert_eq!(
        rename(&app, &app.alice, "tenant_a", "mine").await.0,
        StatusCode::FORBIDDEN
    );
    assert!(databases(&app).await.contains(&"tenant_a".to_string()));
}

#[tokio::test]
async fn grants_follow_the_database() {
    let app = app();
    // A role assignment limited to the database.
    let (status, _) = call(
        &app,
        &app.admin,
        "POST",
        &format!("/_api/auth/users/{}/roles", app.user),
        Some(json!({"role": "editor", "database": "tenant_a"})),
    )
    .await;
    assert!(status.is_success());
    // A custom role with a permission on it.
    let (status, body) = call(
        &app,
        &app.admin,
        "POST",
        "/_api/auth/roles",
        Some(json!({
            "name": "a_reader",
            "permissions": [{"action": "read", "scope": "database", "database": "tenant_a"}]
        })),
    )
    .await;
    assert!(status.is_success(), "{body}");
    // An API key scoped to it.
    let (status, key) = call(
        &app,
        &app.admin,
        "POST",
        "/_api/auth/api-keys",
        Some(json!({"name": "k", "roles": ["editor"], "scoped_databases": ["tenant_a"]})),
    )
    .await;
    assert!(status.is_success(), "{key}");
    let raw = key["key"].as_str().unwrap().to_string();

    assert_eq!(
        rename(&app, &app.admin, "tenant_a", "tenant_c").await.0,
        StatusCode::OK
    );

    // The user's assignment reaches the new name.
    let write = |db: &'static str| {
        let app = &app;
        async move {
            call(
                app,
                &app.alice,
                "POST",
                &format!("/_api/database/{db}/document/items"),
                Some(json!({"v": 1})),
            )
            .await
            .0
        }
    };
    assert!(write("tenant_c").await.is_success());
    assert!(!write("tenant_b").await.is_success());

    // The role's permission names the new database.
    let (_, role) = call(&app, &app.admin, "GET", "/_api/auth/roles/a_reader", None).await;
    assert_eq!(role["permissions"][0]["database"], "tenant_c", "{role}");

    // The API key works on the new name, still nowhere else.
    let with_key = |db: &'static str| {
        let app = &app;
        let raw = raw.clone();
        async move {
            send(
                app,
                ("X-API-Key", &raw),
                "GET",
                &format!("/_api/database/{db}/collection"),
                None,
            )
            .await
            .0
        }
    };
    assert!(with_key("tenant_c").await.is_success());
    assert!(!with_key("tenant_b").await.is_success());
}
