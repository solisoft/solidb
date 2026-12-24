//! Failures and recoveries of a three-node cluster, under load.
//!
//! Each scenario starts a fresh cluster of real `solidb` processes on one
//! host (`n1`..`n3`, every node given the others as peers, one keyfile),
//! puts three workloads on it, injects a failure, restores the node, lets
//! the load run on, then stops it and checks what every node holds.
//!
//! **Workloads**, spread over every node, as clients behind a load balancer
//! that does not know a node is down:
//! - **Transfers** (`--clients`): a transaction at `serializable` reads two
//!   of 20 accounts, moves an amount from one to the other and records the
//!   move in `ledger`. In a cluster it runs on the writer node, whichever
//!   node it was sent to.
//! - **Events**: one writer per node inserts documents with a unique `uid`
//!   into `events`, outside any transaction.
//! - **Claims**: one client per node inserts, every 25 ms, a user with the
//!   email of that 25 ms slot into `users`, which has a unique index on
//!   `email`: three nodes race for every value.
//!
//! **Scenarios** (`--scenarios`, all by default):
//!
//! | Name | Failure | Recovery |
//! |---|---|---|
//! | `baseline` | none: the load alone, the yardstick of the checks | — |
//! | `replica-crash` | SIGKILL of a node that is not the writer | restarted 10 s later |
//! | `writer-crash` | SIGKILL of the writer node (the one `begin` names) | restarted after 45 s |
//! | `writer-freeze` | SIGSTOP of the writer for 45 s (a VM paused, a stalled disk) | SIGCONT |
//! | `cluster-crash` | SIGKILL of all three at once | all restarted |
//! | `disk-loss` | SIGKILL of a node that is not the writer, its data directory deleted | restarted empty, same node id |
//! | `rolling-restart` | each node in turn stopped with SIGTERM | restarted, 5 s apart |
//! | `writer-cut` | nobody reaches the writer for 45 s (it still reaches the others) | links healed |
//! | `replica-cut` | nobody reaches a replica for 20 s | links healed |
//! | `slow-links` | 150 ms added to every chunk between nodes for 30 s | delay removed |
//! | `rolling-upgrade` | all nodes on `--old-bin`, then each stopped and restarted on this build in turn, the writer last | — |
//! | `flapping` | a replica unreachable 1.5 s out of every 3, ten times | links healed |
//!
//! The last four put a relay (`netproxy`) in front of every node: each
//! advertises it and knows the others by theirs, so what nodes send each
//! other passes through the harness, while clients reach the nodes
//! directly (card #1181).
//!
//! **Checks**, once the load has stopped:
//! - the nodes converge: within two minutes every node holds the same
//!   documents in every collection;
//! - on every node, the balances sum to what they started at, and each
//!   account's balance is its start plus what `ledger` moved to it, minus
//!   what it moved away: no transfer half applied, no update lost;
//! - every acknowledged transfer, event and claim is present, and nothing
//!   refused is (`disk-loss` excepted, see below); an answer that never came
//!   allows either;
//! - no email is held by two users;
//! - every index agrees with its documents (`…/index/{c}/check`), and each
//!   collection's count with the documents it holds;
//! - the cluster recovered: transfers committed, and events were accepted
//!   on every node, in the last half of the time after the recovery;
//! - it was never unavailable for long: at most 12 s without a committed
//!   transfer, whatever failed.
//!
//! `disk-loss` loses, by design of an asynchronous replication, what n3
//! acknowledged and had not yet sent: such losses are counted
//! (`lost_with_disk`), and are a violation only for a write acknowledged by
//! another node.
//!
//! `FAULTS_KEEP=1` keeps every scenario's data and logs, not only a
//! failed one's.
//!
//! Output: one JSON line per scenario, with the counts, the longest time
//! without a committed transfer and every violation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::server::{login, tail, Server};
use crate::{Res, Rng};

const DB: &str = "faults";
const ACCOUNTS: u64 = 20;
const START_BALANCE: i64 = 1000;
/// A request to a stopped node hangs: the client gives up after this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// After the load stops, how long the nodes have to agree.
const CONVERGE: Duration = Duration::from_secs(120);
/// How long a writer stays down: long past the few seconds after which
/// another is elected (`cluster::election`), as a real outage would be.
const WRITER_DOWN: Duration = Duration::from_secs(45);
/// One email per slot of this length, raced for by every node.
const CLAIM_SLOT_MS: u128 = 25;
/// Documents every node replaces at once, outside any transaction.
const HOT_KEYS: u64 = 10;
/// The longest a scenario may go without a committed transfer.
const MAX_WITHOUT_COMMIT_S: f64 = 12.0;

pub const SCENARIOS: &[&str] = &[
    "baseline",
    "replica-crash",
    "writer-crash",
    "writer-freeze",
    "cluster-crash",
    "disk-loss",
    "rolling-restart",
    "writer-cut",
    "replica-cut",
    "slow-links",
    "flapping",
    "partition-all",
    "majority-loss",
    "rolling-upgrade",
];

/// Scenarios `--scenarios all` leaves out: `rolling-upgrade` needs
/// `--old-bin` (card #1214), and runs with it.
pub const NOT_IN_ALL: &[&str] = &["rolling-upgrade"];

/// The scenarios whose nodes talk to each other through relays the
/// harness cuts or slows (`netproxy`, card #1181).
const RELAYED: &[&str] = &[
    "writer-cut",
    "replica-cut",
    "slow-links",
    "flapping",
    "partition-all",
];

/// Scenarios where the cluster has no majority on purpose, so commits are
/// expected to pause until quorum returns.
const NO_QUORUM_ALLOWED: &[&str] = &["partition-all", "majority-loss"];

pub struct Opts {
    pub nodes: usize,
    pub base_port: u16,
    pub seed: u64,
    pub clients: u32,
    pub scenarios: Vec<String>,
    /// Load before the failure.
    pub warmup: Duration,
    /// Load after the recovery.
    pub settle: Duration,
    pub env: Vec<(String, String)>,
    /// The previous release's binary, for `rolling-upgrade` (card #1214).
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
        eprintln!("[cluster] {name}: starting {} nodes", opts.nodes);
        let started = Instant::now();
        let mut cluster = Cluster::new(bin, &dir, opts)?;
        if RELAYED.contains(&name.as_str()) {
            cluster.relay(opts.base_port).await?;
        }
        if name == "rolling-upgrade" {
            let old = opts
                .old_bin
                .as_ref()
                .ok_or("rolling-upgrade needs --old-bin, the previous release's solidb")?;
            for node in &mut cluster.nodes {
                node.bin = old.clone();
            }
        }
        let report = match scenario(&mut cluster, name, opts, bin).await {
            Ok(report) => report,
            Err(e) => {
                let mut logs = String::new();
                for node in &cluster.nodes {
                    logs.push_str(&format!(
                        "\n--- {} ---\n{}",
                        node.log.display(),
                        tail(&node.log, 15)
                    ));
                }
                Report::failed(name, format!("did not complete: {e}{logs}"))
            }
        };
        cluster.kill_all().await;
        let mut line = report.to_json();
        line["secs"] = json!(started.elapsed().as_secs_f64().round());
        writeln!(out, "{line}")?;
        out.flush()?;
        eprintln!(
            "[cluster] {name}: {} violation(s) in {:.0} s",
            report.violations.len(),
            started.elapsed().as_secs_f64()
        );
        for v in &report.violations {
            eprintln!("[cluster]   {v}");
        }
        if report.violations.is_empty() && std::env::var("FAULTS_KEEP").as_deref() != Ok("1") {
            // Kept only for a scenario that failed, with its logs.
            let _ = std::fs::remove_dir_all(&dir);
        }
        total += report.violations.len();
    }
    Ok(total)
}

// ---------------------------------------------------------------- cluster

pub(crate) struct Cluster {
    pub(crate) nodes: Vec<Server>,
    /// One relay per node when the scenario cuts or slows links.
    pub(crate) relays: Vec<crate::netproxy::Relay>,
}

impl Cluster {
    fn new(bin: &Path, dir: &Path, opts: &Opts) -> Res<Self> {
        Self::with_nodes(
            bin,
            dir,
            opts.nodes,
            opts.nodes,
            opts.base_port,
            opts.seed,
            &opts.env,
        )
    }

    /// `nodes` servers, the first `initial` of which know each other as
    /// peers; the others are started later and know only those.
    pub(crate) fn with_nodes(
        bin: &Path,
        dir: &Path,
        nodes: usize,
        initial: usize,
        base_port: u16,
        seed: u64,
        env: &[(String, String)],
    ) -> Res<Self> {
        let keyfile = dir.join("keyfile");
        let mut key = [0u8; 48];
        let mut rng = Rng::new(seed ^ 0x6b65_7966);
        for b in key.iter_mut() {
            *b = rng.next_u64() as u8;
        }
        std::fs::write(&keyfile, hex(&key))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o600))?;
        }
        let ports: Vec<u16> = (0..nodes).map(|i| base_port + 1 + i as u16).collect();
        let mut servers = Vec::new();
        for (i, port) in ports.iter().enumerate() {
            let data = dir.join(format!("n{}", i + 1));
            std::fs::create_dir_all(&data)?;
            let mut server = Server::new(
                bin.to_path_buf(),
                data,
                *port,
                env.to_vec(),
                dir.join(format!("n{}.server.log", i + 1)),
            );
            server.args = vec![
                "--node-id".into(),
                format!("n{}", i + 1),
                "--keyfile".into(),
                keyfile.display().to_string(),
            ];
            for other in ports[..initial].iter().filter(|p| *p != port) {
                server.args.push("--peer".into());
                server.args.push(format!("127.0.0.1:{other}"));
            }
            servers.push(server);
        }
        Ok(Cluster {
            nodes: servers,
            relays: Vec::new(),
        })
    }

    /// Put a relay in front of every node: each advertises its relay and
    /// knows the others by theirs. Before the first start.
    pub(crate) async fn relay(&mut self, base_port: u16) -> Res<()> {
        let mut relays = Vec::new();
        for (i, node) in self.nodes.iter().enumerate() {
            relays.push(crate::netproxy::Relay::spawn(base_port + 40 + i as u16, node.port).await?);
        }
        for (i, node) in self.nodes.iter_mut().enumerate() {
            let mut args = Vec::new();
            let mut it = node.args.iter();
            while let Some(arg) = it.next() {
                if arg == "--peer" {
                    it.next();
                    continue;
                }
                args.push(arg.clone());
            }
            args.push("--advertise".into());
            args.push(format!("127.0.0.1:{}", relays[i].port));
            for (j, relay) in relays.iter().enumerate() {
                if j != i {
                    args.push("--peer".into());
                    args.push(format!("127.0.0.1:{}", relay.port));
                }
            }
            node.args = args;
        }
        self.relays = relays;
        Ok(())
    }

    pub(crate) fn urls(&self) -> Vec<String> {
        self.nodes.iter().map(|n| n.url()).collect()
    }

    pub(crate) async fn start(&mut self, i: usize, http: &reqwest::Client) -> Res<()> {
        self.nodes[i]
            .start(http)
            .await
            .map_err(|e| format!("n{}: {e}", i + 1))?;
        Ok(())
    }

    pub(crate) async fn kill_all(&mut self) {
        for relay in self.relays.drain(..) {
            relay.close();
        }
        for node in &mut self.nodes {
            // A stopped process cannot die of SIGKILL until it runs again.
            let _ = node.signal("CONT").await;
            let _ = node.kill().await;
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------- scenario

async fn scenario(cluster: &mut Cluster, name: &str, opts: &Opts, bin: &Path) -> Res<Report> {
    let bin_now = bin.to_path_buf();
    let http = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .pool_max_idle_per_host(32)
        .build()?;
    for i in 0..cluster.nodes.len() {
        cluster.start(i, &http).await?;
    }
    let load = Arc::new(Load::new(http.clone(), cluster.urls()));
    setup(&load).await?;

    let mut report = Report::new(name);
    let tasks = load.clone().spawn(opts);
    tokio::time::sleep(opts.warmup).await;

    let fault_at = load.now();
    // The writer is elected, not "n1": fail the one that holds the lease,
    // and, for a replica, another one.
    let writer = current_writer(&load, cluster.nodes.len()).await?;
    let last = (0..cluster.nodes.len())
        .rev()
        .find(|i| *i != writer)
        .unwrap_or(0);
    report.stats_writer = format!("n{}", writer + 1);
    match name {
        "baseline" => tokio::time::sleep(Duration::from_secs(10)).await,
        "replica-crash" => {
            cluster.nodes[last].kill().await?;
            tokio::time::sleep(Duration::from_secs(10)).await;
            cluster.start(last, &http).await?;
        }
        "writer-crash" => {
            cluster.nodes[writer].kill().await?;
            tokio::time::sleep(WRITER_DOWN).await;
            cluster.start(writer, &http).await?;
        }
        "writer-freeze" => {
            cluster.nodes[writer].signal("STOP").await?;
            tokio::time::sleep(WRITER_DOWN).await;
            cluster.nodes[writer].signal("CONT").await?;
        }
        "cluster-crash" => {
            for node in cluster.nodes.iter_mut() {
                node.kill().await?;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            for i in 0..cluster.nodes.len() {
                cluster.start(i, &http).await?;
            }
        }
        "disk-loss" => {
            cluster.nodes[last].kill().await?;
            load.wiped.store(last as u64 + 1, Ordering::SeqCst);
            std::fs::remove_dir_all(&cluster.nodes[last].data)?;
            std::fs::create_dir_all(&cluster.nodes[last].data)?;
            tokio::time::sleep(Duration::from_secs(5)).await;
            cluster.start(last, &http).await?;
        }
        "rolling-restart" => {
            for i in 0..cluster.nodes.len() {
                let clean = cluster.nodes[i].stop(Duration::from_secs(30)).await?;
                if !clean {
                    report.violations.push(format!(
                        "n{} did not stop within 30 s of a SIGTERM and was killed",
                        i + 1
                    ));
                }
                cluster.start(i, &http).await?;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        // Nobody reaches the writer, though it still reaches the others
        // (a one-way partition: see `netproxy`).
        "writer-cut" => {
            cluster.relays[writer].cut();
            tokio::time::sleep(WRITER_DOWN).await;
            cluster.relays[writer].heal();
        }
        "replica-cut" => {
            cluster.relays[last].cut();
            tokio::time::sleep(Duration::from_secs(20)).await;
            cluster.relays[last].heal();
        }
        "slow-links" => {
            for relay in &cluster.relays {
                relay.delay(Duration::from_millis(150));
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
            for relay in &cluster.relays {
                relay.delay(Duration::ZERO);
            }
        }
        // Every node starts on the previous release; one after the other,
        // each is stopped and started again on this build, under load: the
        // cluster runs mixed (N−1 and N) between the first and the last
        // (card #1214).
        "rolling-upgrade" => {
            let order: Vec<usize> = (0..cluster.nodes.len())
                .filter(|i| *i != writer)
                .chain(std::iter::once(writer))
                .collect();
            for i in order {
                let clean = cluster.nodes[i].stop(Duration::from_secs(30)).await?;
                if !clean {
                    report.violations.push(format!(
                        "n{} (previous release) did not stop within 30 s of a SIGTERM",
                        i + 1
                    ));
                }
                cluster.nodes[i].bin = bin_now.clone();
                cluster.start(i, &http).await?;
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
        "flapping" => {
            for _ in 0..10 {
                cluster.relays[last].cut();
                tokio::time::sleep(Duration::from_millis(1500)).await;
                cluster.relays[last].heal();
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        }
        // Total network partition: every node stays alive and receives
        // client requests, but no node can reach any peer for 20 s.
        "partition-all" => {
            for relay in &cluster.relays {
                relay.cut();
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
            for relay in &cluster.relays {
                relay.heal();
            }
        }
        // Temporary loss of majority: kill the writer and one replica,
        // leaving a lone survivor for 15 s, then bring both back.
        "majority-loss" => {
            cluster.nodes[writer].kill().await?;
            cluster.nodes[last].kill().await?;
            tokio::time::sleep(Duration::from_secs(15)).await;
            cluster.start(writer, &http).await?;
            cluster.start(last, &http).await?;
        }
        _ => unreachable!(),
    }
    let recovered_at = load.now();
    load.relogin_all();
    tokio::time::sleep(opts.settle).await;
    load.stop.store(true, Ordering::SeqCst);
    for task in tasks {
        let _ = task.await;
    }
    let stopped_at = load.now();

    report.stats = load.stats(fault_at, recovered_at, stopped_at);
    // Not unavailable for long: a writer lost or paused is replaced within
    // a few seconds (card #1088: 16 s after a crash and 40 s after a pause
    // before).
    if !NO_QUORUM_ALLOWED.contains(&name) {
        if let Some(gap) = report.stats["longest_without_commit_s"].as_f64() {
            if gap > MAX_WITHOUT_COMMIT_S {
                report.violations.push(format!(
                    "{gap:.1} s without a committed transfer (from {:.1} s): more than {MAX_WITHOUT_COMMIT_S} s",
                    report.stats["longest_without_commit_from_s"].as_f64().unwrap_or(0.0)
                ));
            }
        }
    }
    report.stats["writer_at_fault"] = json!(report.stats_writer);
    liveness(&load, recovered_at, stopped_at, &mut report);
    let snapshots = converge(&load, &mut report).await;
    for (i, snap) in snapshots.iter().enumerate() {
        if let Some(snap) = snap {
            check_node(&load, i, snap, &mut report);
        }
    }
    for (i, _) in snapshots.iter().enumerate() {
        check_indexes(&load, i, &mut report).await;
    }
    Ok(report)
}

/// Which node is the writer now: the one a transaction's begin names.
async fn current_writer(load: &Load, nodes: usize) -> Res<usize> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok((s, body)) = load
            .call(0, "POST", &db_path("/transaction/begin"), Some(json!({})))
            .await
        {
            if s.is_success() {
                let tx = body["id"].as_str().unwrap_or_default().to_string();
                let _ = load
                    .call(
                        0,
                        "POST",
                        &db_path(&format!("/transaction/{tx}/rollback")),
                        None,
                    )
                    .await;
                let node = body["node"].as_str().unwrap_or_default();
                if let Some(i) = node
                    .strip_prefix('n')
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| (1..=nodes).contains(n))
                {
                    return Ok(i - 1);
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

async fn setup(load: &Load) -> Res<()> {
    let must = |what: &str, r: Result<(StatusCode, Value), String>| match r {
        Ok((s, _)) if s.is_success() => Ok(()),
        Ok((s, body)) => Err(format!("{what}: HTTP {s} {body}")),
        Err(e) => Err(format!("{what}: {e}")),
    };
    // Every node must know every node before the load starts, or the
    // first writes are taken by a node that believes it is alone.
    must(
        "create database",
        load.call_ready(0, "POST", "/_api/database", Some(json!({"name": DB})))
            .await,
    )?;
    for c in ["accounts", "ledger", "events", "users", "hot"] {
        must(
            &format!("create {c}"),
            load.call_ready(0, "POST", &db_path("/collection"), Some(json!({"name": c})))
                .await,
        )?;
    }
    for (c, field) in [("events", "uid"), ("users", "email")] {
        must(
            &format!("index {c}.{field}"),
            load.call_ready(
                0,
                "POST",
                &db_path(&format!("/index/{c}")),
                Some(json!({"name": format!("{field}_unique"), "field": field,
                            "type": "persistent", "unique": true})),
            )
            .await,
        )?;
    }
    for a in 0..ACCOUNTS {
        must(
            "create account",
            load.call_ready(
                0,
                "POST",
                &db_path("/document/accounts"),
                Some(json!({"_key": format!("a{a}"), "balance": START_BALANCE})),
            )
            .await,
        )?;
    }
    // Wait until every node has the accounts and both unique indexes.
    let deadline = Instant::now() + Duration::from_secs(60);
    for i in 0..load.urls.len() {
        loop {
            let accounts = load
                .query(i, "RETURN COLLECTION_COUNT('accounts')")
                .await
                .ok()
                .and_then(|r| r.first().and_then(Value::as_u64));
            let mut indexes = true;
            for (c, name) in [("events", "uid_unique"), ("users", "email_unique")] {
                let listed = load
                    .call(i, "GET", &db_path(&format!("/index/{c}")), None)
                    .await;
                indexes &= matches!(listed, Ok((s, body)) if s.is_success() && body.to_string().contains(name));
            }
            if accounts == Some(ACCOUNTS) && indexes {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "n{} did not receive the schema and the accounts within 60 s",
                    i + 1
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    // And until a writer is elected: a new cluster has none for its first
    // seconds, and the load is there to measure the failure, not the start.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let begun = load
            .call_ready(0, "POST", &db_path("/transaction/begin"), Some(json!({})))
            .await;
        if let Ok((s, body)) = &begun {
            if s.is_success() {
                let tx = body["id"].as_str().unwrap_or_default();
                let _ = load
                    .call_ready(
                        0,
                        "POST",
                        &db_path(&format!("/transaction/{tx}/rollback")),
                        None,
                    )
                    .await;
                return Ok(());
            }
        }
        if Instant::now() > deadline {
            return Err(format!("no writer elected within 60 s: {begun:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn db_path(rest: &str) -> String {
    format!("/_api/database/{DB}{rest}")
}

// ---------------------------------------------------------------- load

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    /// Acknowledged: it must be there.
    Ok,
    /// Refused: it must not be there.
    Failed,
    /// No answer, or an error that does not say: either.
    Unknown,
}

struct Transfer {
    key: String,
    outcome: Outcome,
    at: f64,
    node: usize,
}

struct Write {
    key: String,
    outcome: Outcome,
    at: f64,
    node: usize,
}

struct Load {
    http: reqwest::Client,
    urls: Vec<String>,
    tokens: Mutex<Vec<Option<String>>>,
    stop: AtomicBool,
    start: Instant,
    /// The node whose disk was lost, 1-based; 0 for none.
    wiped: AtomicU64,
    transfers: Mutex<Vec<Transfer>>,
    events: Mutex<Vec<Write>>,
    claims: Mutex<Vec<Write>>,
    /// Refusals by their message, to read why a node said no.
    refusals: Mutex<BTreeMap<String, u64>>,
}

impl Load {
    fn new(http: reqwest::Client, urls: Vec<String>) -> Self {
        let n = urls.len();
        Load {
            http,
            urls,
            tokens: Mutex::new(vec![None; n]),
            stop: AtomicBool::new(false),
            start: Instant::now(),
            wiped: AtomicU64::new(0),
            transfers: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            claims: Mutex::new(Vec::new()),
            refusals: Mutex::new(BTreeMap::new()),
        }
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// A node restarted, or restarted empty, may not know an old token.
    fn relogin_all(&self) {
        for t in self.tokens.lock().unwrap().iter_mut() {
            *t = None;
        }
    }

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

    /// One request; `Err` when no answer came.
    async fn call(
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
            let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
            return Ok((status, value));
        }
        unreachable!()
    }

    /// Every row of `query`, batch after batch.
    /// [`Self::call`], tried again while the node answers 503: a node
    /// that starts empty takes no write until its first full sync is done,
    /// and a new cluster has no writer for its first seconds.
    async fn call_ready(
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
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                _ => return r,
            }
        }
    }

    async fn query(&self, node: usize, query: &str) -> Result<Vec<Value>, String> {
        let (s, mut body) = self
            .call(
                node,
                "POST",
                &db_path("/cursor"),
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

    fn refused(&self, what: &str, status: StatusCode, body: &Value) {
        let msg = body["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        // Keys and numbers vary: count the messages by their shape.
        let mut shape = String::new();
        for c in msg.chars() {
            if !c.is_ascii_digit() {
                shape.push(c);
            } else if !shape.ends_with('#') {
                shape.push('#');
            }
        }
        let msg = shape;
        let msg: String = msg.chars().take(110).collect();
        *self
            .refusals
            .lock()
            .unwrap()
            .entry(format!("{what} {status}: {msg}"))
            .or_default() += 1;
    }

    fn spawn(self: Arc<Self>, opts: &Opts) -> Vec<tokio::task::JoinHandle<()>> {
        let mut tasks = Vec::new();
        let n = self.urls.len();
        // Then one that stays on each node. The others go round the nodes,
        // and one that hangs (paused, cut off) holds them all for
        // `REQUEST_TIMEOUT` at a time: a writer elected after 9 s was seen
        // to commit after 16 (writer-freeze, 2026-12-13 and 12-22).
        let roaming = opts.clients;
        for c in 0..roaming + n as u32 {
            let load = self.clone();
            let seed = opts.seed.wrapping_mul(1000) + c as u64;
            tasks.push(tokio::spawn(async move {
                let mut rng = Rng::new(seed);
                let mut seq = 0u64;
                while !load.stopped() {
                    let node = match c.checked_sub(roaming) {
                        Some(own) => own as usize,
                        None => (c as usize + seq as usize) % n,
                    };
                    let key = format!("t{c}-{seq}");
                    let outcome = load.transfer(node, &key, &mut rng).await;
                    let at = load.now();
                    load.transfers.lock().unwrap().push(Transfer {
                        key,
                        outcome,
                        at,
                        node,
                    });
                    if outcome != Outcome::Ok {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    seq += 1;
                }
            }));
        }
        for node in 0..n {
            let load = self.clone();
            tasks.push(tokio::spawn(async move {
                let mut seq = 0u64;
                while !load.stopped() {
                    let key = format!("e{}-{seq}", node + 1);
                    let doc = json!({"_key": key, "uid": format!("u{}-{seq}", node + 1)});
                    let outcome = load.insert(node, "events", doc).await;
                    let at = load.now();
                    load.events.lock().unwrap().push(Write {
                        key,
                        outcome,
                        at,
                        node,
                    });
                    seq += 1;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }));
            let load = self.clone();
            tasks.push(tokio::spawn(async move {
                let mut last = u128::MAX;
                while !load.stopped() {
                    let slot = load.start.elapsed().as_millis() / CLAIM_SLOT_MS;
                    if slot == last {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        continue;
                    }
                    last = slot;
                    let key = format!("c{}-{slot}", node + 1);
                    let doc = json!({"_key": key, "email": format!("m{slot}")});
                    let outcome = load.insert(node, "users", doc).await;
                    let at = load.now();
                    load.claims.lock().unwrap().push(Write {
                        key,
                        outcome,
                        at,
                        node,
                    });
                }
            }));
            // The same few documents replaced through every node at once,
            // outside any transaction: whatever wins, every node must end
            // with the same version (card #1078). Each replace has a field
            // the one before had not, and lacks that one's: a copy that
            // merges what it receives keeps both.
            let load = self.clone();
            tasks.push(tokio::spawn(async move {
                let mut seq = 0u64;
                while !load.stopped() {
                    let key = format!("h{}", seq % HOT_KEYS);
                    // A replace does not create: the first round does.
                    let replace = seq >= HOT_KEYS;
                    let _ = load
                        .call(
                            node,
                            "PUT",
                            &db_path(&format!(
                                "/document/hot/{key}?upsert={}&replace={replace}",
                                !replace
                            )),
                            Some(json!({
                                "by": node + 1,
                                "n": seq,
                                format!("f{}", seq / HOT_KEYS % 7): true,
                            })),
                        )
                        .await;
                    seq += 1;
                    tokio::time::sleep(Duration::from_millis(7)).await;
                }
            }));
        }
        tasks
    }

    async fn insert(&self, node: usize, collection: &str, doc: Value) -> Outcome {
        match self
            .call(
                node,
                "POST",
                &db_path(&format!("/document/{collection}")),
                Some(doc),
            )
            .await
        {
            Err(_) => Outcome::Unknown,
            Ok((s, _)) if s.is_success() => Outcome::Ok,
            Ok((s, body)) => {
                self.refused(collection, s, &body);
                if s.is_server_error() {
                    Outcome::Unknown
                } else {
                    Outcome::Failed
                }
            }
        }
    }

    /// One transfer between two accounts, in a transaction. Until the
    /// commit is sent nothing can be applied, whatever the answers.
    async fn transfer(&self, node: usize, key: &str, rng: &mut Rng) -> Outcome {
        let from = rng.below(ACCOUNTS);
        let to = (from + 1 + rng.below(ACCOUNTS - 1)) % ACCOUNTS;
        let amount = 1 + rng.below(50) as i64;
        let base = db_path("/transaction");
        let begun = self
            .call(
                node,
                "POST",
                &format!("{base}/begin"),
                Some(json!({"isolationLevel": "serializable"})),
            )
            .await;
        let tx = match begun {
            Ok((s, body)) if s.is_success() => body["id"].as_str().unwrap_or_default().to_string(),
            Ok((s, body)) => {
                self.refused("begin", s, &body);
                return Outcome::Failed;
            }
            Err(_) => return Outcome::Failed,
        };
        let staged: Result<(), ()> = async {
            let mut balances = [0i64; 2];
            for (i, a) in [from, to].iter().enumerate() {
                match self
                    .call(node, "GET", &format!("{base}/{tx}/document/accounts/a{a}"), None)
                    .await
                {
                    Ok((s, doc)) if s.is_success() => {
                        balances[i] = doc["balance"].as_i64().ok_or(())?
                    }
                    Ok((s, body)) => {
                        self.refused("read", s, &body);
                        return Err(());
                    }
                    Err(_) => return Err(()),
                }
            }
            let writes = [
                ("PUT", format!("{base}/{tx}/document/accounts/a{from}"), json!({"balance": balances[0] - amount})),
                ("PUT", format!("{base}/{tx}/document/accounts/a{to}"), json!({"balance": balances[1] + amount})),
                (
                    "POST",
                    format!("{base}/{tx}/document/ledger"),
                    json!({"_key": key, "from": format!("a{from}"), "to": format!("a{to}"), "amount": amount}),
                ),
            ];
            for (method, path, body) in writes {
                match self.call(node, method, &path, Some(body)).await {
                    Ok((s, _)) if s.is_success() => {}
                    Ok((s, body)) => {
                        self.refused("write", s, &body);
                        return Err(());
                    }
                    Err(_) => return Err(()),
                }
            }
            Ok(())
        }
        .await;
        if staged.is_err() {
            let _ = self
                .call(node, "POST", &format!("{base}/{tx}/rollback"), None)
                .await;
            return Outcome::Failed;
        }
        match self
            .call(node, "POST", &format!("{base}/{tx}/commit"), None)
            .await
        {
            Err(_) => Outcome::Unknown,
            Ok((s, _)) if s.is_success() => Outcome::Ok,
            Ok((s, body)) => {
                self.refused("commit", s, &body);
                if s.is_server_error() {
                    Outcome::Unknown
                } else {
                    Outcome::Failed
                }
            }
        }
    }

    fn stats(&self, fault_at: f64, recovered_at: f64, stopped_at: f64) -> Value {
        let count = |v: &[(Outcome, f64)]| {
            let mut m = BTreeMap::new();
            for (o, _) in v {
                *m.entry(format!("{o:?}").to_lowercase()).or_insert(0u64) += 1;
            }
            json!(m)
        };
        let transfers: Vec<(Outcome, f64)> = self
            .transfers
            .lock()
            .unwrap()
            .iter()
            .map(|t| (t.outcome, t.at))
            .collect();
        let events: Vec<(Outcome, f64)> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|w| (w.outcome, w.at))
            .collect();
        let claims: Vec<(Outcome, f64)> = self
            .claims
            .lock()
            .unwrap()
            .iter()
            .map(|w| (w.outcome, w.at))
            .collect();
        // The longest stretch without a committed transfer, and when the
        // first one after the failure was answered.
        let mut commits: Vec<f64> = transfers
            .iter()
            .filter(|(o, _)| *o == Outcome::Ok)
            .map(|(_, at)| *at)
            .collect();
        commits.sort_by(f64::total_cmp);
        let mut longest = 0f64;
        let mut longest_from = 0f64;
        let mut prev = commits.first().copied().unwrap_or(0.0);
        for at in &commits {
            if at - prev > longest {
                longest = at - prev;
                longest_from = prev;
            }
            prev = *at;
        }
        if stopped_at - prev > longest {
            longest = stopped_at - prev;
            longest_from = prev;
        }
        let resumed = commits
            .iter()
            .find(|at| **at > fault_at + 0.5)
            .map(|at| at - fault_at);
        json!({
            "fault_at": round(fault_at),
            "recovered_at": round(recovered_at),
            "stopped_at": round(stopped_at),
            "transfers": count(&transfers),
            "events": count(&events),
            "claims": count(&claims),
            "longest_without_commit_s": round(longest),
            "longest_without_commit_from_s": round(longest_from),
            "first_commit_after_fault_s": resumed.map(round),
            "refusals": *self.refusals.lock().unwrap(),
        })
    }
}

fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

// ---------------------------------------------------------------- checks

struct Report {
    name: String,
    stats_writer: String,
    stats: Value,
    violations: Vec<String>,
    notes: Vec<String>,
}

impl Report {
    fn new(name: &str) -> Self {
        Report {
            name: name.to_string(),
            stats_writer: String::new(),
            stats: json!({}),
            violations: Vec::new(),
            notes: Vec::new(),
        }
    }
    fn failed(name: &str, why: String) -> Self {
        let mut r = Report::new(name);
        r.violations.push(why);
        r
    }
    fn to_json(&self) -> Value {
        json!({
            "scenario": self.name,
            "stats": self.stats,
            "notes": self.notes,
            "violations": self.violations,
        })
    }
}

/// The cluster works again: in the last half of the time after the
/// recovery, transfers committed and every node accepted events.
fn liveness(load: &Load, recovered_at: f64, stopped_at: f64, report: &mut Report) {
    let from = recovered_at + (stopped_at - recovered_at) / 2.0;
    let committed = load
        .transfers
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.outcome == Outcome::Ok && t.at >= from)
        .count();
    if committed == 0 {
        report.violations.push(format!(
            "no transfer committed between {from:.1} s and {stopped_at:.1} s, after the recovery"
        ));
    }
    for node in 0..load.urls.len() {
        let accepted = load
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.node == node && w.outcome == Outcome::Ok && w.at >= from)
            .count();
        if accepted == 0 {
            report.violations.push(format!(
                "n{} accepted no event between {from:.1} s and {stopped_at:.1} s, after the recovery",
                node + 1
            ));
        }
    }
    let by_node: HashMap<usize, usize> = load
        .transfers
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.outcome == Outcome::Ok && t.at >= from)
        .fold(HashMap::new(), |mut m, t| {
            *m.entry(t.node).or_default() += 1;
            m
        });
    for node in 0..load.urls.len() {
        if !by_node.contains_key(&node) {
            report.violations.push(format!(
                "no transfer sent to n{} committed after the recovery",
                node + 1
            ));
        }
    }
}

/// What a node holds of the four collections.
#[derive(PartialEq, Eq, Clone)]
struct Snapshot {
    accounts: BTreeMap<String, i64>,
    /// key -> (from, to, amount)
    ledger: BTreeMap<String, (String, String, i64)>,
    events: BTreeSet<String>,
    /// key -> email
    users: BTreeMap<String, String>,
    /// key -> the whole hot document, `_rev` included.
    hot: BTreeMap<String, Value>,
    /// COLLECTION_COUNT of the four, in that order.
    counts: Vec<u64>,
}

async fn snapshot(load: &Load, node: usize) -> Result<Snapshot, String> {
    let accounts = load
        .query(node, "FOR d IN accounts RETURN [d._key, d.balance]")
        .await?
        .into_iter()
        .map(|r| (s(&r[0]), r[1].as_i64().unwrap_or(i64::MIN)))
        .collect();
    let ledger = load
        .query(
            node,
            "FOR d IN ledger RETURN [d._key, d.from, d.to, d.amount]",
        )
        .await?
        .into_iter()
        .map(|r| (s(&r[0]), (s(&r[1]), s(&r[2]), r[3].as_i64().unwrap_or(0))))
        .collect();
    let events = load
        .query(node, "FOR d IN events RETURN d._key")
        .await?
        .iter()
        .map(s)
        .collect();
    let users = load
        .query(node, "FOR d IN users RETURN [d._key, d.email]")
        .await?
        .into_iter()
        .map(|r| (s(&r[0]), s(&r[1])))
        .collect();
    let hot = load
        .query(node, "FOR d IN hot RETURN d")
        .await?
        .into_iter()
        .map(|d| (s(&d["_key"]), d))
        .collect();
    let counts = load
        .query(
            node,
            "RETURN [COLLECTION_COUNT('accounts'), COLLECTION_COUNT('ledger'), \
             COLLECTION_COUNT('events'), COLLECTION_COUNT('users')]",
        )
        .await?
        .first()
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_u64().unwrap_or(u64::MAX)).collect())
        .unwrap_or_default();
    Ok(Snapshot {
        accounts,
        ledger,
        events,
        users,
        hot,
        counts,
    })
}

fn s(v: &Value) -> String {
    v.as_str()
        .map(str::to_string)
        .unwrap_or_else(|| v.to_string())
}

/// Wait until every node holds the same documents; report the difference
/// if they still do not after [`CONVERGE`].
async fn converge(load: &Load, report: &mut Report) -> Vec<Option<Snapshot>> {
    let started = Instant::now();
    let n = load.urls.len();
    loop {
        let mut snaps = Vec::new();
        for node in 0..n {
            snaps.push(snapshot(load, node).await);
        }
        let all_read = snaps.iter().all(Result::is_ok);
        let same = all_read && {
            let first = snaps[0].as_ref().unwrap();
            snaps.iter().all(|s| {
                let s = s.as_ref().unwrap();
                // Counts are checked against the documents, not across
                // nodes: a node's count may lag its documents briefly.
                s.accounts == first.accounts
                    && s.ledger == first.ledger
                    && s.events == first.events
                    && s.users == first.users
                    && s.hot == first.hot
            })
        };
        // Compared empty, they would agree whatever a replica does.
        if same && snaps[0].as_ref().unwrap().hot.len() as u64 != HOT_KEYS {
            report.violations.push(format!(
                "the hot collection does not hold its {HOT_KEYS} documents"
            ));
        }
        if same {
            report.stats["converged_after_s"] = json!(round(started.elapsed().as_secs_f64()));
            return snaps.into_iter().map(Result::ok).collect();
        }
        if started.elapsed() > CONVERGE {
            for (i, snap) in snaps.iter().enumerate() {
                if let Err(e) = snap {
                    report
                        .violations
                        .push(format!("n{} could not be read after the load: {e}", i + 1));
                }
            }
            if all_read {
                let first = snaps[0].as_ref().unwrap();
                for (i, snap) in snaps.iter().enumerate().skip(1) {
                    let snap = snap.as_ref().unwrap();
                    diverged(
                        "accounts",
                        1,
                        i + 1,
                        &first.accounts,
                        &snap.accounts,
                        report,
                    );
                    diverged("ledger", 1, i + 1, &first.ledger, &snap.ledger, report);
                    let ev = |s: &BTreeSet<String>| -> BTreeMap<String, ()> {
                        s.iter().map(|k| (k.clone(), ())).collect()
                    };
                    diverged(
                        "events",
                        1,
                        i + 1,
                        &ev(&first.events),
                        &ev(&snap.events),
                        report,
                    );
                    diverged("users", 1, i + 1, &first.users, &snap.users, report);
                    diverged("hot", 1, i + 1, &first.hot, &snap.hot, report);
                }
            }
            return snaps.into_iter().map(Result::ok).collect();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn diverged<V: PartialEq + std::fmt::Debug>(
    what: &str,
    a: usize,
    b: usize,
    left: &BTreeMap<String, V>,
    right: &BTreeMap<String, V>,
    report: &mut Report,
) {
    let only_a: Vec<&String> = left.keys().filter(|k| !right.contains_key(*k)).collect();
    let only_b: Vec<&String> = right.keys().filter(|k| !left.contains_key(*k)).collect();
    let differ: Vec<String> = left
        .iter()
        .filter_map(|(k, v)| match right.get(k) {
            Some(w) if w != v => Some(format!("{k}: {v:?} on n{a}, {w:?} on n{b}")),
            _ => None,
        })
        .collect();
    if only_a.is_empty() && only_b.is_empty() && differ.is_empty() {
        return;
    }
    report.violations.push(format!(
        "n{a} and n{b} still disagree on {what} after {} s: {} only on n{a} {:?}, {} only on n{b} {:?}, {} differ {:?}",
        CONVERGE.as_secs(),
        only_a.len(),
        only_a.iter().take(5).collect::<Vec<_>>(),
        only_b.len(),
        only_b.iter().take(5).collect::<Vec<_>>(),
        differ.len(),
        differ.iter().take(5).collect::<Vec<_>>(),
    ));
}

fn check_node(load: &Load, node: usize, snap: &Snapshot, report: &mut Report) {
    let n = node + 1;
    let mut v = Vec::new();

    // The bank: money is neither made nor lost, and each balance is what
    // the ledger present says.
    let total: i64 = snap.accounts.values().sum();
    if total != START_BALANCE * ACCOUNTS as i64 || snap.accounts.len() as u64 != ACCOUNTS {
        v.push(format!(
            "n{n}: {} accounts holding {total}, not {ACCOUNTS} holding {}",
            snap.accounts.len(),
            START_BALANCE * ACCOUNTS as i64
        ));
    }
    let mut expected: BTreeMap<String, i64> = (0..ACCOUNTS)
        .map(|a| (format!("a{a}"), START_BALANCE))
        .collect();
    for (from, to, amount) in snap.ledger.values() {
        *expected.entry(from.clone()).or_default() -= amount;
        *expected.entry(to.clone()).or_default() += amount;
    }
    let wrong: Vec<String> = expected
        .iter()
        .filter(|(k, want)| snap.accounts.get(*k) != Some(want))
        .map(|(k, want)| {
            format!(
                "{k} holds {:?}, its ledger says {want}",
                snap.accounts.get(k)
            )
        })
        .collect();
    if !wrong.is_empty() {
        v.push(format!(
            "n{n}: {} account(s) disagree with the ledger (a transfer half applied, or an update lost): {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(5)]
        ));
    }

    // Durability and refusals.
    let wiped = load.wiped.load(Ordering::SeqCst) as usize;
    let mut lost_with_disk = 0u64;
    {
        let transfers = load.transfers.lock().unwrap();
        let present = |k: &str| snap.ledger.contains_key(k);
        check_outcomes(
            n,
            "transfer",
            transfers
                .iter()
                .map(|t| (t.key.as_str(), t.outcome, t.node)),
            present,
            None,
            &mut v,
            &mut lost_with_disk,
        );
    }
    {
        let events = load.events.lock().unwrap();
        check_outcomes(
            n,
            "event",
            events.iter().map(|w| (w.key.as_str(), w.outcome, w.node)),
            |k| snap.events.contains(k),
            (wiped > 0).then_some(wiped - 1),
            &mut v,
            &mut lost_with_disk,
        );
    }
    {
        let claims = load.claims.lock().unwrap();
        check_outcomes(
            n,
            "claim",
            claims.iter().map(|w| (w.key.as_str(), w.outcome, w.node)),
            |k| snap.users.contains_key(k),
            (wiped > 0).then_some(wiped - 1),
            &mut v,
            &mut lost_with_disk,
        );
    }
    if node == 0 && lost_with_disk > 0 {
        report.notes.push(format!(
            "{lost_with_disk} write(s) acknowledged by the node whose disk was lost had not reached another node"
        ));
        report.stats["lost_with_disk"] = json!(lost_with_disk);
    }

    // Unique emails.
    let mut holders: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (k, email) in &snap.users {
        holders.entry(email).or_default().push(k);
    }
    let twice: Vec<String> = holders
        .iter()
        .filter(|(_, ks)| ks.len() > 1)
        .map(|(e, ks)| format!("{e}: {ks:?}"))
        .collect();
    if !twice.is_empty() {
        v.push(format!(
            "n{n}: {} email(s) held by more than one user: {:?}",
            twice.len(),
            &twice[..twice.len().min(5)]
        ));
    }

    // Counts.
    let held = [
        snap.accounts.len() as u64,
        snap.ledger.len() as u64,
        snap.events.len() as u64,
        snap.users.len() as u64,
    ];
    for (i, c) in ["accounts", "ledger", "events", "users"].iter().enumerate() {
        if snap.counts.get(i) != Some(&held[i]) {
            v.push(format!(
                "n{n}: COLLECTION_COUNT('{c}') is {:?}, the collection holds {}",
                snap.counts.get(i),
                held[i]
            ));
        }
    }
    report.violations.extend(v);
}

/// Acknowledged ⊆ present ⊆ acknowledged ∪ unanswered. Writes
/// acknowledged by `lossy` (the node whose disk was lost) may be missing.
fn check_outcomes<'a>(
    n: usize,
    what: &str,
    sent: impl Iterator<Item = (&'a str, Outcome, usize)>,
    present: impl Fn(&str) -> bool,
    lossy: Option<usize>,
    v: &mut Vec<String>,
    lost_with_disk: &mut u64,
) {
    let mut missing = Vec::new();
    let mut applied = Vec::new();
    for (key, outcome, node) in sent {
        match (outcome, present(key)) {
            (Outcome::Ok, false) if Some(node) == lossy => *lost_with_disk += 1,
            (Outcome::Ok, false) => missing.push(key.to_string()),
            (Outcome::Failed, true) => applied.push(key.to_string()),
            _ => {}
        }
    }
    if !missing.is_empty() {
        v.push(format!(
            "n{n}: {} acknowledged {what}(s) missing: {:?}",
            missing.len(),
            &missing[..missing.len().min(5)]
        ));
    }
    if !applied.is_empty() {
        v.push(format!(
            "n{n}: {} refused {what}(s) present: {:?}",
            applied.len(),
            &applied[..applied.len().min(5)]
        ));
    }
}

async fn check_indexes(load: &Load, node: usize, report: &mut Report) {
    for c in ["events", "users"] {
        match load
            .call(node, "POST", &db_path(&format!("/index/{c}/check")), None)
            .await
        {
            Ok((s, body)) if s.is_success() => {
                if body["consistent"].as_bool() != Some(true) {
                    let detail: String = body.to_string().chars().take(400).collect();
                    report.violations.push(format!(
                        "n{}: the indexes of {c} disagree with its documents: {detail}",
                        node + 1
                    ));
                }
            }
            Ok((s, body)) => report.violations.push(format!(
                "n{}: index check of {c}: HTTP {s} {body}",
                node + 1
            )),
            Err(e) => report
                .violations
                .push(format!("n{}: index check of {c}: {e}", node + 1)),
        }
    }
}
