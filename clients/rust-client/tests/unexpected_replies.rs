//! What the client makes of answers a healthy server does not give: another
//! kind of response than the one asked for, a commit whose outcome is
//! unknown, a cursor that does not advance. A caller must get an error that
//! says so, never an empty result or a commit taken for granted.

use serde_json::{json, Value};
use solidb_client::protocol::{decode_message, encode_response, Command, DRIVER_MAGIC};
use solidb_client::{
    DriverError, HttpClient, Response, SoliDBClient, SoliDBClientBuilder, TransactionStep,
};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A driver server for one connection, answering with `replies` in order,
/// and the commands it received.
async fn driver(replies: Vec<Response>) -> (String, Arc<Mutex<Vec<Command>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut magic = [0u8; 14];
        stream.read_exact(&mut magic).await.unwrap();
        assert_eq!(&magic[..], DRIVER_MAGIC);
        for reply in replies {
            let mut len = [0u8; 4];
            stream.read_exact(&mut len).await.unwrap();
            let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
            stream.read_exact(&mut payload).await.unwrap();
            log.lock().unwrap().push(decode_message(&payload).unwrap());
            let frame = encode_response(&reply).unwrap();
            stream.write_all(&frame).await.unwrap();
        }
        // Hold the connection open until the client is done with it.
        let _ = stream.read_to_end(&mut Vec::new()).await;
    });
    (addr, seen)
}

async fn client(replies: Vec<Response>) -> SoliDBClient {
    let (addr, _) = driver(replies).await;
    SoliDBClient::connect_with_pool(&addr, 1).await.unwrap()
}

fn refused() -> Response {
    Response::error(DriverError::ServerError("refused".into()))
}

fn batch() -> Response {
    Response::Batch { responses: vec![] }
}

/// An HTTP server answering request `n` with `replies[n]` (status, body),
/// and what it was sent: `METHOD path`, and the transaction header if any.
async fn http(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (status, body) in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http(&mut stream).await;
            log.lock().unwrap().push(request);
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (url, seen)
}

async fn read_http(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let end = loop {
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
    };
    let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (k, v) = l.split_once(": ")?;
            k.eq_ignore_ascii_case(name).then(|| v.to_string())
        })
    };
    let length: usize = header("content-length").map_or(0, |v| v.parse().unwrap());
    while bytes.len() < end + length {
        assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
    }
    let line = head.split(" HTTP/").next().unwrap().to_string();
    match header("x-transaction-id") {
        Some(tx) => format!("{line} tx={tx}"),
        None => line,
    }
}

async fn http_client(replies: Vec<(u16, Value)>) -> (HttpClient, Arc<Mutex<Vec<String>>>) {
    let replies = replies
        .into_iter()
        .map(|(status, body)| (status, body.to_string()))
        .collect();
    let (url, seen) = http(replies).await;
    (HttpClient::new(&url).with_database("db"), seen)
}

#[track_caller]
fn fails<T: std::fmt::Debug>(result: Result<T, DriverError>, with: &str) {
    let error = result.expect_err("an error").to_string();
    assert!(error.contains(with), "{error:?} does not say {with:?}");
}

#[tokio::test]
async fn a_ping_needs_a_pong() {
    let mut c = client(vec![refused(), Response::ok_empty(), Response::pong()]).await;
    fails(c.ping().await, "refused");
    fails(c.ping().await, "Expected pong");
    assert!(c.ping().await.unwrap() > 0);
}

#[tokio::test]
async fn an_authentication_needs_an_ok() {
    let mut c = client(vec![refused(), Response::pong(), Response::ok_empty()]).await;
    fails(c.auth("db", "u", "p").await, "refused");
    fails(c.auth("db", "u", "p").await, "Unexpected response");
    c.auth("db", "u", "p").await.unwrap();
}

#[tokio::test]
async fn an_api_key_is_sent_alone() {
    let (addr, seen) = driver(vec![Response::ok_empty()]).await;
    SoliDBClientBuilder::new(&addr)
        .use_tcp()
        .pool_size(1)
        .auth_with_api_key("db", "the-key")
        .build_with_transport()
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    let [Command::Auth {
        username,
        password,
        api_key,
        ..
    }] = &seen[..]
    else {
        panic!("one Auth command, not {seen:?}");
    };
    assert_eq!((username.as_str(), password.as_str()), ("", ""));
    assert_eq!(api_key.as_deref(), Some("the-key"));
}

#[tokio::test]
async fn a_transaction_that_did_not_begin_is_not_open() {
    let mut c = client(vec![refused(), Response::ok_empty(), Response::pong()]).await;
    fails(c.begin_transaction("db", None).await, "refused");
    fails(
        c.begin_transaction("db", None).await,
        "Expected transaction ID",
    );
    fails(
        c.begin_transaction("db", None).await,
        "Unexpected response type",
    );
    assert!(!c.in_transaction());
    fails(c.commit().await, "No active transaction");
    fails(c.rollback().await, "No active transaction");
}

#[tokio::test]
async fn a_commit_needs_an_ok_and_closes_the_transaction_anyway() {
    let mut c = client(vec![
        Response::ok_tx("t1".into()),
        refused(),
        Response::ok_tx("t2".into()),
        batch(),
        Response::ok_tx("t3".into()),
        Response::ok_empty(),
    ])
    .await;
    assert_eq!(c.begin_transaction("db", None).await.unwrap(), "t1");
    assert_eq!(c.transaction_id(), Some("t1"));
    fails(c.begin_transaction("db", None).await, "already open");
    fails(c.commit().await, "refused");
    assert!(!c.in_transaction());

    c.begin_transaction("db", None).await.unwrap();
    fails(c.commit().await, "unexpected commit response");
    assert!(!c.in_transaction());

    c.begin_transaction("db", None).await.unwrap();
    c.commit().await.unwrap();
}

#[tokio::test]
async fn a_one_request_transaction_says_how_it_ended() {
    let steps = || vec![TransactionStep::query("db", "RETURN 1", None)];
    let mut c = client(vec![batch(), Response::ok(json!({"done": 1})), refused()]).await;
    fails(c.run_transaction("db", steps()).await, "Expected data");
    fails(c.run_transaction("db", steps()).await, "unexpected answer");
    fails(c.run_transaction("db", steps()).await, "refused");
}

#[tokio::test]
async fn a_login_needs_a_token() {
    let (url, _) = http(vec![
        (401, "{}".into()),
        (200, "{}".into()),
        (200, "not json".into()),
        (200, r#"{"token": "t"}"#.into()),
    ])
    .await;
    let mut c = HttpClient::new(&url);
    fails(c.login("db", "u", "p").await, "Invalid credentials");
    fails(c.login("db", "u", "p").await, "No token");
    fails(c.login("db", "u", "p").await, "parse login response");
    // None of the failures left a database behind.
    fails(c.query("RETURN 1", None).await, "No database specified");
    c.login("db", "u", "p").await.unwrap();
}

#[tokio::test]
async fn an_answer_that_is_not_json_is_an_error() {
    let (url, _) = http(vec![(200, String::new()), (200, "<html>".into())]).await;
    let c = HttpClient::new(&url);
    fails(c.cluster_status().await, "Empty response");
    fails(c.cluster_info().await, "Failed to parse response");
}

#[tokio::test]
async fn a_cursor_that_cannot_go_on_is_an_error_and_is_closed() {
    let page = |rows: Value, id: &str| json!({"result": rows, "has_more": true, "id": id});

    // Two pages, then the end.
    let (c, seen) = http_client(vec![
        (200, page(json!([1, 2]), "c1")),
        (200, json!({"result": [3], "has_more": false})),
    ])
    .await;
    assert_eq!(c.query("q", None).await.unwrap(), [1, 2, 3]);
    assert_eq!(
        *seen.lock().unwrap(),
        ["POST /_api/database/db/cursor", "PUT /_api/cursor/c1"]
    );

    // No rows, and more to come: asking again could go on for ever.
    let (c, seen) = http_client(vec![(200, page(json!([]), "c2")), (200, json!({}))]).await;
    fails(c.query("q", None).await, "no progress");
    assert_eq!(seen.lock().unwrap()[1], "DELETE /_api/cursor/c2");

    // The second page fails: not the first page alone, taken for the whole.
    let (c, seen) = http_client(vec![
        (200, page(json!([1]), "c3")),
        (500, json!({"error": "lost"})),
        (200, json!({})),
    ])
    .await;
    fails(c.query("q", None).await, "lost");
    assert_eq!(seen.lock().unwrap()[2], "DELETE /_api/cursor/c3");

    let (c, _) = http_client(vec![(200, page(json!([1]), "")), (200, json!({}))]).await;
    fails(c.query("q", None).await, "Missing cursor id");
    fails(c.query("q", None).await, "Missing query result");
}

#[tokio::test]
async fn an_http_commit_says_whether_its_outcome_is_known() {
    let id = |id: &str| (200, json!({ "id": id }));
    let (c, seen) = http_client(vec![
        id("t1"),
        (409, json!({"commitOutcome": "rejected"})),
        id("t2"),
        (503, json!({})),
        id("t3"),
        (200, json!({"status": "?"})),
        id("t4"),
        (200, json!({"result": [], "has_more": false})),
        (200, json!({"status": "committed"})),
    ])
    .await;
    for (tx, outcome) in [
        ("t1", "COMMIT_REJECTED"),
        ("t2", "COMMIT_UNKNOWN"),
        ("t3", "COMMIT_UNKNOWN"),
    ] {
        c.begin_transaction(None).await.unwrap();
        fails(c.commit_transaction(tx).await, outcome);
    }
    // Each failed commit released the client: another transaction begins,
    // and the queries are sent in that one.
    c.begin_transaction(Some("serializable")).await.unwrap();
    c.query("q", None).await.unwrap();
    c.commit_transaction("t4").await.unwrap();
    assert_eq!(
        seen.lock().unwrap()[7],
        "POST /_api/database/db/cursor tx=t4"
    );
}

#[tokio::test]
async fn an_http_transaction_belongs_to_one_client_and_database() {
    let (mut c, seen) = http_client(vec![(200, json!({})), (200, json!({"id": "t1"}))]).await;
    fails(c.begin_transaction(None).await, "No transaction id");
    c.begin_transaction(None).await.unwrap();
    fails(c.begin_transaction(None).await, "already active");
    fails(c.commit_transaction("other").await, "mismatch");
    fails(c.rollback_transaction("other").await, "mismatch");
    c.set_database("elsewhere");
    fails(c.query("q", None).await, "another database");
    fails(c.commit_transaction("t1").await, "mismatch");
    // None of the refusals reached the server.
    assert_eq!(seen.lock().unwrap().len(), 2);
}
