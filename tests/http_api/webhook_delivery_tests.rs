//! Webhook triggers are delivered at least once (card #1186): a target that
//! answers 500, or does not answer, is tried again until it takes the
//! delivery or the job runs out of attempts; every attempt carries the same
//! delivery id and a signature the receiver can check.

use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use solidb::queue::{Job, JobStatus, QueueWorker};
use solidb::scripting::ScriptStats;
use solidb::storage::StorageEngine;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SECRET: &str = "s3cret-for-the-test";

/// A receiver that answers each request with the next status of `answers`
/// (the last one repeated), and records the delivery id, the signature and
/// the body of every request.
async fn receiver(answers: Vec<u16>) -> (String, Arc<Mutex<Vec<(String, String, Vec<u8>)>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut n = 0usize;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 65536];
            let mut len = 0;
            // Read the head, then the body by its length.
            let (head_end, content_length) = loop {
                let r = sock.read(&mut buf[len..]).await.unwrap_or(0);
                if r == 0 {
                    break (len, 0);
                }
                len += r;
                if let Some(p) = buf[..len].windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    break (p + 4, cl);
                }
            };
            while len < head_end + content_length {
                let r = sock.read(&mut buf[len..]).await.unwrap_or(0);
                if r == 0 {
                    break;
                }
                len += r;
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let header = |name: &str| {
                head.lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case(name)
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default()
            };
            log.lock().unwrap().push((
                header("X-Webhook-Delivery"),
                header("X-Webhook-Signature"),
                buf[head_end..len].to_vec(),
            ));
            let status = answers[n.min(answers.len() - 1)];
            n += 1;
            let reply =
                format!("HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    (url, seen)
}

fn job(url: &str, max_retries: i32) -> Job {
    Job {
        id: "hook-1".to_string(),
        revision: None,
        queue: "default".to_string(),
        priority: 0,
        script_path: String::new(),
        webhook_url: Some(url.to_string()),
        webhook_secret: Some(SECRET.to_string()),
        webhook_headers: None,
        params: json!({"event": "insert", "key": "k1", "doc": {"n": 1, "s": "été"}}),
        status: JobStatus::Pending,
        retry_count: 0,
        max_retries,
        last_error: None,
        cron_job_id: None,
        run_at: 0,
        created_at: 0,
        started_at: None,
        completed_at: None,
    }
}

/// Run the job until it is no longer pending: each failed attempt is
/// rescheduled with a backoff of seconds, which the test skips by moving
/// `run_at` back. Returns the job as it ends.
async fn run_until_settled(storage: &Arc<StorageEngine>, worker: &QueueWorker) -> Job {
    let jobs = storage
        .get_database("app")
        .unwrap()
        .get_collection("_jobs")
        .unwrap();
    for _ in 0..40 {
        worker.check_jobs().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let doc = jobs.get("hook-1").unwrap().to_value();
        let job: Job = serde_json::from_value(doc).unwrap();
        match job.status {
            JobStatus::Pending => {
                jobs.update("hook-1", json!({"run_at": 0})).unwrap();
            }
            JobStatus::Running => {}
            _ => return job,
        }
    }
    panic!("the job never settled");
}

fn setup() -> (Arc<StorageEngine>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    storage.create_database("app".to_string()).unwrap();
    let db = storage.get_database("app").unwrap();
    db.create_collection("_jobs".to_string(), None).unwrap();
    (storage, tmp)
}

fn signature_of(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_is_tried_again_until_the_target_takes_it() {
    // The receiver is on loopback, which deliveries refuse by default.
    std::env::set_var("SOLIDB_ALLOW_WEBHOOK_LOOPBACK", "1");
    let (storage, _tmp) = setup();
    let (url, seen) = receiver(vec![500, 503, 200]).await;
    let jobs = storage
        .get_database("app")
        .unwrap()
        .get_collection("_jobs")
        .unwrap();
    jobs.insert(serde_json::to_value(job(&url, 5)).unwrap())
        .unwrap();
    let worker = QueueWorker::new(storage.clone(), Arc::new(ScriptStats::default()));

    let done = run_until_settled(&storage, &worker).await;
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.last_error);
    assert_eq!(done.retry_count, 2);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "attempts the receiver saw");
    for (delivery, signature, body) in &seen {
        assert_eq!(delivery, "hook-1", "the same delivery id on every attempt");
        assert_eq!(
            signature,
            &signature_of(body),
            "the signature of the body sent"
        );
        let sent: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(sent["doc"]["s"], json!("été"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_that_keeps_failing_ends_failed_after_its_attempts() {
    std::env::set_var("SOLIDB_ALLOW_WEBHOOK_LOOPBACK", "1");
    let (storage, _tmp) = setup();
    let (url, seen) = receiver(vec![500]).await;
    let jobs = storage
        .get_database("app")
        .unwrap()
        .get_collection("_jobs")
        .unwrap();
    jobs.insert(serde_json::to_value(job(&url, 3)).unwrap())
        .unwrap();
    let worker = QueueWorker::new(storage.clone(), Arc::new(ScriptStats::default()));

    let done = run_until_settled(&storage, &worker).await;
    assert_eq!(done.status, JobStatus::Failed);
    assert_eq!(done.retry_count, 3);
    assert!(done.last_error.unwrap_or_default().contains("500"));
    assert_eq!(
        seen.lock().unwrap().len(),
        3,
        "one request per attempt, no more"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_does_not_answer_is_tried_again() {
    std::env::set_var("SOLIDB_ALLOW_WEBHOOK_LOOPBACK", "1");
    let (storage, _tmp) = setup();
    // A port nothing listens on: the transport fails.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/hook");
    let jobs = storage
        .get_database("app")
        .unwrap()
        .get_collection("_jobs")
        .unwrap();
    jobs.insert(serde_json::to_value(job(&url, 2)).unwrap())
        .unwrap();
    let worker = QueueWorker::new(storage.clone(), Arc::new(ScriptStats::default()));

    let done = run_until_settled(&storage, &worker).await;
    assert_eq!(done.status, JobStatus::Failed);
    assert_eq!(done.retry_count, 2);
}
