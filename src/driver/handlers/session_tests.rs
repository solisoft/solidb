//! A driver session's credential, checked at login and again while it lasts
//! (`revalidate_session`, Audit L2): what keeps it, what ends it.

use super::*;
use crate::server::auth::{ApiKey, AuthService, ADMIN_COLL, API_KEYS_COLL, USER_ROLES_COLL};
use serde_json::json;

struct Fixture {
    _tmp: tempfile::TempDir,
    engine: Arc<StorageEngine>,
}

/// An engine with RBAC set up, a database `d`, and a user `u` holding the
/// viewer role.
fn fixture() -> Fixture {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().to_str().unwrap().to_string();
    let engine = Arc::new(StorageEngine::new(&dir).unwrap());
    engine.create_database("_system".to_string()).unwrap();
    AuthService::init(&engine, None, &dir).unwrap();
    engine.create_database("d".to_string()).unwrap();
    let system = engine.get_database("_system").unwrap();
    system
        .get_or_create_system_collection(ADMIN_COLL)
        .unwrap()
        .insert(json!({"_key": "u", "password_hash": "x"}))
        .unwrap();
    system
        .get_or_create_system_collection(USER_ROLES_COLL)
        .unwrap()
        .insert(json!({
            "_key": "u:viewer",
            "id": "u:viewer",
            "username": "u",
            "role": "viewer",
            "assigned_at": "2026-01-01T00:00:00Z",
            "assigned_by": "test",
        }))
        .unwrap();
    AuthService::invalidate_user_roles_cache("u");
    Fixture { _tmp: tmp, engine }
}

fn store_key(
    engine: &StorageEngine,
    id: &str,
    roles: &[&str],
    scoped: Option<Vec<String>>,
    expires_at: Option<String>,
) -> String {
    let (raw, key_hash) = AuthService::generate_api_key();
    let key = ApiKey {
        id: id.to_string(),
        name: id.to_string(),
        key_hash,
        created_at: chrono::Utc::now().to_rfc3339(),
        roles: roles.iter().map(|r| r.to_string()).collect(),
        scoped_databases: scoped,
        expires_at,
    };
    engine
        .get_database("_system")
        .unwrap()
        .get_or_create_system_collection(API_KEYS_COLL)
        .unwrap()
        .insert(serde_json::to_value(&key).unwrap())
        .unwrap();
    crate::server::auth::api_key_cache().insert(key);
    raw
}

fn user_session(engine: &Arc<StorageEngine>, user: &str) -> DriverHandler {
    let mut h = DriverHandler::new(engine.clone(), None);
    h.authenticated_db = Some("d".to_string());
    h.session_subject = user.to_string();
    h
}

#[test]
fn a_session_that_never_authenticated_has_nothing_to_check() {
    let f = fixture();
    let mut h = DriverHandler::new(f.engine.clone(), None);
    assert_eq!(h.revalidate_session(), Ok(()));
    assert!(h.session_validated_at.is_none());
}

#[test]
fn a_user_session_is_refreshed_then_ended_when_the_user_goes() {
    let f = fixture();
    let mut h = user_session(&f.engine, "u");
    assert_eq!(h.revalidate_session(), Ok(()));
    assert_eq!(h.session_roles, ["viewer"]);
    assert!(!h.session_permissions.is_empty());
    assert!(h.session_validated_at.is_some());
    assert!(h.session_scoped_databases.is_none());

    f.engine
        .get_database("_system")
        .unwrap()
        .system_collection(ADMIN_COLL)
        .unwrap()
        .delete("u")
        .unwrap();
    assert_eq!(
        h.revalidate_session(),
        Err("user no longer exists".to_string())
    );
}

#[test]
fn a_user_whose_roles_no_longer_reach_the_database_is_ended() {
    let f = fixture();
    f.engine
        .get_database("_system")
        .unwrap()
        .get_or_create_system_collection(ADMIN_COLL)
        .unwrap()
        .insert(json!({"_key": "nobody", "password_hash": "x"}))
        .unwrap();
    AuthService::invalidate_user_roles_cache("nobody");
    let mut h = user_session(&f.engine, "nobody");
    let e = h.revalidate_session().unwrap_err();
    assert!(!e.is_empty());
    assert!(h.session_validated_at.is_none());
}

#[test]
fn an_api_key_session_ends_when_the_key_expires_is_deleted_or_is_unreadable() {
    let f = fixture();
    let session = |id: &str| {
        let mut h = DriverHandler::new(f.engine.clone(), None);
        h.authenticated_db = Some("d".to_string());
        h.session_subject = format!("apikey:{id}");
        h.session_api_key_id = Some(id.to_string());
        h
    };

    // An empty scope list is no scope.
    store_key(&f.engine, "live", &["admin"], Some(vec![]), None);
    let mut h = session("live");
    assert_eq!(h.revalidate_session(), Ok(()));
    assert_eq!(h.session_roles, ["admin"]);
    assert!(h.session_scoped_databases.is_none());

    // A key scoped to another database no longer reaches this one.
    store_key(
        &f.engine,
        "elsewhere",
        &["admin"],
        Some(vec!["other".to_string()]),
        None,
    );
    assert!(session("elsewhere").revalidate_session().is_err());

    store_key(
        &f.engine,
        "old",
        &["admin"],
        None,
        Some("2001-01-01T00:00:00+00:00".to_string()),
    );
    assert_eq!(
        session("old").revalidate_session(),
        Err("API key expired".to_string())
    );

    f.engine
        .get_database("_system")
        .unwrap()
        .system_collection(API_KEYS_COLL)
        .unwrap()
        .delete("live")
        .unwrap();
    assert_eq!(
        h.revalidate_session(),
        Err("API key no longer exists".to_string())
    );

    // A row that does not read as a key.
    f.engine
        .get_database("_system")
        .unwrap()
        .system_collection(API_KEYS_COLL)
        .unwrap()
        .insert(json!({"_key": "garbled", "name": 7}))
        .unwrap();
    assert_eq!(
        session("garbled").revalidate_session(),
        Err("API key no longer valid".to_string())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_key_login_is_held_to_its_scope_and_roles() {
    let f = fixture();
    let scoped = store_key(
        &f.engine,
        "scoped",
        &["admin"],
        Some(vec!["other".to_string()]),
        None,
    );
    let mut h = DriverHandler::new(f.engine.clone(), None);
    h.peer_ip = "10.9.8.7".to_string();
    let r = auth::handle_auth(
        &mut h,
        "d".into(),
        String::new(),
        String::new(),
        Some(scoped),
    )
    .await;
    assert!(
        matches!(&r, Response::Error { error: DriverError::AuthError(m) } if m.contains("does not have access")),
        "{r:?}"
    );
    assert!(h.authenticated_db.is_none());

    // A key whose roles grant nothing on the database.
    let powerless = store_key(&f.engine, "powerless", &["no-such-role"], None, None);
    let r = auth::handle_auth(
        &mut h,
        "d".into(),
        String::new(),
        String::new(),
        Some(powerless),
    )
    .await;
    assert!(
        matches!(
            &r,
            Response::Error {
                error: DriverError::AuthError(_)
            }
        ),
        "{r:?}"
    );
    assert!(h.authenticated_db.is_none());

    let good = store_key(
        &f.engine,
        "good",
        &["viewer"],
        Some(vec!["d".to_string()]),
        None,
    );
    let r = auth::handle_auth(&mut h, "d".into(), String::new(), String::new(), Some(good)).await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    assert_eq!(h.authenticated_db.as_deref(), Some("d"));
    assert_eq!(h.session_subject, "apikey:good");
    assert_eq!(h.session_scoped_databases, Some(vec!["d".to_string()]));
    assert_eq!(h.session_api_key_id.as_deref(), Some("good"));

    // A viewer key reads, and is refused a write through the dispatch.
    let r = h
        .execute_command(Command::ListCollections {
            database: "d".to_string(),
        })
        .await;
    assert!(matches!(r, Response::Ok { .. }), "{r:?}");
    let r = h
        .execute_command(Command::CreateCollection {
            database: "d".to_string(),
            name: "c".to_string(),
            collection_type: None,
        })
        .await;
    assert!(
        matches!(
            &r,
            Response::Error {
                error: DriverError::AuthError(_)
            }
        ),
        "{r:?}"
    );
    // Its scope keeps it off another database, even one it names.
    let r = h
        .execute_command(Command::ListCollections {
            database: "_system".to_string(),
        })
        .await;
    assert!(
        matches!(
            &r,
            Response::Error {
                error: DriverError::AuthError(_)
            }
        ),
        "{r:?}"
    );
}

#[test]
fn the_peer_ip_is_the_address_without_its_port() {
    assert_eq!(peer_ip_of("10.0.0.5:4242"), "10.0.0.5");
    assert_eq!(peer_ip_of("[::1]:80"), "::1");
    assert_eq!(peer_ip_of("not an address"), "not an address");
}
