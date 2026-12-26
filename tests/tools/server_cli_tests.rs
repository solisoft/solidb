//! The `solidb` server binary's own options: storage tuning, the checks it
//! makes before starting, `--migrate-only`, and daemon mode with its PID
//! file. Each server is stopped with SIGTERM so it exits on its own (and
//! writes its coverage profile).

use crate::support::{free_port, run, text, PASSWORD};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_solidb");

fn base_args(dir: &Path, port: u16) -> Vec<String> {
    vec![
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "--data-dir".into(),
        dir.display().to_string(),
        "--dev".into(),
        "--no-lua".into(),
    ]
}

fn spawn(dir: &Path, port: u16, extra: &[&str]) -> Child {
    Command::new(BIN)
        .args(base_args(dir, port))
        .args(extra)
        .env("SOLIDB_ADMIN_PASSWORD", PASSWORD)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the server starts")
}

/// A server killed when the test that started it fails: left running, it
/// keeps the port, and the build host's lock it inherited.
struct Killed(Option<Child>);

impl Killed {
    fn stop(mut self) -> std::process::ExitStatus {
        stop(self.0.take().expect("stopped once"))
    }
}

impl Drop for Killed {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Whether `/_api/health` answers 200 within `secs`.
fn healthy(port: u16, secs: u64) -> bool {
    let client = reqwest::blocking::Client::new();
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(secs) {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/_api/health"))
            .send()
        {
            if r.status().as_u16() == 200 {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn sigterm(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Wait for `pid` to be gone, up to `secs`.
fn gone(pid: i32, secs: u64) -> bool {
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(secs) {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// SIGTERM, and the exit status once the server has shut down.
fn stop(mut child: Child) -> std::process::ExitStatus {
    sigterm(child.id() as i32);
    let began = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the server did not stop on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_server_starts_with_every_storage_tuning_option() {
    let dir = TempDir::new().unwrap();
    let port = free_port();
    let child = spawn(
        dir.path(),
        port,
        &[
            "--block-cache",
            "64MB",
            "--memtable-budget",
            "32MB",
            "--write-buffer-size",
            "8MB",
            "--max-open-files",
            "512",
            "--bounded-index-cache",
            "--max-background-jobs",
            "2",
            "--max-total-wal-size",
            "64MB",
        ],
    );
    assert!(healthy(port, 60), "the tuned server did not answer");
    assert!(stop(child).success(), "a SIGTERM is a clean shutdown");
}

#[test]
fn the_server_refuses_what_it_cannot_start_with() {
    let dir = TempDir::new().unwrap();
    let port = free_port();
    let args = base_args(dir.path(), port);
    let refused = |extra: &[&str], fragment: &str| {
        let mut all: Vec<&str> = args.iter().map(String::as_str).collect();
        all.extend_from_slice(extra);
        let out = run(BIN, &all, "", &[("SOLIDB_ADMIN_PASSWORD", PASSWORD)]);
        let (stdout, stderr) = text(&out);
        assert!(
            !out.status.success(),
            "{extra:?} started:\n{stdout}\n{stderr}"
        );
        assert!(
            stderr.contains(fragment) || stdout.contains(fragment),
            "{extra:?}: no {fragment:?} in\n{stdout}\n{stderr}"
        );
    };
    refused(&["--block-cache", "12XB"], "12XB");
    refused(&["--write-buffer-size", "99999999999GB"], "overflows");
    refused(&["--peer", "127.0.0.1:1"], "keyfile");
}

#[test]
fn migrate_only_opens_the_data_and_exits() {
    let dir = TempDir::new().unwrap();
    let port = free_port();
    let mut args = base_args(dir.path(), port);
    args.push("--migrate-only".into());
    let all: Vec<&str> = args.iter().map(String::as_str).collect();
    let began = Instant::now();
    let out = run(BIN, &all, "", &[("SOLIDB_ADMIN_PASSWORD", PASSWORD)]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(began.elapsed() < Duration::from_secs(60));
    assert!(
        dir.path().read_dir().unwrap().next().is_some(),
        "nothing was written"
    );
}

/// `-d` detaches and writes its PID file; a second daemon on the same PID
/// file stops the first before it starts.
#[test]
fn a_daemon_writes_its_pid_file_and_a_second_one_replaces_it() {
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("data");
    let pid_file = dir.path().join("solidb.pid");
    let log_file = dir.path().join("solidb.log");
    let pid_of = || -> i32 {
        let began = Instant::now();
        loop {
            if let Ok(s) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = s.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(began.elapsed() < Duration::from_secs(30), "no PID file");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let daemon = |port: u16| {
        let mut args = base_args(&data, port);
        args.extend([
            "--daemon".to_string(),
            "--pid-file".to_string(),
            pid_file.display().to_string(),
            "--log-file".to_string(),
            log_file.display().to_string(),
        ]);
        let all: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(BIN, &all, "", &[("SOLIDB_ADMIN_PASSWORD", PASSWORD)]);
        assert!(out.status.success(), "{:?}", text(&out));
    };

    let first_port = free_port();
    daemon(first_port);
    let first = pid_of();
    assert!(healthy(first_port, 60), "the daemon did not answer");

    // The same PID file: the running daemon is stopped first.
    let _ = std::fs::remove_file(&log_file);
    let second_port = free_port();
    daemon(second_port);
    assert!(gone(first, 30), "the first daemon was not stopped");
    let began = Instant::now();
    let second = loop {
        let pid = pid_of();
        if pid != first {
            break pid;
        }
        assert!(began.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(healthy(second_port, 60), "the second daemon did not answer");
    assert!(log_file.exists(), "the daemon logs to its log file");

    sigterm(second);
    assert!(
        gone(second, 30),
        "the second daemon did not stop on SIGTERM"
    );
}

/// A stop writes the document counts the next start trusts. It waited for
/// the HTTP server to end, which emptied the cache the counts were in: each
/// start showed the count of an earlier run (card #1407).
#[test]
fn a_stop_keeps_the_document_counts() {
    use serde_json::{json, Value};
    let dir = TempDir::new().unwrap();
    let client = reqwest::blocking::Client::new();
    for run in 0..3 {
        let port = free_port();
        let child = Killed(Some(spawn(dir.path(), port, &[])));
        assert!(healthy(port, 60), "the server did not answer");
        let base = format!("http://127.0.0.1:{port}");
        let login = json!({"username": "admin", "password": PASSWORD});
        let login = client.post(format!("{base}/auth/login")).json(&login);
        let login: Value = login.send().unwrap().json().unwrap();
        let token = login["token"].as_str().unwrap();
        let post = |path: &str, body: Value| {
            let sent = client.post(format!("{base}{path}")).bearer_auth(token);
            let answer = sent.json(&body).send().unwrap();
            assert!(answer.status().is_success(), "{path}: {}", answer.status());
        };
        if run == 0 {
            post("/_api/database", json!({"name": "d"}));
            post("/_api/database/d/collection", json!({"name": "c"}));
            // Leaves a count on disk: without one, a start counts.
            let truncate = client.put(format!("{base}/_api/database/d/collection/c/truncate"));
            let truncated = truncate.bearer_auth(token).send().unwrap();
            assert!(truncated.status().is_success());
        }
        let listed = client.get(format!("{base}/_api/database/d/collection"));
        let listed: Value = listed.bearer_auth(token).send().unwrap().json().unwrap();
        let collections = listed["collections"].as_array().unwrap();
        let c = collections.iter().find(|c| c["name"] == "c").unwrap();
        assert_eq!(c["count"], json!(run * 5), "at start {run}");
        let query = json!({"query": "FOR i IN 1..5 INSERT {i: i} INTO c"});
        post("/_api/database/d/cursor", query);
        assert!(child.stop().success());
    }
}

/// A request under way when the server is told to stop is answered: cut
/// after its write was stored, it left in a cluster a document the other
/// nodes never had (card #1398).
#[test]
fn a_stop_lets_the_requests_under_way_end() {
    use serde_json::{json, Value};
    let dir = TempDir::new().unwrap();
    let port = free_port();
    let child = spawn(dir.path(), port, &[]);
    assert!(healthy(port, 60), "the server did not answer");
    let client = reqwest::blocking::Client::new();
    let post = |path: &str, token: &str, body: Value| {
        let url = format!("http://127.0.0.1:{port}{path}");
        client.post(url).bearer_auth(token).json(&body).send()
    };
    let login = json!({"username": "admin", "password": PASSWORD});
    let login: Value = post("/auth/login", "", login).unwrap().json().unwrap();
    let token = login["token"].as_str().unwrap();
    let made = post("/_api/database", token, json!({"name": "d"})).unwrap();
    assert!(made.status().is_success());
    let made = post("/_api/database/d/collection", token, json!({"name": "c"})).unwrap();
    assert!(made.status().is_success());

    std::thread::scope(|threads| {
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let post = &post;
                threads.spawn(move || {
                    let q = format!("FOR i IN 1..30000 INSERT {{w: {w}, i: i}} INTO c");
                    let sent = Instant::now();
                    let answer = post("/_api/database/d/cursor", token, json!({"query": q}))
                        .map(|r| r.status().as_u16());
                    (answer, sent.elapsed())
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(60));
        let told = Instant::now();
        assert!(stop(child).success());
        let stopped_in = told.elapsed();
        for writer in writers {
            let (answer, took) = writer.join().unwrap();
            assert_eq!(answer.expect("an answer"), 200, "after {took:?}");
            println!("answered in {took:?}, stopped in {stopped_in:?}");
        }
    });
}
