//! The Rust client's HTTP transport (`solidb_client::HttpClient`) against a
//! real router on a local port: every call it makes reaches a route the
//! server has, and answers what the server did.

use serde_json::{json, Value};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use solidb_client::{DriverError, HttpClient, SoliDBClientBuilder};
use std::sync::Arc;
use tempfile::TempDir;

const PASSWORD: &str = "http-client-password";
const DB: &str = "shop";

/// `create_router` reloads the process-wide API key cache from its own
/// storage: held while a router is built, and by the test that needs its
/// key in the cache while it runs.
static ROUTERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Server {
    url: String,
    engine: StorageEngine,
    api_key: String,
    key: solidb::server::auth::ApiKey,
    _tmp: TempDir,
}

/// A server with the admin's password set, a database `shop` holding
/// `items`, and an API key with the admin role.
async fn serve() -> Server {
    std::env::set_var("SOLIDB_ADMIN_PASSWORD", PASSWORD);
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_str().unwrap().to_string();
    let engine = StorageEngine::new(&dir).unwrap();
    engine.initialize().unwrap();
    solidb::server::auth::AuthService::init(&engine, None, &dir).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    engine
        .get_database(DB)
        .unwrap()
        .create_collection("items".to_string(), None)
        .unwrap();

    let (api_key, key_hash) = solidb::server::auth::AuthService::generate_api_key();
    let key = solidb::server::auth::ApiKey {
        // One id per server: the key cache is process-wide, and a key stored
        // under an id another server reuses would replace this one.
        id: format!("http-client-key-{}", uuid::Uuid::new_v4()),
        name: "http client".to_string(),
        key_hash,
        created_at: chrono::Utc::now().to_rfc3339(),
        roles: vec!["admin".to_string()],
        scoped_databases: None,
        expires_at: None,
    };
    engine
        .get_database("_system")
        .unwrap()
        .get_or_create_system_collection("_api_keys")
        .unwrap()
        .insert(serde_json::to_value(&key).unwrap())
        .unwrap();
    solidb::server::auth::api_key_cache().insert(key.clone());

    let _routers = ROUTERS.lock().await;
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Server {
        url,
        engine,
        api_key,
        key,
        _tmp: tmp,
    }
}

async fn logged_in(server: &Server) -> HttpClient {
    let mut client = HttpClient::new(&format!("{}/", server.url));
    client.login(DB, "admin", PASSWORD).await.unwrap();
    client
}

fn stored(server: &Server, key: &str) -> Option<Value> {
    server
        .engine
        .get_database(DB)
        .unwrap()
        .get_collection("items")
        .unwrap()
        .get(key)
        .ok()
        .map(|d| d.data)
}

#[tokio::test(flavor = "multi_thread")]
async fn login_refuses_bad_credentials_and_a_missing_database_is_reported() {
    let server = serve().await;
    let mut client = HttpClient::new(&server.url);
    let e = client
        .login(DB, "no-such-http-user", "wrong")
        .await
        .unwrap_err();
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");
    // Without a token every call is refused by the server.
    let e = client.list_databases().await.unwrap_err();
    assert!(e.to_string().contains("401"), "{e}");
    // Without a database the calls that need one say so before sending.
    let e = client.create_collection("x").await.unwrap_err();
    assert!(e.to_string().contains("No database specified"), "{e}");
    let e = client.list_collections(None).await.unwrap_err();
    assert!(e.to_string().contains("No database specified"), "{e}");
    for e in [
        client.insert("items", json!({}), None).await.unwrap_err(),
        client.get("items", "k").await.unwrap_err(),
        client
            .update("items", "k", json!({}), true)
            .await
            .unwrap_err(),
        client.delete("items", "k").await.unwrap_err(),
        client.query("RETURN 1", None).await.unwrap_err(),
        client.begin_transaction(None).await.unwrap_err(),
        client.commit_transaction("tx:1").await.unwrap_err(),
        client.rollback_transaction("tx:1").await.unwrap_err(),
    ] {
        assert!(e.to_string().contains("No database specified"), "{e}");
    }
    // A server that is not there.
    let gone = HttpClient::new("http://127.0.0.1:1").with_database(DB);
    assert!(!gone.ping().await.unwrap());
    let e = gone.get("items", "k").await.unwrap_err();
    assert!(matches!(e, DriverError::ConnectionError(_)), "{e:?}");
    let e = gone.delete("items", "k").await.unwrap_err();
    assert!(matches!(e, DriverError::ConnectionError(_)), "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn databases_collections_and_documents_round_trip() {
    let server = serve().await;
    let client = logged_in(&server).await;
    assert!(client.ping().await.unwrap());

    client.create_database("other").await.unwrap();
    let dbs = client.list_databases().await.unwrap();
    assert!(dbs.contains(&"other".to_string()) && dbs.contains(&DB.to_string()));
    assert!(client.create_database("other").await.is_err());

    client.create_collection("extra").await.unwrap();
    let names: Vec<String> = client
        .list_collections(None)
        .await
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_string))
        .collect();
    assert!(names.contains(&"extra".to_string()), "{names:?}");
    assert!(client
        .list_collections(Some("other"))
        .await
        .unwrap()
        .is_empty());

    let doc = client
        .insert("items", json!({"name": "pen", "qty": 3}), Some("pen"))
        .await
        .unwrap();
    assert_eq!(doc["_key"], "pen", "{doc}");
    let auto = client
        .insert("items", json!({"name": "cup"}), None)
        .await
        .unwrap();
    assert!(auto["_key"].is_string(), "{auto}");
    // A duplicate key is an error, not the error's body.
    let e = client
        .insert("items", json!({"name": "again"}), Some("pen"))
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("409") || e.to_string().contains("exists"),
        "{e}"
    );

    let got = client.get("items", "pen").await.unwrap().unwrap();
    assert_eq!(got["qty"], 3);
    assert_eq!(client.get("items", "nothing").await.unwrap(), None);

    // A merge keeps the other fields; a replace drops them.
    client
        .update("items", "pen", json!({"qty": 4}), true)
        .await
        .unwrap();
    let pen = stored(&server, "pen").unwrap();
    assert_eq!(
        (pen["name"].clone(), pen["qty"].clone()),
        (json!("pen"), json!(4))
    );
    client
        .update("items", "pen", json!({"qty": 5}), false)
        .await
        .unwrap();
    let pen = stored(&server, "pen").unwrap();
    assert_eq!(pen["qty"], 5);
    assert!(pen.get("name").is_none(), "{pen}");
    assert!(client
        .update("items", "nothing", json!({"qty": 1}), true)
        .await
        .is_err());

    for i in 0..4 {
        client
            .insert("items", json!({"n": i}), Some(&format!("z{i}")))
            .await
            .unwrap();
    }
    let page = client.list("items", 2, 1).await.unwrap();
    let keys: Vec<&str> = page.iter().map(|d| d["_key"].as_str().unwrap()).collect();
    assert_eq!(keys.len(), 2);
    let all = client.list("items", 100, 0).await.unwrap();
    assert_eq!(all.len(), 6);
    let mut sorted: Vec<&str> = all.iter().map(|d| d["_key"].as_str().unwrap()).collect();
    let in_order = sorted.clone();
    sorted.sort();
    assert_eq!(sorted, in_order, "a page is in key order");
    assert_eq!(keys, in_order[1..3]);

    client.delete("items", "pen").await.unwrap();
    assert!(stored(&server, "pen").is_none());
    let e = client.list("not a name", 1, 0).await.unwrap_err();
    assert!(e.to_string().contains("Invalid collection name"), "{e}");
    let e = client.delete("items", "pen").await.unwrap_err();
    assert!(e.to_string().contains("404"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_and_transactions() {
    let server = serve().await;
    let client = logged_in(&server).await;
    for i in 0..5 {
        client
            .insert("items", json!({"n": i}), Some(&format!("k{i}")))
            .await
            .unwrap();
    }
    let rows = client
        .query(
            "FOR d IN items FILTER d.n >= @min SORT d.n RETURN d.n",
            Some(json!({"min": 3})),
        )
        .await
        .unwrap();
    assert_eq!(rows, vec![json!(3), json!(4)]);
    let rows = client.query("RETURN 1 + 1", None).await.unwrap();
    assert_eq!(rows, vec![json!(2)]);
    let e = client.query("FOR d IN", None).await.unwrap_err();
    assert!(e.to_string().contains("400"), "{e}");

    let rows = client
        .query("FOR i IN 1..2500 RETURN i", None)
        .await
        .unwrap();
    assert_eq!(rows, (1..=2500).map(|i| json!(i)).collect::<Vec<_>>());

    // A transaction begun and committed, another rolled back.
    let tx = client
        .begin_transaction(Some("serializable"))
        .await
        .unwrap();
    assert!(tx.starts_with("tx:"), "{tx}");
    client
        .insert("items", json!({}), Some("kept"))
        .await
        .unwrap();
    client.commit_transaction(&tx).await.unwrap();
    assert!(stored(&server, "kept").is_some());
    // Committed once, it is gone.
    assert!(client.commit_transaction(&tx).await.is_err());
    let tx = client.begin_transaction(None).await.unwrap();
    client
        .insert("items", json!({}), Some("discarded"))
        .await
        .unwrap();
    client.rollback_transaction(&tx).await.unwrap();
    assert!(stored(&server, "discarded").is_none());
    assert!(client.rollback_transaction(&tx).await.is_err());
    let e = client.begin_transaction(Some("sloppy")).await.unwrap_err();
    assert!(e.to_string().contains("isolation"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_calls_answer_on_a_single_node() {
    let server = serve().await;
    let client = logged_in(&server).await;
    let status = client.cluster_status().await.unwrap();
    assert!(status.is_object(), "{status}");
    let info = client.cluster_info().await.unwrap();
    assert!(info.is_object(), "{info}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_builder_logs_in_or_sends_an_api_key() {
    let server = serve().await;
    let _routers = ROUTERS.lock().await;
    solidb::server::auth::api_key_cache().insert(server.key.clone());

    let client = SoliDBClientBuilder::new(&server.url)
        .auth(DB, "admin", PASSWORD)
        .build_http()
        .await
        .unwrap();
    assert!(!client.list_collections(None).await.unwrap().is_empty());

    // An API key goes out as one, and is honored.
    let client = SoliDBClientBuilder::new(&server.url)
        .auth_with_api_key(DB, &server.api_key)
        .build_http()
        .await
        .unwrap();
    let names: Vec<String> = client
        .list_collections(None)
        .await
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_string))
        .collect();
    assert_eq!(names, ["items"]);
    client
        .insert("items", json!({"via": "api key"}), Some("k"))
        .await
        .unwrap();
    assert_eq!(stored(&server, "k").unwrap()["via"], "api key");

    // No credentials: a client that has none.
    let anonymous = SoliDBClientBuilder::new(&server.url)
        .build_http()
        .await
        .unwrap();
    assert!(anonymous.list_databases().await.is_err());

    // Wrong credentials fail the build.
    let e = SoliDBClientBuilder::new(&server.url)
        .auth(DB, "no-such-builder-user", "nope")
        .build_http()
        .await
        .err()
        .unwrap();
    assert!(matches!(e, DriverError::AuthError(_)), "{e:?}");

    // `build` is for the TCP transport: on an HTTP address it says so.
    for build_with_transport in [false, true] {
        let builder = SoliDBClientBuilder::new(&server.url).auth(DB, "admin", PASSWORD);
        let e = if build_with_transport {
            builder.build_with_transport().await.err().unwrap()
        } else {
            builder.build().await.err().unwrap()
        };
        assert!(e.to_string().contains("build_http"), "{e}");
    }
    // A host:port address switched to HTTP, and an http:// one to TCP.
    let e = SoliDBClientBuilder::new(server.url.trim_start_matches("http://"))
        .use_http()
        .build()
        .await
        .err()
        .unwrap();
    assert!(e.to_string().contains("build_http"), "{e}");
    let e = SoliDBClientBuilder::new(&server.url)
        .use_tcp()
        .build_with_transport()
        .await
        .err()
        .unwrap();
    assert!(matches!(e, DriverError::ConnectionError(_)), "{e:?}");
}
