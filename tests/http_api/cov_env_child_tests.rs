//! Settings read from the process environment (CORS origins, the API rate
//! limit, the authorization rollout mode, the semantic LLM cache, metrics
//! access, the backup root, Lua switched off). Each is process-wide, so each
//! runs in a child process: the parent test re-runs this test binary on one
//! ignored child test with the variables set, and no other test ever sees
//! them. A child test returns at once when its variables are not set.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::cov_harness::{get, post, App, Opts, Row, SECRET};

/// Run `cov_env_child_tests::{child}` alone in a child process with `envs`.
fn run_child(child: &str, envs: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            &format!("cov_env_child_tests::{child}"),
            "--ignored",
            "--test-threads=1",
        ])
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child {child} {envs:?} failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "the child test {child} did not run:\n{stdout}"
    );
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn preflight(origin: &str) -> Row {
    Row::new("OPTIONS", "/_api/databases", Value::Null, 0, "")
        .anon()
        .h("Origin", origin)
        .h("Access-Control-Request-Method", "POST")
}

async fn allowed_origin(app: &App, origin: &str) -> Option<String> {
    let (_, headers, _) = app.send_full(preflight(origin)).await;
    headers
        .get("access-control-allow-origin")
        .map(|v| v.to_str().unwrap().to_string())
}

/// The upgrade status of a changefeed socket opened from `origin`: `None`
/// when it upgraded.
async fn ws_from_origin(app: &App, origin: &str) -> Option<u16> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let addr = app.serve().await;
    let mut req = format!("ws://{addr}/_api/ws/changefeed?token={}", app.token)
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("Origin", origin.parse().unwrap());
    match tokio_tungstenite::connect_async(req).await {
        Ok(_) => None,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Some(r.status().as_u16()),
        Err(e) => panic!("{e:?}"),
    }
}

// ---------------------------------------------------------------- CORS

#[test]
fn cors_origins_are_read_from_the_environment() {
    run_child("cors_child", &[("SOLIDB_CORS_ALLOWED_ORIGINS", "*")]);
    run_child("cors_child", &[("SOLIDB_CORS_ALLOWED_ORIGINS", "*:*")]);
    run_child(
        "cors_child",
        &[(
            "SOLIDB_CORS_ALLOWED_ORIGINS",
            "https://a.example, not a url, ftp://x.example, https://c.example/path, \
             https://d.example?q=1, https://e.example#f, http://b.example:8080/, ,",
        )],
    );
    run_child(
        "cors_child",
        &[("SOLIDB_CORS_ALLOWED_ORIGINS", "not-a-url, mailto:x@y.z")],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by cors_origins_are_read_from_the_environment"]
async fn cors_child() {
    let Some(origins) = env("SOLIDB_CORS_ALLOWED_ORIGINS") else {
        return;
    };
    let app = App::new();
    let evil = "https://evil.example";
    if origins == "*" || origins == "*:*" {
        assert_eq!(allowed_origin(&app, evil).await.as_deref(), Some("*"));
        assert_eq!(ws_from_origin(&app, evil).await, None);
    } else if origins.contains("a.example") {
        assert_eq!(
            allowed_origin(&app, "https://a.example").await.as_deref(),
            Some("https://a.example")
        );
        assert_eq!(allowed_origin(&app, evil).await, None);
        // Malformed entries were dropped, not allowed.
        assert_eq!(allowed_origin(&app, "https://c.example").await, None);
        assert_eq!(ws_from_origin(&app, "https://a.example").await, None);
        assert_eq!(ws_from_origin(&app, evil).await, Some(403));
    } else {
        // Nothing valid: no cross-origin request is allowed.
        assert_eq!(allowed_origin(&app, evil).await, None);
        assert_eq!(ws_from_origin(&app, evil).await, Some(403));
    }
}

// ---------------------------------------------------------------- rate limit

#[test]
fn the_api_rate_limit_answers_429_past_the_budget() {
    run_child(
        "rate_limit_child",
        &[
            ("SOLIDB_API_RATE_LIMIT", "5"),
            ("SOLIDB_API_RATE_WINDOW_SECS", "60"),
            ("SOLIDB_TRUST_PROXY_HEADERS", "1"),
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_api_rate_limit_answers_429_past_the_budget"]
async fn rate_limit_child() {
    if env("SOLIDB_API_RATE_LIMIT").as_deref() != Some("5") {
        return;
    }
    let app = App::with(Opts {
        keyfile: true,
        ..Default::default()
    });
    // A credential's own budget: five, then 429 with Retry-After.
    for _ in 0..5 {
        let (s, _) = app.send(get("/_api/databases", 0, "")).await;
        assert_eq!(s, 200);
    }
    let (s, headers, body) = app.send_full(get("/_api/databases", 0, "")).await;
    assert_eq!(s, 429, "{body}");
    assert!(headers.get("retry-after").is_some());
    // Preflights and the cluster's own requests are never limited.
    let (s, _) = app.send(preflight("https://x.example")).await;
    assert_ne!(s, 429);
    let (s, _) = app
        .send(get("/_api/databases", 0, "").h("X-Cluster-Secret", SECRET))
        .await;
    assert_eq!(s, 200);
    // Without a credential the client address is the key: behind a trusted
    // proxy, the forwarded one.
    for _ in 0..5 {
        let (s, _) = app
            .send(
                get("/_api/health", 0, "")
                    .anon()
                    .h("X-Forwarded-For", "9.9.9.9, 10.0.0.1"),
            )
            .await;
        assert_ne!(s, 429);
    }
    let (s, _) = app
        .send(
            get("/_api/health", 0, "")
                .anon()
                .h("X-Forwarded-For", "9.9.9.9"),
        )
        .await;
    assert_eq!(s, 429);
    for _ in 0..5 {
        let (s, _) = app
            .send(get("/_api/health", 0, "").anon().h("X-Real-IP", "8.8.8.8"))
            .await;
        assert_ne!(s, 429);
    }
    let (s, _) = app
        .send(get("/_api/health", 0, "").anon().h("X-Real-IP", "8.8.8.8"))
        .await;
    assert_eq!(s, 429);
    // A fresh made-up credential per request still meets the address's
    // backstop (ten times the budget).
    let mut limited = false;
    for i in 0..60 {
        let (s, _) = app
            .send(
                get("/_api/health", 0, "")
                    .by_user(&format!("made-up-{i}"))
                    .h("X-Forwarded-For", "7.7.7.7"),
            )
            .await;
        if s == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "the address backstop never answered 429");
}

// ---------------------------------------------------------------- authz mode

#[test]
fn the_authorization_rollout_mode_is_read_from_the_environment() {
    run_child(
        "authz_mode_child",
        &[
            ("SOLIDB_DB_AUTHZ_MODE", "warn"),
            ("SOLIDB_DB_AUTHZ_ALLOW_WARN", "1"),
        ],
    );
    run_child("authz_mode_child", &[("SOLIDB_DB_AUTHZ_MODE", "warn")]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_authorization_rollout_mode_is_read_from_the_environment"]
async fn authz_mode_child() {
    if env("SOLIDB_DB_AUTHZ_MODE").as_deref() != Some("warn") {
        return;
    }
    let warn = env("SOLIDB_DB_AUTHZ_ALLOW_WARN").as_deref() == Some("1");
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    app.db("d", &["c"]).await;
    let viewer = app.user("warn_viewer", &["viewer"]);
    let nobody = app.user("warn_nobody", &[]);
    // A viewer's write: only logged in warn mode.
    let (s, b) = app
        .send(
            post(
                "/_api/database/d/cursor",
                json!({"query": "INSERT {_key: 'w'} INTO c"}),
                0,
                "",
            )
            .by_user(&viewer),
        )
        .await;
    assert_eq!(s, if warn { 200 } else { 403 }, "{b}");
    // A principal with no role pulls the sync log: its changes are served
    // only in warn mode.
    app.insert("d", "c", &[json!({"_key": "x"})]).await;
    let reg = app
        .send(
            post(
                "/_api/sync/session",
                json!({"device_id": "dn", "api_key": "k", "subscriptions": ["c"]}),
                0,
                "",
            )
            .by_user(&nobody),
        )
        .await;
    if reg.0 == 200 {
        let sid = serde_json::from_str::<Value>(&reg.1).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (s, b) = app
            .send(post("/_api/sync/pull", json!({"session_id": sid}), 0, "").by_user(&nobody))
            .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b.contains(r#""document_key":"x""#), warn, "{b}");
    }
}

// ---------------------------------------------------------------- semantic cache

/// A fake Ollama that counts its chat calls and answers every embedding
/// with the same vector.
fn counting_ollama() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/api/chat",
                    axum::routing::post(move || {
                        let counted = counted.clone();
                        async move {
                            let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                            axum::Json(json!({"message": {"role": "assistant", "content": format!("answer {n}")}}))
                        }
                    }),
                )
                .route(
                    "/api/embeddings",
                    axum::routing::post(|| async { axum::Json(json!({"embedding": [0.5, 0.5, 0.0]})) }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    (format!("http://{}", rx.recv().unwrap()), calls)
}

#[test]
fn the_semantic_cache_answers_a_repeated_prompt() {
    run_child(
        "semantic_cache_child",
        &[
            ("SEMANTIC_CACHE_ENABLED", "1"),
            ("SEMANTIC_CACHE_PROVIDER", "ollama"),
            ("SOLIDB_ALLOW_PRIVATE_LLM_URL", "1"),
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_semantic_cache_answers_a_repeated_prompt"]
async fn semantic_cache_child() {
    if env("SEMANTIC_CACHE_ENABLED").as_deref() != Some("1") {
        return;
    }
    let (url, calls) = counting_ollama();
    let app = App::new();
    app.db("d", &[]).await;
    for (k, v) in [
        ("OLLAMA_URL", url.as_str()),
        ("NL_DEFAULT_PROVIDER", "ollama"),
    ] {
        app.call(
            "PUT",
            &format!("/_api/database/d/env/{k}"),
            json!({"value": v}),
        )
        .await;
    }
    let gen = "/_api/database/d/ai/generate";
    app.assert_rows(vec![
        post(
            gen,
            json!({"prompt": "same question", "system": "s"}),
            200,
            "answer 1",
        ),
        // Asked again: the cached answer, no second call.
        post(
            gen,
            json!({"prompt": "same question", "system": "s"}),
            200,
            "answer 1",
        ),
    ])
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------- metrics

#[test]
fn metrics_access_is_read_from_the_environment() {
    run_child("metrics_child", &[("SOLIDB_METRICS_PUBLIC", "true")]);
    run_child("metrics_child", &[("SOLIDB_METRICS_TOKEN", "scrape-me")]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by metrics_access_is_read_from_the_environment"]
async fn metrics_child() {
    let public = env("SOLIDB_METRICS_PUBLIC").is_some();
    let token = env("SOLIDB_METRICS_TOKEN");
    if !public && token.is_none() {
        return;
    }
    let app = App::new();
    if public {
        app.assert_rows(vec![
            get("/metrics", 200, "solidb_http_requests_total").anon()
        ])
        .await;
    } else {
        app.assert_rows(vec![
            get("/metrics", 200, "solidb_http_requests_total")
                .anon()
                .h("X-Metrics-Token", "scrape-me"),
            get("/metrics", 200, "solidb_http_requests_total").by_user("scrape-me"),
            get("/metrics", 401, "")
                .anon()
                .h("X-Metrics-Token", "wrong"),
            // With a token configured, an admin JWT is not the token.
            get("/metrics", 401, ""),
        ])
        .await;
    }
}

// ---------------------------------------------------------------- backup root

#[test]
fn the_backup_root_is_read_from_the_environment() {
    let root = tempfile::TempDir::new().unwrap();
    let root_path = root.path().join("backups");
    run_child(
        "backup_root_child",
        &[("SOLIDB_BACKUP_ROOT", root_path.to_str().unwrap())],
    );
    // A root that cannot be made (a file is in the way).
    let blocked = root.path().join("a-file");
    std::fs::write(&blocked, b"x").unwrap();
    run_child(
        "backup_root_child",
        &[("SOLIDB_BACKUP_ROOT", blocked.join("sub").to_str().unwrap())],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_backup_root_is_read_from_the_environment"]
async fn backup_root_child() {
    let Some(root) = env("SOLIDB_BACKUP_ROOT") else {
        return;
    };
    let app = App::new();
    if root.contains("a-file") {
        app.assert_rows(vec![post(
            "/_api/backup",
            json!({"path": "b1"}),
            500,
            "Failed to create backup root",
        )])
        .await;
        return;
    }
    let (s, v) = app
        .json("POST", "/_api/backup", json!({"path": "b1"}))
        .await;
    assert_eq!(s, 200, "{v}");
    let made = std::path::PathBuf::from(v["path"].as_str().unwrap());
    let canon_root = std::path::Path::new(&root).canonicalize().unwrap();
    assert!(made.starts_with(&canon_root), "{made:?} outside {root}");
    assert!(made.exists());
    app.assert_rows(vec![post(
        "/_api/backup",
        json!({"path": "/tmp/elsewhere-backup"}),
        400,
        "inside the configured backup root",
    )])
    .await;
}

// ---------------------------------------------------------------- Lua off

#[cfg(feature = "lua")]
#[test]
fn lua_switched_off_at_start_refuses_scripts() {
    run_child("lua_off_child", &[("SOLIDB_NO_LUA", "1")]);
}

#[cfg(feature = "lua")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by lua_switched_off_at_start_refuses_scripts"]
async fn lua_off_child() {
    if env("SOLIDB_NO_LUA").as_deref() != Some("1") {
        return;
    }
    let app = App::new();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        get("/api/d/svc/x", 501, "Lua is disabled"),
        post(
            "/_api/database/d/repl",
            json!({"code": "return 1"}),
            501,
            "Lua",
        ),
    ])
    .await;
}

// ---------------------------------------------------------------- admin password

#[test]
fn the_first_admin_takes_the_password_from_the_environment() {
    run_child(
        "admin_password_child",
        &[("SOLIDB_ADMIN_PASSWORD", "env-given-password-1")],
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_first_admin_takes_the_password_from_the_environment"]
async fn admin_password_child() {
    if env("SOLIDB_ADMIN_PASSWORD").is_none() {
        return;
    }
    let app = App::new();
    app.assert_rows(vec![
        post(
            "/auth/login",
            json!({"username": "admin", "password": "env-given-password-1"}),
            200,
            r#""token""#,
        )
        .anon(),
        post(
            "/auth/login",
            json!({"username": "admin", "password": "something-else-1"}),
            400,
            "Invalid credentials",
        )
        .anon(),
    ])
    .await;
}

// ---------------------------------------------------------------- index autopilot

#[test]
fn the_autopilot_builds_an_index_and_measures_it() {
    let on = [
        ("SOLIDB_AUTOPILOT_DATABASE", "d"),
        ("SOLIDB_AUTOPILOT_MIN_MS", "1"),
    ];
    for budget in ["100000000", "1"] {
        let mut envs = on.to_vec();
        envs.push(("SOLIDB_AUTOPILOT_BYTES", budget));
        run_child("autopilot_child", &envs);
    }
}

/// A slow filter repeated on the allowed database gets an index, and the
/// report says what it gained; over the budget nothing is built. Another
/// database is left alone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the_autopilot_builds_an_index_and_measures_it"]
async fn autopilot_child() {
    let Some(budget) = env("SOLIDB_AUTOPILOT_BYTES") else {
        return;
    };
    let app = App::new();
    for db in ["d", "other"] {
        app.db(db, &["c"]).await;
        let docs: Vec<Value> = (0..40_000)
            .map(|i| json!({"_key": format!("k{i}"), "tenant": i, "pad": "x".repeat(100)}))
            .collect();
        let database = app.engine.get_database(db).unwrap();
        let coll = database.get_collection("c").unwrap();
        coll.insert_batch(docs).unwrap();
    }
    let read = |db: &str| {
        post(
            &format!("/_api/database/{db}/cursor"),
            json!({"query": "FOR d IN c FILTER d.tenant == 7 RETURN d._key", "cache": false}),
            200,
            r#"["k7"]"#,
        )
    };
    let trials = |db: &'static str| {
        let app = &app;
        async move {
            let path = format!("/_api/database/{db}/query/advisor");
            let (status, report) = app.json("GET", &path, Value::Null).await;
            assert_eq!(status, 200, "{report}");
            report["autopilot"]["trials"].clone()
        }
    };
    let wanted: &[&str] = if budget == "1" {
        &["skipped"]
    } else {
        &["validated", "unconfirmed"]
    };
    let mut trial = Value::Null;
    for _ in 0..200 {
        app.assert_rows(vec![read("d"), read("other")]).await;
        trial = trials("d").await[0]["trial"].clone();
        if wanted.iter().any(|w| trial["status"] == *w) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        wanted.iter().any(|w| trial["status"] == *w),
        "{wanted:?}: {trial}"
    );
    assert_eq!(trial["fields"], json!(["tenant"]), "{trial}");
    let indexes = |db: &str| {
        let database = app.engine.get_database(db).unwrap();
        database.get_collection("c").unwrap().get_all_indexes()
    };
    if budget == "1" {
        assert!(trial["error"].is_string(), "{trial}");
        assert!(indexes("d").is_empty());
    } else {
        assert_eq!(trial["index"], json!(indexes("d")[0].name), "{trial}");
        assert!(trial["after_ms"].is_number(), "{trial}");
    }
    assert_eq!(trials("other").await, json!([]));
    assert!(indexes("other").is_empty());
}
