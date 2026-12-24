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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    "shard-reshard-writer-kill",
    "shard-rebalance-kill",
    "shard-disk-loss",
    "shard-blobs-chaos",
    "shard-double-restart",
    "shard-stop-rebalance",
    "shard-columnar-chaos",
    "shard-timeseries-chaos",
    "shard-rich-types-chaos",
    "shard-sql-delete-chaos",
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
                "DELETE" => self.http.delete(url),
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
        // Kill the elected writer mid-reshard (not always n2), while
        // another node drives the migration request.
        "shard-reshard-writer-kill" => {
            let writer = current_writer(&client, 3).await?;
            let caller = (writer + 1) % 3;
            let migration = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .call_ready(
                            caller,
                            "PUT",
                            &format!("/_api/database/{DB}/collection/{COLL}/properties"),
                            Some(json!({"numShards": 8})),
                        )
                        .await
                })
            };
            tokio::time::sleep(Duration::from_millis(300)).await;
            load.live.lock().unwrap()[writer] = false;
            cluster.nodes[writer].kill().await?;
            report.stats["killed"] = json!(format!("n{}", writer + 1));
            let answered = migration.await.map_err(|e| e.to_string())?;
            note_call(report, "the migration the writer died in", answered);
            tokio::time::sleep(Duration::from_secs(20)).await;
            cluster.start(writer, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[writer] = true;
        }
        // Wipe a node's data directory and restart it empty with the same
        // node id: with 2 copies per shard, no acknowledged write may be
        // lost and the node must rebuild every copy it owns.
        "shard-disk-loss" => {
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
            report.stats["wiped"] = json!(victim_id);
            load.live.lock().unwrap()[victim] = false;
            cluster.nodes[victim].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[victim].data)?;
            std::fs::create_dir_all(&cluster.nodes[victim].data)?;
            tokio::time::sleep(Duration::from_secs(10)).await;
            cluster.start(victim, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[victim] = true;
        }
        // Real binary files (32 KiB) uploaded continuously to both a
        // replicated blob collection (`rep_files`) and a sharded RF=2 blob
        // collection (`sharded_files`) while n2 is SIGKILLed, wiped, and
        // restarted empty: every acknowledged file must download
        // byte-for-byte intact from every node afterwards.
        "shard-blobs-chaos" => {
            for body in [
                json!({"name": "rep_files", "type": "blob"}),
                json!({
                    "name": "sharded_files",
                    "type": "blob",
                    "numShards": 6,
                    "replicationFactor": 2
                }),
            ] {
                let r = client
                    .call_ready(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/collection"),
                        Some(body.clone()),
                    )
                    .await;
                if !matches!(&r, Ok((s, _)) if s.is_success()) {
                    return Err(format!("create blob collection {body}: {r:?}").into());
                }
            }
            let uploaded: Arc<Mutex<Vec<(&'static str, String, u64, usize)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let rep_refused = Arc::new(AtomicU64::new(0));
            let sharded_refused = Arc::new(AtomicU64::new(0));
            let stop_blobs = Arc::new(AtomicBool::new(false));
            let mut blob_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let uploaded = uploaded.clone();
                let rep_refused = rep_refused.clone();
                let sharded_refused = sharded_refused.clone();
                let stop_blobs = stop_blobs.clone();
                blob_tasks.push(tokio::spawn(async move {
                    let mut seq = 0u64;
                    while !stop_blobs.load(Ordering::SeqCst) {
                        for coll in ["rep_files", "sharded_files"] {
                            let id = (node as u64) * 100_000 + seq;
                            let payload = blob_payload(coll, id);
                            let token = match client.token(node).await {
                                Ok(t) => t,
                                Err(_) => {
                                    if coll == "rep_files" {
                                        rep_refused.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        sharded_refused.fetch_add(1, Ordering::Relaxed);
                                    }
                                    continue;
                                }
                            };
                            let part = reqwest::multipart::Part::bytes(payload)
                                .file_name(format!("{coll}-{id}.bin"))
                                .mime_str("application/octet-stream")
                                .unwrap();
                            let form = reqwest::multipart::Form::new().part("file", part);
                            let resp = client
                                .http
                                .post(format!("{}/_api/blob/{DB}/{coll}", client.urls[node]))
                                .bearer_auth(token)
                                .multipart(form)
                                .send()
                                .await;
                            match resp {
                                Ok(r) if r.status().is_success() => {
                                    if let Ok(body) = r.json::<Value>().await {
                                        if let Some(key) = body["_key"].as_str() {
                                            uploaded.lock().unwrap().push((
                                                coll,
                                                key.to_string(),
                                                id,
                                                node,
                                            ));
                                        }
                                    }
                                }
                                _ => {
                                    if coll == "rep_files" {
                                        rep_refused.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        sharded_refused.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }));
            }
            // Verify B1 regression guard: resharding a blob collection must
            // return 400 Bad Request mentioning blob resharding, and leave
            // the sharding table at 6 shards (checked via GET .../sharding).
            let reshard_try = client
                .call_ready(
                    0,
                    "PUT",
                    &format!("/_api/database/{DB}/collection/sharded_files/properties"),
                    Some(json!({"numShards": 8})),
                )
                .await;
            match reshard_try {
                Ok((s, body))
                    if s == StatusCode::BAD_REQUEST
                        && body.to_string().contains("resharding blob collection") =>
                {
                    report
                        .notes
                        .push(format!("blob_reshard_guard=400 ({body})"));
                }
                other => {
                    report.violations.push(format!(
                        "B1 regression: expected 400 'resharding blob collection' on blob reshard, got {other:?}"
                    ));
                }
            }
            match placement_for(&client, 0, "sharded_files").await {
                Ok(t) if t.len() == 6 => {}
                other => {
                    report.violations.push(format!(
                        "B1 regression: expected sharded_files to remain at 6 shards, got {other:?}"
                    ));
                }
            }
            // Let initial files land on all three nodes.
            tokio::time::sleep(Duration::from_secs(3)).await;
            // SIGKILL n2, wipe its disk, keep uploading on n1 and n3.
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            report.stats["wiped"] = json!("n2");
            tokio::time::sleep(Duration::from_secs(6)).await;
            // Restart n2 empty and let uploads keep flowing.
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            tokio::time::sleep(Duration::from_secs(6)).await;
            stop_blobs.store(true, Ordering::SeqCst);
            for t in blob_tasks {
                let _ = t.await;
            }
            // Give replication/rebalance time to catch up.
            tokio::time::sleep(Duration::from_secs(15)).await;
            let files = uploaded.lock().unwrap().clone();
            let mut rep_ok = 0u64;
            let mut sharded_ok = 0u64;
            let mut rep_fail = 0u64;
            let mut sharded_fail = 0u64;
            for (coll, key, id, origin) in &files {
                let expected = blob_payload(coll, *id);
                let mut all_ok = true;
                for node in 0..3 {
                    let token = match client.token(node).await {
                        Ok(t) => t,
                        Err(e) => {
                            report.violations.push(format!(
                                "{coll} {key} (origin n{}): login on n{} failed: {e}",
                                origin + 1,
                                node + 1
                            ));
                            all_ok = false;
                            continue;
                        }
                    };
                    let r = client
                        .http
                        .get(format!("{}/_api/blob/{DB}/{coll}/{key}", client.urls[node]))
                        .bearer_auth(token)
                        .send()
                        .await;
                    match r {
                        Ok(resp) if resp.status().is_success() => {
                            let bytes = resp.bytes().await.unwrap_or_default();
                            if bytes.as_ref() != expected.as_slice() {
                                report.violations.push(format!(
                                    "{coll} {key} (origin n{}): byte mismatch on n{} ({} vs {} bytes)",
                                    origin + 1,
                                    node + 1,
                                    bytes.len(),
                                    expected.len()
                                ));
                                all_ok = false;
                            }
                        }
                        Ok(resp) => {
                            report.violations.push(format!(
                                "{coll} {key} (origin n{}): HTTP {} on n{}",
                                origin + 1,
                                resp.status(),
                                node + 1
                            ));
                            all_ok = false;
                        }
                        Err(e) => {
                            report.violations.push(format!(
                                "{coll} {key} (origin n{}): download error on n{}: {e}",
                                origin + 1,
                                node + 1
                            ));
                            all_ok = false;
                        }
                    }
                }
                if *coll == "rep_files" {
                    if all_ok {
                        rep_ok += 1;
                    } else {
                        rep_fail += 1;
                    }
                } else if all_ok {
                    sharded_ok += 1;
                } else {
                    sharded_fail += 1;
                }
            }
            let r_ref = rep_refused.load(Ordering::Relaxed);
            let s_ref = sharded_refused.load(Ordering::Relaxed);
            let multi_ok = files
                .iter()
                .filter(|(c, _, id, _)| *c == "sharded_files" && *id % 10 == 0)
                .count();
            if rep_ok == 0 || sharded_ok == 0 || multi_ok == 0 {
                report.violations.push(format!(
                    "vacuous shard-blobs-chaos run: rep_ok={rep_ok} sharded_ok={sharded_ok} multi_chunk_sharded={multi_ok}"
                ));
            }
            // True zero-fallback physical chunk check for sharded_files on
            // every holder via `/_internal/blob/replicate/.../chunk/{idx}`.
            let secret_path = cluster.nodes[0].data.parent().unwrap().join("keyfile");
            let secret = std::fs::read_to_string(&secret_path)?.trim().to_string();
            let blob_table = placement_for(&client, 0, "sharded_files").await?;
            let sharded_list: Vec<(String, u64)> = files
                .iter()
                .filter(|(c, _, _, _)| *c == "sharded_files")
                .map(|(_, k, id, _)| (k.clone(), *id))
                .collect();
            let (phys_ok, phys_fail) =
                verify_physical_blob_chunks(&client, &secret, &blob_table, &sharded_list, report)
                    .await;
            report.notes.push(format!(
                "blobs_uploaded={} multi_chunk_sharded={multi_ok} rep_files_ok={rep_ok} rep_files_fail={rep_fail} rep_refused={r_ref} sharded_files_ok={sharded_ok} sharded_files_fail={sharded_fail} sharded_refused={s_ref} physical_chunks_ok={phys_ok} physical_chunks_fail={phys_fail}",
                files.len()
            ));
            report.stats["blobs_uploaded"] = json!(files.len());
            report.stats["rep_files_verified_all_nodes"] = json!(rep_ok);
            report.stats["rep_files_failed"] = json!(rep_fail);
            report.stats["rep_files_refused"] = json!(r_ref);
            report.stats["sharded_files_verified_all_nodes"] = json!(sharded_ok);
            report.stats["sharded_files_failed"] = json!(sharded_fail);
            report.stats["sharded_files_refused"] = json!(s_ref);
        }
        // Double restart mid-recovery: wipe n2, restart it, SIGKILL it
        // again 500 ms later while recovery is in progress, then restart it
        // to verify the durable `.started_empty` marker prevents a partial
        // primary from wiping surviving replicas.
        "shard-double-restart" => {
            let marker = cluster.nodes[1].data.join(".started_empty");
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            report.stats["wiped"] = json!("n2");
            tokio::time::sleep(Duration::from_secs(4)).await;
            cluster.start(1, &http).await?;
            let marker_present_at_kill = marker.exists();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let marker_present_after_500ms = marker.exists();
            cluster.nodes[1].kill().await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            // Wait up to 30 s for `.started_empty` to be cleared once recovery finishes.
            let clear_deadline = Instant::now() + Duration::from_secs(30);
            while marker.exists() && Instant::now() < clear_deadline {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let marker_cleared = !marker.exists();
            if !marker_cleared {
                report
                    .violations
                    .push("n2 .started_empty marker was not cleared within 30 s".to_string());
            }
            report.notes.push(format!(
                "marker_at_restart={marker_present_at_kill} marker_at_second_kill={marker_present_after_500ms} marker_cleared={marker_cleared}"
            ));
        }
        // Stop n3 cleanly (SIGTERM) and leave it down past the eviction
        // threshold: verify that BOTH `items` and `sharded_files` (blobs)
        // rebalance onto {n1, n2} with 2 live holders per shard, AND verify
        // every physical blob shard copy directly on BOTH n1 and n2 without
        // replica fallback (including 1.2 MiB multi-chunk files).
        "shard-stop-rebalance" => {
            let r = client
                .call_ready(
                    0,
                    "POST",
                    &format!("/_api/database/{DB}/collection"),
                    Some(json!({
                        "name": "sharded_files",
                        "type": "blob",
                        "numShards": 6,
                        "replicationFactor": 2
                    })),
                )
                .await;
            if !matches!(&r, Ok((s, _)) if s.is_success()) {
                return Err(format!("create sharded_files: {r:?}").into());
            }
            let uploaded: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
            let stop_blobs = Arc::new(AtomicBool::new(false));
            let mut blob_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let uploaded = uploaded.clone();
                let stop_blobs = stop_blobs.clone();
                blob_tasks.push(tokio::spawn(async move {
                    let mut seq = 0u64;
                    while !stop_blobs.load(Ordering::SeqCst) {
                        let id = (node as u64) * 100_000 + seq;
                        let payload = blob_payload("sharded_files", id);
                        let token = match client.token(node).await {
                            Ok(t) => t,
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        };
                        let part = reqwest::multipart::Part::bytes(payload)
                            .file_name(format!("sf-{id}.bin"))
                            .mime_str("application/octet-stream")
                            .unwrap();
                        let form = reqwest::multipart::Form::new().part("file", part);
                        let resp = client
                            .http
                            .post(format!(
                                "{}/_api/blob/{DB}/sharded_files",
                                client.urls[node]
                            ))
                            .bearer_auth(token)
                            .multipart(form)
                            .send()
                            .await;
                        if let Ok(r) = resp {
                            if r.status().is_success() {
                                if let Ok(body) = r.json::<Value>().await {
                                    if let Some(key) = body["_key"].as_str() {
                                        uploaded.lock().unwrap().push((key.to_string(), id));
                                    }
                                }
                            }
                        }
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                }));
            }
            tokio::time::sleep(Duration::from_secs(4)).await;
            // Confirm n3 actually held shards in both collections before stop.
            let before_items = placement_for(&client, 0, COLL).await?;
            let before_blobs = placement_for(&client, 0, "sharded_files").await?;
            let n3_items = before_items
                .values()
                .filter(|(p, rs)| p == "n3" || rs.iter().any(|r| r == "n3"))
                .count();
            let n3_blobs = before_blobs
                .values()
                .filter(|(p, rs)| p == "n3" || rs.iter().any(|r| r == "n3"))
                .count();
            if n3_items == 0 || n3_blobs == 0 {
                report.violations.push(format!(
                    "precondition failed: n3 held {n3_items} items shards and {n3_blobs} blob shards before stop"
                ));
            }
            // Stop n3 cleanly and assert SIGTERM succeeded (no SIGKILL fallback).
            load.live.lock().unwrap()[2] = false;
            let clean_stop = cluster.nodes[2].stop(Duration::from_secs(30)).await?;
            if !clean_stop {
                report
                    .violations
                    .push("n3 did not stop cleanly within 30 s of SIGTERM".to_string());
            }
            members.retain(|n| *n != 2);
            tokio::time::sleep(Duration::from_secs(20)).await;
            stop_blobs.store(true, Ordering::SeqCst);
            for t in blob_tasks {
                let _ = t.await;
            }
            // Wait up to 30 s for both tables to converge on 2 live holders
            // ({n1, n2}) per shard with no reference to n3.
            let wait_start = Instant::now();
            let mut rebalanced = false;
            let mut items_t1 = BTreeMap::new();
            let mut blobs_t1 = BTreeMap::new();
            while wait_start.elapsed() < Duration::from_secs(30) {
                let it1 = placement_for(&client, 0, COLL).await.ok();
                let it2 = placement_for(&client, 1, COLL).await.ok();
                let bt1 = placement_for(&client, 0, "sharded_files").await.ok();
                let bt2 = placement_for(&client, 1, "sharded_files").await.ok();
                let ok_table = |t: &BTreeMap<u64, (String, Vec<String>)>| {
                    t.len() == 6
                        && t.values().all(|(p, rs)| {
                            let mut h = rs.clone();
                            h.push(p.clone());
                            h.sort();
                            h == vec!["n1".to_string(), "n2".to_string()]
                        })
                };
                if let (Some(a), Some(b), Some(c), Some(d)) = (it1, it2, bt1, bt2) {
                    items_t1 = a.clone();
                    blobs_t1 = c.clone();
                    if a == b && c == d && ok_table(&a) && ok_table(&c) {
                        rebalanced = true;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if !rebalanced {
                report.violations.push(format!(
                    "shards did not rebalance onto {{n1, n2}} with RF=2 after stopping n3: items={items_t1:?} blobs={blobs_t1:?}"
                ));
            }
            // Verify EVERY acknowledged blob chunk strictly locally on BOTH
            // physical holders (n1 and n2) via `/_internal/blob/replicate/.../chunk/{idx}`
            // — ZERO cluster fallback.
            let secret_path = cluster.nodes[0].data.parent().unwrap().join("keyfile");
            let secret = std::fs::read_to_string(&secret_path)?.trim().to_string();
            let files = uploaded.lock().unwrap().clone();
            let multi_count = files.iter().filter(|(_, id)| *id % 10 == 0).count();
            if files.is_empty() || multi_count == 0 {
                report.violations.push(format!(
                    "vacuous shard-stop-rebalance run: blobs_uploaded={} multi_chunk={multi_count}",
                    files.len()
                ));
            }
            let (copies_ok, copies_fail) =
                verify_physical_blob_chunks(&client, &secret, &blobs_t1, &files, report).await;
            report.notes.push(format!(
                "rebalanced={rebalanced} n3_items_before={n3_items} n3_blobs_before={n3_blobs} clean_stop={clean_stop} blobs_uploaded={} multi_chunk={multi_count} physical_chunks_ok={copies_ok} physical_copies_fail={copies_fail}",
                files.len()
            ));
        }
        // Replicated (`rep_col`) and sharded RF=2 (`sh_col`) columnar
        // collections under SIGKILL + disk wipe + empty restart of n2:
        // every acknowledged 10-row batch must be readable whole with exact
        // values and zero duplicates on all three nodes after recovery.
        "shard-columnar-chaos" => {
            for body in [
                json!({
                    "name": "rep_col",
                    "columns": [
                        {"name": "k", "type": "string"},
                        {"name": "b", "type": "string"},
                        {"name": "v", "type": "int64"}
                    ]
                }),
                json!({
                    "name": "sh_col",
                    "columns": [
                        {"name": "k", "type": "string"},
                        {"name": "b", "type": "string"},
                        {"name": "v", "type": "int64"}
                    ],
                    "num_shards": 6,
                    "shard_key": "k",
                    "replication_factor": 2
                }),
            ] {
                let r = client
                    .call_ready(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/columnar"),
                        Some(body.clone()),
                    )
                    .await;
                if !matches!(&r, Ok((s, _)) if s.is_success()) {
                    return Err(format!("create columnar {body}: {r:?}").into());
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            const BATCH: i64 = 10;
            let rep_acked: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let sh_acked: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let rep_refused = Arc::new(AtomicU64::new(0));
            let sh_refused = Arc::new(AtomicU64::new(0));
            let stop_col = Arc::new(AtomicBool::new(false));
            let mut col_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let rep_acked = rep_acked.clone();
                let sh_acked = sh_acked.clone();
                let rep_refused = rep_refused.clone();
                let sh_refused = sh_refused.clone();
                let stop_col = stop_col.clone();
                col_tasks.push(tokio::spawn(async move {
                    let mut seq = 0i64;
                    while !stop_col.load(Ordering::SeqCst) {
                        for coll in ["rep_col", "sh_col"] {
                            let batch_id = format!("n{}-{seq}", node + 1);
                            let rows: Vec<Value> = (0..BATCH)
                                .map(|i| {
                                    json!({
                                        "k": format!("{batch_id}-{i}"),
                                        "b": batch_id,
                                        "v": seq * 100 + i
                                    })
                                })
                                .collect();
                            let r = client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/columnar/{coll}/insert"),
                                    Some(json!({"rows": rows})),
                                )
                                .await;
                            match r {
                                Ok((s, _)) if s.is_success() => {
                                    if coll == "rep_col" {
                                        rep_acked.lock().unwrap().push((batch_id, seq));
                                    } else {
                                        sh_acked.lock().unwrap().push((batch_id, seq));
                                    }
                                }
                                _ => {
                                    if coll == "rep_col" {
                                        rep_refused.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        sh_refused.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                }));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            // SIGKILL n2, wipe its disk, keep inserting on n1 and n3.
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            // Restart n2 empty and keep inserting.
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            tokio::time::sleep(Duration::from_secs(6)).await;
            stop_col.store(true, Ordering::SeqCst);
            for t in col_tasks {
                let _ = t.await;
            }
            // Wait for recovery/convergence.
            tokio::time::sleep(Duration::from_secs(20)).await;
            let rep_list = rep_acked.lock().unwrap().clone();
            let sh_list = sh_acked.lock().unwrap().clone();
            let r_ref = rep_refused.load(Ordering::Relaxed);
            let s_ref = sh_refused.load(Ordering::Relaxed);
            if rep_list.is_empty() || sh_list.is_empty() {
                report.violations.push(format!(
                    "vacuous shard-columnar-chaos run: rep_acked={} sh_acked={}",
                    rep_list.len(),
                    sh_list.len()
                ));
            }
            let mut rep_missing = 0u64;
            let mut sh_missing = 0u64;
            // 1. Direct zero-fallback physical shard check BEFORE any logical gather() read!
            //    This verifies every shard physically exists on at least RF=2 holders
            //    and that all holders agree on its rows (without gather() masking missing copies).
            let mut phys_ok_shards = 0u64;
            let mut phys_copies_checked = 0u64;
            let mut phys_mismatches = 0u64;
            let mut phys_detail: Vec<String> = Vec::new();
            let secret_path = cluster.nodes[0].data.parent().unwrap().join("keyfile");
            let secret = std::fs::read_to_string(&secret_path)?.trim().to_string();
            for shard in 0..6u64 {
                let phys = format!("sh_col_s{shard}");
                let mut holder_bytes: Vec<(usize, Vec<u8>)> = Vec::new();
                for node in 0..3usize {
                    let url = format!(
                        "{}/_api/database/{DB}/columnar/{phys}/rows",
                        client.urls[node]
                    );
                    if let Ok(resp) = client
                        .http
                        .get(&url)
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", &secret)
                        .send()
                        .await
                    {
                        if resp.status().is_success() {
                            if let Ok(bytes) = resp.bytes().await {
                                holder_bytes.push((node, bytes.to_vec()));
                            }
                        }
                    }
                }
                phys_copies_checked += holder_bytes.len() as u64;
                let summary: Vec<String> = holder_bytes
                    .iter()
                    .map(|(n, b)| format!("n{}={}", n + 1, b.len()))
                    .collect();
                phys_detail.push(format!("s{shard}:[{}]", summary.join(",")));
                if holder_bytes.len() < 2 {
                    report.violations.push(format!(
                        "{phys}: only {} holder(s) have physical shard (expected >= 2 for RF=2)",
                        holder_bytes.len()
                    ));
                } else {
                    let (_, ref first) = holder_bytes[0];
                    let mut diverged = false;
                    for (node, ref bytes) in &holder_bytes[1..] {
                        if bytes != first {
                            diverged = true;
                            phys_mismatches += 1;
                            report.violations.push(format!(
                                "{phys}: physical shard bytes mismatch between n{} ({} B) and n{} ({} B)",
                                holder_bytes[0].0 + 1,
                                first.len(),
                                node + 1,
                                bytes.len()
                            ));
                        }
                    }
                    if !diverged {
                        phys_ok_shards += 1;
                    }
                }
            }
            // 2. Verify fold_shard() via COLLECT aggregation on every node (including restarted n2).
            let mut collect_ok = 0u64;
            let mut collect_counts: Vec<(usize, i64)> = Vec::new();
            for node in 0..3usize {
                let r = client
                    .call(
                        node,
                        "POST",
                        &format!("/_api/database/{DB}/cursor"),
                        Some(json!({
                            "query": "FOR r IN `sh_col` COLLECT AGGREGATE c = COUNT(1) RETURN c",
                            "batchSize": 10
                        })),
                    )
                    .await;
                match r {
                    Ok((s, body)) if s.is_success() => {
                        let c = body["result"][0].as_i64().unwrap_or(-1);
                        collect_counts.push((node, c));
                        collect_ok += 1;
                    }
                    _ => {
                        report.violations.push(format!(
                            "sh_col COLLECT failed on n{}: {r:?}",
                            node + 1
                        ));
                    }
                }
            }
            if collect_counts.len() == 3
                && (collect_counts[0].1 != collect_counts[1].1
                    || collect_counts[0].1 != collect_counts[2].1)
            {
                report.violations.push(format!(
                    "sh_col COLLECT counts disagree across nodes: {collect_counts:?}"
                ));
            }
            // 3. Logical full-row verification on every node.
            for (coll, expected_batches, missing_counter) in [
                ("rep_col", &rep_list, &mut rep_missing),
                ("sh_col", &sh_list, &mut sh_missing),
            ] {
                for node in 0..3 {
                    let r = client
                        .call(
                            node,
                            "POST",
                            &format!("/_api/database/{DB}/cursor"),
                            Some(json!({
                                "query": format!("FOR r IN `{coll}` RETURN [r.b, r.k, r.v]"),
                                "batchSize": 100_000
                            })),
                        )
                        .await;
                    let Ok((s, body)) = r else {
                        report
                            .violations
                            .push(format!("{coll} query failed on n{}: {r:?}", node + 1));
                        continue;
                    };
                    if !s.is_success() {
                        report
                            .violations
                            .push(format!("{coll} query HTTP {s} on n{}: {body}", node + 1));
                        continue;
                    }
                    let mut seen: HashMap<String, i64> = HashMap::new();
                    let mut dups = 0u64;
                    for row in body["result"].as_array().cloned().unwrap_or_default() {
                        let k = row[1].as_str().unwrap_or_default().to_string();
                        let v = row[2].as_i64().unwrap_or(-1);
                        if seen.insert(k, v).is_some() {
                            dups += 1;
                        }
                    }
                    if dups > 0 {
                        report
                            .violations
                            .push(format!("{coll} on n{}: {dups} duplicate row(s)", node + 1));
                    }
                    let mut lost_for_node = 0u64;
                    let mut bad_val = 0u64;
                    for (batch_id, seq) in expected_batches {
                        for i in 0..BATCH {
                            let k = format!("{batch_id}-{i}");
                            match seen.get(&k) {
                                Some(&v) if v == seq * 100 + i => {}
                                Some(_) => bad_val += 1,
                                None => lost_for_node += 1,
                            }
                        }
                    }
                    if lost_for_node > 0 {
                        *missing_counter += lost_for_node;
                        report.violations.push(format!(
                            "{coll} on n{}: {lost_for_node} acknowledged row(s) missing (of {})",
                            node + 1,
                            expected_batches.len() * BATCH as usize
                        ));
                    }
                    if bad_val > 0 {
                        report.violations.push(format!(
                            "{coll} on n{}: {bad_val} row(s) with wrong value",
                            node + 1
                        ));
                    }
                }
            }
            report.notes.push(format!(
                "rep_batches_acked={} rep_refused={r_ref} rep_missing={rep_missing} sh_batches_acked={} sh_refused={s_ref} sh_missing={sh_missing} phys_ok={phys_ok_shards}/6 phys_copies={phys_copies_checked} phys_mismatches={phys_mismatches} collect_ok={collect_ok}/3 phys={}",
                rep_list.len(),
                sh_list.len(),
                phys_detail.join(" ")
            ));
        }
        "shard-timeseries-chaos" => {
            for body in [
                json!({
                    "name": "rep_ts",
                    "type": "timeseries"
                }),
                json!({
                    "name": "sh_ts",
                    "type": "timeseries",
                    "numShards": 6,
                    "replicationFactor": 2
                }),
            ] {
                let r = client
                    .call_ready(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/collection"),
                        Some(body.clone()),
                    )
                    .await;
                if !matches!(&r, Ok((s, _)) if s.is_success()) {
                    return Err(format!("create timeseries {body}: {r:?}").into());
                }
            }
            // Declare column_blocks on n1 for rep_ts (node-local accelerator).
            let r = client
                .call_ready(
                    0,
                    "PUT",
                    &format!("/_api/database/{DB}/collection/rep_ts/blocks"),
                    Some(json!({"time": "ts", "fields": ["sensor", "value"]})),
                )
                .await;
            if !matches!(&r, Ok((s, _)) if s.is_success()) {
                return Err(format!("setup rep_ts column blocks: {r:?}").into());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            const BATCH: i64 = 10;
            let rep_acked: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let sh_acked: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let rep_refused = Arc::new(AtomicU64::new(0));
            let sh_refused = Arc::new(AtomicU64::new(0));
            let sh_nokey_acked = Arc::new(AtomicU64::new(0));
            let sealed_ok = Arc::new(AtomicU64::new(0));
            let stop_ts = Arc::new(AtomicBool::new(false));
            let mut ts_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let rep_acked = rep_acked.clone();
                let sh_acked = sh_acked.clone();
                let rep_refused = rep_refused.clone();
                let sh_refused = sh_refused.clone();
                let sh_nokey_acked = sh_nokey_acked.clone();
                let sealed_ok = sealed_ok.clone();
                let stop_ts = stop_ts.clone();
                ts_tasks.push(tokio::spawn(async move {
                    let mut seq = 0i64;
                    while !stop_ts.load(Ordering::SeqCst) {
                        for coll in ["rep_ts", "sh_ts"] {
                            let batch_id = format!("n{}-{seq}", node + 1);
                            let ts_base = 1_700_000_000_000i64 + seq * 1_000;
                            let r = client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/cursor"),
                                    Some(json!({
                                        "query": format!("FOR i IN 0..{} INSERT {{_key: CONCAT(@b, '-', i), b: @b, ts: @ts + i, sensor: CONCAT('s', (@seq + i) % 4), value: @seq * 100 + i}} INTO `{coll}`", BATCH - 1),
                                        "bindVars": {
                                            "b": batch_id,
                                            "ts": ts_base,
                                            "seq": seq
                                        }
                                    })),
                                )
                                .await;
                            match r {
                                Ok((s, _)) if s.is_success() => {
                                    if coll == "rep_ts" {
                                        rep_acked.lock().unwrap().push((batch_id, seq));
                                    } else {
                                        sh_acked.lock().unwrap().push((batch_id, seq));
                                    }
                                }
                                _ => {
                                    if coll == "rep_ts" {
                                        rep_refused.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        sh_refused.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        // Also exercise the real ShardCoordinator batch path (no explicit `_key`).
                        if seq % 2 == 1 {
                            let nk_batch_id = format!("nk-n{}-{seq}", node + 1);
                            let ts_base = 1_700_000_000_000i64 + seq * 1_000;
                            let r = client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/cursor"),
                                    Some(json!({
                                        "query": "FOR i IN 0..4 INSERT {b: @b, ts: @ts + i, sensor: CONCAT('nk', i), value: @seq * 100 + i} INTO `sh_ts`",
                                        "bindVars": {
                                            "b": nk_batch_id,
                                            "ts": ts_base,
                                            "seq": seq
                                        }
                                    })),
                                )
                                .await;
                            if matches!(&r, Ok((s, _)) if s.is_success()) {
                                sh_nokey_acked.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        if node == 0 && seq % 4 == 3 {
                            let r = client
                                .call(
                                    0,
                                    "POST",
                                    &format!("/_api/database/{DB}/collection/rep_ts/blocks/seal"),
                                    None,
                                )
                                .await;
                            if matches!(&r, Ok((s, _)) if s.is_success()) {
                                sealed_ok.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                }));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            // SIGKILL n2, wipe its disk, keep inserting on n1 and n3.
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            // Restart n2 empty and keep inserting on all 3 nodes.
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            tokio::time::sleep(Duration::from_secs(6)).await;
            stop_ts.store(true, Ordering::SeqCst);
            for t in ts_tasks {
                let _ = t.await;
            }
            // Wait for recovery and convergence.
            tokio::time::sleep(Duration::from_secs(20)).await;
            let rep_list = rep_acked.lock().unwrap().clone();
            let sh_list = sh_acked.lock().unwrap().clone();
            let r_ref = rep_refused.load(Ordering::Relaxed);
            let s_ref = sh_refused.load(Ordering::Relaxed);
            let seals = sealed_ok.load(Ordering::Relaxed);
            let nk_acked = sh_nokey_acked.load(Ordering::Relaxed);
            if rep_list.is_empty() || sh_list.is_empty() || nk_acked == 0 {
                report.violations.push(format!(
                    "vacuous shard-timeseries-chaos run: rep_acked={} sh_acked={} sh_nokey_acked={nk_acked}",
                    rep_list.len(),
                    sh_list.len()
                ));
            }
            // 1. Verify collection type == "timeseries" survived recovery on every node.
            let mut types_ok = 0u64;
            for node in 0..3usize {
                let r = client
                    .call(
                        node,
                        "GET",
                        &format!("/_api/database/{DB}/collection"),
                        None,
                    )
                    .await;
                if let Ok((s, body)) = r {
                    if s.is_success() {
                        let arr = body["collections"]
                            .as_array()
                            .or_else(|| body.as_array())
                            .cloned()
                            .unwrap_or_default();
                        for coll in ["rep_ts", "sh_ts"] {
                            let found = arr.iter().find(|c| c["name"].as_str() == Some(coll));
                            match found.and_then(|c| c["type"].as_str()) {
                                Some("timeseries") => types_ok += 1,
                                other => report.violations.push(format!(
                                    "{coll} on n{}: expected type=timeseries after recovery, got {other:?}",
                                    node + 1
                                )),
                            }
                        }
                    } else {
                        report.violations.push(format!(
                            "collections list HTTP {s} on n{}: {body}",
                            node + 1
                        ));
                    }
                } else {
                    report.violations.push(format!(
                        "collections list failed on n{}: {r:?}",
                        node + 1
                    ));
                }
            }
            // 2. Verify rep_ts column_blocks status is intact on n1.
            let mut blocks_sealed = 0i64;
            if let Ok((s, body)) = client
                .call(
                    0,
                    "GET",
                    &format!("/_api/database/{DB}/collection/rep_ts/blocks"),
                    None,
                )
                .await
            {
                if s.is_success() {
                    blocks_sealed = body["blocks"].as_i64().unwrap_or(0);
                    if blocks_sealed == 0 && seals > 0 {
                        report.violations.push(
                            "rep_ts on n1: expected sealed column blocks > 0".to_string(),
                        );
                    }
                } else {
                    report
                        .violations
                        .push(format!("rep_ts blocks status HTTP {s} on n1: {body}"));
                }
            }
            // 3. Direct physical shard verification for sh_ts against placement table.
            let ts_table = placement_for(&client, 0, "sh_ts").await?;
            let mut phys_ok_shards = 0u64;
            let mut phys_mismatches = 0u64;
            let mut phys_detail: Vec<String> = Vec::new();
            for shard in 0..6u64 {
                let phys = format!("sh_ts_s{shard}");
                let Some((p, rs)) = ts_table.get(&shard) else {
                    report
                        .violations
                        .push(format!("{phys}: missing from sh_ts placement table"));
                    continue;
                };
                let holders: Vec<usize> = std::iter::once(p)
                    .chain(rs.iter())
                    .filter_map(|id| node_index(id))
                    .collect();
                if holders.len() < 2 {
                    report.violations.push(format!(
                        "{phys}: expected >= 2 holders for RF=2, got {}",
                        holders.len()
                    ));
                    continue;
                }
                let mut holder_maps: Vec<(usize, HashMap<String, i64>)> = Vec::new();
                for node in &holders {
                    let r = client
                        .call(
                            *node,
                            "POST",
                            &format!("/_api/database/{DB}/cursor"),
                            Some(json!({
                                "query": format!("FOR d IN `{phys}` RETURN [d._key, d.value]"),
                                "batchSize": 100_000
                            })),
                        )
                        .await;
                    match r {
                        Ok((s, body)) if s.is_success() => {
                            let mut map = HashMap::new();
                            for row in body["result"].as_array().cloned().unwrap_or_default() {
                                if let (Some(k), Some(v)) = (row[0].as_str(), row[1].as_i64()) {
                                    map.insert(k.to_string(), v);
                                }
                            }
                            holder_maps.push((*node, map));
                        }
                        _ => {
                            report.violations.push(format!(
                                "{phys} direct query failed on holder n{}: {r:?}",
                                node + 1
                            ));
                        }
                    }
                }
                let summary: Vec<String> = holder_maps
                    .iter()
                    .map(|(n, m)| format!("n{}={}", n + 1, m.len()))
                    .collect();
                phys_detail.push(format!("s{shard}:[{}]", summary.join(",")));
                if holder_maps.len() == holders.len() {
                    let (_, ref first) = holder_maps[0];
                    let mut diverged = false;
                    for (node, ref map) in &holder_maps[1..] {
                        if map != first {
                            diverged = true;
                            phys_mismatches += 1;
                            report.violations.push(format!(
                                "{phys}: holder divergence between n{} ({} pts) and n{} ({} pts)",
                                holder_maps[0].0 + 1,
                                first.len(),
                                node + 1,
                                map.len()
                            ));
                        }
                    }
                    if !diverged {
                        phys_ok_shards += 1;
                    }
                }
            }
            // 4. Logical full-point verification across all 3 nodes.
            let mut rep_missing = 0u64;
            let mut sh_missing = 0u64;
            for (coll, expected_batches, missing_counter) in [
                ("rep_ts", &rep_list, &mut rep_missing),
                ("sh_ts", &sh_list, &mut sh_missing),
            ] {
                for node in 0..3 {
                    let r = client
                        .call(
                            node,
                            "POST",
                            &format!("/_api/database/{DB}/cursor"),
                            Some(json!({
                                "query": format!("FOR d IN `{coll}` RETURN [d._key, d.value]"),
                                "batchSize": 100_000
                            })),
                        )
                        .await;
                    let Ok((s, body)) = r else {
                        report
                            .violations
                            .push(format!("{coll} query failed on n{}: {r:?}", node + 1));
                        continue;
                    };
                    if !s.is_success() {
                        report
                            .violations
                            .push(format!("{coll} query HTTP {s} on n{}: {body}", node + 1));
                        continue;
                    }
                    let mut seen: HashMap<String, i64> = HashMap::new();
                    let mut dups = 0u64;
                    for row in body["result"].as_array().cloned().unwrap_or_default() {
                        let k = row[0].as_str().unwrap_or_default().to_string();
                        let v = row[1].as_i64().unwrap_or(-1);
                        if seen.insert(k, v).is_some() {
                            dups += 1;
                        }
                    }
                    if dups > 0 {
                        report
                            .violations
                            .push(format!("{coll} on n{}: {dups} duplicate point(s)", node + 1));
                    }
                    let mut lost_for_node = 0u64;
                    let mut bad_val = 0u64;
                    for (batch_id, seq) in expected_batches {
                        for i in 0..BATCH {
                            let k = format!("{batch_id}-{i}");
                            match seen.get(&k) {
                                Some(&v) if v == seq * 100 + i => {}
                                Some(_) => bad_val += 1,
                                None => lost_for_node += 1,
                            }
                        }
                    }
                    if lost_for_node > 0 {
                        *missing_counter += lost_for_node;
                        report.violations.push(format!(
                            "{coll} on n{}: {lost_for_node} acknowledged point(s) missing (of {})",
                            node + 1,
                            expected_batches.len() * BATCH as usize
                        ));
                    }
                    if bad_val > 0 {
                        report.violations.push(format!(
                            "{coll} on n{}: {bad_val} point(s) with wrong value",
                            node + 1
                        ));
                    }
                }
            }
            report.notes.push(format!(
                "rep_batches_acked={} rep_refused={r_ref} rep_missing={rep_missing} sh_batches_acked={} sh_nokey_batches_acked={nk_acked} sh_refused={s_ref} sh_missing={sh_missing} types_ok={types_ok}/6 seals={seals} blocks_sealed={blocks_sealed} phys_ok={phys_ok_shards}/6 phys_mismatches={phys_mismatches} phys={}",
                rep_list.len(),
                sh_list.len(),
                phys_detail.join(" ")
            ));
        }
        "shard-rich-types-chaos" => {
            for body in [
                json!({"name": "edges", "type": "edge"}),
                json!({"name": "docs_vec", "type": "document"}),
            ] {
                let r = client
                    .call_ready(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/collection"),
                        Some(body.clone()),
                    )
                    .await;
                if !matches!(&r, Ok((s, _)) if s.is_success()) {
                    return Err(format!("create {body}: {r:?}").into());
                }
            }
            let r = client
                .call_ready(
                    0,
                    "POST",
                    &format!("/_api/database/{DB}/vector/docs_vec"),
                    Some(json!({
                        "name": "vec_idx",
                        "field": "embedding",
                        "dimension": 4,
                        "metric": "cosine"
                    })),
                )
                .await;
            if !matches!(&r, Ok((s, _)) if s.is_success()) {
                return Err(format!("create vector index: {r:?}").into());
            }
            let r = client
                .call_ready(
                    0,
                    "POST",
                    &format!("/_api/database/{DB}/index/docs_vec"),
                    Some(json!({
                        "name": "ft_idx",
                        "field": "body",
                        "type": "fulltext"
                    })),
                )
                .await;
            if !matches!(&r, Ok((s, _)) if s.is_success()) {
                return Err(format!("create fulltext index: {r:?}").into());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;

            let edges_acked: Arc<Mutex<Vec<(String, String, String)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let vec_acked: Arc<Mutex<Vec<(String, String, [f64; 4])>>> =
                Arc::new(Mutex::new(Vec::new()));
            let stop_rich = Arc::new(AtomicBool::new(false));
            let mut rich_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let edges_acked = edges_acked.clone();
                let vec_acked = vec_acked.clone();
                let stop_rich = stop_rich.clone();
                rich_tasks.push(tokio::spawn(async move {
                    let mut seq = 0u64;
                    while !stop_rich.load(Ordering::SeqCst) {
                        let key = format!("e-n{}-{seq}", node + 1);
                        let from = format!("docs_vec/v-n{}-{seq}", node + 1);
                        let to = format!("docs_vec/v-n{}-{}", node + 1, seq.saturating_sub(1));
                        if matches!(
                            client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/document/edges"),
                                    Some(json!({"_key": key, "_from": from, "_to": to, "seq": seq})),
                                )
                                .await,
                            Ok((s, _)) if s.is_success()
                        ) {
                            edges_acked.lock().unwrap().push((key, from, to));
                        }
                        let vkey = format!("v-n{}-{seq}", node + 1);
                        let tok = format!("tokn{}s{}", node + 1, seq);
                        let angle = (node as f64) * 0.7 + (seq as f64) * 0.13;
                        let emb = [
                            angle.cos(),
                            angle.sin(),
                            (angle * 1.7).cos(),
                            (angle * 2.3).sin(),
                        ];
                        if matches!(
                            client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/document/docs_vec"),
                                    Some(json!({
                                        "_key": vkey,
                                        "body": format!("chaos document {tok} alpha beta"),
                                        "embedding": emb
                                    })),
                                )
                                .await,
                            Ok((s, _)) if s.is_success()
                        ) {
                            vec_acked.lock().unwrap().push((vkey, tok, emb));
                        }
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                }));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            tokio::time::sleep(Duration::from_secs(6)).await;
            stop_rich.store(true, Ordering::SeqCst);
            for t in rich_tasks {
                let _ = t.await;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;

            let edges = edges_acked.lock().unwrap().clone();
            let docs = vec_acked.lock().unwrap().clone();
            if edges.is_empty() || docs.is_empty() {
                report.violations.push(format!(
                    "vacuous shard-rich-types-chaos run: edges={} docs={}",
                    edges.len(),
                    docs.len()
                ));
            }
            // Verify every acknowledged edge and doc on all 3 nodes.
            let mut edges_missing = 0u64;
            let mut docs_missing = 0u64;
            for node in 0..3 {
                let r = client
                    .call(
                        node,
                        "POST",
                        &format!("/_api/database/{DB}/cursor"),
                        Some(json!({
                            "query": "FOR e IN edges RETURN [e._key, e._from, e._to]",
                            "batchSize": 100_000
                        })),
                    )
                    .await;
                if let Ok((s, body)) = r {
                    if s.is_success() {
                        let mut seen = HashMap::new();
                        for row in body["result"].as_array().cloned().unwrap_or_default() {
                            seen.insert(
                                row[0].as_str().unwrap_or_default().to_string(),
                                (
                                    row[1].as_str().unwrap_or_default().to_string(),
                                    row[2].as_str().unwrap_or_default().to_string(),
                                ),
                            );
                        }
                        for (k, f, t) in &edges {
                            match seen.get(k) {
                                Some((sf, st)) if sf == f && st == t => {}
                                _ => edges_missing += 1,
                            }
                        }
                    } else {
                        report
                            .violations
                            .push(format!("edges query HTTP {s} on n{}", node + 1));
                    }
                }
                let r = client
                    .call(
                        node,
                        "POST",
                        &format!("/_api/database/{DB}/cursor"),
                        Some(json!({
                            "query": "FOR d IN docs_vec RETURN d._key",
                            "batchSize": 100_000
                        })),
                    )
                    .await;
                if let Ok((s, body)) = r {
                    if s.is_success() {
                        let seen: std::collections::HashSet<String> = body["result"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect();
                        for (k, _, _) in &docs {
                            if !seen.contains(k) {
                                docs_missing += 1;
                            }
                        }
                    } else {
                        report
                            .violations
                            .push(format!("docs_vec query HTTP {s} on n{}", node + 1));
                    }
                }
            }
            if edges_missing > 0 {
                report
                    .violations
                    .push(format!("edges: {edges_missing} acked edge(s) missing across nodes"));
            }
            if docs_missing > 0 {
                report
                    .violations
                    .push(format!("docs_vec: {docs_missing} acked doc(s) missing across nodes"));
            }
            // Spot-check vector search + fulltext search on all 3 nodes.
            let mut vec_ok = 0u64;
            let mut ft_ok = 0u64;
            for node in 0..3 {
                if let Some((want_key, want_tok, want_emb)) = docs.last() {
                    if let Ok((s, body)) = client
                        .call(
                            node,
                            "POST",
                            &format!("/_api/database/{DB}/vector/docs_vec/vec_idx/search"),
                            Some(json!({"vector": want_emb, "limit": 5})),
                        )
                        .await
                    {
                        let hits = body["results"]
                            .as_array()
                            .or_else(|| body.as_array())
                            .cloned()
                            .unwrap_or_default();
                        if s.is_success()
                            && hits.iter().any(|h| {
                                h["doc_key"].as_str() == Some(want_key.as_str())
                                    || h["key"].as_str() == Some(want_key.as_str())
                                    || h["document"]["_key"].as_str() == Some(want_key.as_str())
                            })
                        {
                            vec_ok += 1;
                        } else {
                            report.violations.push(format!(
                                "vector search on n{} did not find {want_key}: HTTP {s} {body}",
                                node + 1
                            ));
                        }
                    }
                    if let Ok((s, body)) = client
                        .call(
                            node,
                            "POST",
                            &format!("/_api/database/{DB}/cursor"),
                            Some(json!({
                                "query": "FOR d IN FULLTEXT('docs_vec', 'body', @tok) RETURN d",
                                "bindVars": {"tok": want_tok}
                            })),
                        )
                        .await
                    {
                        let found = body["result"].as_array().is_some_and(|a| {
                            a.iter().any(|v| {
                                v.as_str() == Some(want_key.as_str())
                                    || v["_key"].as_str() == Some(want_key.as_str())
                                    || v["doc_key"].as_str() == Some(want_key.as_str())
                                    || v["key"].as_str() == Some(want_key.as_str())
                                    || v["doc"]["_key"].as_str() == Some(want_key.as_str())
                                    || v["document"]["_key"].as_str() == Some(want_key.as_str())
                            })
                        });
                        if s.is_success() && found {
                            ft_ok += 1;
                        } else {
                            report.violations.push(format!(
                                "fulltext search on n{} did not find {want_key} ({want_tok}): HTTP {s} {body}",
                                node + 1
                            ));
                        }
                    }
                }
            }
            report.notes.push(format!(
                "edges_acked={} edges_missing={edges_missing} docs_acked={} docs_missing={docs_missing} vec_ok={vec_ok}/3 ft_ok={ft_ok}/3",
                edges.len(),
                docs.len()
            ));
        }
        "shard-sql-delete-chaos" => {
            for body in [
                json!({"name": "sql_docs", "type": "document"}),
                json!({"name": "crud_docs", "type": "document"}),
            ] {
                let r = client
                    .call_ready(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/collection"),
                        Some(body.clone()),
                    )
                    .await;
                if !matches!(&r, Ok((s, _)) if s.is_success()) {
                    return Err(format!("create {body}: {r:?}").into());
                }
            }
            let r = client
                .call_ready(
                    0,
                    "POST",
                    &format!("/_api/database/{DB}/columnar"),
                    Some(json!({
                        "name": "tmp_drop_col",
                        "columns": [{"name": "k", "type": "string"}, {"name": "v", "type": "int64"}]
                    })),
                )
                .await;
            if !matches!(&r, Ok((s, _)) if s.is_success()) {
                return Err(format!("create tmp_drop_col: {r:?}").into());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;

            let sql_acked: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let crud_kept: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(Vec::new()));
            let crud_deleted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let stop_p = Arc::new(AtomicBool::new(false));
            let mut p_tasks = Vec::new();
            for node in 0..3 {
                let client = client.clone();
                let sql_acked = sql_acked.clone();
                let crud_kept = crud_kept.clone();
                let crud_deleted = crud_deleted.clone();
                let stop_p = stop_p.clone();
                p_tasks.push(tokio::spawn(async move {
                    let mut seq = 0i64;
                    while !stop_p.load(Ordering::SeqCst) {
                        let skey = format!("s-n{}-{seq}", node + 1);
                        let q = format!(
                            "INSERT INTO sql_docs (_key, v) VALUES ('{skey}', {seq})"
                        );
                        if matches!(
                            client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/sql"),
                                    Some(json!({"query": q})),
                                )
                                .await,
                            Ok((s, _)) if s.is_success()
                        ) {
                            sql_acked.lock().unwrap().push((skey, seq));
                        }
                        let ckey = format!("c-n{}-{seq}", node + 1);
                        let inserted = matches!(
                            client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/document/crud_docs"),
                                    Some(json!({"_key": ckey, "v": seq})),
                                )
                                .await,
                            Ok((s, _)) if s.is_success()
                        );
                        if inserted {
                            if seq % 3 == 0 {
                                if matches!(
                                    client
                                        .call(
                                            node,
                                            "DELETE",
                                            &format!("/_api/database/{DB}/document/crud_docs/{ckey}"),
                                            None,
                                        )
                                        .await,
                                    Ok((s, _)) if s.is_success()
                                ) {
                                    crud_deleted.lock().unwrap().push(ckey);
                                }
                            } else {
                                let new_v = seq * 10;
                                if matches!(
                                    client
                                        .call(
                                            node,
                                            "PUT",
                                            &format!("/_api/database/{DB}/document/crud_docs/{ckey}"),
                                            Some(json!({"v": new_v})),
                                        )
                                        .await,
                                    Ok((s, _)) if s.is_success()
                                ) {
                                    crud_kept.lock().unwrap().push((ckey, new_v));
                                }
                            }
                        }
                        // Also insert into tmp_drop_col so concurrent DROP hits in-flight inserts.
                        let _ = client
                            .call(
                                node,
                                "POST",
                                &format!("/_api/database/{DB}/columnar/tmp_drop_col/insert"),
                                Some(json!({"rows": [{"k": format!("n{}-{seq}", node + 1), "v": seq}]})),
                            )
                            .await;
                        seq += 1;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                }));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            // Concurrent DROP of replicated columnar collection while inserts are in flight!
            let _ = client
                .call(
                    0,
                    "DELETE",
                    &format!("/_api/database/{DB}/columnar/tmp_drop_col"),
                    None,
                )
                .await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            std::fs::remove_dir_all(&cluster.nodes[1].data)?;
            std::fs::create_dir_all(&cluster.nodes[1].data)?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            cluster.start(1, &http).await?;
            client.relogin_all();
            load.live.lock().unwrap()[1] = true;
            tokio::time::sleep(Duration::from_secs(6)).await;
            stop_p.store(true, Ordering::SeqCst);
            for t in p_tasks {
                let _ = t.await;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;

            let sql_list = sql_acked.lock().unwrap().clone();
            let kept_list = crud_kept.lock().unwrap().clone();
            let del_list = crud_deleted.lock().unwrap().clone();
            if sql_list.is_empty() || kept_list.is_empty() || del_list.is_empty() {
                report.violations.push(format!(
                    "vacuous shard-sql-delete-chaos run: sql={} kept={} deleted={}",
                    sql_list.len(),
                    kept_list.len(),
                    del_list.len()
                ));
            }
            let mut sql_missing = 0u64;
            let mut crud_missing = 0u64;
            let mut crud_zombie = 0u64;
            for node in 0..3 {
                if let Ok((s, body)) = client
                    .call(
                        node,
                        "POST",
                        &format!("/_api/database/{DB}/cursor"),
                        Some(json!({
                            "query": "FOR d IN sql_docs RETURN [d._key, d.v]",
                            "batchSize": 100_000
                        })),
                    )
                    .await
                {
                    if s.is_success() {
                        let mut seen = HashMap::new();
                        for row in body["result"].as_array().cloned().unwrap_or_default() {
                            if let (Some(k), Some(v)) = (row[0].as_str(), row[1].as_i64()) {
                                seen.insert(k.to_string(), v);
                            }
                        }
                        for (k, v) in &sql_list {
                            if seen.get(k) != Some(v) {
                                sql_missing += 1;
                            }
                        }
                    } else {
                        report
                            .violations
                            .push(format!("sql_docs query HTTP {s} on n{}", node + 1));
                    }
                }
                if let Ok((s, body)) = client
                    .call(
                        node,
                        "POST",
                        &format!("/_api/database/{DB}/cursor"),
                        Some(json!({
                            "query": "FOR d IN crud_docs RETURN [d._key, d.v]",
                            "batchSize": 100_000
                        })),
                    )
                    .await
                {
                    if s.is_success() {
                        let mut seen = HashMap::new();
                        for row in body["result"].as_array().cloned().unwrap_or_default() {
                            if let (Some(k), Some(v)) = (row[0].as_str(), row[1].as_i64()) {
                                seen.insert(k.to_string(), v);
                            }
                        }
                        for (k, v) in &kept_list {
                            if seen.get(k) != Some(v) {
                                crud_missing += 1;
                            }
                        }
                        for k in &del_list {
                            if seen.contains_key(k) {
                                crud_zombie += 1;
                            }
                        }
                    } else {
                        report
                            .violations
                            .push(format!("crud_docs query HTTP {s} on n{}", node + 1));
                    }
                }
            }
            if sql_missing > 0 {
                report.violations.push(format!(
                    "sql_docs: {sql_missing} acked SQL insert(s) missing or wrong"
                ));
            }
            if crud_missing > 0 {
                report.violations.push(format!(
                    "crud_docs: {crud_missing} acked doc update(s) missing or wrong"
                ));
            }
            if crud_zombie > 0 {
                report.violations.push(format!(
                    "crud_docs: {crud_zombie} acked deleted doc(s) resurrected"
                ));
            }
            report.notes.push(format!(
                "sql_acked={} sql_missing={sql_missing} crud_kept={} crud_missing={crud_missing} crud_deleted={} crud_zombie={crud_zombie}",
                sql_list.len(),
                kept_list.len(),
                del_list.len()
            ));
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

fn blob_payload(coll: &str, id: u64) -> Vec<u8> {
    // Every 10th file is 1.2 MiB (> 1 MiB chunk boundary) to exercise
    // multi-chunk splitting, replication, and streaming; others are 32 KiB.
    let size = if id % 10 == 0 { 1200 * 1024 } else { 32 * 1024 };
    let seed = format!("{coll}:{id}:");
    let mut out = Vec::with_capacity(size);
    let mut i = 0u64;
    while out.len() < size {
        let b = seed.as_bytes()[i as usize % seed.len()];
        out.push(b.wrapping_add((i.wrapping_mul(37) ^ id) as u8));
        i += 1;
    }
    out
}

/// Strictly verify every chunk of every blob in `files` directly on each
/// holder node via `/_internal/blob/replicate/{db}/{physical}/{key}/chunk/{idx}`
/// (which reads ONLY that node's local storage — zero cluster fallback).
async fn verify_physical_blob_chunks(
    client: &Client,
    secret: &str,
    table: &BTreeMap<u64, (String, Vec<String>)>,
    files: &[(String, u64)],
    report: &mut Report,
) -> (u64, u64) {
    const CHUNK_SIZE: usize = 1024 * 1024;
    let mut ok = 0u64;
    let mut fail = 0u64;
    for (key, id) in files {
        let shard = seahash::hash(key.as_bytes()) % 6;
        let physical = format!("sharded_files_s{shard}");
        let expected = blob_payload("sharded_files", *id);
        let holders: Vec<usize> = match table.get(&shard) {
            Some((p, rs)) => std::iter::once(p)
                .chain(rs.iter())
                .filter_map(|id| node_index(id))
                .collect(),
            None => {
                report.violations.push(format!(
                    "{physical}/{key}: shard missing from placement table"
                ));
                fail += 1;
                continue;
            }
        };
        let chunk_count = expected.len().div_ceil(CHUNK_SIZE);
        for node in holders {
            for idx in 0..chunk_count {
                let start = idx * CHUNK_SIZE;
                let end = (start + CHUNK_SIZE).min(expected.len());
                let want = &expected[start..end];
                let url = format!(
                    "{}/_internal/blob/replicate/{DB}/{physical}/{key}/chunk/{idx}",
                    client.urls[node]
                );
                let r = client
                    .http
                    .get(&url)
                    .header("X-Cluster-Secret", secret)
                    .send()
                    .await;
                match r {
                    Ok(resp) if resp.status().is_success() => {
                        let bytes = resp.bytes().await.unwrap_or_default();
                        if bytes.as_ref() == want {
                            ok += 1;
                        } else {
                            report.violations.push(format!(
                                "{physical}/{key} chunk {idx} on n{}: byte mismatch ({} vs {} bytes)",
                                node + 1,
                                bytes.len(),
                                want.len()
                            ));
                            fail += 1;
                        }
                    }
                    Ok(resp) => {
                        report.violations.push(format!(
                            "{physical}/{key} chunk {idx} missing/failed locally on n{}: HTTP {}",
                            node + 1,
                            resp.status()
                        ));
                        fail += 1;
                    }
                    Err(e) => {
                        report.violations.push(format!(
                            "{physical}/{key} chunk {idx} error locally on n{}: {e}",
                            node + 1
                        ));
                        fail += 1;
                    }
                }
            }
        }
    }
    (ok, fail)
}

fn node_index(id: &str) -> Option<usize> {
    id.strip_prefix('n')?
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=4).contains(n))
        .map(|n| n - 1)
}

async fn current_writer(client: &Client, nodes: usize) -> Res<usize> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok((s, body)) = client
            .call(
                0,
                "POST",
                &format!("/_api/database/{DB}/transaction/begin"),
                Some(json!({})),
            )
            .await
        {
            if s.is_success() {
                let tx = body["id"].as_str().unwrap_or_default().to_string();
                let _ = client
                    .call(
                        0,
                        "POST",
                        &format!("/_api/database/{DB}/transaction/{tx}/rollback"),
                        None,
                    )
                    .await;
                let node = body["node"].as_str().unwrap_or_default();
                if let Some(i) = node_index(node).filter(|i| *i < nodes) {
                    return Ok(i);
                }
                return Err(format!("the begin answer names no writer: {body}").into());
            }
        }
        if Instant::now() > deadline {
            return Err("no writer elected within 30 s".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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
    placement_for(client, node, COLL).await
}

async fn placement_for(
    client: &Client,
    node: usize,
    coll: &str,
) -> Res<BTreeMap<u64, (String, Vec<String>)>> {
    let (s, body) = client
        .call(
            node,
            "GET",
            &format!("/_api/database/{DB}/collection/{coll}/sharding"),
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
