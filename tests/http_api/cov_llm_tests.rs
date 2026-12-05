//! The routes that call an LLM provider — `/nl`, `/nl/feedback`,
//! `/ai/generate`, and auto-embeddings on insert — against a fake Ollama
//! served by the test.

use serde_json::{json, Value};

use crate::cov_harness::{post, put, App};

const D: &str = "/_api/database/d";

/// A fake Ollama. `/api/chat` answers by the user's question:
/// - "count users": a fenced query that counts `users`;
/// - "plain": a bare query, no fence;
/// - "fix me": an invalid query, then a valid one once told of the error;
/// - "never": always an invalid query;
/// - "wipe": a query that removes every user;
/// - anything else: "echo: <question>".
///
/// `/api/embeddings` answers a 3-dimension vector, or 2 for "short".
fn fake_ollama() -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/api/chat",
                    axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                        let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                        let told_error = msgs.iter().any(|m| {
                            m["content"]
                                .as_str()
                                .unwrap_or("")
                                .starts_with("Parse error")
                        });
                        let first_user = msgs
                            .iter()
                            .find(|m| m["role"] == "user")
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or("")
                            .to_string();
                        let content = match first_user.as_str() {
                            "count users" => {
                                "```sdbql\nFOR u IN users COLLECT WITH COUNT INTO n RETURN n\n```"
                                    .to_string()
                            }
                            "plain" => "FOR u IN users SORT u.name RETURN u.name".to_string(),
                            "fix me" if told_error => {
                                "```\nFOR u IN users RETURN u.name".to_string()
                            }
                            "fix me" | "never" => "FOR u IN".to_string(),
                            "wipe" => "FOR u IN users REMOVE u IN users".to_string(),
                            other => format!("echo: {other}"),
                        };
                        axum::Json(json!({"message": {"role": "assistant", "content": content}}))
                    }),
                )
                .route(
                    "/api/embeddings",
                    axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                        let embedding = if body["prompt"] == "short" {
                            json!([1.0, 0.0])
                        } else {
                            json!([0.0, 1.0, 0.0])
                        };
                        axum::Json(json!({ "embedding": embedding }))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

async fn app_with_ollama() -> App {
    // The fake listens on the loopback, which a tenant's LLM URL may only
    // reach when the operator allows it.
    std::env::set_var("SOLIDB_ALLOW_PRIVATE_LLM_URL", "1");
    let url = fake_ollama();
    let app = App::new();
    app.db("d", &["users"]).await;
    app.insert(
        "d",
        "users",
        &[json!({"_key": "a", "name": "Ann", "age": 30, "tags": ["x"], "addr": {"c": 1}, "ok": true, "none": null})],
    )
    .await;
    app.call(
        "POST",
        &format!("{D}/index/users"),
        json!({"name": "by_age", "field": "age"}),
    )
    .await;
    for (k, v) in [
        ("OLLAMA_URL", url.as_str()),
        ("OLLAMA_MODEL", "fake"),
        ("NL_DEFAULT_PROVIDER", "ollama"),
    ] {
        let (s, b) = app
            .call("PUT", &format!("{D}/env/{k}"), json!({ "value": v }))
            .await;
        assert!(s == 200 || s == 201 || s == 204, "{k}: {s} {b}");
    }
    app
}

#[tokio::test(flavor = "multi_thread")]
async fn natural_language_is_translated_checked_and_run() {
    let app = app_with_ollama().await;
    let viewer = app.user("nl_viewer", &["viewer"]);
    let nl = format!("{D}/nl");
    app.assert_rows(vec![
        post(&nl, json!({"query": "count users"}), 200, r#""result":[1]"#),
        post(&nl, json!({"query": "count users", "execute": false}), 200, r#""sdbql":"FOR u IN users COLLECT WITH COUNT INTO n RETURN n""#).without(r#""result""#),
        post(&nl, json!({"query": "plain", "provider": "ollama"}), 200, r#""result":["Ann"]"#),
        // Wrong once, right after the parse error is sent back.
        post(&nl, json!({"query": "fix me"}), 200, r#""attempts":2"#),
        post(&nl, json!({"query": "never"}), 400, "Failed to generate valid SDBQL after 3 attempts"),
        // A generated write needs Write.
        post(&nl, json!({"query": "wipe"}), 403, "").by_user(&viewer),
        post(&nl, json!({"query": "count users"}), 200, r#""result":[1]"#).by_user(&viewer),
        post(&nl, json!({"query": "x", "provider": "nonsense"}), 400, ""),
        // Feedback: refused when it does not parse, updates a matching
        // entry, or makes a new one.
        post(&format!("{nl}/feedback"), json!({"query": "plain", "original_sdbql": "x", "corrected_sdbql": "FOR"}), 400, "Corrected SDBQL is invalid"),
        post(&format!("{nl}/feedback"), json!({"query": "plain", "original_sdbql": "FOR u IN users SORT u.name RETURN u.name", "corrected_sdbql": "FOR u IN users RETURN u.name"}), 200, r#""status":"updated""#),
        post(&format!("{nl}/feedback"), json!({"query": "new q", "original_sdbql": "RETURN 1", "corrected_sdbql": "RETURN 2"}), 200, r#""status":"created""#),
        // The corrected examples now go into the prompt.
        post(&nl, json!({"query": "count users"}), 200, r#""result":[1]"#),
    ])
    .await;
    let rows = app
        .query(
            "d",
            "FOR h IN _nl_history FILTER h.success == false RETURN h.query",
        )
        .await;
    assert_eq!(rows, vec![json!("never")]);
    let rows = app
        .query("d", "FOR u IN users COLLECT WITH COUNT INTO n RETURN n")
        .await;
    assert_eq!(rows, vec![json!(1)], "the viewer's wipe must not have run");
}

#[tokio::test(flavor = "multi_thread")]
async fn natural_language_needs_a_collection_and_a_provider() {
    let app = App::new();
    app.db("empty", &[]).await;
    app.db("nokey", &["c"]).await;
    app.assert_rows(vec![
        post(
            "/_api/database/empty/nl",
            json!({"query": "anything"}),
            400,
            "No collections found",
        ),
        post(
            "/_api/database/nokey/nl",
            json!({"query": "anything", "provider": "openai"}),
            400,
            "OPENAI_API_KEY not found",
        ),
        post(
            "/_api/database/nokey/nl",
            json!({"query": "anything", "provider": "anthropic"}),
            400,
            "ANTHROPIC_API_KEY not found",
        ),
        post(
            "/_api/database/nokey/ai/generate",
            json!({"prompt": "hi", "provider": "openai"}),
            400,
            "OPENAI_API_KEY not found",
        ),
        post(
            "/_api/database/ghost/nl",
            json!({"query": "anything"}),
            404,
            "",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generate_returns_the_providers_answer() {
    let app = app_with_ollama().await;
    let gen = format!("{D}/ai/generate");
    app.assert_rows(vec![
        post(
            &gen,
            json!({"prompt": "hello there"}),
            200,
            r#""content":"echo: hello there""#,
        ),
        post(
            &gen,
            json!({"prompt": "with system", "system": "be brief", "provider": "ollama"}),
            200,
            r#""provider":"ollama""#,
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_insert_is_embedded_by_the_indexes_provider() {
    let app = app_with_ollama().await;
    let vec = format!("{D}/vector/notes");
    app.db_collection("notes").await;
    app.assert_rows(vec![
        post(&vec, json!({"name": "auto", "field": "emb", "dimension": 3, "embedding_source": "body", "embedding_provider": "ollama", "embedding_model": "fake"}), 200, "created"),
        post(&format!("{D}/document/notes"), json!({"_key": "n1", "body": "some text"}), 200, r#""emb":[0.0,1.0,0.0]"#),
        // The provider answers the wrong dimension: stored without one.
        post(&format!("{D}/document/notes"), json!({"_key": "n2", "body": "short"}), 200, r#""_key":"n2""#).without(r#""emb""#),
        // A vector search by text, embedded the same way.
        post(&format!("{vec}/auto/search"), json!({"text": "anything", "limit": 1}), 200, r#""doc_key":"n1""#),
        put(&format!("{D}/document/notes/n1"), json!({"x": 1}), 200, r#""x":1"#),
    ])
    .await;
}

impl App {
    async fn db_collection(&self, name: &str) {
        let (s, b) = self
            .call("POST", &format!("{D}/collection"), json!({ "name": name }))
            .await;
        assert_eq!(s, 200, "{b}");
    }
}
