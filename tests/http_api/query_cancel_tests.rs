//! A query whose client goes away stops (card #1189).

use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

/// The tests of this file measure the process's CPU, or load it for
/// seconds: one at a time, and with no `cov_harness::App` test running
/// (those load the process too).
fn alone() -> crate::cov_harness::Quiet {
    crate::cov_harness::quiet()
}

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
///
/// The measure is the CPU of the whole process, so it runs in a process of
/// its own: this test binary run again on the test below alone. In the
/// harness's process, tests running beside it made it fail (1.84 s of CPU
/// "after the client left", on CI).
#[test]
fn a_read_stops_when_its_client_goes_away() {
    let _alone = alone();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "query_cancel_tests::a_read_stops_when_its_client_goes_away_alone",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the test did not run:\n{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run alone, in its own process, by a_read_stops_when_its_client_goes_away"]
async fn a_read_stops_when_its_client_goes_away_alone() {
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
    let _alone = alone();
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

/// One request over a fresh connection: the status and the body.
fn call(addr: std::net::SocketAddr, method: &str, path: &str, token: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut stream, &mut answer).unwrap();
    let status = answer[9..12].parse().unwrap();
    let body = answer
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_string();
    (status, body)
}

/// A running read is listed, and a kill stops it: its request answers with
/// the cancellation within a second. A write cannot be killed (card #1228).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_read_is_listed_and_killed() {
    let _alone = alone();
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    // A database of its own: the registry is the process's, and the other
    // tests run queries on _system.
    engine.create_database("killing".to_string()).unwrap();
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
    let reader = crate::common::seed_user_token(&engine, "reader", &["viewer"]);
    let editor = crate::common::seed_user_token(&engine, "editor", &["editor"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service()).await;
    });

    let body =
        r#"{"query":"FOR i IN 1..4000000 FILTER LENGTH(SHA256(TO_STRING(i))) == 1 RETURN i"}"#;
    let request = format!(
        "POST /_api/database/killing/cursor HTTP/1.1\r\nHost: {addr}\r\n\
         Authorization: Bearer {reader}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let client = std::thread::spawn(move || {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        std::io::Read::read_to_string(&mut stream, &mut answer).unwrap();
        (answer, std::time::Instant::now())
    });

    let listed = tokio::task::spawn_blocking({
        let reader = reader.clone();
        move || {
            for _ in 0..250 {
                let (status, body) =
                    call(addr, "GET", "/_api/database/killing/query/current", &reader);
                assert_eq!(status, 200, "{body}");
                let found: serde_json::Value = serde_json::from_str(&body).unwrap();
                if let Some(first) = found["result"].as_array().and_then(|r| r.first()) {
                    return first.clone();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the query was never listed");
        }
    })
    .await
    .unwrap();
    assert_eq!(listed["user"], "reader");
    assert_eq!(listed["via"], "http");
    assert!(listed["query"]
        .as_str()
        .unwrap()
        .starts_with("FOR i IN 1..4000000"));
    let id = listed["id"].as_str().unwrap().to_string();

    let (status, body, killed_at) = tokio::task::spawn_blocking(move || {
        // A reader may list, not kill.
        let (status, _) = call(
            addr,
            "DELETE",
            &format!("/_api/database/killing/query/{id}"),
            &reader,
        );
        assert_eq!(status, 403);
        let (status, body) = call(
            addr,
            "DELETE",
            &format!("/_api/database/killing/query/{id}"),
            &editor,
        );
        let killed_at = std::time::Instant::now();
        // Unknown and malformed ids.
        assert_eq!(
            call(
                addr,
                "DELETE",
                "/_api/database/killing/query/999999999",
                &editor
            )
            .0,
            404
        );
        assert_eq!(
            call(addr, "DELETE", "/_api/database/killing/query/abc", &editor).0,
            400
        );
        (status, body, killed_at)
    })
    .await
    .unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""killed":true"#), "{body}");

    let (answer, answered_at) = client.join().unwrap();
    assert!(answer.contains("cancelled"), "{answer}");
    assert!(
        answered_at.saturating_duration_since(killed_at) < Duration::from_millis(1000),
        "answered {:?} after the kill",
        answered_at.saturating_duration_since(killed_at)
    );
}

/// Every long stage stops soon once its flag is raised, not only FILTER and
/// LET: the RETURN projection, a SORT key, a nested FOR, a COLLECT, a
/// subquery (card #1228).
#[test]
fn every_long_stage_stops_soon_once_cancelled() {
    let _alone = alone();
    use solidb::sdbql::executor::QueryExecutor;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let heavy = "LENGTH(SHA256(TO_STRING(i)))";
    let queries = [
        format!("FOR i IN 1..4000000 RETURN {heavy}"),
        "FOR i IN 1..3000000 SORT SHA256(TO_STRING(i)) LIMIT 1 RETURN i".to_string(),
        "FOR i IN 1..2000 FOR j IN 1..2000 RETURN LENGTH(SHA256(TO_STRING(i * j)))".to_string(),
        format!("FOR i IN 1..4000000 COLLECT k = {heavy} % 7 WITH COUNT INTO n RETURN [k, n]"),
        format!("FOR i IN 1..4000000 COLLECT AGGREGATE s = SUM({heavy}) RETURN s"),
        format!("RETURN LENGTH(FOR i IN 1..4000000 RETURN {heavy})"),
        format!("FOR i IN 1..4000000 LET x = {heavy} FILTER x > 0 LIMIT 3999990, 1 RETURN x"),
    ];
    let mut slow = Vec::new();
    for q in &queries {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let raise = flag.clone();
        let raiser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            raise.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let query = solidb::sdbql::parser::parse(q).unwrap();
        let started = std::time::Instant::now();
        let result = QueryExecutor::with_database(&engine, "_system".to_string())
            .with_cancel(flag)
            .execute(&query);
        let took = started.elapsed();
        raiser.join().unwrap();
        if result.is_ok() || took > Duration::from_millis(900) {
            slow.push(format!(
                "{q}: {took:?}, {}",
                if result.is_ok() {
                    "finished"
                } else {
                    "stopped"
                }
            ));
        }
    }
    assert!(slow.is_empty(), "stages that ran on:\n{}", slow.join("\n"));
}
