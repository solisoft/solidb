//! Behaviour that depends on process-wide environment variables, run in a
//! child process: each parent test re-runs this test binary on one ignored
//! test with the variables set, so no other test ever sees them.

use serde_json::json;
use solidb::storage::collection::references::ForeignKeySpec;
use solidb::storage::foreign_keys::OnDelete;
use solidb::storage::{StorageEngine, VectorIndexConfig};
use std::io::{Read, Write};
use std::net::TcpListener;
use tempfile::TempDir;

/// Marks the child process: the ignored tests do nothing without it.
const CHILD: &str = "SOLIDB_STORAGE_ENV_CHILD";

fn in_child() -> bool {
    std::env::var(CHILD).as_deref() == Ok("1")
}

fn run_child(test: &str, env: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "--exact",
        &format!("env_child_tests::{test}"),
        "--ignored",
        "--test-threads=1",
    ])
    .env(CHILD, "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{test} failed:\n{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{test} did not run:\n{stdout}");
}

// ==================== foreign-key cascade limit ====================

#[test]
fn a_cascade_past_its_limit_is_refused() {
    run_child("fk_cascade_limit_child", &[("SOLIDB_FK_MAX_CASCADE", "2")]);
}

#[test]
#[ignore = "run by a_cascade_past_its_limit_is_refused"]
fn fk_cascade_limit_child() {
    if !in_child() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("app".into()).unwrap();
    let db = engine.get_database("app").unwrap();
    db.create_collection("customers".into(), None).unwrap();
    db.create_collection("orders".into(), None).unwrap();
    let customers = db.get_collection("customers").unwrap();
    let orders = db.get_collection("orders").unwrap();
    customers.insert(json!({"_key": "alice"})).unwrap();
    customers.insert(json!({"_key": "bob"})).unwrap();
    orders
        .add_foreign_key(ForeignKeySpec::new(
            "customer",
            "customers",
            OnDelete::Cascade,
        ))
        .unwrap();
    for i in 0..3 {
        orders
            .insert(json!({"_key": format!("a{i}"), "customer": "alice"}))
            .unwrap();
    }
    orders
        .insert(json!({"_key": "b0", "customer": "bob"}))
        .unwrap();

    // Three children: past the limit of two, nothing is deleted.
    let err = customers.delete("alice").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("cascades into more than 2 documents"), "{msg}");
    assert!(customers.get("alice").is_ok());
    assert_eq!(orders.count(), 4);

    // One child is within it.
    customers.delete("bob").unwrap();
    assert!(orders.get("b0").is_err());
}

// ==================== embeddings at index creation ====================

/// A one-shot mock Ollama: answers each `/api/embeddings` request with the
/// next canned `(status, body)`, the last one repeated.
fn mock_ollama(responses: Vec<(u16, &'static str)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for (i, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { return };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Headers, then a body of Content-Length bytes.
            let body_len = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break Some(end + 4 + len);
                }
            };
            let Some(total) = body_len else { continue };
            while buf.len() < total {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let (status, body) = responses[i.min(responses.len() - 1)];
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    base
}

#[test]
fn an_index_over_texts_embeds_them_when_it_is_created() {
    run_child("embed_at_index_creation_child", &[]);
}

#[test]
#[ignore = "run by an_index_over_texts_embeds_them_when_it_is_created"]
fn embed_at_index_creation_child() {
    if !in_child() {
        return;
    }
    // Alone in this process: setting the variable races nobody.
    let base = mock_ollama(vec![
        (200, r#"{"embedding":[1.0,0.0]}"#),
        (200, r#"{"embedding":[1.0,0.0,0.0]}"#),
        (500, "down"),
    ]);
    std::env::set_var("OLLAMA_URL", &base);

    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path()).unwrap();
    engine.initialize().unwrap();
    engine
        .create_collection("_system:texts".into(), None)
        .unwrap();
    let c = engine.get_collection("texts").unwrap();
    c.insert(json!({"_key": "a", "text": "first"})).unwrap();
    c.insert(json!({"_key": "b", "text": "second"})).unwrap();
    // A vector of its own: indexed as it is, never embedded.
    c.insert(json!({"_key": "c", "emb": [0.0, 1.0]})).unwrap();
    // Nothing to embed.
    c.insert(json!({"_key": "d", "text": "   "})).unwrap();

    let mut config = VectorIndexConfig::new("by_text".into(), "emb".into(), 2);
    config.embedding_source = Some("text".into());
    config.embedding_provider = Some("ollama".into());
    c.create_vector_index(config).unwrap();
    // `a` got a vector of the right size, `b` one of the wrong size (left
    // out), `c` brought its own.
    let index = c.get_vector_index("by_text").unwrap();
    assert_eq!(index.len(), 2);
    let hit = c.vector_search("by_text", &[1.0, 0.0], 1, None).unwrap();
    assert_eq!(hit[0].doc_key, "a");

    // The provider failing: the index is built from what it has.
    c.insert(json!({"_key": "e", "text": "third"})).unwrap();
    let mut config = VectorIndexConfig::new("by_text2".into(), "emb".into(), 2);
    config.embedding_source = Some("text".into());
    config.embedding_provider = Some("ollama".into());
    c.create_vector_index(config).unwrap();
    assert_eq!(c.get_vector_index("by_text2").unwrap().len(), 1, "only c");
}
