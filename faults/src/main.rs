//! Fault tests for SoliDB: what it keeps when it is killed mid-write.
//!
//! ```text
//! faults crash --bin ./solidb --engine solistore --durability full --cycles 20 --out crash.jsonl
//! faults probe-client-tx --bin ./solidb
//! faults isolation --bin ./solidb --mode doc --isolation serializable --history h.json
//! ```
//!
//! The server is a real binary started and killed by the harness, on a data
//! directory of its own (`--data`, deleted first). `crash` is described in
//! `crash.rs`; `probe-client-tx` checks what the Rust client's transaction
//! calls actually do.

mod cluster;
mod corrupt;
mod crash;
mod isolation;
mod mixed;
mod netproxy;
mod probe;
mod server;
mod shards;
mod soak;
mod zones;

use std::collections::HashMap;
use std::path::PathBuf;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// xorshift64*, seeded: a run is reproducible up to the kill timings.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next_u64() % n
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage:\n  faults crash --bin PATH [--engine solistore] [--durability eventual|full] \
         [--cycles N] [--tx-writers N] [--single-writers N] [--single-rate N] [--min-ms N] [--max-ms N] \
         [--tx-isolation read_committed|read_uncommitted|repeatable_read|serializable] [--seed N] \
         [--port N] [--data DIR] [--out FILE]\n  faults probe-client-tx --bin PATH [--port N] [--data DIR]\n  \
         faults isolation --bin PATH [--mode doc|sdbql|cursor|driver] [--isolation LEVEL] [--clients N] [--keys N] \
         [--max-writes N] [--secs N] [--seed N] [--history FILE] [--port N] [--data DIR]\n  \
         faults cluster --bin PATH [--scenarios a,b|all] [--old-bin PATH] [--nodes N] [--clients N] [--warmup-secs N] \
         [--settle-secs N] [--seed N] [--port N] [--data DIR] [--out FILE]\n  \
         faults shards --bin PATH [--scenarios a,b|all] [--old-bin PATH] [--writers N] [--warmup-secs N] \
         [--settle-secs N] [--seed N] [--port N] [--data DIR] [--out FILE]\n  \
         faults zones --bin PATH [--scenarios a,b|all] [--writers N] [--warmup-secs N] \
         [--seed N] [--port N] [--data DIR] [--out FILE]\n  \
         faults soak --bin PATH [--secs N] [--warmup-secs N] [--sample-secs N] [--clients N] \
         [--seed N] [--port N] [--data DIR] [--out FILE]\n  \
         faults corrupt --bin PATH [--kinds torn-wal,flipped-wal,flipped-table,disk-full|all] [--docs N] \
         [--seed N] [--port N] [--data DIR] [--out FILE]"
    );
    std::process::exit(2)
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        usage()
    };
    let mut opt: HashMap<String, String> = HashMap::new();
    let mut it = args[1..].iter();
    while let Some(k) = it.next() {
        let Some(name) = k.strip_prefix("--") else {
            usage()
        };
        let Some(v) = it.next() else { usage() };
        opt.insert(name.to_string(), v.clone());
    }
    let get = |k: &str, d: &str| opt.get(k).cloned().unwrap_or_else(|| d.to_string());
    let num = |k: &str, d: u64| {
        get(k, &d.to_string())
            .parse::<u64>()
            .unwrap_or_else(|_| usage())
    };

    let bin = PathBuf::from(opt.get("bin").cloned().unwrap_or_else(|| usage()));
    let engine = get("engine", "solistore");
    let durability = get("durability", "eventual");
    let port = num("port", 6900) as u16;
    let data = PathBuf::from(get(
        "data",
        &format!("/tmp/faults-{cmd}-{engine}-{durability}"),
    ));
    if data.exists() {
        std::fs::remove_dir_all(&data)?;
    }
    std::fs::create_dir_all(&data)?;
    let log = data.with_extension("server.log");
    let _ = std::fs::remove_file(&log);
    let env = vec![
        ("SOLIDB_ENGINE".to_string(), engine.clone()),
        ("SOLIDB_DURABILITY".to_string(), durability.clone()),
    ];
    let mut server = server::Server::new(bin, data, port, env, log);

    match cmd.as_str() {
        "corrupt" => {
            let opts = corrupt::Opts {
                docs: num("docs", 3000) as u32,
                kinds: match get("kinds", "all").as_str() {
                    "all" => corrupt::KINDS.iter().map(|k| k.to_string()).collect(),
                    list => list.split(',').map(str::to_string).collect(),
                },
                seed: num("seed", 1),
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] corrupt: {:?}, {} documents, engine {engine}, durability {durability}",
                opts.kinds, opts.docs
            );
            let violations = corrupt::run(&mut server, opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "soak" => {
            // A bounded cache, so its warming is not taken for a leak.
            server
                .env
                .push(("SOLIDB_BLOCK_CACHE".to_string(), "128MB".to_string()));
            let opts = soak::Opts {
                secs: num("secs", 3600),
                warmup_secs: num("warmup-secs", 300),
                sample_secs: num("sample-secs", 30),
                clients: num("clients", 8) as u32,
                seed: num("seed", 1),
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] soak: {} s, {} clients, engine {engine}, durability {durability}",
                opts.secs, opts.clients
            );
            let violations = soak::run(&mut server, opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "crash" => {
            let opts = crash::Opts {
                cycles: num("cycles", 10) as u32,
                tx_writers: num("tx-writers", 4) as u32,
                single_writers: num("single-writers", 4) as u32,
                single_rate: num("single-rate", 2000) as u32,
                min_ms: num("min-ms", 500),
                max_ms: num("max-ms", 4000),
                tx_isolation: get("tx-isolation", "read_committed"),
                seed: num("seed", 1),
                power_loss: opt.get("lazyfs-fifo").map(|fifo| {
                    let done = opt.get("lazyfs-done").cloned().unwrap_or_else(|| usage());
                    (PathBuf::from(fifo), PathBuf::from(done))
                }),
                singles_may_be_lost: get("singles-may-be-lost", "0") == "1",
                tx_may_be_lost: get("tx-may-be-lost", "0") == "1",
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] crash: engine {engine}, durability {durability}, {} cycles",
                opts.cycles
            );
            let violations = crash::run(&mut server, opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "isolation" => {
            let opts = isolation::Opts {
                mode: get("mode", "doc"),
                isolation: get("isolation", "serializable"),
                clients: num("clients", 10) as u32,
                keys: num("keys", 8),
                max_writes: num("max-writes", 32),
                secs: num("secs", 30),
                seed: num("seed", 1),
            };
            let history = get("history", "history.json");
            let anomalies = isolation::run(&mut server, opts, &history).await?;
            std::process::exit(if anomalies == 0 { 0 } else { 1 });
        }
        "cluster" => {
            let scenarios = match get("scenarios", "all").as_str() {
                "all" => cluster::SCENARIOS
                    .iter()
                    .filter(|s| {
                        !cluster::NOT_IN_ALL.contains(s)
                            || (**s == "rolling-upgrade" && opt.contains_key("old-bin"))
                    })
                    .map(|s| s.to_string())
                    .collect(),
                list => list.split(',').map(str::to_string).collect(),
            };
            let opts = cluster::Opts {
                nodes: num("nodes", 3) as usize,
                base_port: port,
                seed: num("seed", 1),
                clients: num("clients", 6) as u32,
                scenarios,
                warmup: std::time::Duration::from_secs(num("warmup-secs", 5)),
                settle: std::time::Duration::from_secs(num("settle-secs", 20)),
                env: server.env.clone(),
                old_bin: opt.get("old-bin").map(PathBuf::from),
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] cluster: {} nodes, engine {engine}, durability {durability}, scenarios {}",
                opts.nodes,
                opts.scenarios.join(",")
            );
            let violations = cluster::run(&server.bin, &server.data, &opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "shards" => {
            let scenarios = match get("scenarios", "all").as_str() {
                // The rolling upgrade runs only with the release to start from.
                "all" => shards::SCENARIOS
                    .iter()
                    .filter(|s| **s != "shard-rolling-upgrade" || opt.contains_key("old-bin"))
                    .map(|s| s.to_string())
                    .collect(),
                list => list.split(',').map(str::to_string).collect(),
            };
            let opts = shards::Opts {
                base_port: port,
                seed: num("seed", 1),
                writers: num("writers", 6) as u32,
                scenarios,
                warmup: std::time::Duration::from_secs(num("warmup-secs", 5)),
                settle: std::time::Duration::from_secs(num("settle-secs", 20)),
                env: server.env.clone(),
                old_bin: opt.get("old-bin").map(PathBuf::from),
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] shards: engine {engine}, durability {durability}, scenarios {}",
                opts.scenarios.join(",")
            );
            let violations = shards::run(&server.bin, &server.data, &opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "zones" => {
            let scenarios = match get("scenarios", "all").as_str() {
                "all" => zones::SCENARIOS.iter().map(|s| s.to_string()).collect(),
                list => list.split(',').map(str::to_string).collect(),
            };
            let opts = zones::Opts {
                base_port: port,
                seed: num("seed", 1),
                writers: num("writers", 6) as u32,
                scenarios,
                warmup: std::time::Duration::from_secs(num("warmup-secs", 5)),
                env: server.env.clone(),
            };
            let mut out: Box<dyn std::io::Write> = match opt.get("out") {
                Some(p) => Box::new(std::fs::File::create(p)?),
                None => Box::new(std::io::stdout()),
            };
            eprintln!(
                "[faults] zones: engine {engine}, durability {durability}, scenarios {}",
                opts.scenarios.join(",")
            );
            let violations = zones::run(&server.bin, &server.data, &opts, &mut out).await?;
            eprintln!("[faults] done: {violations} violation(s)");
            std::process::exit(if violations == 0 { 0 } else { 1 });
        }
        "probe-client-tx" => {
            let findings = probe::run(&mut server).await?;
            println!("{}", serde_json::to_string_pretty(&findings)?);
        }
        _ => usage(),
    }
    Ok(())
}
