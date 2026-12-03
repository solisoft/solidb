//! A query whose client goes away stops (card #1189).

use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

/// CPU time used by this process so far (user + system), from /proc.
fn cpu() -> Duration {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // Fields after the command name, which is in parentheses.
    let rest = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or("");
    let fields: Vec<u64> = rest
        .split_whitespace()
        .map(|f| f.parse().unwrap_or(0))
        .collect();
    // utime and stime are fields 14 and 15 of the line, 12 and 13 here.
    let ticks = fields.get(11).copied().unwrap_or(0) + fields.get(12).copied().unwrap_or(0);
    Duration::from_millis(ticks * 10)
}

/// A read whose HTTP client disconnects stops at its next check, instead
/// of running for nobody until its 30 s timeout: the process is idle again
/// within a second of the disconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_stops_when_its_client_goes_away() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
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
    let token = crate::common::seed_user_token(&engine, "reader", &["viewer"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service()).await;
    });

    // Four million hashes, none kept: a read of several seconds under
    // every bound (ranges stop at 10 million, rows at 5 million).
    let body =
        r#"{"query":"FOR i IN 1..4000000 FILTER LENGTH(SHA256(TO_STRING(i))) == 1 RETURN i"}"#;
    let request = format!(
        "POST /_api/database/_system/cursor HTTP/1.1\r\nHost: {addr}\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let start = cpu();
    let client = std::thread::spawn(move || {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        let mut answer = Vec::new();
        let mut chunk = [0u8; 4096];
        // An answer within the wait means the query did not run long.
        while let Ok(n) = std::io::Read::read(&mut stream, &mut chunk) {
            if n == 0 {
                break;
            }
            answer.extend_from_slice(&chunk[..n]);
            if answer.windows(4).any(|w| w == b"\r\n\r\n") && answer.ends_with(b"}") {
                break;
            }
        }
        if !answer.is_empty() {
            panic!(
                "answered within 0.8 s: {}",
                String::from_utf8_lossy(&answer)
            );
        }
        stream
    });
    let stream = client.join().unwrap();
    // The control: while its client waits, the query is running.
    let busy = cpu().saturating_sub(start);
    assert!(
        busy >= Duration::from_millis(300),
        "only {busy:?} of CPU in the 0.8 s the client waited: the query is not a long one"
    );
    // The client gives up.
    drop(stream);
    // Give the server a moment to notice, then measure a quiet window.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = cpu();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let used = cpu().saturating_sub(before);
    assert!(
        used < Duration::from_millis(500),
        "{used:?} of CPU in 1.5 s after the client left: the query is still running"
    );
}

/// The executor itself stops soon once its flag is raised, in the middle
/// of a long filter.
#[test]
fn an_executor_stops_soon_once_cancelled() {
    use solidb::sdbql::executor::QueryExecutor;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raise = flag.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        raise.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let query = solidb::sdbql::parser::parse(
        "FOR i IN 1..4000000 FILTER LENGTH(SHA256(TO_STRING(i))) == 1 RETURN i",
    )
    .unwrap();
    let started = std::time::Instant::now();
    let result = QueryExecutor::with_database(&engine, "_system".to_string())
        .with_cancel(flag)
        .execute(&query);
    let took = started.elapsed();
    assert!(result.is_err(), "the query was not stopped");
    assert!(took < Duration::from_millis(800), "stopped after {took:?}");
}
