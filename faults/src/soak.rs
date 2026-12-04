//! `faults soak`: a long mixed load, and what the server holds through it.
//!
//! Clients read documents by key, query them through an index, upsert and
//! remove them, all over a bounded key space so the data itself stops
//! growing; every minute an index is built and dropped. Every
//! `--sample-secs` the harness reads, from `/proc/<pid>`, the server's
//! resident memory, open file descriptors and threads, and the p99 latency
//! and error count of the requests of that window (one JSON line each).
//!
//! The verdict compares the end of the run with its start, once
//! `--warmup-secs` have passed: descriptors may grow by 32, threads by 16,
//! the p99 may triple (above a 5 ms floor), and fewer than 1% of the
//! requests may fail. Resident memory is judged on the second half of the
//! steady run, where it may grow by an eighth plus 16 MB: the caches fill
//! for longer than any warmup (on CI they reached 290 MB after 28 minutes
//! and stayed there to the hour), and a leak keeps growing once they are
//! full. What grows past that is a leak or a drift, and the run fails
//! (card #1189).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::server::{login, Server};
use crate::{Res, Rng};

const DB: &str = "soak";
const KEYS: u64 = 20_000;

pub struct Opts {
    pub secs: u64,
    pub warmup_secs: u64,
    pub sample_secs: u64,
    pub clients: u32,
    pub seed: u64,
}

#[derive(Default)]
struct Window {
    latencies_us: Vec<u64>,
    errors: u64,
}

/// `(resident bytes, open descriptors, threads)` of process `pid`.
fn process(pid: u32) -> (u64, u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|d| d.count() as u64)
        .unwrap_or(0);
    (field("VmRSS:") * 1024, fds, field("Threads:"))
}

fn p99(latencies: &mut [u64]) -> u64 {
    if latencies.is_empty() {
        return 0;
    }
    latencies.sort_unstable();
    latencies[(latencies.len() * 99 / 100).min(latencies.len() - 1)]
}

async fn cursor(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    query: &str,
    vars: Value,
) -> Res<()> {
    let r = http
        .post(format!("{url}/_api/database/{DB}/cursor"))
        .bearer_auth(token)
        .json(&json!({"query": query, "bindVars": vars}))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    if r.status().is_server_error() {
        return Err(format!("cursor: HTTP {}", r.status()).into());
    }
    let _ = r.bytes().await?;
    Ok(())
}

async fn setup(http: &reqwest::Client, url: &str, token: &str) -> Res<()> {
    let post = |path: String, body: Value| {
        http.post(format!("{url}{path}"))
            .bearer_auth(token)
            .json(&body)
            .timeout(Duration::from_secs(30))
            .send()
    };
    post("/_api/database".into(), json!({"name": DB})).await?;
    post(
        format!("/_api/database/{DB}/collection"),
        json!({"name": "docs"}),
    )
    .await?;
    post(
        format!("/_api/database/{DB}/index/docs"),
        json!({"name": "by_g", "type": "persistent", "fields": ["g"]}),
    )
    .await?;
    // The key space, filled once.
    cursor(
        http,
        url,
        token,
        "FOR i IN 0..@n INSERT {_key: TO_STRING(i), g: i % 100, text: 'some words of a document'} INTO docs",
        json!({"n": KEYS - 1}),
    )
    .await
}

async fn client(
    http: reqwest::Client,
    url: String,
    token: String,
    seed: u64,
    stop: Arc<AtomicBool>,
    window: Arc<Mutex<Window>>,
    ops: Arc<AtomicU64>,
) {
    let mut rng = Rng::new(seed);
    while !stop.load(Ordering::Relaxed) {
        let key = rng.below(KEYS).to_string();
        let started = Instant::now();
        let outcome: Res<()> = match rng.below(10) {
            0..=3 => http
                .get(format!("{url}/_api/database/{DB}/document/docs/{key}"))
                .bearer_auth(&token)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(Into::into)
                .and_then(|r| {
                    if r.status().is_server_error() {
                        Err(format!("get: HTTP {}", r.status()).into())
                    } else {
                        Ok(())
                    }
                }),
            4..=6 => {
                cursor(
                    &http,
                    &url,
                    &token,
                    "FOR d IN docs FILTER d.g == @g LIMIT 20 RETURN d._key",
                    json!({"g": rng.below(100)}),
                )
                .await
            }
            7..=8 => {
                cursor(
                    &http,
                    &url,
                    &token,
                    "UPSERT {_key: @k} INSERT {_key: @k, g: @g, text: 'new'} UPDATE {g: @g, n: (OLD.n || 0) + 1} IN docs",
                    json!({"k": key, "g": rng.below(100)}),
                )
                .await
            }
            _ => {
                cursor(
                    &http,
                    &url,
                    &token,
                    "REMOVE @k IN docs OPTIONS {ignoreErrors: true}",
                    json!({"k": key}),
                )
                .await
            }
        };
        let took = started.elapsed().as_micros() as u64;
        ops.fetch_add(1, Ordering::Relaxed);
        let mut w = window.lock().unwrap();
        w.latencies_us.push(took);
        if outcome.is_err() {
            w.errors += 1;
        }
    }
}

pub async fn run(server: &mut Server, opts: Opts, out: &mut dyn std::io::Write) -> Res<usize> {
    let http = reqwest::Client::new();
    server.start(&http).await?;
    let pid = server.pid().ok_or("soak: no server pid")?;
    let url = server.url();
    let token = login(&http, &url).await?;
    setup(&http, &url, &token).await?;

    let stop = Arc::new(AtomicBool::new(false));
    let window = Arc::new(Mutex::new(Window::default()));
    let ops = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();
    for c in 0..opts.clients {
        tasks.push(tokio::spawn(client(
            http.clone(),
            url.clone(),
            token.clone(),
            opts.seed.wrapping_mul(31).wrapping_add(u64::from(c)),
            stop.clone(),
            window.clone(),
            ops.clone(),
        )));
    }

    // Each sample: seconds, rss, fds, threads, p99 µs, requests, errors.
    let mut samples: Vec<(u64, u64, u64, u64, u64, u64, u64)> = Vec::new();
    let started = Instant::now();
    let mut last_index = Instant::now();
    let mut index_builds = 0u64;
    while started.elapsed() < Duration::from_secs(opts.secs) {
        tokio::time::sleep(Duration::from_secs(opts.sample_secs)).await;
        // An index built and dropped under the load, once a minute.
        if last_index.elapsed() >= Duration::from_secs(60) {
            last_index = Instant::now();
            let made = http
                .post(format!("{url}/_api/database/{DB}/index/docs"))
                .bearer_auth(&token)
                .json(&json!({"name": "by_text", "type": "persistent", "fields": ["text"]}))
                .send()
                .await;
            if made.is_ok() {
                let _ = http
                    .delete(format!("{url}/_api/database/{DB}/index/docs/by_text"))
                    .bearer_auth(&token)
                    .send()
                    .await;
                index_builds += 1;
            }
        }
        let mut w = std::mem::take(&mut *window.lock().unwrap());
        let requests = w.latencies_us.len() as u64;
        let (rss, fds, threads) = process(pid);
        let sample = (
            started.elapsed().as_secs(),
            rss,
            fds,
            threads,
            p99(&mut w.latencies_us),
            requests,
            w.errors,
        );
        writeln!(
            out,
            "{}",
            json!({
                "secs": sample.0, "rss_mb": sample.1 >> 20, "fds": sample.2,
                "threads": sample.3, "p99_us": sample.4, "requests": sample.5,
                "errors": sample.6, "index_builds": index_builds,
            })
        )?;
        out.flush()?;
        samples.push(sample);
    }
    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        let _ = t.await;
    }
    server.kill().await?;

    // The verdict: the first sample past the warmup against the last ones.
    let steady: Vec<_> = samples.iter().filter(|s| s.0 >= opts.warmup_secs).collect();
    if steady.len() < 4 {
        return Err("soak: too few samples past the warmup; run longer".into());
    }
    let first = steady[0];
    let tail: Vec<_> = steady[steady.len() - 3..].to_vec();
    let median = |f: fn(&(u64, u64, u64, u64, u64, u64, u64)) -> u64| {
        let mut v: Vec<u64> = tail.iter().map(|s| f(s)).collect();
        v.sort_unstable();
        v[1]
    };
    let mut violations = Vec::new();
    let (rss0, rss1) = (steady[steady.len() / 2].1, median(|s| s.1));
    if rss1 > rss0 + rss0 / 8 + (16 << 20) {
        violations.push(format!(
            "resident memory {} MB → {} MB over the second half",
            rss0 >> 20,
            rss1 >> 20
        ));
    }
    let (fds0, fds1) = (first.2, median(|s| s.2));
    if fds1 > fds0 + 32 {
        violations.push(format!("open descriptors {fds0} → {fds1}"));
    }
    let (th0, th1) = (first.3, median(|s| s.3));
    if th1 > th0 + 16 {
        violations.push(format!("threads {th0} → {th1}"));
    }
    let (p0, p1) = (first.4.max(5_000), median(|s| s.4));
    if p1 > 3 * p0 {
        violations.push(format!("p99 {} µs → {} µs", first.4, p1));
    }
    let requests: u64 = samples.iter().map(|s| s.5).sum();
    let errors: u64 = samples.iter().map(|s| s.6).sum();
    if errors * 100 > requests {
        violations.push(format!("{errors} of {requests} requests failed"));
    }
    eprintln!(
        "[faults] soak: {} requests, {} index builds, rss {} → {} MB, fds {fds0} → {fds1}, \
         threads {th0} → {th1}, p99 {} → {p1} µs",
        ops.load(Ordering::Relaxed),
        index_builds,
        rss0 >> 20,
        rss1 >> 20,
        first.4
    );
    for v in &violations {
        eprintln!("[faults] soak: {v}");
    }
    Ok(violations.len())
}
