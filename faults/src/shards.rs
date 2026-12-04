//! Shards and their replicas through failures and placement changes.
//!
//! Each scenario starts a fresh cluster of real processes (n1..n3, and n4
//! for the one that adds a node), creates a sharded collection `items` (6
//! shards, 2 copies of each), puts a load of plain writes on it through
//! every node, changes or breaks something, lets the load run on, stops it
//! and checks every node.
//!
//! **Load** (`--writers`, 6): each writer owns its keys and either inserts a
//! new one (`v = 1`) or replaces one of its own with the next version
//! (`v + 1`), through each live node in turn, as clients behind a load
//! balancer would. What was acknowledged, refused or left unanswered is
//! recorded per key and version.
//!
//! **Scenarios** (`--scenarios`, all by default):
//!
//! | Name | What happens |
//! |---|---|
//! | `shard-baseline` | nothing: the yardstick of the checks |
//! | `shard-scale-out` | n4 joins, then the operator calls `POST /_api/cluster/rebalance` on every node |
//! | `shard-primary-crash` | SIGKILL of the node holding the most primaries; restarted 40 s later |
//! | `shard-scale-in` | `POST /_api/cluster/remove-node` for n3, then n3 is stopped for good |
//! | `shard-reshard` | the collection goes from 6 to 8 shards (`PUT …/properties`) |
//! | `shard-reshard-kill` | the same, and n2 is killed 300 ms into it; restarted 20 s later (card #1181) |
//! | `shard-rolling-upgrade` | n1..n3 start on `--old-bin`, then each is restarted on this build in turn (card #1214) |
//! | `shard-rebalance-kill` | n4 joins, and n2 is killed 300 ms into the rebalance; restarted 20 s later (card #1181) |
//!
//! **Checks**, once the load has stopped and the cluster has had up to two
//! minutes to settle:
//! - *readable everywhere*: queries of `items` through each node return
//!   every acknowledged key once, at its last acknowledged version or a
//!   later one that was sent, and nothing that was refused;
//! - *counts*: each node's count of `items` equals the documents its query
//!   returns, and a `COLLECT AGGREGATE` count and sum through it agree with
//!   them (card #1214);
//! - *one placement*: every node reports the same primary and replicas for
//!   each shard (`…/sharding`);
//! - *copies agree*: every node that holds a shard holds the same keys at
//!   the same versions in it, and only keys that route to it;
//! - *recovered*: writes through every live node succeed in the last half
//!   of the time after the change;
//! - *cursors*: paging a cursor over the whole collection returns as many
//!   rows as `LENGTH` counts (read apart: the checks above read in slices
//!   that fit one batch).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::cluster::Cluster;
use crate::server::{login, tail};
use crate::{Res, Rng};

const DB: &str = "faults";
const COLL: &str = "items";
const SHARDS: u64 = 6;
const COPIES: u64 = 2;
const SETTLE_MAX: Duration = Duration::from_secs(120);
/// Keys per query when reading the collection back.
const SLICE: u64 = 4_000;

pub const SCENARIOS: &[&str] = &[
    "shard-baseline",
    "shard-scale-out",
    "shard-primary-crash",
    "shard-scale-in",
    "shard-reshard",
    "shard-reshard-kill",
    "shard-rebalance-kill",
    "shard-rolling-upgrade",
];

pub struct Opts {
    pub base_port: u16,
    pub seed: u64,
    pub writers: u32,
    pub scenarios: Vec<String>,
    pub warmup: Duration,
    pub settle: Duration,
    pub env: Vec<(String, String)>,
    /// The previous release's binary, for `shard-rolling-upgrade` (card
    /// #1214).
    pub old_bin: Option<std::path::PathBuf>,
}

pub async fn run(bin: &Path, root: &Path, opts: &Opts, out: &mut dyn std::io::Write) -> Res<usize> {
    let mut total = 0;
    for name in &opts.scenarios {
        if !SCENARIOS.contains(&name.as_str()) {
            return Err(format!("unknown scenario {name}; known: {}", SCENARIOS.join(", ")).into());
        }
        let dir = root.join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        eprintln!("[shards] {name}");
        let started = Instant::now();
        let mut cluster =
            Cluster::with_nodes(bin, &dir, 4, 3, opts.base_port, opts.seed, &opts.env)?;
        let mut report = Report::new(name);
        if name == "shard-rolling-upgrade" {
            let old = opts
                .old_bin
                .as_ref()
                .ok_or("shard-rolling-upgrade needs --old-bin, the previous release's solidb")?;
            for node in &mut cluster.nodes {
                node.bin = old.clone();
            }
        }
        if let Err(e) = scenario(&mut cluster, name, opts, &mut report, bin).await {
            let mut logs = String::new();
            for node in &cluster.nodes {
                logs.push_str(&format!(
                    "\n--- {} ---\n{}",
                    node.log.display(),
                    tail(&node.log, 12)
                ));
            }
            report
                .violations
                .push(format!("did not complete: {e}{logs}"));
        }
        cluster.kill_all().await;
        let mut line = json!({
            "scenario": name,
            "stats": report.stats,
            "notes": report.notes,
            "violations": report.violations,
        });
        line["secs"] = json!(started.elapsed().as_secs_f64().round());
        writeln!(out, "{line}")?;
        out.flush()?;
        eprintln!(
            "[shards] {name}: {} violation(s) in {:.0} s",
            report.violations.len(),
            started.elapsed().as_secs_f64()
        );
        for v in &report.violations {
            eprintln!("[shards]   {}", v.chars().take(600).collect::<String>());
        }
        if report.violations.is_empty() && std::env::var("FAULTS_KEEP").as_deref() != Ok("1") {
            let _ = std::fs::remove_dir_all(&dir);
        }
        total += report.violations.len();
    }
    Ok(total)
}

struct Report {
    stats: Value,
    notes: Vec<String>,
    violations: Vec<String>,
}

impl Report {
    fn new(_: &str) -> Self {
        Report {
            stats: json!({}),
            notes: Vec::new(),
            violations: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------- client

pub(crate) struct Client {
    pub(crate) http: reqwest::Client,
    pub(crate) urls: Vec<String>,
    pub(crate) tokens: Mutex<Vec<Option<String>>>,
}

impl Client {
    async fn token(&self, node: usize) -> Result<String, String> {
        if let Some(t) = self.tokens.lock().unwrap()[node].clone() {
            return Ok(t);
        }
        let t = login(&self.http, &self.urls[node])
            .await
            .map_err(|e| e.to_string())?;
        self.tokens.lock().unwrap()[node] = Some(t.clone());
        Ok(t)
    }

    fn relogin_all(&self) {
        for t in self.tokens.lock().unwrap().iter_mut() {
            *t = None;
        }
    }

    pub(crate) async fn call(
        &self,
        node: usize,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value), String> {
        for attempt in 0..2 {
            let token = self.token(node).await?;
            let url = format!("{}{path}", self.urls[node]);
            let mut rb = match method {
                "GET" => self.http.get(url),
                "PUT" => self.http.put(url),
                _ => self.http.post(url),
            }
            .bearer_auth(token);
            if let Some(body) = &body {
                rb = rb.json(body);
            }
            let r = rb.send().await.map_err(|e| e.to_string())?;
            let status = r.status();
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.tokens.lock().unwrap()[node] = None;
                continue;
            }
            let text = r.text().await.map_err(|e| e.to_string())?;
            return Ok((
                status,
                serde_json::from_str(&text).unwrap_or(Value::String(text)),
            ));
        }
        unreachable!()
    }

    /// Retried while the node answers 503 (starting, joining).
    pub(crate) async fn call_ready(
        &self,
        node: usize,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value), String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let r = self.call(node, method, path, body.clone()).await;
            match &r {
                Ok((s, _))
                    if *s == StatusCode::SERVICE_UNAVAILABLE && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(200)).await
                }
                _ => return r,
            }
        }
    }

    /// Every row of `query` on `node`, batch after batch.
    pub(crate) async fn query(&self, node: usize, query: &str) -> Result<Vec<Value>, String> {
        let (s, mut body) = self
            .call(
                node,
                "POST",
                &format!("/_api/database/{DB}/cursor"),
                Some(json!({"query": query, "batchSize": 10_000})),
            )
            .await?;
        if !s.is_success() {
            return Err(format!("HTTP {s}: {body}"));
        }
        let mut rows = Vec::new();
        loop {
            rows.extend(body["result"].as_array().cloned().unwrap_or_default());
            let more = body["has_more"].as_bool().or(body["hasMore"].as_bool()) == Some(true);
            let Some(id) = body["id"].as_str().filter(|_| more).map(str::to_string) else {
                return Ok(rows);
            };
            let (s, next) = self
                .call(node, "PUT", &format!("/_api/cursor/{id}"), None)
                .await?;
            if !s.is_success() {
                return Err(format!("next batch: HTTP {s}: {next}"));
            }
            body = next;
        }
    }
}

// ---------------------------------------------------------------- load

#[derive(Default)]
struct KeyLog {
    /// Highest version acknowledged.
    acked: u64,
    /// Highest version sent, whatever came back.
    sent: u64,
    /// Versions refused (they must never be read).
    refused: BTreeSet<u64>,
    /// The insert itself was acknowledged.
    inserted: bool,
    /// The insert was answered by nothing conclusive.
    insert_unknown: bool,
}

struct Load {
    client: Arc<Client>,
    live: Mutex<Vec<bool>>,
    stop: AtomicBool,
    start: Instant,
    keys: Mutex<HashMap<String, KeyLog>>,
    /// (time, node, ok) of every write.
    writes: Mutex<Vec<(f64, usize, bool)>>,
    refusals: Mutex<BTreeMap<String, u64>>,
}

impl Load {
    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn live_nodes(&self) -> Vec<usize> {
        self.live
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, l)| **l)
            .map(|(i, _)| i)
            .collect()
    }

    fn refused(&self, what: &str, status: StatusCode, body: &Value) {
        let msg = body["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        let mut shape = String::new();
        for c in msg.chars() {
            if !c.is_ascii_digit() {
                shape.push(c);
            } else if !shape.ends_with('#') {
                shape.push('#');
            }
        }
        let shape: String = shape.chars().take(110).collect();
        *self
            .refusals
            .lock()
            .unwrap()
            .entry(format!("{what} {status}: {shape}"))
            .or_default() += 1;
    }

    fn spawn(self: Arc<Self>, writers: u32, seed: u64) -> Vec<tokio::task::JoinHandle<()>> {
        (0..writers)
            .map(|w| {
                let load = self.clone();
                tokio::spawn(async move {
                    let mut rng = Rng::new(seed.wrapping_mul(7919) + w as u64);
                    let mut own: Vec<String> = Vec::new();
                    let mut next = 0u64;
                    let mut turn = w as usize;
                    while !load.stop.load(Ordering::SeqCst) {
                        let live = load.live_nodes();
                        if live.is_empty() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                        turn += 1;
                        let node = live[turn % live.len()];
                        let insert = own.len() < 4 || rng.below(2) == 0;
                        let (key, v, method, path) = if insert {
                            let key = format!("w{w}-{next}");
                            next += 1;
                            (
                                key,
                                1,
                                "POST",
                                format!("/_api/database/{DB}/document/{COLL}"),
                            )
                        } else {
                            let key = own[rng.below(own.len() as u64) as usize].clone();
                            let v = load.keys.lock().unwrap()[&key].sent + 1;
                            let path = format!("/_api/database/{DB}/document/{COLL}/{key}");
                            (key, v, "PUT", path)
                        };
                        {
                            let mut keys = load.keys.lock().unwrap();
                            let k = keys.entry(key.clone()).or_default();
                            k.sent = k.sent.max(v);
                        }
                        let i: u64 = key
                            .rsplit('-')
                            .next()
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(0);
                        let body = json!({"_key": key, "v": v, "w": w, "i": i});
                        let answer = load.client.call(node, method, &path, Some(body)).await;
                        let at = load.now();
                        let ok = matches!(&answer, Ok((s, _)) if s.is_success());
                        {
                            let mut keys = load.keys.lock().unwrap();
                            let k = keys.get_mut(&key).unwrap();
                            match &answer {
                                Ok((s, _)) if s.is_success() => {
                                    k.acked = k.acked.max(v);
                                    if insert {
                                        k.inserted = true;
                                    }
                                }
                                Ok((s, body)) if s.is_client_error() => {
                                    k.refused.insert(v);
                                    load.refused(method, *s, body);
                                }
                                Ok((s, body)) => {
                                    if insert {
                                        k.insert_unknown = true;
                                    }
                                    load.refused(method, *s, body);
                                }
                                Err(_) => {
                                    if insert {
                                        k.insert_unknown = true;
                                    }
                                }
                            }
                        }
                        if insert && (ok || !matches!(&answer, Ok((s, _)) if s.is_client_error())) {
                            own.push(key);
                        }
                        load.writes.lock().unwrap().push((at, node, ok));
                        // Paced: the checks read every key back from
                        // every node.
                        let pause = if ok { 5 } else { 20 };
                        tokio::time::sleep(Duration::from_millis(pause)).await;
                    }
                })
            })
            .collect()
    }
}

// ---------------------------------------------------------------- scenario

async fn scenario(
    cluster: &mut Cluster,
    name: &str,
    opts: &Opts,
    report: &mut Report,
    bin: &Path,
) -> Res<()> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(32)
        .build()?;
    for i in 0..3 {
        cluster.start(i, &http).await?;
    }
    let client = Arc::new(Client {
        http: http.clone(),
        urls: cluster.urls(),
        tokens: Mutex::new(vec![None; 4]),
    });
    setup(&client).await?;
    let load = Arc::new(Load {
        client: client.clone(),
        live: Mutex::new(vec![true, true, true, false]),
        stop: AtomicBool::new(false),
        start: Instant::now(),
        keys: Mutex::new(HashMap::new()),
        writes: Mutex::new(Vec::new()),
        refusals: Mutex::new(BTreeMap::new()),
    });
    let tasks = load.clone().spawn(opts.writers, opts.seed);
    tokio::time::sleep(opts.warmup).await;
    let fault_at = load.now();
    // Who checks at the end: the nodes still in the cluster.
    let mut members: Vec<usize> = vec![0, 1, 2];

    match name {
        "shard-baseline" => tokio::time::sleep(Duration::from_secs(10)).await,
        "shard-scale-out" => {
            cluster.start(3, &http).await?;
            // A new node rebuilds from its peers before it takes writes.
            wait_ready(&client, 3).await;
            tokio::time::sleep(Duration::from_secs(15)).await;
            load.live.lock().unwrap()[3] = true;
            members.push(3);
            for node in 0..4 {
                let r = client
                    .call(node, "POST", "/_api/cluster/rebalance", None)
                    .await;
                note_call(report, &format!("rebalance on n{}", node + 1), r);
            }
        }
        "shard-primary-crash" => {
            let table = placement(&client, 0).await?;
            let mut primaries: HashMap<String, usize> = HashMap::new();
            for (primary, _) in table.values() {
                *primaries.entry(primary.clone()).or_default() += 1;
            }
            let victim_id = primaries
                .iter()
                .max_by_key(|(id, n)| (**n, std::cmp::Reverse((*id).clone())))
                .map(|(id, _)| id.clone())
                .ok_or("no primary in the shard table")?;
            let victim = node_index(&victim_id).ok_or(format!("unknown node {victim_id}"))?;
            report.stats["killed"] = json!(victim_id);
            load.live.lock().unwrap()[victim] = false;
            cluster.nodes[victim].kill().await?;
            tokio::time::sleep(Duration::from_secs(40)).await;
            cluster.start(victim, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[victim] = true;
        }
        "shard-scale-in" => {
            let r = client
                .call(
                    0,
                    "POST",
                    "/_api/cluster/remove-node",
                    Some(json!({"node_address": "n3"})),
                )
                .await;
            note_call(report, "remove-node n3", r);
            load.live.lock().unwrap()[2] = false;
            tokio::time::sleep(Duration::from_secs(2)).await;
            cluster.nodes[2].stop(Duration::from_secs(30)).await?;
            members.retain(|n| *n != 2);
        }
        "shard-reshard" => {
            let r = client
                .call_ready(
                    0,
                    "PUT",
                    &format!("/_api/database/{DB}/collection/{COLL}/properties"),
                    Some(json!({"numShards": 8})),
                )
                .await;
            note_call(report, "numShards 6 → 8", r);
        }
        // The three nodes started on the previous release, each in turn
        // restarted on this build under load (card #1214).
        "shard-rolling-upgrade" => {
            for i in 0..3 {
                load.live.lock().unwrap()[i] = false;
                let clean = cluster.nodes[i].stop(Duration::from_secs(30)).await?;
                if !clean {
                    report.violations.push(format!(
                        "n{} (previous release) did not stop within 30 s of a SIGTERM",
                        i + 1
                    ));
                }
                cluster.nodes[i].bin = bin.to_path_buf();
                cluster.start(i, &http).await?;
                client.relogin_all();
                load.live.lock().unwrap()[i] = true;
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
        // A migration a node dies in the middle of (card #1181): whether
        // it completes or not, the checks must hold once n2 is back.
        "shard-reshard-kill" | "shard-rebalance-kill" => {
            if name == "shard-rebalance-kill" {
                cluster.start(3, &http).await?;
                wait_ready(&client, 3).await;
                tokio::time::sleep(Duration::from_secs(15)).await;
                load.live.lock().unwrap()[3] = true;
                members.push(3);
            }
            let migration = {
                let client = client.clone();
                let rebalance = name == "shard-rebalance-kill";
                tokio::spawn(async move {
                    if rebalance {
                        client
                            .call(0, "POST", "/_api/cluster/rebalance", None)
                            .await
                    } else {
                        client
                            .call_ready(
                                0,
                                "PUT",
                                &format!("/_api/database/{DB}/collection/{COLL}/properties"),
                                Some(json!({"numShards": 8})),
                            )
                            .await
                    }
                })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            report.stats["killed"] = json!("n2");
            let answered = migration.await.map_err(|e| e.to_string())?;
            note_call(report, "the migration n2 died in", answered);
            tokio::time::sleep(Duration::from_secs(20)).await;
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
        }
        _ => unreachable!(),
    }
    let recovered_at = load.now();
    tokio::time::sleep(opts.settle).await;
    load.stop.store(true, Ordering::SeqCst);
    for t in tasks {
        let _ = t.await;
    }
    let stopped_at = load.now();
    stats(&load, report, fault_at, recovered_at, stopped_at);
    liveness(&load, report, &members, recovered_at, stopped_at);
    settle_and_check(&client, &load, &members, report).await;
    Ok(())
}

fn node_index(id: &str) -> Option<usize> {
    id.strip_prefix('n')?
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=4).contains(n))
        .map(|n| n - 1)
}

fn note_call(report: &mut Report, what: &str, r: Result<(StatusCode, Value), String>) {
    let line = match r {
        Ok((s, body)) => format!(
            "{what}: HTTP {s} {}",
            body.to_string().chars().take(200).collect::<String>()
        ),
        Err(e) => format!("{what}: {e}"),
    };
    report.notes.push(line);
}

async fn wait_ready(client: &Client, node: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok((s, _)) = client
            .call(
                node,
                "GET",
                &format!("/_api/database/{DB}/collection/{COLL}/count"),
                None,
            )
            .await
        {
            if s.is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn setup(client: &Client) -> Res<()> {
    let must = |what: &str, r: Result<(StatusCode, Value), String>| match r {
        Ok((s, _)) if s.is_success() => Ok(()),
        Ok((s, body)) => Err(format!("{what}: HTTP {s} {body}")),
        Err(e) => Err(format!("{what}: {e}")),
    };
    must(
        "create database",
        client
            .call_ready(0, "POST", "/_api/database", Some(json!({"name": DB})))
            .await,
    )?;
    // Every node of the cluster must know every other before the sharded
    // collection is placed, or it is placed over fewer nodes.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut all = true;
        for node in 0..3 {
            let ok = matches!(
                client.call(node, "GET", "/_api/databases", None).await,
                Ok((s, body)) if s.is_success() && body.to_string().contains(DB)
            );
            all &= ok;
        }
        if all {
            break;
        }
        if Instant::now() > deadline {
            return Err("the database did not reach every node".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    must(
        "create sharded collection",
        client
            .call_ready(
                0,
                "POST",
                &format!("/_api/database/{DB}/collection"),
                Some(json!({"name": COLL, "numShards": SHARDS, "replicationFactor": COPIES})),
            )
            .await,
    )?;
    // Until every node routes the collection.
    let deadline = Instant::now() + Duration::from_secs(60);
    for node in 0..3 {
        loop {
            let ok = matches!(
                client
                    .call(node, "GET", &format!("/_api/database/{DB}/collection/{COLL}/sharding"), None)
                    .await,
                Ok((s, body)) if s.is_success() && body["sharded"].as_bool() == Some(true)
            );
            if ok {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("n{} does not know the sharded collection", node + 1).into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    Ok(())
}

fn stats(load: &Load, report: &mut Report, fault_at: f64, recovered_at: f64, stopped_at: f64) {
    let keys = load.keys.lock().unwrap();
    let writes = load.writes.lock().unwrap();
    let ok = writes.iter().filter(|w| w.2).count();
    report.stats = json!({
        "fault_at": (fault_at * 10.0).round() / 10.0,
        "recovered_at": (recovered_at * 10.0).round() / 10.0,
        "stopped_at": (stopped_at * 10.0).round() / 10.0,
        "keys": keys.len(),
        "writes_ok": ok,
        "writes_failed": writes.len() - ok,
        "refusals": *load.refusals.lock().unwrap(),
        "killed": report.stats.get("killed").cloned().unwrap_or(Value::Null),
    });
}

fn liveness(
    load: &Load,
    report: &mut Report,
    members: &[usize],
    recovered_at: f64,
    stopped_at: f64,
) {
    let from = recovered_at + (stopped_at - recovered_at) / 2.0;
    let writes = load.writes.lock().unwrap();
    for node in members {
        if !writes
            .iter()
            .any(|(at, n, ok)| *ok && n == node && *at >= from)
        {
            report.violations.push(format!(
                "no write through n{} succeeded between {from:.1} s and {stopped_at:.1} s, after the change",
                node + 1
            ));
        }
    }
}

/// shard id -> (primary, sorted replicas), as `node` reports it.
async fn placement(client: &Client, node: usize) -> Res<BTreeMap<u64, (String, Vec<String>)>> {
    let (s, body) = client
        .call(
            node,
            "GET",
            &format!("/_api/database/{DB}/collection/{COLL}/sharding"),
            None,
        )
        .await?;
    if !s.is_success() {
        return Err(format!("sharding on n{}: HTTP {s} {body}", node + 1).into());
    }
    let mut table = BTreeMap::new();
    for shard in body["shards"].as_array().cloned().unwrap_or_default() {
        let id = shard["shard_id"].as_u64().unwrap_or(u64::MAX);
        let primary = shard["primary"]["node_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mut replicas: Vec<String> = shard["replicas"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|r| r["node_id"].as_str().map(str::to_string))
            .collect();
        replicas.sort();
        table.insert(id, (primary, replicas));
    }
    Ok(table)
}

async fn num_shards(client: &Client, node: usize) -> u64 {
    match client
        .call(
            node,
            "GET",
            &format!("/_api/database/{DB}/collection/{COLL}/sharding"),
            None,
        )
        .await
    {
        Ok((s, body)) if s.is_success() => body["config"]["num_shards"].as_u64().unwrap_or(SHARDS),
        _ => SHARDS,
    }
}

/// What queries of `items` through `node` return: key -> versions read
/// (more than one: the key came back twice). Read in slices of at most
/// [`SLICE`] keys (writer, key number), each in one batch: past the first
/// batch, a cursor over a sharded collection loses rows (see
/// `cursor_pages_lose_rows`), which would hide everything else.
async fn read_all(
    client: &Client,
    load: &Load,
    node: usize,
) -> Result<BTreeMap<String, Vec<u64>>, String> {
    let mut highest: BTreeMap<u64, u64> = BTreeMap::new();
    for key in load.keys.lock().unwrap().keys() {
        let mut parts = key.trim_start_matches('w').split('-');
        let (Some(w), Some(i)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(w), Ok(i)) = (w.parse::<u64>(), i.parse::<u64>()) else {
            continue;
        };
        let h = highest.entry(w).or_default();
        *h = (*h).max(i + 1);
    }
    let mut map: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (w, end) in highest {
        let mut lo = 0;
        while lo < end {
            let hi = lo + SLICE;
            let rows = client
                .query(
                    node,
                    &format!(
                        "FOR d IN {COLL} FILTER d.w == {w} AND d.i >= {lo} AND d.i < {hi} \
                         RETURN [d._key, d.v]"
                    ),
                )
                .await?;
            for r in rows {
                let key = r[0].as_str().unwrap_or_default().to_string();
                map.entry(key).or_default().push(r[1].as_u64().unwrap_or(0));
            }
            lo = hi;
        }
    }
    // Keys outside what the writers wrote would not be in any slice.
    let rows = client
        .query(
            node,
            &format!("FOR d IN {COLL} FILTER d.w == null RETURN d._key"),
        )
        .await?;
    for r in rows {
        map.entry(r.as_str().unwrap_or_default().to_string())
            .or_default()
            .push(0);
    }
    Ok(map)
}

/// Whether paging through a cursor over `items` returns as many rows as
/// the collection counts, on `node` (a known failure: checked apart).
async fn cursor_pages_lose_rows(client: &Client, node: usize) -> Option<String> {
    let all = client
        .query(node, &format!("FOR d IN {COLL} RETURN d._key"))
        .await
        .ok()?;
    let counted = client
        .query(node, &format!("RETURN LENGTH(FOR d IN {COLL} RETURN 1)"))
        .await
        .ok()?
        .first()
        .and_then(Value::as_u64)?;
    (all.len() as u64 != counted).then(|| {
        format!(
            "n{}: paging a cursor over {COLL} returns {} rows, LENGTH counts {counted}",
            node + 1,
            all.len()
        )
    })
}

/// The keys and versions in `node`'s own copy of shard `shard`.
async fn read_copy(
    client: &Client,
    node: usize,
    shard: u64,
) -> Result<BTreeMap<String, u64>, String> {
    let rows = client
        .query(
            node,
            &format!("FOR d IN {COLL}_s{shard} RETURN [d._key, d.v]"),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r[0].as_str().unwrap_or_default().to_string(),
                r[1].as_u64().unwrap_or(0),
            )
        })
        .collect())
}

async fn count(client: &Client, node: usize) -> Option<u64> {
    match client
        .call(
            node,
            "GET",
            &format!("/_api/database/{DB}/collection/{COLL}/count"),
            None,
        )
        .await
    {
        Ok((s, body)) if s.is_success() => body["count"].as_u64(),
        _ => None,
    }
}

/// The problems on `node`'s logical view, empty when it is right.
fn judge_view(load: &Load, node: usize, view: &BTreeMap<String, Vec<u64>>) -> Vec<String> {
    let keys = load.keys.lock().unwrap();
    let mut missing = Vec::new();
    let mut stale = Vec::new();
    let mut twice = Vec::new();
    let mut invented = Vec::new();
    for (key, log) in keys.iter() {
        match view.get(key) {
            None if log.inserted => missing.push(key.clone()),
            None => {}
            Some(vs) => {
                if vs.len() > 1 {
                    twice.push(format!("{key} {vs:?}"));
                }
                let v = *vs.iter().max().unwrap();
                if v < log.acked {
                    stale.push(format!("{key}: v{v}, acknowledged v{}", log.acked));
                } else if v > log.sent || log.refused.contains(&v) {
                    invented.push(format!("{key}: v{v}"));
                }
            }
        }
    }
    let unknown_keys: Vec<&String> = view.keys().filter(|k| !keys.contains_key(*k)).collect();
    let n = node + 1;
    let mut v = Vec::new();
    let sample = |xs: &[String]| xs.iter().take(5).cloned().collect::<Vec<_>>();
    if !missing.is_empty() {
        v.push(format!(
            "n{n}: {} acknowledged key(s) not returned: {:?}",
            missing.len(),
            sample(&missing)
        ));
    }
    if !stale.is_empty() {
        v.push(format!(
            "n{n}: {} key(s) older than acknowledged (a lost update): {:?}",
            stale.len(),
            sample(&stale)
        ));
    }
    if !twice.is_empty() {
        v.push(format!(
            "n{n}: {} key(s) returned more than once: {:?}",
            twice.len(),
            sample(&twice)
        ));
    }
    if !invented.is_empty() {
        v.push(format!(
            "n{n}: {} version(s) never acknowledged nor in flight: {:?}",
            invented.len(),
            sample(&invented)
        ));
    }
    if !unknown_keys.is_empty() {
        v.push(format!(
            "n{n}: {} key(s) nobody wrote: {:?}",
            unknown_keys.len(),
            unknown_keys.iter().take(5).collect::<Vec<_>>()
        ));
    }
    v
}

/// Wait for the checks to pass (up to [`SETTLE_MAX`]), then report what
/// still fails.
async fn settle_and_check(client: &Client, load: &Load, members: &[usize], report: &mut Report) {
    let started = Instant::now();
    loop {
        let found = check_once(client, load, members).await;
        if found.is_empty() || started.elapsed() > SETTLE_MAX {
            if found.is_empty() {
                report.stats["settled_after_s"] =
                    json!((started.elapsed().as_secs_f64() * 10.0).round() / 10.0);
            }
            report.violations.extend(found);
            for &node in members {
                if let Some(v) = cursor_pages_lose_rows(client, node).await {
                    report.violations.push(v);
                }
            }
            return;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn check_once(client: &Client, load: &Load, members: &[usize]) -> Vec<String> {
    let mut v = Vec::new();
    // Readable everywhere, and counted right.
    for &node in members {
        match read_all(client, load, node).await {
            Err(e) => v.push(format!("n{}: query of {COLL} failed: {e}", node + 1)),
            Ok(view) => {
                v.extend(judge_view(load, node, &view));
                let returned: u64 = view.values().map(|vs| vs.len() as u64).sum();
                match count(client, node).await {
                    Some(c) if c == returned => {}
                    other => v.push(format!(
                        "n{}: count of {COLL} is {other:?}, its query returns {returned}",
                        node + 1
                    )),
                }
                // A sharded aggregation through this node: what its scan
                // returns, folded on every shard and merged (card #1214).
                let versions: u64 = view.values().flatten().sum();
                match client
                    .query(
                        node,
                        &format!(
                            "FOR d IN {COLL} COLLECT AGGREGATE n = COUNT(1), s = SUM(d.v) RETURN [n, s]"
                        ),
                    )
                    .await
                {
                    Ok(rows)
                        if rows.first().is_some_and(|r| {
                            r[0].as_u64() == Some(returned) && r[1].as_u64() == Some(versions)
                        }) => {}
                    other => v.push(format!(
                        "n{}: COLLECT AGGREGATE over {COLL} gives {other:?}, its scan holds {returned} documents of versions summing to {versions}",
                        node + 1
                    )),
                }
            }
        }
    }
    // One placement.
    let mut tables = Vec::new();
    for &node in members {
        match placement(client, node).await {
            Ok(t) => tables.push((node, t)),
            Err(e) => v.push(e.to_string()),
        }
    }
    if let Some((first, table)) = tables.first() {
        for (node, other) in tables.iter().skip(1) {
            if other != table {
                let differ: Vec<String> = table
                    .iter()
                    .filter(|(id, p)| other.get(id) != Some(p))
                    .map(|(id, p)| {
                        format!(
                            "s{id}: {:?} on n{} vs {:?} on n{}",
                            p,
                            first + 1,
                            other.get(id),
                            node + 1
                        )
                    })
                    .take(4)
                    .collect();
                v.push(format!(
                    "n{} and n{} place the shards differently: {differ:?}",
                    first + 1,
                    node + 1
                ));
            }
        }
        // Copies agree, and hold only their keys.
        let shards = num_shards(client, *first).await;
        let member_ids: BTreeSet<String> = members.iter().map(|n| format!("n{}", n + 1)).collect();
        for (id, (primary, replicas)) in table {
            let holders: Vec<&String> = std::iter::once(primary).chain(replicas.iter()).collect();
            let copies_wanted = COPIES.min(member_ids.len() as u64) as usize;
            let live_holders: Vec<&&String> = holders
                .iter()
                .filter(|h| member_ids.contains(**h))
                .collect();
            if live_holders.len() < copies_wanted {
                v.push(format!(
                    "s{id}: {} live cop(ies), {copies_wanted} wanted: {holders:?}",
                    live_holders.len()
                ));
            }
            let mut copies = Vec::new();
            for h in live_holders {
                let Some(node) = node_index(h) else { continue };
                match read_copy(client, node, *id).await {
                    Ok(c) => copies.push((h.to_string(), c)),
                    Err(e) => v.push(format!("s{id} on {h}: {e}")),
                }
            }
            for (holder, copy) in &copies {
                let misplaced: Vec<&String> = copy
                    .keys()
                    .filter(|k| seahash::hash(k.as_bytes()) % shards != *id)
                    .take(5)
                    .collect();
                if !misplaced.is_empty() {
                    v.push(format!(
                        "s{id} on {holder} holds keys of other shards: {misplaced:?}"
                    ));
                }
            }
            if let Some((h0, c0)) = copies.first() {
                for (h, c) in copies.iter().skip(1) {
                    if c != c0 {
                        let only0 = c0.keys().filter(|k| !c.contains_key(*k)).count();
                        let only1 = c.keys().filter(|k| !c0.contains_key(*k)).count();
                        let differ = c0
                            .iter()
                            .filter(|(k, x)| c.get(*k).is_some_and(|y| y != *x))
                            .count();
                        v.push(format!(
                            "s{id}: the copies on {h0} and {h} disagree: {only0} key(s) only on {h0}, \
                             {only1} only on {h}, {differ} at another version ({} and {} documents)",
                            c0.len(),
                            c.len()
                        ));
                    }
                }
            }
        }
    }
    v
}
