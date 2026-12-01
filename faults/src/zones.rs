//! Documents kept in their zone (card #1130), through failures.
//!
//! Each scenario starts five real processes: n1 and n2 in zone `eu`, n3 and
//! n4 in zone `us`, and n5 in zone `witness`, which no value maps to: it
//! votes and holds the unsharded collections, never a zoned document. It
//! creates `people`, zoned by `country` (FR and DE in `eu`, US and CA in
//! `us`, no default), 4 shards (2 per zone), 2 copies of each.
//!
//! **Load** (`--writers`, 6): each writer inserts people of a random
//! country, or replaces one of its own with the next version, through each
//! live node in turn, as clients behind a load balancer that knows nothing
//! of zones would: a French document may pass through a US node on its way
//! (in memory) to its shard. Every document carries `marker`, the same text
//! for every document of a country (`RESIDENCY-FR-<seed>`), so that it can
//! be looked for in the data files.
//!
//! **Scenarios** (`--scenarios`, all by default):
//!
//! | Name | What happens |
//! |---|---|
//! | `zone-baseline` | nothing: the yardstick of the checks |
//! | `zone-node-crash` | SIGKILL of n2 (eu), restarted 20 s later |
//! | `zone-loss` | SIGKILL of n3 and n4 (all of `us`) at once, restarted 30 s later |
//!
//! **Checks**, once the load has stopped and the cluster has had up to two
//! minutes to settle:
//! - *residency*: on every node, each physical shard of `people` it holds
//!   has only documents of its zone, and the witness holds none;
//! - *placement*: every node reports the same placement, and each shard's
//!   copies are on nodes of its zone;
//! - *on disk*: no node's data directory holds the marker of a country of
//!   another zone. Calibrated: the marker of its own zone's countries must be
//!   found there, or the check is reported as blind;
//! - *durable*: through every node, every acknowledged document is read at
//!   its last acknowledged version or a later one that was sent;
//! - *copies agree*: the copies of each shard hold the same documents;
//! - *the other zone writes on*: in `zone-loss`, `eu` documents are written
//!   in the second half of the outage.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cluster::Cluster;
use crate::server::tail;
use crate::shards::Client;
use crate::{Res, Rng};

const DB: &str = "faults";
const COLL: &str = "people";
const SHARDS: u64 = 4;
const COPIES: u64 = 2;
const NODES: usize = 5;
const ZONE_OF_NODE: [&str; NODES] = ["eu", "eu", "us", "us", "witness"];
const COUNTRIES: [(&str, &str); 4] = [("FR", "eu"), ("DE", "eu"), ("US", "us"), ("CA", "us")];
const SETTLE_MAX: Duration = Duration::from_secs(120);

pub const SCENARIOS: &[&str] = &["zone-baseline", "zone-node-crash", "zone-loss"];

pub struct Opts {
    pub base_port: u16,
    pub seed: u64,
    pub writers: u32,
    pub scenarios: Vec<String>,
    pub warmup: Duration,
    pub env: Vec<(String, String)>,
}

fn zone_of_country(country: &str) -> &'static str {
    COUNTRIES
        .iter()
        .find(|(c, _)| *c == country)
        .map(|(_, z)| *z)
        .unwrap_or("none")
}

fn marker(country: &str, seed: u64) -> String {
    format!("RESIDENCY-{country}-{seed:016x}")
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
        eprintln!("[zones] {name}");
        let started = Instant::now();
        let mut cluster = Cluster::with_nodes(
            bin,
            &dir,
            NODES,
            NODES,
            opts.base_port,
            opts.seed,
            &opts.env,
        )?;
        for (i, node) in cluster.nodes.iter_mut().enumerate() {
            node.args.push("--zone".into());
            node.args.push(ZONE_OF_NODE[i].into());
        }
        let mut report = Report::default();
        if let Err(e) = scenario(&mut cluster, &dir, name, opts, &mut report).await {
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
        let line = json!({
            "scenario": name,
            "stats": report.stats,
            "notes": report.notes,
            "violations": report.violations,
            "secs": started.elapsed().as_secs_f64().round(),
        });
        writeln!(out, "{line}")?;
        out.flush()?;
        eprintln!(
            "[zones] {name}: {} violation(s) in {:.0} s",
            report.violations.len(),
            started.elapsed().as_secs_f64()
        );
        for v in &report.violations {
            eprintln!("[zones]   {}", v.chars().take(600).collect::<String>());
        }
        if report.violations.is_empty() && std::env::var("FAULTS_KEEP").as_deref() != Ok("1") {
            let _ = std::fs::remove_dir_all(&dir);
        }
        total += report.violations.len();
    }
    Ok(total)
}

#[derive(Default)]
struct Report {
    stats: BTreeMap<String, Value>,
    notes: Vec<String>,
    violations: Vec<String>,
}

// ---------------------------------------------------------------- load

#[derive(Default, Clone)]
struct Doc {
    country: String,
    /// Highest version acknowledged.
    acked: u64,
    /// Highest version sent.
    sent: u64,
}

struct Write {
    at: f64,
    zone: &'static str,
    ok: bool,
}

struct Load {
    client: Arc<Client>,
    live: Mutex<Vec<bool>>,
    stop: AtomicBool,
    start: Instant,
    seed: u64,
    docs: Mutex<HashMap<String, Doc>>,
    writes: Mutex<Vec<Write>>,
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

    fn refused(&self, what: &str, status: reqwest::StatusCode, body: &Value) {
        let text: String = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string())
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .take(110)
            .collect();
        *self
            .refusals
            .lock()
            .unwrap()
            .entry(format!("{what} {status}: {text}"))
            .or_default() += 1;
    }

    fn spawn(self: Arc<Self>, writers: u32) -> Vec<tokio::task::JoinHandle<()>> {
        (0..writers)
            .map(|w| {
                let load = self.clone();
                tokio::spawn(async move {
                    let mut rng = Rng::new(load.seed ^ (0x7a6f_6e65 + w as u64));
                    let mut mine: Vec<String> = Vec::new();
                    let mut turn = w as usize;
                    while !load.stop.load(Ordering::SeqCst) {
                        let live = load.live_nodes();
                        if live.is_empty() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                        turn += 1;
                        let node = live[turn % live.len()];
                        if mine.is_empty() || rng.below(3) == 0 {
                            let country = COUNTRIES[rng.below(COUNTRIES.len() as u64) as usize].0;
                            let body = json!({
                                "country": country, "v": 1, "writer": w,
                                "marker": marker(country, load.seed),
                            });
                            let r = load
                                .client
                                .call(
                                    node,
                                    "POST",
                                    &format!("/_api/database/{DB}/document/{COLL}"),
                                    Some(body),
                                )
                                .await;
                            let at = load.now();
                            let zone = zone_of_country(country);
                            match r {
                                Ok((s, body)) if s.is_success() => {
                                    if let Some(key) = body["_key"].as_str() {
                                        load.docs.lock().unwrap().insert(
                                            key.to_string(),
                                            Doc {
                                                country: country.to_string(),
                                                acked: 1,
                                                sent: 1,
                                            },
                                        );
                                        mine.push(key.to_string());
                                    }
                                    load.writes
                                        .lock()
                                        .unwrap()
                                        .push(Write { at, zone, ok: true });
                                }
                                Ok((s, body)) => {
                                    load.refused("POST", s, &body);
                                    load.writes.lock().unwrap().push(Write {
                                        at,
                                        zone,
                                        ok: false,
                                    });
                                }
                                Err(_) => load.writes.lock().unwrap().push(Write {
                                    at,
                                    zone,
                                    ok: false,
                                }),
                            }
                        } else {
                            let key = mine[rng.below(mine.len() as u64) as usize].clone();
                            let (country, v) = {
                                let mut docs = load.docs.lock().unwrap();
                                let d = docs.get_mut(&key).expect("own key");
                                d.sent = d.sent.max(d.acked) + 1;
                                (d.country.clone(), d.sent)
                            };
                            let body = json!({
                                "country": country, "v": v, "writer": w,
                                "marker": marker(&country, load.seed),
                            });
                            let r = load
                                .client
                                .call(
                                    node,
                                    "PUT",
                                    &format!("/_api/database/{DB}/document/{COLL}/{key}"),
                                    Some(body),
                                )
                                .await;
                            let at = load.now();
                            let zone = zone_of_country(&country);
                            match r {
                                Ok((s, _)) if s.is_success() => {
                                    let mut docs = load.docs.lock().unwrap();
                                    let d = docs.get_mut(&key).expect("own key");
                                    d.acked = d.acked.max(v);
                                    load.writes
                                        .lock()
                                        .unwrap()
                                        .push(Write { at, zone, ok: true });
                                }
                                Ok((s, body)) => {
                                    load.refused("PUT", s, &body);
                                    load.writes.lock().unwrap().push(Write {
                                        at,
                                        zone,
                                        ok: false,
                                    });
                                }
                                Err(_) => load.writes.lock().unwrap().push(Write {
                                    at,
                                    zone,
                                    ok: false,
                                }),
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
            })
            .collect()
    }
}

// ---------------------------------------------------------------- scenario

async fn scenario(
    cluster: &mut Cluster,
    dir: &Path,
    name: &str,
    opts: &Opts,
    report: &mut Report,
) -> Res<()> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(32)
        .build()?;
    for i in 0..NODES {
        cluster.start(i, &http).await?;
    }
    let client = Arc::new(Client {
        http: http.clone(),
        urls: cluster.urls(),
        tokens: Mutex::new(vec![None; NODES]),
    });
    setup(&client).await?;
    let load = Arc::new(Load {
        client: client.clone(),
        live: Mutex::new(vec![true; NODES]),
        stop: AtomicBool::new(false),
        start: Instant::now(),
        seed: opts.seed,
        docs: Mutex::new(HashMap::new()),
        writes: Mutex::new(Vec::new()),
        refusals: Mutex::new(BTreeMap::new()),
    });
    let tasks = load.clone().spawn(opts.writers);
    tokio::time::sleep(opts.warmup).await;
    let fault_at = load.now();
    let mut outage: Option<(f64, f64)> = None;

    match name {
        "zone-baseline" => tokio::time::sleep(Duration::from_secs(10)).await,
        "zone-node-crash" => {
            load.live.lock().unwrap()[1] = false;
            cluster.nodes[1].kill().await?;
            tokio::time::sleep(Duration::from_secs(20)).await;
            cluster.start(1, &http).await?;
            load.live.lock().unwrap()[1] = true;
        }
        "zone-loss" => {
            {
                let mut live = load.live.lock().unwrap();
                live[2] = false;
                live[3] = false;
            }
            let down = load.now();
            cluster.nodes[2].kill().await?;
            cluster.nodes[3].kill().await?;
            tokio::time::sleep(Duration::from_secs(30)).await;
            outage = Some((down, load.now()));
            cluster.start(2, &http).await?;
            cluster.start(3, &http).await?;
            let mut live = load.live.lock().unwrap();
            live[2] = true;
            live[3] = true;
        }
        _ => unreachable!(),
    }
    let recovered_at = load.now();
    tokio::time::sleep(Duration::from_secs(15)).await;
    load.stop.store(true, Ordering::SeqCst);
    for t in tasks {
        let _ = t.await;
    }
    let stopped_at = load.now();
    client.relogin_all_nodes();

    {
        let writes = load.writes.lock().unwrap();
        report
            .stats
            .insert("fault_at".into(), json!(fault_at.round()));
        report
            .stats
            .insert("recovered_at".into(), json!(recovered_at.round()));
        report
            .stats
            .insert("stopped_at".into(), json!(stopped_at.round()));
        report.stats.insert(
            "writes_ok".into(),
            json!(writes.iter().filter(|w| w.ok).count()),
        );
        report.stats.insert(
            "writes_failed".into(),
            json!(writes.iter().filter(|w| !w.ok).count()),
        );
        report
            .stats
            .insert("documents".into(), json!(load.docs.lock().unwrap().len()));
        report.stats.insert(
            "refusals".into(),
            json!(load.refusals.lock().unwrap().clone()),
        );
        if let Some((down, up)) = outage {
            let half = down + (up - down) / 2.0;
            let eu_ok = writes
                .iter()
                .filter(|w| w.ok && w.zone == "eu" && w.at >= half && w.at <= up)
                .count();
            let us_ok = writes
                .iter()
                .filter(|w| w.ok && w.zone == "us" && w.at >= half && w.at <= up)
                .count();
            report
                .stats
                .insert("eu_writes_in_outage_2nd_half".into(), json!(eu_ok));
            report
                .stats
                .insert("us_writes_in_outage_2nd_half".into(), json!(us_ok));
            if eu_ok == 0 {
                report
                    .violations
                    .push("no eu document was written in the second half of the us outage".into());
            }
            if us_ok > 0 {
                report.violations.push(format!(
                    "{us_ok} us document(s) acknowledged while every us node was down"
                ));
            }
        }
    }

    settle_and_check(&client, &load, dir, report).await;
    Ok(())
}

impl Client {
    fn relogin_all_nodes(&self) {
        for t in self.tokens.lock().unwrap().iter_mut() {
            *t = None;
        }
    }
}

async fn setup(client: &Client) -> Res<()> {
    let r = client
        .call_ready(0, "POST", "/_api/database", Some(json!({"name": DB})))
        .await;
    match r {
        Ok((s, _)) if s.is_success() => {}
        Ok((s, body)) => return Err(format!("create database: HTTP {s} {body}").into()),
        Err(e) => return Err(format!("create database: {e}").into()),
    }
    // The database on every node, and every node's zone known to n1,
    // before the zoned collection is placed: until then it is refused
    // (400, no node of that zone known), so it is asked again.
    let map: BTreeMap<&str, &str> = COUNTRIES.iter().copied().collect();
    let body = json!({
        "name": COLL,
        "numShards": SHARDS,
        "replicationFactor": COPIES,
        "zones": {"field": "country", "map": map},
    });
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let mut all = true;
        for node in 0..NODES {
            all &= matches!(
                client.call(node, "GET", "/_api/databases", None).await,
                Ok((s, body)) if s.is_success() && body.to_string().contains(DB)
            );
        }
        if all {
            let r = client
                .call_ready(
                    0,
                    "POST",
                    &format!("/_api/database/{DB}/collection"),
                    Some(body.clone()),
                )
                .await;
            match r {
                Ok((s, _)) if s.is_success() => break,
                Ok((s, b)) if Instant::now() > deadline => {
                    return Err(format!("create zoned collection: HTTP {s} {b}").into())
                }
                Err(e) if Instant::now() > deadline => {
                    return Err(format!("create zoned collection: {e}").into())
                }
                _ => {}
            }
        } else if Instant::now() > deadline {
            return Err("the database did not reach every node".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Until every node routes the collection.
    let deadline = Instant::now() + Duration::from_secs(60);
    for node in 0..NODES {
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
                return Err(format!("n{} does not know the zoned collection", node + 1).into());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- checks

async fn settle_and_check(client: &Client, load: &Load, dir: &Path, report: &mut Report) {
    let deadline = Instant::now() + SETTLE_MAX;
    let mut problems;
    loop {
        problems = check_once(client, load).await;
        if problems.is_empty() || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    report.violations.extend(problems);
    // Last: the data files, once nothing is written any more.
    let (violations, notes) = check_disk(dir, load.seed);
    report.violations.extend(violations);
    report.notes.extend(notes);
}

/// node -> shard -> (primary, replicas)
async fn placement(client: &Client, node: usize) -> Result<BTreeMap<u64, Vec<String>>, String> {
    let (s, body) = client
        .call(
            node,
            "GET",
            &format!("/_api/database/{DB}/collection/{COLL}/sharding"),
            None,
        )
        .await?;
    if !s.is_success() {
        return Err(format!("sharding on n{}: HTTP {s} {body}", node + 1));
    }
    let mut table = BTreeMap::new();
    for shard in body["shards"].as_array().cloned().unwrap_or_default() {
        let id = shard["shard_id"].as_u64().unwrap_or(u64::MAX);
        let mut holders = vec![shard["primary"]["node_id"]
            .as_str()
            .unwrap_or_default()
            .to_string()];
        holders.extend(
            shard["replicas"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|r| r["node_id"].as_str().map(str::to_string)),
        );
        table.insert(id, holders);
    }
    Ok(table)
}

fn zone_of_node_id(id: &str) -> &'static str {
    id.strip_prefix('n')
        .and_then(|n| n.parse::<usize>().ok())
        .and_then(|n| ZONE_OF_NODE.get(n.wrapping_sub(1)).copied())
        .unwrap_or("unknown")
}

async fn check_once(client: &Client, load: &Load) -> Vec<String> {
    let mut problems = Vec::new();
    let docs = load.docs.lock().unwrap().clone();

    // Placement: one, and in zone.
    let mut first: Option<BTreeMap<u64, Vec<String>>> = None;
    for node in 0..NODES {
        match placement(client, node).await {
            Ok(table) => {
                for (shard, holders) in &table {
                    let zone = if *shard < SHARDS / 2 { "eu" } else { "us" };
                    for h in holders.iter().filter(|h| !h.is_empty()) {
                        if zone_of_node_id(h) != zone {
                            problems.push(format!(
                                "n{}: shard {shard} (zone {zone}) placed on {h} (zone {})",
                                node + 1,
                                zone_of_node_id(h)
                            ));
                        }
                    }
                }
                match &first {
                    None => first = Some(table),
                    Some(f) if *f != table => problems.push(format!(
                        "n1 and n{} disagree on the placement: {f:?} against {table:?}",
                        node + 1
                    )),
                    _ => {}
                }
            }
            Err(e) => problems.push(e),
        }
    }

    // Residency: what each node holds, shard by shard.
    let mut copies: BTreeMap<u64, Vec<(usize, BTreeMap<String, u64>)>> = BTreeMap::new();
    for node in 0..NODES {
        let zone = ZONE_OF_NODE[node];
        for shard in 0..SHARDS {
            let rows = match client
                .query(
                    node,
                    &format!("FOR d IN {COLL}_s{shard} RETURN [d._key, d.country, d.v]"),
                )
                .await
            {
                Ok(rows) => rows,
                // A node that does not hold the shard has no such collection.
                Err(e) if e.contains("not found") || e.contains("404") => continue,
                Err(e) => {
                    problems.push(format!("n{}: reading {COLL}_s{shard}: {e}", node + 1));
                    continue;
                }
            };
            let mut held = BTreeMap::new();
            for r in rows {
                let key = r[0].as_str().unwrap_or_default().to_string();
                let country = r[1].as_str().unwrap_or_default();
                if zone_of_country(country) != zone {
                    problems.push(format!(
                        "n{} (zone {zone}) holds {key} of {country} (zone {}) in {COLL}_s{shard}",
                        node + 1,
                        zone_of_country(country)
                    ));
                }
                held.insert(key, r[2].as_u64().unwrap_or(0));
            }
            if !held.is_empty() {
                copies.entry(shard).or_default().push((node, held));
            }
        }
    }
    // Copies agree, and every acknowledged document is in one of them at
    // its version or a later sent one.
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    for (shard, list) in &copies {
        let (n0, c0) = &list[0];
        for (n, c) in &list[1..] {
            if c != c0 {
                let only: Vec<_> = c0.keys().filter(|k| !c.contains_key(*k)).take(3).collect();
                let differ: Vec<_> = c0
                    .iter()
                    .filter(|(k, v)| c.get(*k).is_some_and(|w| w != *v))
                    .take(3)
                    .collect();
                problems.push(format!(
                    "{COLL}_s{shard}: the copies on n{} and n{} disagree ({} and {} documents; \
                     only on n{}: {only:?}; at another version: {differ:?})",
                    n0 + 1,
                    n + 1,
                    c0.len(),
                    c.len(),
                    n0 + 1
                ));
            }
        }
        for (k, v) in c0 {
            seen.insert(k.clone(), *v);
        }
    }
    let mut missing = Vec::new();
    for (key, d) in &docs {
        match seen.get(key) {
            None => missing.push(key.clone()),
            Some(v) if *v < d.acked || *v > d.sent => problems.push(format!(
                "{key}: version {v}, acknowledged {}, sent up to {}",
                d.acked, d.sent
            )),
            _ => {}
        }
    }
    if !missing.is_empty() {
        problems.push(format!(
            "{} acknowledged document(s) in no copy, e.g. {:?}",
            missing.len(),
            missing.iter().take(5).collect::<Vec<_>>()
        ));
    }

    // Through every node, the coordinator's view: every acknowledged
    // document, once.
    for node in 0..NODES {
        match client
            .query(node, &format!("FOR d IN {COLL} RETURN [d._key, d.v]"))
            .await
        {
            Ok(rows) => {
                let mut view: BTreeMap<String, u64> = BTreeMap::new();
                let mut twice = 0;
                for r in rows {
                    let k = r[0].as_str().unwrap_or_default().to_string();
                    if view.insert(k, r[1].as_u64().unwrap_or(0)).is_some() {
                        twice += 1;
                    }
                }
                let lost = docs.keys().filter(|k| !view.contains_key(*k)).count();
                if lost > 0 || twice > 0 {
                    problems.push(format!(
                        "n{}: reading {COLL} misses {lost} acknowledged document(s), returns {twice} twice",
                        node + 1
                    ));
                }
            }
            Err(e) => problems.push(format!("n{}: reading {COLL}: {e}", node + 1)),
        }
    }
    problems
}

/// Every file under `dir/nX`, searched for each country's marker. A node
/// must not hold another zone's; finding its own zone's tells that the
/// search can see documents in these files at all.
fn check_disk(dir: &Path, seed: u64) -> (Vec<String>, Vec<String>) {
    let mut violations = Vec::new();
    let mut notes = Vec::new();
    let mut blind = true;
    for (i, zone) in ZONE_OF_NODE.iter().enumerate() {
        let data = dir.join(format!("n{}", i + 1));
        let mut found: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut stack = vec![data.clone()];
        while let Some(path) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let Ok(bytes) = std::fs::read(&p) else {
                    continue;
                };
                for (country, _) in COUNTRIES {
                    let m = marker(country, seed);
                    if bytes.windows(m.len()).any(|w| w == m.as_bytes()) {
                        found
                            .entry(country)
                            .or_default()
                            .push(p.strip_prefix(&data).unwrap_or(&p).display().to_string());
                    }
                }
            }
        }
        for (country, files) in &found {
            if zone_of_country(country) == *zone {
                blind = false;
            } else {
                violations.push(format!(
                    "n{} (zone {zone}) has {country}'s marker on disk in {files:?}",
                    i + 1
                ));
            }
        }
        notes.push(format!(
            "n{} (zone {zone}): markers on disk for {:?}",
            i + 1,
            found.keys().collect::<Vec<_>>()
        ));
    }
    if blind {
        notes.push(
            "on disk: no node's own markers were found either (compressed files?): the disk \
             check saw nothing"
                .to_string(),
        );
    }
    (violations, notes)
}
