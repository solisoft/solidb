//! Authentication as the middleware sees it — API keys (both headers,
//! expired, deleted), Basic credentials, JWTs whose subject is gone or
//! reserved, live-query tokens off their path, the cluster secret — and
//! the account endpoints (password, API keys, roles, users) with the sync
//! log entries they leave.

use base64::Engine;
use serde_json::json;
use solidb::server::auth::AuthService;

use crate::cov_harness::{delete, get, post, put, App, Opts, SECRET};

fn basic(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

fn with_log() -> App {
    App::with(Opts {
        sync_log: true,
        ..Default::default()
    })
}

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

#[tokio::test(flavor = "multi_thread")]
async fn api_keys_authenticate_until_deleted() {
    let app = with_log();
    let keys = "/_api/auth/api-keys";
    app.assert_rows(vec![
        post(
            keys,
            json!({"name": "none", "roles": []}),
            400,
            "must declare at least one role",
        ),
        get(keys, 200, r#""keys":[]"#),
    ])
    .await;
    let (s, v) = app
        .json("POST", keys, json!({"name": "ci", "roles": ["admin"]}))
        .await;
    assert_eq!(s, 200, "{v}");
    let raw = v["key"].as_str().unwrap().to_string();
    let id = v["id"].as_str().unwrap().to_string();
    let (s, v) = app
        .json(
            "POST",
            keys,
            json!({"name": "ro", "roles": ["viewer"], "scoped_databases": ["d"]}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["scoped_databases"], json!(["d"]));
    let viewer_key = v["key"].as_str().unwrap().to_string();

    app.assert_rows(vec![
        get(keys, 200, r#""name":"ci""#),
        get("/_api/databases", 200, "_system")
            .anon()
            .h("X-API-Key", &raw),
        get("/_api/databases", 200, "_system")
            .anon()
            .h("Authorization", &format!("ApiKey {raw}")),
        get("/_api/databases", 401, "")
            .anon()
            .h("X-API-Key", "sdb_wrong"),
        get("/_api/databases", 401, "")
            .anon()
            .h("Authorization", "ApiKey sdb_wrong"),
        // A key is not a user: it has no password to change.
        put(
            "/_api/auth/password",
            json!({"current_password": "x", "new_password": "y"}),
            400,
            "User not found",
        )
        .anon()
        .h("X-API-Key", &raw),
        // The viewer key reads, and cannot make keys.
        post(keys, json!({"name": "x", "roles": ["admin"]}), 403, "")
            .anon()
            .h("X-API-Key", &viewer_key),
        delete(&format!("{keys}/{id}"), 200, r#""deleted":true"#),
        get("/_api/databases", 401, "").anon().h("X-API-Key", &raw),
        get(keys, 200, "").without(r#""name":"ci""#),
    ])
    .await;
    let entries = logged(&app, "_api_keys");
    assert!(
        entries.iter().any(|e| e.starts_with("Insert")),
        "{entries:?}"
    );
    assert!(entries.contains(&format!("Delete {id}")), "{entries:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_api_key_is_refused() {
    let app = App::new();
    let (raw, hash) = AuthService::generate_api_key();
    let db = app.engine.get_database("_system").unwrap();
    let coll = db.get_or_create_system_collection("_api_keys").unwrap();
    coll.insert(json!({
        "_key": "old-key",
        "name": "old",
        "key_hash": hash,
        "created_at": "2020-01-01T00:00:00Z",
        "roles": ["admin"],
        "expires_at": "2021-01-01T00:00:00Z"
    }))
    .unwrap();
    // Stored behind the cache's back: the lookup reloads it, then refuses
    // the key for its date.
    app.assert_rows(vec![get("/_api/databases", 401, "")
        .anon()
        .h("X-API-Key", &raw)])
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn basic_credentials_are_checked_and_then_cached() {
    let app = App::new();
    app.assert_rows(vec![post(
        "/_api/auth/users",
        json!({"username": "basic_bob", "password": "correct-horse-battery", "initial_role": "viewer"}),
        201,
        "basic_bob",
    )])
    .await;
    app.assert_rows(vec![
        get("/_api/databases", 200, "_system").anon().h(
            "Authorization",
            &basic("basic_bob", "correct-horse-battery"),
        ),
        // Again: from the cache this time.
        get("/_api/databases", 200, "_system").anon().h(
            "Authorization",
            &basic("basic_bob", "correct-horse-battery"),
        ),
        get("/_api/databases", 401, "")
            .anon()
            .h("Authorization", &basic("basic_bob", "wrong-password-123")),
        get("/_api/databases", 401, "")
            .anon()
            .h("Authorization", &basic("nobody_here", "whatever-password")),
        get("/_api/databases", 401, "").anon().h(
            "Authorization",
            &basic("cluster-internal", "whatever-password"),
        ),
        get("/_api/databases", 401, "")
            .anon()
            .h("Authorization", "Basic !!!not-base64"),
        get("/_api/databases", 401, "").anon().h(
            "Authorization",
            &format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("no-colon")
            ),
        ),
        get("/_api/databases", 401, "").anon().h(
            "Authorization",
            &format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, b':', b'x'])
            ),
        ),
        // An unknown scheme, and none at all.
        get("/_api/databases", 401, "")
            .anon()
            .h("Authorization", "Digest abc"),
        get("/_api/databases", 401, "").anon(),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_whose_subject_is_gone_or_reserved_are_refused() {
    let app = App::with(Opts {
        keyfile: true,
        ..Default::default()
    });
    let ghost =
        AuthService::create_jwt_with_roles("ghost_user", Some(vec!["admin".into()]), None).unwrap();
    let cluster =
        AuthService::create_jwt_with_roles("cluster-internal", Some(vec!["admin".into()]), None)
            .unwrap();
    let live =
        AuthService::create_livequery_jwt("cov_admin", Some(vec!["admin".into()]), None).unwrap();
    app.assert_rows(vec![
        get("/_api/databases", 401, "").by_user(&ghost),
        get("/_api/databases", 401, "").by_user(&cluster),
        get("/_api/databases", 401, "").by_user("not.a.jwt"),
        // A live-query token is only for the changefeed.
        get("/_api/databases", 403, "").by_user(&live),
        get("/_api/livequery/token", 403, "").by_user(&live),
        // A token in the query string is only for the WebSocket upgrades.
        get(&format!("/_api/databases?token={}", app.token), 401, "").anon(),
        // The cluster identity mints no live-query token.
        get(
            "/_api/livequery/token",
            403,
            "The cluster identity cannot issue",
        )
        .anon()
        .internal(),
        get("/_api/livequery/token", 200, r#""token""#),
        // A wrong cluster secret is refused even with a good token.
        get("/_api/databases", 401, "").h("X-Cluster-Secret", "wrong"),
        get("/_api/databases", 200, "_system").h("X-Cluster-Secret", SECRET),
        get("/_api/databases", 401, "")
            .anon()
            .h("X-Shard-Direct", "true")
            .h("X-Cluster-Secret", "wrong"),
    ])
    .await;

    // A node with no keyfile: internal markers are refused outright, and a
    // secret it does not have is a mismatch.
    let plain = App::new();
    plain
        .assert_rows(vec![
            get("/_api/databases", 503, "")
                .anon()
                .h("X-Shard-Direct", "true"),
            get("/_api/databases", 503, "")
                .anon()
                .h("X-Scatter-Gather", "true")
                .h("X-Cluster-Secret", "x"),
            get("/_api/databases", 401, "").h("X-Cluster-Secret", "anything"),
            get("/_api/databases", 200, "_system").h("X-Cluster-Secret", ""),
        ])
        .await;

    // Each refusal leaves its line in the log, the audit ones under `audit`.
    use crate::cov_harness::logged;
    for (what, line) in [
        (
            "a deleted user's token",
            vec!["audit", "subject no longer exists in _admins", "ghost_user"],
        ),
        (
            "the cluster's own name",
            vec!["audit", "subject is the reserved cluster identity"],
        ),
        (
            "a live-query token off its path",
            vec!["livequery token used on non-whitelisted path"],
        ),
        (
            "a token in a query string",
            vec!["auth token in query string rejected on non-WebSocket path"],
        ),
        ("a wrong secret", vec!["CLUSTER AUTH FAILURE"]),
        ("a node without a keyfile", vec!["CLUSTER AUTH REJECTED"]),
    ] {
        assert!(logged(&line), "no log line for {what}: {line:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_and_password_changes() {
    let app = with_log();
    app.call(
        "POST",
        "/_api/auth/users",
        json!({"username": "pw_carol", "password": "first-password-1", "initial_role": "admin"}),
    )
    .await;
    let (s, v) = app
        .json(
            "POST",
            "/auth/login",
            json!({"username": "pw_carol", "password": "first-password-1"}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let carol = v["token"].as_str().unwrap().to_string();

    app.assert_rows(vec![
        post(
            "/auth/login",
            json!({"username": "pw_nobody", "password": "whatever-1234"}),
            400,
            "Invalid credentials",
        )
        .anon(),
        post(
            "/auth/login",
            json!({"username": "pw_carol", "password": "wrong-one-12345"}),
            400,
            "Invalid credentials",
        )
        .anon(),
        put(
            "/_api/auth/password",
            json!({"current_password": "nope-nope-nope", "new_password": "second-password-2"}),
            400,
            "Current password is incorrect",
        )
        .by_user(&carol),
        put(
            "/_api/auth/password",
            json!({"current_password": "first-password-1", "new_password": "short"}),
            400,
            "at least 12 characters",
        )
        .by_user(&carol),
        put(
            "/_api/auth/password",
            json!({"current_password": "first-password-1", "new_password": "second-password-2"}),
            200,
            "password_updated",
        )
        .by_user(&carol),
        post(
            "/auth/login",
            json!({"username": "pw_carol", "password": "second-password-2"}),
            200,
            r#""token""#,
        )
        .anon(),
    ])
    .await;
    assert!(logged(&app, "_admins")
        .iter()
        .any(|e| e == "Update pw_carol"));
}

#[tokio::test(flavor = "multi_thread")]
async fn roles_and_users_are_logged_for_the_peers() {
    let app = with_log();
    let roles = "/_api/auth/roles";
    let users = "/_api/auth/users";
    app.db("d", &[]).await;
    app.assert_rows(vec![
        post(roles, json!({"name": "ops", "permissions": [{"action": "fly", "scope": "global"}]}), 400, "Invalid action: fly"),
        post(roles, json!({"name": "ops", "permissions": [{"action": "read", "scope": "planet"}]}), 400, "Invalid scope: planet"),
        post(roles, json!({"name": "ops", "permissions": [{"action": "read", "scope": "database"}]}), 400, "database field is required"),
        post(roles, json!({"name": "a@b", "permissions": []}), 400, "cannot contain '@'"),
        post(roles, json!({"name": "admin2", "permissions": []}), 400, "reserved name prefix"),
        post(roles, json!({"name": "ops", "description": "ops team", "permissions": [{"action": "admin", "scope": "global"}, {"action": "read", "scope": "database", "database": "d"}]}), 201, r#""name":"ops""#),
        get(&format!("{roles}/ops"), 200, "ops team"),
        put(&format!("{roles}/ops"), json!({"description": "renamed", "permissions": [{"action": "write", "scope": "global"}]}), 200, "renamed"),
        put(&format!("{roles}/nope"), json!({"description": "x"}), 404, ""),
        post(users, json!({"username": "ru_dan", "password": "a-long-password-1", "initial_role": "ops"}), 201, "ru_dan"),
        post(&format!("{users}/ru_dan/roles"), json!({"role": "viewer", "database": "d"}), 201, "viewer"),
        get(&format!("{users}/ru_dan/roles"), 200, "viewer"),
        delete(&format!("{users}/ru_dan/roles/viewer"), 404, "not assigned"),
        delete(&format!("{users}/ru_dan/roles/viewer?database=d"), 204, ""),
        put(&format!("{users}/ru_dan/password"), json!({"password": "another-long-pass"}), 204, ""),
        delete(&format!("{roles}/ops"), 204, ""),
        delete(&format!("{users}/ru_dan"), 204, ""),
        get(users, 200, "").without("ru_dan"),
    ])
    .await;
    let r = logged(&app, "_roles");
    assert!(r.iter().any(|e| e == "Update ops"), "{r:?}");
    assert!(r.iter().any(|e| e == "Delete ops"), "{r:?}");
    let a = logged(&app, "_admins");
    assert!(a.iter().any(|e| e == "Insert ru_dan"), "{a:?}");
    assert!(a.iter().any(|e| e == "Delete ru_dan"), "{a:?}");
    let ur = logged(&app, "_user_roles");
    assert!(ur.iter().any(|e| e.starts_with("Insert")), "{ur:?}");
    assert!(ur.iter().any(|e| e.starts_with("Delete")), "{ur:?}");
}
