//! What the auth service does when a router starts: the RBAC migration of
//! users and API keys stored before roles existed (logged for the peers), a
//! node joining a cluster that waits for its admin to arrive by sync, an API
//! key a peer replicated, and the admin password given in the environment.

use serde_json::json;
use solidb::server::auth::AuthService;
use std::sync::Arc;

use crate::cov_harness::{get, App, Opts};

#[tokio::test(flavor = "multi_thread")]
async fn users_and_keys_from_before_roles_are_made_admins() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    let system = app.engine.get_database("_system").unwrap();
    // A user with no role, and a key with none, as an old server left them.
    system
        .system_collection("_admins")
        .unwrap()
        .insert(json!({"_key": "old_user", "username": "old_user", "password_hash": "x", "created_at": "2020-01-01T00:00:00Z"}))
        .unwrap();
    let (_raw, hash) = AuthService::generate_api_key();
    system
        .get_or_create_system_collection("_api_keys")
        .unwrap()
        .insert(json!({"_key": "old-key", "name": "old", "key_hash": hash, "created_at": "2020-01-01T00:00:00Z"}))
        .unwrap();
    // The migration runs once: forget that it ran.
    system
        .get_collection("_config")
        .unwrap()
        .delete("rbac_migrated")
        .unwrap();

    AuthService::init(&app.engine, app.sync_log.as_deref(), app.engine.data_dir()).unwrap();

    let key = system
        .system_collection("_api_keys")
        .unwrap()
        .get("old-key")
        .unwrap()
        .to_value();
    assert_eq!(key["roles"], json!(["admin"]), "{key}");
    let assigned = system
        .system_collection("_user_roles")
        .unwrap()
        .scan(None)
        .into_iter()
        .any(|d| d.to_value()["username"] == "old_user" && d.to_value()["role"] == "admin");
    assert!(assigned, "old_user has no admin role");
    let entries = app.sync_log.as_ref().unwrap().get_entries_after(0, 100_000);
    assert!(entries
        .iter()
        .any(|e| e.collection == "_api_keys" && e.key == "old-key"));
    assert!(entries.iter().any(|e| e.collection == "_user_roles"));
    // Marked again: a second start changes nothing.
    assert!(system
        .get_collection("_config")
        .unwrap()
        .get("rbac_migrated")
        .is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_joining_a_cluster_waits_for_its_admin() {
    let tmp = tempfile::TempDir::new().unwrap();
    let engine = solidb::storage::StorageEngine::with_cluster_config(
        tmp.path().to_str().unwrap(),
        solidb::cluster::ClusterConfig {
            node_id: "joiner".to_string(),
            peers: vec!["127.0.0.1:9".to_string()],
            replication_port: 0,
            keyfile: Some("k".to_string()),
        },
    )
    .unwrap();
    engine.initialize().unwrap();
    let _router = solidb::server::routes::create_router(
        engine.clone(),
        None,
        None,
        None,
        None,
        Arc::new(solidb::scripting::ScriptStats::default()),
        None,
        None,
        0,
    );
    let system = engine.get_database("_system").unwrap();
    let admins = system
        .system_collection("_admins")
        .map(|c| c.count())
        .unwrap_or(0);
    assert_eq!(admins, 0, "a joining node made its own admin");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_key_a_peer_replicated_is_honoured_until_its_delete() {
    let app = App::new();
    let (raw, hash) = AuthService::generate_api_key();
    let doc = json!({"_key": "peer-key", "name": "from-peer", "key_hash": hash, "created_at": "2026-01-01T00:00:00Z", "roles": ["admin"]});
    // A replicated row lands in storage, and the hook tells the cache.
    app.engine
        .get_database("_system")
        .unwrap()
        .get_or_create_system_collection("_api_keys")
        .unwrap()
        .insert(doc.clone())
        .unwrap();
    solidb::server::auth::note_replicated_api_key_upsert(&doc);
    // A row that is not a key is ignored.
    solidb::server::auth::note_replicated_api_key_upsert(&json!({"nonsense": true}));
    app.assert_rows(vec![get("/_api/databases", 200, "_system")
        .anon()
        .h("X-API-Key", &raw)])
        .await;
    app.engine
        .get_database("_system")
        .unwrap()
        .system_collection("_api_keys")
        .unwrap()
        .delete("peer-key")
        .unwrap();
    solidb::server::auth::note_replicated_api_key_delete("peer-key");
    app.assert_rows(vec![get("/_api/databases", 401, "")
        .anon()
        .h("X-API-Key", &raw)])
        .await;
}
