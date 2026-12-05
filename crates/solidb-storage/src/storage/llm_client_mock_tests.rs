//! The provider adapters of [`LLMClient`] against a local mock HTTP server:
//! what each one sends (path, headers, body shape) and how it reads every
//! kind of answer — success, an error status, an unparsable body, an empty
//! answer, and a server that is not there.
//!
//! Also the two constructors, `from_storage` (credentials in `_env`) and
//! `from_env` (process environment). Both read process-wide state, so every
//! test that touches the environment holds [`ENV_LOCK`].

use super::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// Serialises the tests that read or write the process environment.
pub(super) static ENV_LOCK: Mutex<()> = Mutex::new(());
/// Serialises the tests that depend on the verdict cache's contents, since
/// one of them fills it until it is cleared.
pub(super) static VERDICT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("request body is JSON")
    }
}

struct Mock {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?.to_string();
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Seen {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

/// A server answering each request with the next canned `(status, body)`,
/// repeating the last one once the list runs out.
fn mock(responses: Vec<(u16, &str)>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen);
    let responses: Vec<(u16, String)> = responses
        .into_iter()
        .map(|(s, b)| (s, b.to_string()))
        .collect();
    std::thread::spawn(move || {
        let mut i = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let Some(req) = read_request(&mut stream) else {
                continue;
            };
            seen_srv.lock().unwrap().push(req);
            let (status, body) = &responses[i.min(responses.len() - 1)];
            i += 1;
            let reply = format!(
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        }
    });
    Mock { base, seen }
}

/// An address nothing listens on: bound, then released.
fn dead_base() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{}", addr)
}

fn client(provider: LLMProvider, api_url: String, embedding_model: Option<&str>) -> LLMClient {
    LLMClient {
        config: LLMConfig {
            provider,
            api_url,
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            embedding_model: embedding_model.map(str::to_string),
        },
        http_client: Client::new(),
    }
}

fn convo() -> Vec<Message> {
    vec![
        Message::system("be terse"),
        Message::user("count users"),
        Message::assistant("RETURN 1"),
        Message::user("again"),
    ]
}

// ==================== chat ====================

#[tokio::test]
async fn openai_chat_sends_bearer_and_returns_the_trimmed_first_choice() {
    let m = mock(vec![(
        200,
        r#"{"choices":[{"message":{"content":"  FOR u IN users RETURN u \n"}},{"message":{"content":"second"}}]}"#,
    )]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    assert_eq!(c.provider(), LLMProvider::OpenAI);
    let out = c.chat(convo()).await.unwrap();
    assert_eq!(out, "FOR u IN users RETURN u");

    let reqs = m.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/v1/chat/completions");
    assert_eq!(r.header("authorization"), Some("Bearer test-key"));
    let body = r.json();
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["temperature"], 0.0);
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4, "OpenAI keeps the system message inline");
    assert_eq!(msgs[0], json!({"role": "system", "content": "be terse"}));
    assert_eq!(msgs[2]["role"], "assistant");
}

/// Every adapter's answer to the four ways a provider call can go wrong.
#[tokio::test]
async fn chat_failures_are_reported_per_provider() {
    struct Case {
        provider: LLMProvider,
        path: &'static str,
        name: &'static str,
        empty: &'static str,
        empty_msg: Option<&'static str>,
    }
    let cases = [
        Case {
            provider: LLMProvider::OpenAI,
            path: "/v1/chat/completions",
            name: "OpenAI",
            empty: r#"{"choices":[]}"#,
            empty_msg: Some("No response from OpenAI"),
        },
        Case {
            provider: LLMProvider::Anthropic,
            path: "/v1/messages",
            name: "Anthropic",
            empty: r#"{"content":[]}"#,
            empty_msg: Some("No response from Anthropic"),
        },
        Case {
            provider: LLMProvider::Ollama,
            path: "/api/chat",
            name: "Ollama",
            empty: r#"{"message":{"content":""}}"#,
            empty_msg: None,
        },
        Case {
            provider: LLMProvider::Gemini,
            path: "/v1beta/models",
            name: "Gemini",
            empty: r#"{"candidates":[]}"#,
            empty_msg: Some("No response content from Gemini"),
        },
    ];

    for case in cases {
        // An error status: reported with the status, never with the body
        // (SEC-177: the body of a tenant-chosen URL must not be echoed).
        let m = mock(vec![(500, r#"{"secret":"internal-service-body"}"#)]);
        let c = client(case.provider, format!("{}{}", m.base, case.path), None);
        let err = c.chat(convo()).await.unwrap_err();
        assert!(matches!(err, DbError::Unavailable(_)), "{:?}", err);
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("{} API request failed with status 500", case.name)),
            "{}: {}",
            case.name,
            msg
        );
        assert!(!msg.contains("internal-service-body"), "{}", msg);

        // A body that is not the provider's shape.
        let m = mock(vec![(200, "not json")]);
        let c = client(case.provider, format!("{}{}", m.base, case.path), None);
        let msg = c.chat(convo()).await.unwrap_err().to_string();
        assert!(
            msg.contains(&format!("Failed to parse {} response", case.name)),
            "{}: {}",
            case.name,
            msg
        );

        // A well-formed answer with nothing in it.
        let m = mock(vec![(200, case.empty)]);
        let c = client(case.provider, format!("{}{}", m.base, case.path), None);
        let got = c.chat(convo()).await;
        match case.empty_msg {
            Some(want) => {
                let msg = got.unwrap_err().to_string();
                assert!(msg.contains(want), "{}: {}", case.name, msg);
            }
            None => assert_eq!(got.unwrap(), ""),
        }

        // Nobody listening.
        let base = dead_base();
        let c = client(case.provider, format!("{}{}", base, case.path), None);
        let msg = c.chat(convo()).await.unwrap_err().to_string();
        assert!(msg.contains(case.name), "{}: {}", case.name, msg);
        assert!(msg.contains("request"), "{}: {}", case.name, msg);
        if case.provider == LLMProvider::Ollama {
            // Ollama names the URL it tried, so a wrong OLLAMA_URL is visible.
            assert!(msg.contains(&base), "{}", msg);
        }
    }
}

#[tokio::test]
async fn anthropic_chat_lifts_the_system_message_out_of_the_conversation() {
    let m = mock(vec![(
        200,
        r#"{"content":[{"text":"  RETURN 42  "},{"text":"ignored"}]}"#,
    )]);
    let c = client(
        LLMProvider::Anthropic,
        format!("{}/v1/messages", m.base),
        None,
    );
    assert_eq!(c.chat(convo()).await.unwrap(), "RETURN 42");

    let r = &m.requests()[0];
    assert_eq!(r.path, "/v1/messages");
    assert_eq!(r.header("x-api-key"), Some("test-key"));
    assert_eq!(r.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(r.header("authorization"), None);
    let body = r.json();
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["system"], "be terse");
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert!(msgs.iter().all(|m| m["role"] != "system"));
    assert_eq!(msgs[1], json!({"role": "assistant", "content": "RETURN 1"}));

    // Without a system message the field is sent as null.
    let m = mock(vec![(200, r#"{"content":[{"text":"ok"}]}"#)]);
    let c = client(
        LLMProvider::Anthropic,
        format!("{}/v1/messages", m.base),
        None,
    );
    assert_eq!(c.chat(vec![Message::user("hi")]).await.unwrap(), "ok");
    assert_eq!(m.requests()[0].json()["system"], Value::Null);
}

#[tokio::test]
async fn ollama_chat_disables_streaming_and_reads_message_content() {
    let m = mock(vec![(
        200,
        r#"{"message":{"role":"assistant","content":" hi there\n"}}"#,
    )]);
    let c = client(LLMProvider::Ollama, format!("{}/api/chat", m.base), None);
    assert_eq!(c.chat(convo()).await.unwrap(), "hi there");
    let r = &m.requests()[0];
    assert_eq!(r.path, "/api/chat");
    assert_eq!(r.header("authorization"), None);
    let body = r.json();
    assert_eq!(body["stream"], false);
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["messages"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn gemini_chat_puts_the_key_in_a_header_and_maps_roles() {
    let m = mock(vec![(
        200,
        r#"{"candidates":[{"content":{"parts":[{"text":" gem \n"}]}}]}"#,
    )]);
    let c = client(
        LLMProvider::Gemini,
        format!("{}/v1beta/models", m.base),
        None,
    );
    assert_eq!(c.chat(convo()).await.unwrap(), "gem");

    let r = &m.requests()[0];
    assert_eq!(r.path, "/v1beta/models/test-model:generateContent");
    assert!(!r.path.contains("key="), "the key must not be in the URL");
    assert_eq!(r.header("x-goog-api-key"), Some("test-key"));
    let body = r.json();
    assert_eq!(
        body["system_instruction"],
        json!({"parts": [{"text": "be terse"}]})
    );
    let roles: Vec<&str> = body["contents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "model", "user"]);

    // No system message: the field is omitted, not sent as null.
    let m = mock(vec![(
        200,
        r#"{"candidates":[{"content":{"parts":[{"text":"x"}]}}]}"#,
    )]);
    let c = client(
        LLMProvider::Gemini,
        format!("{}/v1beta/models", m.base),
        None,
    );
    c.chat(vec![Message::user("hi")]).await.unwrap();
    assert!(m.requests()[0].json().get("system_instruction").is_none());

    // Every level of the answer is optional; any missing one is "no content".
    for body in [
        r#"{}"#,
        r#"{"candidates":[{}]}"#,
        r#"{"candidates":[{"content":{}}]}"#,
        r#"{"candidates":[{"content":{"parts":[]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{}]}}]}"#,
    ] {
        let m = mock(vec![(200, body)]);
        let c = client(
            LLMProvider::Gemini,
            format!("{}/v1beta/models", m.base),
            None,
        );
        let msg = c.chat(convo()).await.unwrap_err().to_string();
        assert!(
            msg.contains("No response content from Gemini"),
            "{body}: {msg}"
        );
    }
}

#[test]
fn chat_blocking_runs_from_a_plain_thread() {
    let m = mock(vec![(200, r#"{"message":{"content":"blocking"}}"#)]);
    let c = client(LLMProvider::Ollama, format!("{}/api/chat", m.base), None);
    assert_eq!(
        c.chat_blocking(vec![Message::user("x")]).unwrap(),
        "blocking"
    );
    let m = mock(vec![(503, "down")]);
    let c = client(LLMProvider::Ollama, format!("{}/api/chat", m.base), None);
    let msg = c
        .chat_blocking(vec![Message::user("x")])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("status 503"), "{}", msg);
}

// ==================== embeddings ====================

#[tokio::test]
async fn openai_embeddings_derive_the_endpoint_from_the_chat_url() {
    // A chat URL: the embeddings endpoint sits next to it.
    let m = mock(vec![(200, r#"{"data":[{"embedding":[0.5,-1.0,2.0]}]}"#)]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    assert_eq!(c.embed("hello").await.unwrap(), vec![0.5, -1.0, 2.0]);
    let r = &m.requests()[0];
    assert_eq!(r.path, "/v1/embeddings");
    assert_eq!(r.header("authorization"), Some("Bearer test-key"));
    assert_eq!(
        r.json(),
        json!({"model": "text-embedding-3-small", "input": "hello"}),
        "no embedding model configured: the provider default is asked for"
    );

    // A gateway base URL: `/embeddings` is appended, trailing slash or not.
    let m = mock(vec![(200, r#"{"data":[{"embedding":[1.0]}]}"#)]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/gateway/", m.base),
        Some("my-embedder"),
    );
    assert_eq!(c.embed("x").await.unwrap(), vec![1.0]);
    let r = &m.requests()[0];
    assert_eq!(r.path, "/gateway/embeddings");
    assert_eq!(r.json()["model"], "my-embedder");
}

/// Each embedding adapter: the request it makes and its failure messages.
#[tokio::test]
async fn embedding_failures_are_reported_per_provider() {
    struct Case {
        provider: LLMProvider,
        api_path: &'static str,
        name: &'static str,
        empty: &'static str,
        empty_msg: Option<&'static str>,
        parse_msg: &'static str,
    }
    let cases = [
        Case {
            provider: LLMProvider::OpenAI,
            api_path: "/v1/chat/completions",
            name: "OpenAI embeddings",
            empty: r#"{"data":[]}"#,
            empty_msg: Some("No embedding returned from OpenAI"),
            parse_msg: "Failed to parse OpenAI embeddings response",
        },
        Case {
            provider: LLMProvider::Ollama,
            api_path: "/api/chat",
            name: "Ollama embeddings",
            empty: r#"{"embedding":[]}"#,
            empty_msg: None,
            parse_msg: "Failed to parse Ollama embeddings",
        },
        Case {
            provider: LLMProvider::Gemini,
            api_path: "/v1beta/models",
            name: "Gemini embeddings",
            empty: r#"{}"#,
            empty_msg: Some("No embedding returned from Gemini"),
            parse_msg: "Failed to parse Gemini embeddings",
        },
    ];
    for case in cases {
        // Unlike chat, the embedding paths report the provider's body.
        let m = mock(vec![(400, "bad model name")]);
        let c = client(case.provider, format!("{}{}", m.base, case.api_path), None);
        let err = c.embed("t").await.unwrap_err();
        assert!(matches!(err, DbError::ExecutionError(_)), "{:?}", err);
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("{} error 400", case.name)) && msg.contains("bad model name"),
            "{}",
            msg
        );

        let m = mock(vec![(200, "[")]);
        let c = client(case.provider, format!("{}{}", m.base, case.api_path), None);
        let msg = c.embed("t").await.unwrap_err().to_string();
        assert!(msg.contains(case.parse_msg), "{}", msg);

        let m = mock(vec![(200, case.empty)]);
        let c = client(case.provider, format!("{}{}", m.base, case.api_path), None);
        match case.empty_msg {
            Some(want) => {
                let msg = c.embed("t").await.unwrap_err().to_string();
                assert!(msg.contains(want), "{}", msg);
            }
            None => assert!(c.embed("t").await.unwrap().is_empty()),
        }

        let c = client(
            case.provider,
            format!("{}{}", dead_base(), case.api_path),
            None,
        );
        let msg = c.embed("t").await.unwrap_err().to_string();
        assert!(
            msg.contains(&format!("{} request failed", case.name)),
            "{}",
            msg
        );
    }
}

#[tokio::test]
async fn ollama_and_gemini_embeddings_use_their_own_endpoints_and_defaults() {
    let m = mock(vec![(200, r#"{"embedding":[3.0,4.0]}"#)]);
    let c = client(LLMProvider::Ollama, format!("{}/api/chat", m.base), None);
    assert_eq!(c.embed("doc").await.unwrap(), vec![3.0, 4.0]);
    let r = &m.requests()[0];
    assert_eq!(r.path, "/api/embeddings");
    assert_eq!(
        r.json(),
        json!({"model": "nomic-embed-text", "prompt": "doc"})
    );

    let m = mock(vec![(200, r#"{"embedding":{"values":[0.25,0.75]}}"#)]);
    let c = client(
        LLMProvider::Gemini,
        format!("{}/v1beta/models", m.base),
        None,
    );
    assert_eq!(c.embed("doc").await.unwrap(), vec![0.25, 0.75]);
    let r = &m.requests()[0];
    assert_eq!(r.path, "/v1beta/models/text-embedding-004:embedContent");
    assert_eq!(r.header("x-goog-api-key"), Some("test-key"));
    assert_eq!(r.json(), json!({"content": {"parts": [{"text": "doc"}]}}));

    // A configured embedding model wins over the default.
    let m = mock(vec![(200, r#"{"embedding":{"values":[1.0]}}"#)]);
    let c = client(
        LLMProvider::Gemini,
        format!("{}/v1beta/models", m.base),
        Some("custom-embed"),
    );
    c.embed("doc").await.unwrap();
    assert_eq!(
        m.requests()[0].path,
        "/v1beta/models/custom-embed:embedContent"
    );
}

#[tokio::test]
async fn anthropic_has_no_embeddings() {
    let c = client(LLMProvider::Anthropic, dead_base(), None);
    let err = c.embed("x").await.unwrap_err();
    assert!(matches!(err, DbError::ExecutionError(_)));
    assert!(err
        .to_string()
        .contains("Anthropic does not provide native embeddings"));
    // The batch path falls back to one call per text, so it fails the same.
    let err = c.embed_batch(&["a"]).await.unwrap_err();
    assert!(err.to_string().contains("Anthropic does not provide"));
}

#[tokio::test]
async fn openai_batch_embeddings_send_one_request_for_all_texts() {
    let m = mock(vec![(
        200,
        r#"{"data":[{"embedding":[1.0]},{"embedding":[2.0]},{"embedding":[3.0]}]}"#,
    )]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    let out = c.embed_batch(&["a", "b", "c"]).await.unwrap();
    assert_eq!(out, vec![vec![1.0], vec![2.0], vec![3.0]]);
    let reqs = m.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/embeddings");
    assert_eq!(
        reqs[0].json(),
        json!({"model": "text-embedding-3-small", "input": ["a", "b", "c"]})
    );

    // Gateway base and a configured model.
    let m = mock(vec![(200, r#"{"data":[{"embedding":[9.0]}]}"#)]);
    let c = client(LLMProvider::OpenAI, format!("{}/gw/", m.base), Some("e5"));
    c.embed_batch(&["z"]).await.unwrap();
    let r = &m.requests()[0];
    assert_eq!(r.path, "/gw/embeddings");
    assert_eq!(r.json()["model"], "e5");

    // An empty batch makes no request at all.
    let m = mock(vec![(500, "must not be called")]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    assert!(c.embed_batch(&[]).await.unwrap().is_empty());
    assert!(m.requests().is_empty());

    // Failures.
    let m = mock(vec![(429, "slow down")]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    let msg = c.embed_batch(&["a"]).await.unwrap_err().to_string();
    assert!(
        msg.contains("OpenAI batch embeddings error 429") && msg.contains("slow down"),
        "{}",
        msg
    );
    let m = mock(vec![(200, "{}")]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    let msg = c.embed_batch(&["a"]).await.unwrap_err().to_string();
    assert!(
        msg.contains("Failed to parse OpenAI batch embeddings response"),
        "{}",
        msg
    );
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", dead_base()),
        None,
    );
    let msg = c.embed_batch(&["a"]).await.unwrap_err().to_string();
    assert!(
        msg.contains("OpenAI batch embeddings request failed"),
        "{}",
        msg
    );
}

#[tokio::test]
async fn other_providers_batch_one_request_per_text_in_order() {
    let m = mock(vec![
        (200, r#"{"embedding":[1.0]}"#),
        (200, r#"{"embedding":[2.0]}"#),
    ]);
    let c = client(
        LLMProvider::Ollama,
        format!("{}/api/chat", m.base),
        Some("mx"),
    );
    let out = c.embed_batch(&["first", "second"]).await.unwrap();
    assert_eq!(out, vec![vec![1.0], vec![2.0]]);
    let prompts: Vec<Value> = m
        .requests()
        .iter()
        .map(|r| r.json()["prompt"].clone())
        .collect();
    assert_eq!(prompts, vec![json!("first"), json!("second")]);

    // The first failure stops the batch.
    let m = mock(vec![(200, r#"{"embedding":[1.0]}"#), (500, "boom")]);
    let c = client(LLMProvider::Ollama, format!("{}/api/chat", m.base), None);
    let err = c.embed_batch(&["a", "b", "c"]).await.unwrap_err();
    assert!(err.to_string().contains("Ollama embeddings error 500"));
    assert_eq!(m.requests().len(), 2);
}

#[test]
fn blocking_embedding_variants_work_outside_a_runtime() {
    let m = mock(vec![(200, r#"{"data":[{"embedding":[7.0,8.0]}]}"#)]);
    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", m.base),
        None,
    );
    assert_eq!(c.embed_blocking("x").unwrap(), vec![7.0, 8.0]);
    assert_eq!(
        c.embed_batch_blocking(&["x"]).unwrap(),
        vec![vec![7.0, 8.0]]
    );
    assert_eq!(m.requests().len(), 2);
    assert!(c.embed_batch_blocking(&[]).unwrap().is_empty());

    let c = client(
        LLMProvider::OpenAI,
        format!("{}/v1/chat/completions", dead_base()),
        None,
    );
    assert!(c.embed_blocking("x").is_err());
    assert!(c.embed_batch_blocking(&["x"]).is_err());
}

// ==================== small pieces ====================

#[test]
fn providers_parse_case_insensitively() {
    for (s, p) in [
        ("openai", LLMProvider::OpenAI),
        ("OpenAI", LLMProvider::OpenAI),
        ("ANTHROPIC", LLMProvider::Anthropic),
        ("ollama", LLMProvider::Ollama),
        ("Gemini", LLMProvider::Gemini),
    ] {
        assert_eq!(LLMProvider::from_str(s).unwrap(), p, "{s}");
    }
    let err = LLMProvider::from_str("mistral").unwrap_err();
    assert!(matches!(err, DbError::ExecutionError(_)));
    let msg = err.to_string();
    assert!(msg.contains("Unknown LLM provider: mistral"), "{}", msg);
    assert!(msg.contains("openai, anthropic, ollama, gemini"), "{}", msg);
}

#[test]
fn message_constructors_set_the_role() {
    let ms = [
        Message::system("s"),
        Message::user("u"),
        Message::assistant("a"),
    ];
    let pairs: Vec<(&str, &str)> = ms
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    assert_eq!(pairs, [("system", "s"), ("user", "u"), ("assistant", "a")]);
}

#[test]
fn the_verdict_cache_is_bounded_by_dropping_it() {
    let _g = VERDICT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let first = "http://bounded-cache-first.invalid";
    store_verdict(first, Ok(()));
    assert_eq!(cached_verdict(first), Some(Ok(())));
    for i in 0..VERDICT_CACHE_MAX {
        store_verdict(&format!("http://bounded-cache-{i}.invalid"), Ok(()));
    }
    // Reaching the bound cleared the map once, taking `first` with it; the
    // newest entry is still there.
    assert_eq!(cached_verdict(first), None);
    let last = format!("http://bounded-cache-{}.invalid", VERDICT_CACHE_MAX - 1);
    assert_eq!(cached_verdict(&last), Some(Ok(())));
    assert!(verdicts().lock().unwrap().len() <= VERDICT_CACHE_MAX);
}

#[test]
fn warming_a_url_leaves_its_verdict_cached() {
    let _g = VERDICT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let url = "http://127.0.0.1:7999";
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(warm_tenant_llm_url(url.to_string()));
    match cached_verdict(url) {
        Some(Err(e)) => assert!(!e.is_empty()),
        other => panic!("a loopback URL must be cached as refused, got {:?}", other),
    }
}

// ==================== constructors ====================

const LLM_VARS: &[&str] = &[
    "NL_DEFAULT_PROVIDER",
    "OPENAI_API_KEY",
    "OPENAI_MODEL",
    "OPENAI_EMBEDDING_MODEL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_MODEL",
    "OLLAMA_URL",
    "OLLAMA_MODEL",
    "OLLAMA_EMBEDDING_MODEL",
    "GEMINI_API_KEY",
    "GEMINI_MODEL",
    "GEMINI_EMBEDDING_MODEL",
    "SOLIDB_ALLOW_PRIVATE_LLM_URL",
];

/// Holds [`ENV_LOCK`] with every LLM variable cleared, and clears them again
/// when dropped.
struct CleanEnv<'a>(#[allow(dead_code)] std::sync::MutexGuard<'a, ()>);

impl CleanEnv<'_> {
    fn new() -> Self {
        let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for v in LLM_VARS {
            std::env::remove_var(v);
        }
        CleanEnv(g)
    }
}

impl Drop for CleanEnv<'_> {
    fn drop(&mut self) {
        for v in LLM_VARS {
            std::env::remove_var(v);
        }
    }
}

fn engine_with_env(
    system: &[(&str, Value)],
    tenant: &[(&str, Value)],
) -> (StorageEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("tenant".to_string()).unwrap();
    for (db_name, vars) in [("_system", system), ("tenant", tenant)] {
        if vars.is_empty() {
            continue;
        }
        let db = engine.get_database(db_name).unwrap();
        if db.system_collection("_env").is_err() {
            db.create_collection("_env".to_string(), None).unwrap();
        }
        let env = db.system_collection("_env").unwrap();
        for (k, v) in vars {
            env.insert(json!({"_key": k, "value": v})).unwrap();
        }
    }
    (engine, dir)
}

#[test]
fn from_storage_reads_the_tenant_env_then_system_env() {
    let _env = CleanEnv::new();
    let (engine, _dir) = engine_with_env(
        &[
            ("NL_DEFAULT_PROVIDER", json!("openai")),
            ("OPENAI_API_KEY", json!("system-key")),
            ("OPENAI_MODEL", json!("system-model")),
        ],
        &[
            ("OPENAI_MODEL", json!("tenant-model")),
            ("OPENAI_EMBEDDING_MODEL", json!("tenant-embed")),
        ],
    );
    let c = LLMClient::from_storage(&engine, "tenant", None, None).unwrap();
    assert_eq!(c.provider(), LLMProvider::OpenAI);
    assert_eq!(c.config.api_key, "system-key");
    assert_eq!(c.config.model, "tenant-model", "the tenant's value wins");
    assert_eq!(c.config.embedding_model.as_deref(), Some("tenant-embed"));
    assert_eq!(
        c.config.api_url,
        "https://api.openai.com/v1/chat/completions"
    );

    // An explicit embedding model beats the env one.
    let c = LLMClient::from_storage(&engine, "tenant", None, Some("explicit".into())).unwrap();
    assert_eq!(c.config.embedding_model.as_deref(), Some("explicit"));

    // From `_system` itself only `_system/_env` is read.
    let c = LLMClient::from_storage(&engine, "_system", None, None).unwrap();
    assert_eq!(c.config.model, "system-model");
    assert_eq!(c.config.embedding_model, None);

    // A database that does not exist still falls through to `_system`.
    let c = LLMClient::from_storage(&engine, "nowhere", None, None).unwrap();
    assert_eq!(c.config.api_key, "system-key");
}

#[test]
fn from_storage_defaults_and_missing_keys_per_provider() {
    let _env = CleanEnv::new();
    let (engine, _dir) = engine_with_env(&[], &[("GEMINI_API_KEY", json!(7))]);

    // No provider anywhere: Anthropic, which needs a key.
    let err = LLMClient::from_storage(&engine, "tenant", None, None)
        .err()
        .unwrap();
    assert_eq!(
        err.to_string(),
        DbError::ExecutionError("ANTHROPIC_API_KEY not found in _env collection".into())
            .to_string()
    );
    for (p, want) in [
        ("openai", "OPENAI_API_KEY not found"),
        // A non-string value is ignored, so the key is still missing.
        ("gemini", "GEMINI_API_KEY not found"),
    ] {
        let msg = LLMClient::from_storage(&engine, "tenant", Some(p), None)
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains(want), "{p}: {msg}");
    }
    let msg = LLMClient::from_storage(&engine, "tenant", Some("bard"), None)
        .err()
        .unwrap()
        .to_string();
    assert!(msg.contains("Unknown LLM provider: bard"), "{}", msg);

    // Ollama needs nothing: the server's own default URL is not validated.
    let c = LLMClient::from_storage(&engine, "tenant", Some("ollama"), None).unwrap();
    assert_eq!(c.config.api_url, "http://localhost:11434/api/chat");
    assert_eq!(c.config.model, "llama3");
    assert!(c.config.api_key.is_empty());

    // The OS environment is the last fallback.
    std::env::set_var("ANTHROPIC_API_KEY", "os-key");
    let c = LLMClient::from_storage(&engine, "tenant", None, None).unwrap();
    assert_eq!(c.provider(), LLMProvider::Anthropic);
    assert_eq!(c.config.api_key, "os-key");
    assert_eq!(c.config.model, "claude-sonnet-4-20250514");
    assert_eq!(c.config.api_url, "https://api.anthropic.com/v1/messages");
    assert_eq!(c.config.embedding_model, None);
}

#[test]
fn from_storage_builds_anthropic_and_gemini_from_env_records() {
    let _env = CleanEnv::new();
    let (engine, _dir) = engine_with_env(
        &[],
        &[
            ("ANTHROPIC_API_KEY", json!("ak")),
            ("ANTHROPIC_MODEL", json!("claude-x")),
            ("GEMINI_API_KEY", json!("gk")),
            ("GEMINI_MODEL", json!("gemini-x")),
            ("GEMINI_EMBEDDING_MODEL", json!("gemini-embed")),
        ],
    );
    let c = LLMClient::from_storage(&engine, "tenant", Some("anthropic"), None).unwrap();
    assert_eq!(
        (c.config.api_key.as_str(), c.config.model.as_str()),
        ("ak", "claude-x")
    );
    let c = LLMClient::from_storage(&engine, "tenant", Some("gemini"), None).unwrap();
    assert_eq!(c.provider(), LLMProvider::Gemini);
    assert_eq!(c.config.api_key, "gk");
    assert_eq!(c.config.model, "gemini-x");
    assert_eq!(c.config.embedding_model.as_deref(), Some("gemini-embed"));
    assert_eq!(
        c.config.api_url,
        "https://generativelanguage.googleapis.com/v1beta/models"
    );
}

/// SEC-177 end to end: a tenant's `OLLAMA_URL` pointing at a private address
/// is refused unless the operator opted in; once opted in, the client talks
/// to it.
#[test]
fn from_storage_validates_a_tenant_ollama_url() {
    let _env = CleanEnv::new();
    let m = mock(vec![(
        200,
        r#"{"message":{"content":"from tenant ollama"}}"#,
    )]);
    let (engine, _dir) = engine_with_env(
        &[],
        &[
            ("OLLAMA_URL", json!(format!("  {}/  ", m.base))),
            ("OLLAMA_MODEL", json!("  qwen  ")),
            ("OLLAMA_EMBEDDING_MODEL", json!("ollama-embed")),
        ],
    );
    let err = LLMClient::from_storage(&engine, "tenant", Some("ollama"), None)
        .err()
        .unwrap();
    assert!(matches!(err, DbError::BadRequest(_)), "{:?}", err);
    assert!(
        err.to_string().contains("OLLAMA_URL rejected (SSRF)"),
        "{}",
        err
    );

    std::env::set_var("SOLIDB_ALLOW_PRIVATE_LLM_URL", "TRUE");
    let c = LLMClient::from_storage(&engine, "tenant", Some("ollama"), None).unwrap();
    assert_eq!(c.config.api_url, format!("{}/api/chat", m.base));
    assert_eq!(c.config.model, "qwen", "the model name is trimmed");
    assert_eq!(c.config.embedding_model.as_deref(), Some("ollama-embed"));
    assert_eq!(
        c.chat_blocking(vec![Message::user("hi")]).unwrap(),
        "from tenant ollama"
    );
    assert_eq!(m.requests()[0].json()["model"], "qwen");
}

#[test]
fn from_env_reads_the_process_environment_only() {
    let _env = CleanEnv::new();

    // Embeddings default to OpenAI, which needs a key.
    let msg = LLMClient::from_env(None, None).err().unwrap().to_string();
    assert!(
        msg.contains("OPENAI_API_KEY not found in environment"),
        "{}",
        msg
    );
    let msg = LLMClient::from_env(Some("gemini"), None)
        .err()
        .unwrap()
        .to_string();
    assert!(
        msg.contains("GEMINI_API_KEY not found in environment"),
        "{}",
        msg
    );
    let msg = LLMClient::from_env(Some("anthropic"), None)
        .err()
        .unwrap()
        .to_string();
    assert!(
        msg.contains("Anthropic embeddings not supported"),
        "{}",
        msg
    );
    assert!(LLMClient::from_env(Some("nope"), None).is_err());

    std::env::set_var("OPENAI_API_KEY", "ok");
    let c = LLMClient::from_env(None, None).unwrap();
    assert_eq!(c.provider(), LLMProvider::OpenAI);
    assert_eq!(c.config.api_key, "ok");
    assert_eq!(c.config.model, "gpt-4o");
    assert_eq!(
        c.config.embedding_model.as_deref(),
        Some("text-embedding-3-small")
    );
    std::env::set_var("OPENAI_EMBEDDING_MODEL", "env-embed");
    std::env::set_var("OPENAI_MODEL", "env-chat");
    let c = LLMClient::from_env(Some("openai"), None).unwrap();
    assert_eq!(c.config.embedding_model.as_deref(), Some("env-embed"));
    assert_eq!(c.config.model, "env-chat");
    let c = LLMClient::from_env(Some("openai"), Some("arg-embed".into())).unwrap();
    assert_eq!(c.config.embedding_model.as_deref(), Some("arg-embed"));

    // NL_DEFAULT_PROVIDER picks the provider when none is passed.
    std::env::set_var("NL_DEFAULT_PROVIDER", "ollama");
    std::env::set_var("OLLAMA_URL", " gpu-box:11434/ ");
    let c = LLMClient::from_env(None, None).unwrap();
    assert_eq!(c.provider(), LLMProvider::Ollama);
    assert_eq!(c.config.api_url, "http://gpu-box:11434/api/chat");
    assert_eq!(c.config.model, "llama3");
    assert_eq!(
        c.config.embedding_model.as_deref(),
        Some("nomic-embed-text")
    );
    assert!(c.config.api_key.is_empty());
    std::env::set_var("OLLAMA_URL", "https://ollama.example/");
    std::env::set_var("OLLAMA_MODEL", "phi");
    std::env::set_var("OLLAMA_EMBEDDING_MODEL", "mxbai");
    let c = LLMClient::from_env(Some("ollama"), None).unwrap();
    assert_eq!(c.config.api_url, "https://ollama.example/api/chat");
    assert_eq!(c.config.model, "phi");
    assert_eq!(c.config.embedding_model.as_deref(), Some("mxbai"));
    std::env::remove_var("OLLAMA_URL");
    let c = LLMClient::from_env(Some("ollama"), Some("given".into())).unwrap();
    assert_eq!(c.config.api_url, "http://localhost:11434/api/chat");
    assert_eq!(c.config.embedding_model.as_deref(), Some("given"));

    std::env::set_var("GEMINI_API_KEY", "g");
    let c = LLMClient::from_env(Some("gemini"), None).unwrap();
    assert_eq!(c.config.api_key, "g");
    assert_eq!(c.config.model, "gemini-1.5-pro");
    assert_eq!(
        c.config.embedding_model.as_deref(),
        Some("text-embedding-004")
    );
    std::env::set_var("GEMINI_MODEL", "gemini-2");
    std::env::set_var("GEMINI_EMBEDDING_MODEL", "g-embed");
    let c = LLMClient::from_env(Some("gemini"), None).unwrap();
    assert_eq!(c.config.model, "gemini-2");
    assert_eq!(c.config.embedding_model.as_deref(), Some("g-embed"));
}
