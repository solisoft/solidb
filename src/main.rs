// Use jemalloc instead of the system (glibc) allocator. RocksDB + many threads
// make glibc's per-thread arenas pin RSS at the high-water mark; jemalloc keeps
// RSS tracking the actual working set and returns freed memory to the OS.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc tuning, read by the allocator during its own initialization —
/// before `main`, which is why this is a link-time symbol and not a runtime
/// mallctl call. tikv-jemalloc-sys leaves `malloc_conf` weak, so this strong
/// definition wins at link time.
///
/// The symbol name must track the prefix: with
/// `unprefixed_malloc_on_supported_platforms` enabled it is plain
/// `malloc_conf`, and it would be `_rjem_malloc_conf` without. Getting this
/// wrong loses the tuning silently — which is exactly what
/// `log_allocator_tuning` below exists to catch.
///
/// `background_thread` is off by default, and without it an arena only purges
/// its dirty pages while some thread keeps allocating *in that arena*. Under a
/// burst of concurrent queries every Tokio worker grows its own arena; when the
/// burst ends those threads go idle and their freed pages stay resident
/// forever. Measured on a dev box with 89 databases: a 3200-query burst at 32×
/// concurrency took RSS from 662 MB to 1296 MB and was still at 954 MB five
/// minutes later. With a background purger and a 2s decay the same burst came
/// back to 625 MB, and the idle baseline dropped ~18%.
///
/// `thp:never` keeps jemalloc's mappings out of transparent huge pages. With
/// the kernel in THP `always` mode (the default on many distributions), every
/// range the decay purged came back on the next allocation as a freshly
/// zeroed 2 MB page: on an uncached 50-row driver query, page faults clearing
/// huge pages were ~30% of the server's CPU, and this option alone took the
/// query from ~200 to ~174 µs of CPU.
#[cfg(not(target_env = "msvc"))]
#[allow(non_upper_case_globals)]
#[export_name = "malloc_conf"]
pub static malloc_conf: &[u8; 73] =
    b"background_thread:true,dirty_decay_ms:2000,muzzy_decay_ms:2000,thp:never\0";

/// Restart jemalloc's background purger in a forked child.
///
/// jemalloc stops its background threads in the child of a `fork()` and
/// leaves them off (`background_thread_postfork_child`), while
/// `opt.background_thread` keeps reading `true`. `--daemon` forks, so a
/// daemonized server ran with no purger at all: on a dev box a `-d` server
/// up for five days held 9.2 GB resident (6.9 GB RSS + 2.1 GB swap) against
/// 918 MB allocated. Call this after daemonizing, before any other thread
/// exists.
#[cfg(unix)]
fn restore_allocator_background_thread() {
    use tikv_jemalloc_ctl::{background_thread, opt};

    if opt::background_thread::read().unwrap_or(false) {
        if let Err(e) = background_thread::write(true) {
            eprintln!("jemalloc: could not restart background_thread after fork: {e}");
        }
    }
}

/// Report the allocator options jemalloc is actually running with.
///
/// The tuning above is applied through a link-time symbol, so a rename in
/// tikv-jemalloc-sys (or a build that drops the prefix) would make it a no-op
/// with nothing to show for it. Reading the values back turns that from
/// invisible into a warning in the log. The background thread is read from
/// the live `background_thread` setting, not `opt.background_thread`: a fork
/// turns the former off and leaves the latter `true`.
#[cfg(not(target_env = "msvc"))]
fn log_allocator_tuning() {
    use tikv_jemalloc_ctl::{background_thread, raw};

    let background = background_thread::read().unwrap_or(false);
    // Decay intervals have no typed accessor in tikv-jemalloc-ctl; read the
    // mallctl directly. Both are `ssize_t` (-1 means "never decay").
    let dirty_ms = unsafe { raw::read::<isize>(b"opt.dirty_decay_ms\0") }.unwrap_or(-1);
    let muzzy_ms = unsafe { raw::read::<isize>(b"opt.muzzy_decay_ms\0") }.unwrap_or(-1);

    if background {
        tracing::info!(
            "jemalloc: background_thread=true, dirty_decay_ms={}, muzzy_decay_ms={}",
            dirty_ms,
            muzzy_ms
        );
    } else {
        tracing::warn!(
            "jemalloc: background_thread is OFF (dirty_decay_ms={}) — pages freed by \
             threads that then go idle will stay resident. Either the `malloc_conf` \
             symbol in main.rs is not reaching the allocator, or the process forked \
             without `restore_allocator_background_thread`.",
            dirty_ms
        );
    }
}

#[cfg(target_env = "msvc")]
fn log_allocator_tuning() {}

/// Parse a memory size: a plain byte count, or a number with a `K`/`M`/`G`
/// suffix (optionally `KB`/`MB`/`GB`). Multiples are binary, matching how the
/// RocksDB options in `storage::engine` are written — `512MB` is 512 * 1024^2.
fn parse_size(s: &str) -> Result<usize, String> {
    let t = s.trim();
    let upper = t.to_ascii_uppercase();
    // `to_ascii_uppercase` preserves length, so a suffix stripped from `upper`
    // leaves a prefix of the same length in `t`.
    let (digits, mult): (&str, usize) = if let Some(v) = upper.strip_suffix("GB") {
        (&t[..v.len()], 1 << 30)
    } else if let Some(v) = upper.strip_suffix("MB") {
        (&t[..v.len()], 1 << 20)
    } else if let Some(v) = upper.strip_suffix("KB") {
        (&t[..v.len()], 1 << 10)
    } else if let Some(v) = upper.strip_suffix('G') {
        (&t[..v.len()], 1 << 30)
    } else if let Some(v) = upper.strip_suffix('M') {
        (&t[..v.len()], 1 << 20)
    } else if let Some(v) = upper.strip_suffix('K') {
        (&t[..v.len()], 1 << 10)
    } else {
        (t, 1)
    };

    let n: usize = digits.trim().parse().map_err(|_| {
        format!("invalid size '{s}' (expected a byte count or a value like 512MB / 2GB)")
    })?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("size '{s}' overflows a usize"))
}

/// Render a byte count the way the flags accept it, for the startup log.
fn human_size(bytes: usize) -> String {
    const G: usize = 1 << 30;
    const M: usize = 1 << 20;
    const K: usize = 1 << 10;
    match bytes {
        b if b >= G && b % G == 0 => format!("{}GB", b / G),
        b if b >= M && b % M == 0 => format!("{}MB", b / M),
        b if b >= K && b % K == 0 => format!("{}KB", b / K),
        b => format!("{b}B"),
    }
}

/// Log the storage knobs the engine actually started with, and warn about the
/// two configurations whose memory has no ceiling.
///
/// Both are RocksDB defaults that the prod profile keeps for throughput, and
/// both are silent until the instance is large enough to hurt: memtable RAM
/// scales with the number of write-active collections, and pinned index/filter
/// blocks scale with the dataset. Printing them at startup is what makes the
/// choice visible to whoever sized the box.
fn log_storage_profile(
    base: &str,
    p: &solidb::storage::engine::EngineProfile,
    block_cache_from: &str,
) {
    let budget = p
        .db_write_buffer_size
        .map(human_size)
        .unwrap_or_else(|| "unlimited".to_string());
    let open_files = if p.max_open_files < 0 {
        "unlimited".to_string()
    } else {
        p.max_open_files.to_string()
    };

    tracing::info!(
        "Storage profile: {base} — block_cache={} ({block_cache_from}), \
         write_buffer={}/collection, \
         memtable_budget={budget}, max_open_files={open_files}, \
         bounded_index_cache={}, background_jobs={}, wal_budget={}",
        human_size(p.block_cache_bytes),
        human_size(p.write_buffer_size),
        p.cache_index_and_filter_blocks,
        p.max_background_jobs,
        human_size(p.max_total_wal_size),
    );

    if p.db_write_buffer_size.is_none() {
        tracing::warn!(
            "Storage: no global memtable budget — total memtable RAM scales with the \
             number of write-active collections ({} each) and nothing forces an early \
             flush. Set --memtable-budget on instances with many collections.",
            human_size(p.write_buffer_size),
        );
    }

    if !p.cache_index_and_filter_blocks && p.max_open_files < 0 {
        tracing::warn!(
            "Storage: index/filter blocks are pinned per SST and the table cache is \
             unlimited, so that memory grows with the dataset and is never evicted. \
             Set --bounded-index-cache or --max-open-files on large datasets."
        );
    }
}

use clap::{Parser, Subcommand};
use solidb::server::multiplex::{ChannelListener, PeekedStream};
use solidb::{cluster::ClusterConfig, create_router, scripting::ScriptStats, StorageEngine};
use std::sync::Arc;
use sysinfo::{Pid, System};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio::time::Duration;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(name = "solidb", version, long_version = concat!(env!("CARGO_PKG_VERSION")," (commit ",env!("SOLIDB_BUILD_REVISION"),", sources ",env!("SOLIDB_BUILD_STATE"),")"))]
#[command(about = "SolidDB - A high-performance document database", long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Port to listen on
    #[arg(short, long, default_value_t = 6745)]
    port: u16,

    /// Address to bind the listeners to. Defaults to 127.0.0.1 (loopback).
    /// Use 0.0.0.0 to listen on all interfaces (typically behind a reverse
    /// proxy). Falls back to the SOLIDB_HOST environment variable when the
    /// flag is absent.
    #[arg(long)]
    host: Option<String>,

    /// Unique node identifier (auto-generated if not provided)
    #[arg(long)]
    node_id: Option<String>,

    /// The address peers should use to reach this node.
    ///
    /// Either a bare host (`10.0.0.1`) or a host with a port
    /// (`10.0.0.1:6746`). With a port, that is the port peers dial for
    /// replication; without one, --replication-port is appended.
    ///
    /// Defaults to --host. Required when --host is 0.0.0.0, because a node
    /// cannot guess which of its addresses a peer can route to, and guessing
    /// loopback means advertising "me" to everyone.
    #[arg(long)]
    advertise: Option<String>,

    /// The zone this node is in (a region, a datacenter, a provider:
    /// `us-east`, `eu-ovh`). A zoned collection keeps each document's
    /// copies on the nodes of its zone only.
    #[arg(long, env = "SOLIDB_ZONE")]
    zone: Option<String>,

    /// Peer nodes to replicate with (e.g., --peer 192.168.1.2:6746)
    #[arg(long = "peer")]
    peers: Vec<String>,

    /// Port for inter-node replication traffic (defaults to --port value for multiplexing)
    #[arg(long)]
    replication_port: Option<u16>,

    /// Data directory path
    #[arg(long, default_value = "./data")]
    data_dir: String,

    /// Run as a daemon (background process)
    #[arg(short = 'd', long)]
    daemon: bool,

    /// PID file path (used in daemon mode)
    #[arg(long, default_value = "./solidb.pid")]
    pid_file: String,

    /// Log file path (used in daemon mode)
    #[arg(long, default_value = "./solidb.log")]
    log_file: String,

    /// Optional keyfile for cluster node authentication
    #[arg(long)]
    keyfile: Option<String>,

    /// Migrate a 1.x data directory to the 2.x storage layout (every
    /// collection into the shared keyspace), then exit without serving. The
    /// same migration runs automatically at a normal start; this lets it run
    /// offline, e.g. before a deploy with a short startup probe.
    #[arg(long)]
    migrate_only: bool,

    /// OpenTelemetry OTLP endpoint (e.g., http://localhost:4317)
    /// If not set, tracing is disabled
    #[arg(long)]
    otlp_endpoint: Option<String>,

    /// Point-in-time restore: replay this log archive (written by
    /// `POST /_api/backup/log`) over the data directory, which must be a
    /// checkpoint (it holds `SYNC_LOG_POSITION`), before serving. With
    /// `--replay-until`, stops at that instant.
    #[arg(long)]
    replay_log: Option<String>,

    /// With `--replay-log`: the last instant to replay, as RFC 3339
    /// (`2026-11-17T14:02:00Z`) or milliseconds since the epoch. Without
    /// it the whole archive is replayed.
    #[arg(long)]
    replay_until: Option<String>,

    /// With `--replay-log`: exit once the replay is done.
    #[arg(long)]
    replay_only: bool,

    /// Disable the sync log entirely. Useful for single-node dev setups
    /// where there are no peers — avoids doubling write storage.
    /// WARNING: never set this on a node that participates in replication.
    #[arg(long)]
    no_sync_log: bool,

    /// Use the low-memory storage profile. Shrinks per-CF memtables, adds a
    /// global memtable budget, caps open files, and stores index/filter
    /// blocks in the bounded block cache. Intended for dev boxes with many
    /// idle collections; trades some throughput for much lower RAM.
    ///
    /// This is a preset, not the only way in: every knob it sets is also
    /// available on its own below, so a production node can bound its memory
    /// without also taking the dev cache and background-job cuts.
    #[arg(long)]
    dev: bool,

    /// Do not start Lua VMs. Custom scripts, `/api/{db}/{service}/…`, and the
    /// Lua REPL return 501. Saves the idle RSS of the VM pool (at least four
    /// states). Same as `SOLIDB_NO_LUA=1`.
    #[arg(long)]
    no_lua: bool,

    /// Allow per-query counters when a client requests profile="counters".
    /// Does not change access to the Prometheus /metrics endpoint.
    #[arg(long)]
    metrics: bool,

    /// Retain up to N document changes per watched collection for
    /// COLLECTION_CHANGES. In memory only. Zero disables tracking.
    #[arg(long, default_value_t = 0)]
    change_history: usize,

    /// PEM certificate chain for native HTTPS termination. Requires --tls-key.
    /// Without these, serve plain HTTP and terminate TLS at a reverse proxy.
    #[arg(long)]
    tls_cert: Option<String>,

    /// PEM private key for native HTTPS termination. Requires --tls-cert.
    #[arg(long)]
    tls_key: Option<String>,

    /// Block cache size of either engine (`512MB`, `2GB`, or a byte count).
    /// Defaults to 40% of (memory − 1 GiB), at least 64 MiB, where memory is
    /// the process's cgroup limit or else the host's total; 128MB with --dev.
    #[arg(long, value_parser = parse_size, env = "SOLIDB_BLOCK_CACHE")]
    block_cache: Option<usize>,

    /// Global cap on total memtable memory across ALL collections; `0` means
    /// unlimited.
    ///
    /// Since 2.0 collections share one column family, so memtable RAM no
    /// longer scales with the number of collections; this still bounds the
    /// shared family and any 1.x column families not yet migrated.
    #[arg(long, value_parser = parse_size, env = "SOLIDB_MEMTABLE_BUDGET")]
    memtable_budget: Option<usize>,

    /// Memtable size per column family (`64MB`, or a byte count) — the shared
    /// collection family and any 1.x column families not yet migrated.
    #[arg(long, value_parser = parse_size, env = "SOLIDB_WRITE_BUFFER_SIZE")]
    write_buffer_size: Option<usize>,

    /// Open-file (table cache) limit; `-1` is unlimited (the prod default).
    ///
    /// Each open SST pins its index and filter blocks outside the block cache
    /// unless --bounded-index-cache is set, so on a large dataset this is what
    /// puts a ceiling on that memory.
    #[arg(long, env = "SOLIDB_MAX_OPEN_FILES")]
    max_open_files: Option<i32>,

    /// Keep index/filter blocks in the bounded block cache instead of pinning
    /// them per SST. Caps index/filter RAM on large datasets at the price of
    /// some read latency. Off in prod, on under --dev.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        env = "SOLIDB_BOUNDED_INDEX_CACHE"
    )]
    bounded_index_cache: Option<bool>,

    /// Background compaction/flush threads. Defaults to 6 (prod) or 2 (--dev).
    #[arg(long, env = "SOLIDB_MAX_BACKGROUND_JOBS")]
    max_background_jobs: Option<i32>,

    /// Total WAL budget across all collections (`2GB`, or a byte count).
    /// Defaults to 2GB (prod) or 256MB (--dev).
    ///
    /// Crossing it flushes every collection holding data in the oldest WAL at
    /// once, so lowering this to save disk costs far more than it saves on an
    /// instance with many collections: --memtable-budget is the knob that
    /// bounds memory, and it flushes one collection at a time.
    #[arg(long, value_parser = parse_size, env = "SOLIDB_MAX_TOTAL_WAL_SIZE")]
    max_total_wal_size: Option<usize>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Manage Lua scripts for custom API endpoints
    Scripts(solidb::cli::scripts::ScriptsArgs),
    /// Launch the Terminal User Interface
    Tui(solidb::cli::tui::TuiArgs),
    /// Update SoliDB to the latest release
    Update,
    /// Manage users and their roles (create, delete, passwd, grant, revoke)
    User(solidb::cli::user::UserArgs),
}

/// Raise the soft open-file limit to the hard one. Every connection is a
/// descriptor, and RocksDB keeps every table file open (`max_open_files`
/// -1 in the prod profile), so the common 1024 default ran out at 256 driver
/// connections on a 1M-document database.
fn raise_fd_limit() {
    use solidb::fd_limit::FdLimit;
    match solidb::fd_limit::raise() {
        FdLimit::Unchanged => {}
        FdLimit::Raised { from, to } => {
            tracing::info!("open-file limit raised from {} to {}", from, to)
        }
        FdLimit::Refused { at } => tracing::warn!(
            "open-file limit is {} and could not be raised; each connection takes one",
            at
        ),
    }
}

/// After a failed accept: an accept that failed for lack of a resource
/// (descriptors, buffers, memory) fails again at once, so pause before the
/// next one; and log at most once a second. Without either, a full
/// descriptor table turned the accept loop into a hot loop writing the same
/// error as fast as the disk took it: 100 GB of log in 12 minutes.
async fn accept_failed(e: &std::io::Error) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SUPPRESSED: AtomicU64 = AtomicU64::new(0);
    static LAST_LOG: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

    let now = std::time::Instant::now();
    let due = {
        let mut last = LAST_LOG.lock().unwrap_or_else(|p| p.into_inner());
        match *last {
            Some(t) if now.duration_since(t) < std::time::Duration::from_secs(1) => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    };
    if due {
        let suppressed = SUPPRESSED.swap(0, Ordering::Relaxed);
        if suppressed > 0 {
            tracing::error!(
                "Accept error: {} ({} more in the last second)",
                e,
                suppressed
            );
        } else {
            tracing::error!("Accept error: {}", e);
        }
    } else {
        SUPPRESSED.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(unix)]
    let exhausted = matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    );
    #[cfg(not(unix))]
    let exhausted = true;
    if exhausted {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// How many tasks a busy worker runs between two looks at the sockets
/// (`SOLIDB_IO_POLL_INTERVAL`, tokio's `event_interval`). Tokio's own
/// default is 61: a worker that never runs out of tasks leaves requests
/// that have arrived unread for that long, which no longer happens by
/// itself once commits stop putting threads to sleep (`group_commit`).
/// With 61, grouped commits over five round trips ran at 56,000 transfers
/// a second at 32 clients where 4 gives 75,600; point reads at 32 clients
/// go from 745,000 to 843,000 a second. The price is a longer tail on
/// reads at 32 clients (p99 of an index read 240 -> 350 µs) and under 1%
/// at one client.
/// Async worker threads (`SOLIDB_WORKER_THREADS`); unset, tokio's default
/// of one per CPU.
///
/// With as many workers as CPUs and fewer busy connections than that, a
/// worker that finishes a request finds nothing to run and parks; the next
/// request pays for its wake-up, and each wake-up is a futex call from the
/// worker that noticed it. Counted on single inserts from 8 clients on 8
/// hardware threads: one futex call per request, the server at 3.5 CPUs.
/// Measured there, 8 workers against 6: inserts 219,000 -> 275,000 a
/// second, the latest point of a series 285,000 -> 297,000. And at 32
/// clients, where every worker is busy and each one fewer is a CPU not
/// used: point reads 822,000 -> 717,000, index reads and joins 17% down,
/// inserts and updates 9% up. So it is a setting for a server with few,
/// busy connections, not a default.
fn worker_threads() -> Option<usize> {
    std::env::var("SOLIDB_WORKER_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
}

fn io_poll_interval() -> u32 {
    std::env::var("SOLIDB_IO_POLL_INTERVAL")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(4)
}

fn main() -> anyhow::Result<()> {
    // Install JWT crypto provider (aws-lc backend; avoids vulnerable `rsa` crate)
    let _ = jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER.install_default();

    // Load .env file if present (before parsing CLI args)
    let _ = dotenvy::dotenv();

    let args = Args::parse();
    if args.metrics {
        solidb::server::query_metrics::enable_query_counters();
    }

    if args.no_lua {
        // create_router and ScriptEngine read SOLIDB_NO_LUA.
        std::env::set_var("SOLIDB_NO_LUA", "1");
    }

    // Handle subcommands first (before daemonization)
    if let Some(command) = args.command {
        return match command {
            Command::Scripts(scripts_args) => solidb::cli::scripts::execute(scripts_args),
            Command::Tui(tui_args) => solidb::cli::tui::execute(tui_args),
            Command::Update => solidb::cli::update::execute(),
            Command::User(user_args) => {
                if let Err(error) = solidb::cli::user::execute(user_args) {
                    eprintln!("Error: {:#}", error);
                    std::process::exit(solidb::cli::user::exit_code(&error));
                }
                Ok(())
            }
        };
    }

    // Handle daemonization before starting async runtime
    #[cfg(unix)]
    if args.daemon {
        use solidb::daemon::Daemonize;
        use std::fs::File;
        use std::path::Path;

        // Check if PID file exists and kill existing process
        if Path::new(&args.pid_file).exists() {
            match std::fs::read_to_string(&args.pid_file) {
                Ok(pid_str) => {
                    if let Ok(pid) = pid_str.trim().parse::<i32>() {
                        // Verify process identity using sysinfo to prevent killing arbitrary processes
                        let mut sys = System::new_all();
                        sys.refresh_all();

                        let sys_pid = Pid::from(pid as usize);
                        if let Some(proc) = sys.process(sys_pid) {
                            let proc_name = proc.name().to_string_lossy();
                            if proc_name != "solidb" {
                                eprintln!("SECURITY ERROR: Process with PID {} is named '{}', not 'solidb'. Refusing to kill potential mismatch.", pid, proc_name);
                                return Ok(());
                            }
                        }

                        eprintln!("Found existing server with PID {}. Stopping it...", pid);

                        // Send SIGTERM to gracefully stop the process
                        unsafe {
                            libc::kill(pid, libc::SIGTERM);
                        }

                        // Wait for the process to terminate (max 5 seconds)
                        for i in 0..50 {
                            std::thread::sleep(std::time::Duration::from_millis(100));

                            // Check if process is still running
                            let still_running = unsafe { libc::kill(pid, 0) == 0 };

                            if !still_running {
                                eprintln!("Previous server stopped successfully.");
                                break;
                            }

                            // After 3 seconds, send SIGKILL if still running
                            if i == 30 {
                                eprintln!("Process didn't stop gracefully, forcing shutdown...");
                                unsafe {
                                    libc::kill(pid, libc::SIGKILL);
                                }
                            }
                        }

                        // Remove the old PID file
                        let _ = std::fs::remove_file(&args.pid_file);
                    }
                }
                Err(e) => {
                    eprintln!("Warning: Could not read PID file: {}", e);
                }
            }
        }

        // 0600: the log carries query text, script output and error bodies.
        // `File::create` would apply the umask instead, which on a default
        // system leaves it world-readable.
        let open_log = || -> std::io::Result<File> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(&args.log_file)
            }
            #[cfg(not(unix))]
            {
                File::create(&args.log_file)
            }
        };
        let stdout = open_log()?;
        let stderr = open_log()?;

        let daemonize = Daemonize::new()
            .pid_file(&args.pid_file)
            .working_directory(".")
            .stdout(stdout)
            .stderr(stderr);

        match daemonize.start() {
            Ok(_) => {
                // We're now in the daemon process
                restore_allocator_background_thread();
            }
            Err(e) => {
                eprintln!("Error starting daemon: {}", e);
                std::process::exit(1);
            }
        }
    }

    #[cfg(not(unix))]
    if args.daemon {
        eprintln!("Daemon mode is only supported on Unix systems");
        std::process::exit(1);
    }

    // Start the async runtime
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all().event_interval(io_poll_interval());
    if let Some(workers) = worker_threads() {
        runtime.worker_threads(workers);
    }
    let runtime = runtime.build()?;
    runtime.block_on(async_main(args))
}

/// Address the listeners bind to: `--host`, then `SOLIDB_HOST`, then
/// 127.0.0.1 (loopback). Use `0.0.0.0` only when the process is meant
/// to be reachable on the network.
fn bind_host(args: &Args) -> String {
    args.host
        .clone()
        .or_else(|| std::env::var("SOLIDB_HOST").ok())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// Replay a log archive over the checkpoint the server was started on
/// (`--replay-log`). The checkpoint says where the log stood when it was
/// taken (`SYNC_LOG_POSITION`); that file is renamed once the replay is
/// done, so that a second start does not replay again.
async fn replay_archive(
    worker: &solidb::sync::worker::SyncWorker,
    data_dir: &str,
    archive: &str,
    until: Option<&str>,
) -> anyhow::Result<solidb::sync::worker::Replayed> {
    let position_file = std::path::Path::new(data_dir).join("SYNC_LOG_POSITION");
    let position = std::fs::read_to_string(&position_file).map_err(|e| {
        anyhow::anyhow!(
            "--replay-log: '{}' is not a checkpoint taken with a replication log ({}): \
             nothing says where to replay from",
            position_file.display(),
            e
        )
    })?;
    let position: serde_json::Value = serde_json::from_str(&position)?;
    let after = position["sequence"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("--replay-log: SYNC_LOG_POSITION holds no sequence"))?;
    let until_ms = match until {
        None => None,
        Some(text) => Some(match text.trim().parse::<u64>() {
            Ok(ms) => ms,
            Err(_) => chrono::DateTime::parse_from_rfc3339(text.trim())
                .map_err(|e| anyhow::anyhow!("--replay-until '{}': {}", text, e))?
                .timestamp_millis() as u64,
        }),
    };
    let entries = solidb::sync::log::SyncLog::read_archive(std::path::Path::new(archive))
        .map_err(|e| anyhow::anyhow!("--replay-log '{}': {}", archive, e))?;
    // The archive has to follow the checkpoint: a gap is history lost.
    if let Some(first) = entries.iter().map(|e| e.sequence).min() {
        if first > after + 1 {
            anyhow::bail!(
                "--replay-log: the archive starts at sequence {} and the checkpoint stands at \
                 {}: the entries between them are missing",
                first,
                after
            );
        }
    }
    let replayed = worker
        .replay(entries, after, until_ms)
        .await
        .map_err(|e| anyhow::anyhow!("--replay-log: {}", e))?;
    std::fs::rename(&position_file, position_file.with_extension("replayed"))?;
    Ok(replayed)
}

async fn async_main(args: Args) -> anyhow::Result<()> {
    let host = bind_host(&args);
    // Initialize logging
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "solidb=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // 1. Setup Node Identity
    // A counter field names the node that numbers it, which only an id
    // given on the command line can do: the one made up below changes at
    // every start.
    let given_node_id = args.node_id.clone();
    let node_id = args
        .node_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Default to multiplexing (same port) if replication_port is not set
    let replication_port = args.replication_port.unwrap_or(args.port);

    // The address peers are told to reach this node on.
    //
    // Both of these were hardcoded to `127.0.0.1`, which means a node in a
    // multi-machine cluster advertised itself as "me" to every peer. The
    // cluster came up, logged nothing unusual, and replicated nothing —
    // measured on two Scaleway instances. Same shape as the SoliKV gossip
    // server, which bound loopback unconditionally for the same reason: the
    // address a node *listens* on and the address it *advertises* are
    // different questions, and only one of them can be guessed.
    //
    // `--host 0.0.0.0` is precisely the case that cannot be guessed, so with
    // peers configured it is refused rather than defaulted. A cluster that
    // silently cannot replicate is worse than one that will not start.
    let advertise = args
        .advertise
        .clone()
        .or_else(|| args.host.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    if let Err(reason) = check_advertise(&advertise, &args.peers) {
        eprintln!("ERROR: {reason}");
        eprintln!(
            "       Set --advertise to the address peers can reach this node on, or bind \
             --host to that address."
        );
        std::process::exit(1);
    }

    // `--advertise` may already carry a port, and appending a second one used to
    // produce `10.0.0.1:6746:6746`. That address fails to resolve, the failure
    // was on a discarded `Result`, and the result was a cluster that looked
    // healthy from the seed while the joining node's own node list stayed empty
    // — the join succeeded, the answer never arrived.
    //
    // Accepted in both forms rather than refused, because both are things people
    // write: the flag's own help says "the address peers should use", which reads
    // as host:port, and its default is `--host`, which is a bare host.
    let api_address = with_port(&advertise, args.port);
    let repl_address = with_port(&advertise, replication_port);

    let mut local_node = solidb::cluster::node::Node::new(
        node_id.clone(),
        repl_address.clone(),
        api_address.clone(),
    );
    local_node.zone = args.zone.clone().filter(|z| !z.trim().is_empty());
    tracing::info!("Node ID: {}", local_node.id);
    tracing::info!("Replication Address: {}", local_node.address);
    tracing::info!("API Address: {}", local_node.api_address);
    if let Some(zone) = &local_node.zone {
        tracing::info!("Zone: {}", zone);
    }

    // 2. Initialize Storage
    // We construct ClusterConfig just for StorageEngine compatibility if needed,
    // but ideally StorageEngine shouldn't depend on ClusterConfig anymore?
    // It uses it for _system._config.
    // Let's create a dummy or minimal config.
    let cluster_config = ClusterConfig::new(
        Some(node_id.clone()),
        args.peers.clone(),
        replication_port,
        args.keyfile.clone(),
    );

    // Clustered deployments must authenticate inter-node traffic. Without a
    // keyfile, replication and cluster-control messages would be accepted
    // from anyone who can reach the port (HMAC is silently skipped), so
    // refuse to start rather than run an open cluster.
    if !args.peers.is_empty() && cluster_config.keyfile.is_none() {
        anyhow::bail!(
            "Cluster peers are configured but no keyfile is available. \
             Create a shared secret of 32 cryptographically random bytes, hex-encoded, \
             and pass it with --keyfile (the same file on every node). \
             Unix: `openssl rand -hex 32 > solidb.key`. PowerShell: \
             `$b=[byte[]]::new(32);[Security.Cryptography.RandomNumberGenerator]::Fill($b);\
             [BitConverter]::ToString($b).Replace('-','').ToLower() \
             | Out-File -Encoding ascii solidb.key`. \
             Refusing to start an unauthenticated cluster."
        );
    }
    if args.peers.is_empty() && cluster_config.keyfile.is_none() {
        tracing::warn!(
            "No cluster keyfile configured: replication and cluster ports accept \
             unauthenticated connections. Set --keyfile before adding peers."
        );
    }

    log_allocator_tuning();
    raise_fd_limit();

    // Select the RocksDB memory/tuning profile BEFORE constructing the engine
    // (the shared block cache and CF options are built lazily on first use).
    // A preset picks the baseline; the individual flags then override single
    // knobs on top of it, so bounding memory on a production node does not
    // require taking the dev profile's smaller cache and fewer background
    // jobs along with it.
    use solidb::storage::engine::{set_engine_profile, EngineProfile};
    let (base, mut storage_profile) = if args.dev {
        ("dev", EngineProfile::dev())
    } else {
        ("prod", EngineProfile::prod_sized())
    };
    let block_cache_from = match (args.block_cache, args.dev) {
        (Some(bytes), _) => {
            storage_profile.block_cache_bytes = bytes;
            "--block-cache".to_string()
        }
        (None, true) => "the dev profile's".to_string(),
        (None, false) => {
            use solidb::storage::memory_limit::{block_cache_basis, detected};
            block_cache_basis(detected())
        }
    };
    if let Some(bytes) = args.write_buffer_size {
        storage_profile.write_buffer_size = bytes;
    }
    if let Some(bytes) = args.memtable_budget {
        // `0` is the explicit way to ask for RocksDB's unlimited default,
        // which is otherwise unreachable once a preset has set a budget.
        storage_profile.db_write_buffer_size = (bytes > 0).then_some(bytes);
    }
    if let Some(n) = args.max_open_files {
        storage_profile.max_open_files = n;
    }
    if let Some(on) = args.bounded_index_cache {
        storage_profile.cache_index_and_filter_blocks = on;
    }
    if let Some(n) = args.max_background_jobs {
        storage_profile.max_background_jobs = n;
    }
    if let Some(bytes) = args.max_total_wal_size {
        storage_profile.max_total_wal_size = bytes;
    }
    set_engine_profile(storage_profile);
    log_storage_profile(base, &storage_profile, &block_cache_from);

    let storage = StorageEngine::with_cluster_config(&args.data_dir, cluster_config.clone())?;
    storage.set_change_history_limit(args.change_history);
    storage.set_local_node(given_node_id, !args.peers.is_empty());
    storage.initialize()?;
    tracing::info!("Storage engine initialized: {}", storage.engine_kind());
    if args.migrate_only {
        storage.flush()?;
        tracing::info!("--migrate-only: storage is on the 2.x layout; exiting");
        return Ok(());
    }

    let storage_for_shutdown = Arc::new(storage.clone());

    // 3. Initialize Cluster Components (New Architecture)

    // Transport
    let transport = Arc::new(solidb::cluster::transport::TcpTransport::new(
        repl_address.clone(),
        cluster_config.keyfile.clone(),
    ));

    // Cluster State
    let cluster_state = solidb::cluster::state::ClusterState::new(node_id.clone());

    // Replication Log (Create BEFORE Manager)
    let replication_log = Arc::new(
        solidb::sync::log::SyncLog::new_with_options(
            node_id.clone(),
            &args.data_dir,
            1000, // cache size
            args.no_sync_log,
        )
        .map_err(|e| anyhow::anyhow!("Failed to init replication log: {}", e))?,
    );
    // A new log (first start, or a data directory lost): number it above
    // any log this node had before, or peers that remember its old log
    // would skip its entries as already applied (card #1082). A node
    // started without --peer may still be a cluster's seed.
    let fresh_log = {
        let start = chrono::Utc::now().timestamp_micros().max(1) as u64;
        let fresh = replication_log.number_from_if_new(start);
        if fresh {
            tracing::info!("Replication log is new: its entries are numbered from {start}");
        }
        fresh
    };
    if args.no_sync_log {
        tracing::warn!(
            "Sync log is DISABLED via --no-sync-log; do not use this flag on a node participating in replication"
        );
    }

    // Cluster Manager
    let cluster_manager = Arc::new(solidb::cluster::manager::ClusterManager::new(
        local_node.clone(),
        cluster_state,
        transport.clone(),
        Some(replication_log.clone()),
        Some(Arc::new(storage.clone())),
    ));
    cluster_manager.set_configured_peers(args.peers.len());
    cluster_manager
        .set_started_empty_marker(std::path::Path::new(&args.data_dir).join(".started_empty"));
    // Empty (or interrupted mid-recovery on a previous boot) and with peers:
    // no client write until full sync and shard recovery complete (see
    // `ClusterManager::set_joining` and `started_empty`).
    if (fresh_log || cluster_manager.started_empty()) && !args.peers.is_empty() {
        cluster_manager.set_joining(true);
        let joining = cluster_manager.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            if joining.is_joining() {
                tracing::warn!("no full sync after 120 s: taking writes anyway");
                joining.set_joining(false);
            }
        });
    }

    // 4. Start Background Tasks

    // NOTE: In dual port mode, don't start a separate cluster listener because
    // the SyncWorker will bind to the replication port and handle protocol detection.
    // Cluster JSON messages will need to be routed through the sync protocol.
    // For now, cluster messages (JoinRequest etc) are sent directly via TcpTransport.connect_and_send()
    // which doesn't go through the listener.

    // Start Manager (Heartbeats etc)
    let mgr_clone2 = cluster_manager.clone();
    tokio::spawn(async move {
        mgr_clone2.start().await;
    });

    // Create ONE shared ShardCoordinator for ALL consumers to share the same shard table cache.
    // This is used by: stats collector, heal task, sync worker rebalancing, AND HTTP handlers (via routes).
    let shared_coordinator = Arc::new(solidb::sharding::coordinator::ShardCoordinator::new(
        storage_for_shutdown.clone(),
        Some(cluster_manager.clone()),
        Some(replication_log.clone()),
    ));

    // Start Stats Collector - uses shared coordinator
    let stats_storage = storage_for_shutdown.clone();
    let stats_collector = solidb::cluster::stats::ClusterStatsCollector::new(
        stats_storage,
        shared_coordinator.clone(), // Use shared coordinator
        cluster_manager.clone(),
    );
    tokio::spawn(async move {
        stats_collector.start().await;
    });

    // Start Health Monitor to detect dead nodes
    let health_config = solidb::cluster::health::HealthConfig::default();
    let health_state = cluster_manager.state().clone();
    let health_monitor = solidb::cluster::health::HealthMonitor::new(health_config, health_state);
    tokio::spawn(async move {
        health_monitor.start().await;
    });

    // Start Shard Healing Background Task (runs every 60 seconds) - uses shared coordinator
    // Creates new replicas when nodes fail to maintain replication factor
    // Also cleans up orphaned shards when node rejoins after being replaced

    // Clone for background task
    let healing_coordinator = shared_coordinator.clone();
    tokio::spawn(async move {
        // Exponential backoff on consecutive failures: with an unreachable
        // peer, a fixed 5s cadence turns into a retry storm of failed
        // outbound connections and log spam. Back off up to 5 minutes and
        // reset as soon as a cycle succeeds.
        let base = std::time::Duration::from_secs(5);
        let max_backoff = std::time::Duration::from_secs(300);
        let mut delay = base;
        loop {
            tokio::time::sleep(delay).await;

            let mut failed = false;

            // First, clean up any orphaned shards from previous node assignment
            if let Err(e) = healing_coordinator.cleanup_orphaned_shards().await {
                tracing::error!("Orphaned shard cleanup failed: {}", e);
                failed = true;
            }

            // A primary refills the copies its writes did not reach
            // (card #1240).
            healing_coordinator.catch_up_missed().await;

            // Then, on the placement authority (the writer node): drop
            // unhealthy copies, promote, add copies, send the tables again
            // (cards #1092–#1094). A node alone heals as before.
            if healing_coordinator.cluster_manager().is_some() {
                healing_coordinator.placement_tick().await;
            } else if let Err(e) = healing_coordinator.heal_shards().await {
                tracing::error!("Shard healing failed: {}", e);
                failed = true;
            }

            delay = if failed {
                (delay * 2).min(max_backoff)
            } else {
                base
            };
        }
    });

    // Start Blob Rebalance Worker (if cluster mode with multiple nodes)
    // The worker will check if rebalancing is needed based on node count
    let blob_rebalance_config = Arc::new(solidb::sharding::RebalanceConfig::default());
    let blob_worker = Arc::new(solidb::sharding::BlobRebalanceWorker::new(
        storage_for_shutdown.clone(),
        shared_coordinator.clone(),
        Some(cluster_manager.clone()),
        blob_rebalance_config,
    ));
    let blob_worker_start = blob_worker.clone();
    tokio::spawn(async move {
        blob_worker_start.start().await;
    });
    tracing::info!("BlobRebalanceWorker started");

    // Start Replication Worker
    let worker_log = replication_log.clone();
    let _worker_transport = transport.clone();
    let _worker_mgr = cluster_manager.clone();
    let worker_storage = Arc::new(storage.clone());
    let worker_node_id = node_id.clone();
    // Only ever the operator-supplied keyfile.
    //
    // This used to fall back to `solidb.key` in the working directory when
    // `--keyfile` was absent. Every other channel fails closed without a
    // keyfile (the HTTP bypass, the cluster control messages, startup with
    // peers configured), so the replication transport was quietly
    // authenticating against a different credential — one that any local
    // account able to write the working directory could plant. The empty
    // string leaves the sync transport with no key, which it already treats
    // as "refuse unauthenticated peers".
    let worker_keyfile = args.keyfile.clone().unwrap_or_default();
    let worker_repl_addr = repl_address.clone();

    // Construct Sync Worker dependencies
    let sync_state = Arc::new(solidb::sync::state::SyncState::new(
        worker_storage.clone(),
        worker_node_id.clone(),
    ));

    // A node with no peer, and no history of replicating with one, defers
    // its sync log until a peer or an offline-sync device connects: nothing
    // reads it before then, and it is ~40% of a document write's cost.
    // Unless it is kept for a point-in-time restore
    // (`SOLIDB_SYNC_LOG_KEEP_SECS`): its history then has to hold every
    // write from the start.
    if solidb::sync::log::keep_secs() > 0 {
        replication_log.activate("kept for point-in-time restore");
    } else if args.peers.is_empty() && !sync_state.has_replicated_with_peers() {
        replication_log.defer_until_needed();
    } else {
        replication_log.activate("peers configured or known");
    }

    let connection_pool = Arc::new(solidb::sync::transport::ConnectionPool::new(
        worker_node_id.clone(),
        worker_keyfile.clone(),
    ));

    // The sender was discarded as `_tx`, which made every `SyncCommand`
    // unreachable — including `RequestFullSync`, the only thing that gives a
    // joining node the data that existed before it arrived. `request_full_sync`
    // was implemented, its handler was implemented, and nothing could call it.
    //
    // The visible symptom on two real nodes: the join succeeded, replication
    // carried new writes, and `_admins` — created before the peer joined —
    // never arrived, so the peer answered 401 to everything for good.
    let (sync_cmd_tx, worker_cmd_rx) = solidb::sync::worker::create_command_channel();
    // A commit the writer node took waits here until its writes are back
    // (card #1074).
    cluster_manager.attach_sync(sync_state.clone(), sync_cmd_tx.clone());
    let sync_config = solidb::sync::worker::SyncConfig::default();

    // Create base worker with ClusterManager for peer discovery
    // Use the shared coordinator for rebalancing (same cache as healing task)
    let sync_worker = solidb::sync::worker::SyncWorker::new(
        worker_storage,
        sync_state,
        connection_pool,
        worker_log,
        sync_config,
        worker_cmd_rx,
        worker_node_id,
        worker_keyfile,
        worker_repl_addr,
    )
    .with_cluster_manager(cluster_manager.clone())
    .with_shard_coordinator(shared_coordinator.clone());

    // Point-in-time restore: the data directory is a checkpoint, and the
    // log written after it is replayed up to an instant, before anything
    // is served.
    if let Some(archive) = &args.replay_log {
        let replayed = replay_archive(
            &sync_worker,
            &args.data_dir,
            archive,
            args.replay_until.as_deref(),
        )
        .await?;
        tracing::info!(
            "Point-in-time restore: {} entries replayed from '{}' ({} already in the \
             checkpoint, {} after the instant asked for); last entry replayed: sequence {:?}, \
             stamped {:?} ms",
            replayed.applied,
            archive,
            replayed.in_checkpoint,
            replayed.after_instant,
            replayed.last_sequence,
            replayed.last_timestamp
        );
        if args.replay_only {
            storage.flush()?;
            tracing::info!("--replay-only: the restore is done; exiting");
            return Ok(());
        }
    } else if args.replay_until.is_some() || args.replay_only {
        anyhow::bail!("--replay-until and --replay-only go with --replay-log");
    }

    // Join Cluster if peers provided (as background task)
    if !args.peers.is_empty() {
        let mgr_clone3 = cluster_manager.clone();
        let seeds = args.peers.clone();
        let full_sync_tx = sync_cmd_tx.clone();

        // Use the shared coordinator for startup cleanup (same cache as healing/rebalancing)
        let startup_coordinator = shared_coordinator.clone();

        tokio::spawn(async move {
            // Wait for server to start
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            let mut joined = false;
            let mut joined_via = String::new();
            for seed in seeds {
                if let Err(e) = mgr_clone3.join_cluster(&seed).await {
                    tracing::warn!("Failed to join cluster via seed {}: {}", seed, e);
                } else {
                    tracing::info!("Sent join request to {}", seed);
                    joined_via = seed.clone();
                    joined = true;
                    break; // Only need one successful contact
                }
            }

            if !joined && mgr_clone3.is_joining() {
                tracing::warn!("no seed answered: this node takes writes with what it has");
                mgr_clone3.set_joining(false);
            }
            // If we joined the cluster, wait for shard tables to sync then cleanup orphaned data
            if joined {
                // Ask for everything that existed before this node did.
                //
                // Replication carries writes forward; it has no opinion about
                // the past. Without this the node holds whatever arrives from
                // now on and nothing else — which for a fresh peer means no
                // `_admins`, and therefore no way to authenticate against it.
                tracing::info!("Requesting a full sync from {joined_via}");
                if let Err(e) = full_sync_tx
                    .send(solidb::sync::worker::SyncCommand::RequestFullSync {
                        peer_addr: joined_via.clone(),
                    })
                    .await
                {
                    tracing::error!(
                        "Could not request a full sync from {joined_via}: {e}. This node will \
                         only receive writes made from now on, and will not have the data that \
                         already existed."
                    );
                }

                tracing::info!(
                    "Waiting for shard tables to sync before cleaning up orphaned shards..."
                );
                // Wait for initial sync and shard table discovery
                tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;

                // No rebalance from here: placement is the writer node's, and a
                // node starting moves nothing (card #1093). Its tables come
                // from the writer's next tick; the cleanup trusts only those.

                // Now clean up any shards that were reassigned while we were down
                match startup_coordinator.cleanup_orphaned_shards().await {
                    Ok(count) => {
                        if count > 0 {
                            tracing::info!(
                                "STARTUP: Cleaned up {} orphaned shard collections",
                                count
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!("STARTUP: Orphaned shard cleanup failed: {}", e);
                    }
                }

                // Copies are added and filled by the writer node's ticks.
                startup_coordinator.placement_tick().await;
            }
        });
    }

    // Initialize Script Stats
    let script_stats = Arc::new(ScriptStats::default());

    // Initialize Queue Management
    let queue_worker = Arc::new(solidb::queue::QueueWorker::new(
        Arc::new(storage.clone()),
        script_stats.clone(),
    ));

    let queue_worker_start = queue_worker.clone();
    tokio::spawn(async move {
        queue_worker_start.start().await;
    });

    // Abort transactions nobody has touched past their timeout. Their row
    // locks are no-wait, so an abandoned BEGIN never blocked anyone — it
    // made every later write to the same keys fail with a conflict, forever,
    // because the reaper existed but was never scheduled.
    {
        let storage = storage.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tick.tick().await;
                if let Ok(manager) = storage.transaction_manager() {
                    let reaped = tokio::task::spawn_blocking(move || manager.cleanup_expired())
                        .await
                        .unwrap_or(0);
                    if reaped > 0 {
                        tracing::info!("Aborted {} expired transaction(s)", reaped);
                    }
                }
            }
        });
    }

    // Initialize TTL Worker (background cleanup of expired documents)
    let ttl_worker = Arc::new(solidb::ttl::TtlWorker::new(Arc::new(storage.clone())));
    let ttl_worker_start = ttl_worker.clone();
    tokio::spawn(async move {
        ttl_worker_start.start().await;
    });

    // Foreign keys and unique indexes, looked at on a schedule when asked
    // for: what concurrent writes on two nodes can leave behind.
    let constraint_secs = solidb::storage::constraint_check::interval_secs();
    if constraint_secs > 0 {
        let checked = Arc::new(storage.clone());
        tracing::info!("Constraint check every {}s", constraint_secs);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(constraint_secs)).await;
                let storage = checked.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    solidb::storage::constraint_check::sweep(&storage)
                })
                .await;
            }
        });
    }

    // Persist vector indexes changed by single-document writes, which only
    // persist on a throttle; this bounds what a crash can lose to ~10 s.
    tokio::spawn(async {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let _ = tokio::task::spawn_blocking(
                solidb::storage::collection::flush_dirty_vector_indexes,
            )
            .await;
            let _ = tokio::task::spawn_blocking(solidb::storage::unlogged::forget_logged).await;
        }
    });

    // Initialize Stream Manager
    let stream_manager = Arc::new(solidb::stream::StreamManager::new(Arc::new(
        storage.clone(),
    )));

    // Create HTTP client with connection pooling for better performance.
    //
    // Audit A10: a connect timeout alone let a peer that accepted the
    // connection and then stalled hang sharded writes forever. `timeout` caps
    // the whole request (streaming transfers override it per request with
    // `cluster::http::stream_timeout()`), `read_timeout` catches a peer that
    // goes quiet mid-body even on those.
    let http_client = Arc::new(
        reqwest::Client::builder()
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(solidb::cluster::http::request_timeout())
            .read_timeout(solidb::cluster::http::read_timeout())
            .build()
            .expect("Failed to create HTTP client"),
    );
    tracing::info!("HTTP client with connection pooling initialized");

    // Initialize global HTTP client for use throughout the application
    solidb::storage::http_client::init_http_client(http_client.as_ref().clone());

    // Create Router - use the shared coordinator so all parts share the same shard table cache
    let app = create_router(
        storage,
        Some(cluster_manager.clone()),
        Some(replication_log.clone()),
        Some(shared_coordinator.clone()),
        Some(queue_worker),
        script_stats,
        Some(stream_manager),
        Some(blob_worker),
        args.port,
    );

    let shutdown_storage = storage_for_shutdown.clone(); // prepare for signal

    // Native TLS termination (--tls-cert/--tls-key). When configured, the
    // listener handshakes TLS before protocol sniffing, so HTTP, the native
    // driver protocol, sync, and cluster traffic all run inside TLS.
    let tls_acceptor = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => Some(solidb::server::tls::load_tls_acceptor(cert, key)?),
        (None, None) => None,
        _ => anyhow::bail!("--tls-cert and --tls-key must be provided together to enable HTTPS"),
    };

    // Audit L1: when this listener refuses plaintext, peers configured the
    // same way can only be reached over TLS, so default inter-node URLs to
    // https/wss (SOLIDB_CLUSTER_SCHEME still wins when set).
    if tls_acceptor.is_some() && solidb::server::tls::tls_required() {
        solidb::cluster::http::set_default_https(true);
    }

    // Determine launch mode
    // Determine launch mode
    if args.port == replication_port {
        tracing::info!("Starting in MULTIPLEXED mode on port {}", args.port);
        let addr = format!("{}:{}", host, args.port);
        let listener = tokio::net::TcpListener::bind(&addr).await?;

        let local_addr = listener.local_addr()?;

        // Channels for dispatch. Sized to absorb burst traffic between
        // accept and the protocol worker without back-pressuring the
        // accept loop. 8192 is enough to hold several seconds of typical
        // in-flight requests even at 10K req/s. If the receiver is
        // genuinely saturated, dropping new accepts is preferable to
        // head-of-line blocking behind an `await` on `send()`.
        let (http_tx, http_rx) = mpsc::channel(8192);
        let (sync_tx, sync_rx) = mpsc::channel(8192);

        // 1. Spawn HTTP Server
        //
        // Driven via hyper_util's auto Builder rather than `axum::serve` so we
        // can set an HTTP/1 header-read timeout. Without it, a client that
        // opens a keep-alive connection and then sends partial (or no) request
        // headers parks a server task indefinitely — the keep-alive analogue of
        // the unbounded protocol-sniff read bounded above. Graceful shutdown is
        // preserved via `GracefulShutdown`.
        let channel_listener = ChannelListener::new(http_rx, local_addr);
        let (stop_http, http_shutdown) = tokio::sync::oneshot::channel::<()>();
        let http_server = tokio::spawn(async move {
            use axum::serve::Listener;
            use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
            use hyper_util::server::conn::auto::Builder as HttpConnBuilder;
            use hyper_util::server::graceful::GracefulShutdown;
            use hyper_util::service::TowerToHyperService;

            let mut listener = channel_listener;
            let graceful = GracefulShutdown::new();
            tokio::pin!(http_shutdown);

            // Provide `ConnectInfo<SocketAddr>` to handlers (e.g. login rate
            // limiting keys on the real peer address rather than spoofable
            // proxy headers).
            let mut make_service =
                app.into_make_service_with_connect_info::<std::net::SocketAddr>();

            loop {
                let (io, addr) = tokio::select! {
                    conn = listener.accept() => conn,
                    _ = &mut http_shutdown => {
                        tracing::info!("HTTP server stopping, draining connections");
                        break;
                    }
                };

                let mut builder = HttpConnBuilder::new(TokioExecutor::new());
                // Bound the time a connection may take to send a complete set
                // of request headers (defends against slow/half-open clients).
                // `header_read_timeout` requires a registered timer.
                builder
                    .http1()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(30));
                // Infallible: IntoMakeServiceWithConnectInfo is always ready
                // and its error type is Infallible.
                let tower_service = {
                    use tower::Service;
                    match make_service.call(addr).await {
                        Ok(svc) => svc,
                        Err(never) => match never {},
                    }
                };
                let service = TowerToHyperService::new(tower_service);
                let conn = builder
                    .serve_connection_with_upgrades(TokioIo::new(io), service)
                    .into_owned();
                let watched = graceful.watch(conn);
                tokio::spawn(async move {
                    if let Err(e) = watched.await {
                        tracing::debug!("HTTP connection error: {}", e);
                    }
                });
            }

            graceful.shutdown().await;
        });

        // 2. Spawn Sync Worker (background mode)
        let sync_worker = sync_worker.with_incoming_channel(sync_rx);
        tokio::spawn(async move {
            sync_worker.run_background().await;
        });

        // 3. Spawn Driver Handler (native binary protocol)
        let driver_storage = storage_for_shutdown.clone();
        let driver_tx = solidb::driver::spawn_driver_handler(
            driver_storage,
            Some(replication_log.clone()),
            Some(shared_coordinator.clone()),
        );
        tracing::info!("Native driver protocol enabled on port {}", args.port);
        if tls_acceptor.is_some() {
            if solidb::server::tls::tls_required() {
                tracing::warn!(
                    "SOLIDB_TLS_REQUIRE=1: plaintext refused on port {} — native driver clients, \
                     sync and cluster peers cannot connect",
                    args.port
                );
            } else {
                tracing::info!(
                    "TLS enabled on port {} in mixed mode: HTTPS clients are served over TLS, \
                     plaintext driver/sync/cluster connections are still accepted \
                     (set SOLIDB_TLS_REQUIRE=1 to refuse them)",
                    args.port
                );
            }
        }

        // 3. Dispatch Loop (Main Task) with shutdown handling
        let shutdown_signal_future = stop_requested();

        tokio::pin!(shutdown_signal_future);

        loop {
            tokio::select! {
                _ = &mut shutdown_signal_future => {
                    tracing::info!("Shutdown signal received in multiplexed mode, stopping...");
                    // No connection is accepted from here on. A request cut
                    // after its write was stored and before it was logged
                    // left a document no other node had (`faults cluster`
                    // rolling-upgrade, 2026-12-24).
                    drop(listener);
                    let _ = stop_http.send(());
                    let drained = async {
                        let _ = http_server.await;
                        solidb::driver::drain::drain().await;
                    };
                    if tokio::time::timeout(DRAIN_TIMEOUT, drained).await.is_err() {
                        tracing::warn!(
                            "requests still running after {DRAIN_TIMEOUT:?} are cut short"
                        );
                    }
                    storage_for_shutdown.flush_all_stats();
                    tracing::info!("Shutdown complete");
                    std::process::exit(0);
                }
                accept_result = listener.accept() => {
                    let (stream, addr) = match accept_result {
                        Ok(conn) => conn,
                        Err(e) => {
                            accept_failed(&e).await;
                            continue;
                        }
                    };
                    // Every protocol on this port answers a request and then
                    // waits for the next one, so Nagle's algorithm can only
                    // hold a response back: one that leaves in more than one
                    // write (TLS records, a `write_all` the socket buffer
                    // splits) waited for the client's delayed ACK. The
                    // driver clients already set this on their end.
                    let _ = stream.set_nodelay(true);

                    let http_tx = http_tx.clone();
                    let sync_tx = sync_tx.clone();
                    let driver_tx = driver_tx.clone();
                    let connection_mgr = cluster_manager.clone();
                    let cluster_secret = cluster_config.keyfile.clone();
                    let tls = tls_acceptor.clone();

                    tokio::spawn(async move {
                        // Terminate TLS when the client offers it, so HTTP
                        // and the driver protocol both run inside the tunnel.
                        // The handshake is *sniffed*, not assumed: the native
                        // driver SDKs and the sync/cluster transports are
                        // plaintext-only, and unconditionally handshaking
                        // would cut every one of them off this port.
                        let mut stream: MuxConn = match tls {
                            Some(tls) => {
                                // `peek` leaves the bytes in the socket, so a
                                // plaintext connection is handed on untouched.
                                let mut first = [0u8; 1];
                                let offered_tls = match tokio::time::timeout(
                                    std::time::Duration::from_secs(10),
                                    stream.peek(&mut first),
                                )
                                .await
                                {
                                    Ok(Ok(1)) => first[0] == solidb::server::tls::TLS_HANDSHAKE_CONTENT_TYPE,
                                    Ok(Ok(_)) => return, // peer closed before sending
                                    Ok(Err(e)) => {
                                        tracing::debug!(peer = %addr, "TLS sniff read failed: {}", e);
                                        return;
                                    }
                                    Err(_) => {
                                        tracing::warn!(peer = %addr, "TLS sniff timed out; dropping connection");
                                        return;
                                    }
                                };

                                if !offered_tls {
                                    if solidb::server::tls::tls_required() {
                                        tracing::warn!(peer = %addr, "plaintext connection refused (SOLIDB_TLS_REQUIRE=1)");
                                        return;
                                    }
                                    Box::new(stream)
                                } else {
                                    match tokio::time::timeout(
                                        std::time::Duration::from_secs(10),
                                        tls.accept(stream),
                                    )
                                    .await
                                    {
                                        Ok(Ok(tls_stream)) => Box::new(tls_stream),
                                        Ok(Err(e)) => {
                                            tracing::debug!(peer = %addr, "TLS handshake failed: {}", e);
                                            return;
                                        }
                                        Err(_) => {
                                            tracing::warn!(peer = %addr, "TLS handshake timed out; dropping connection");
                                            return;
                                        }
                                    }
                                }
                            }
                            None => Box::new(stream),
                        };

                        // Read initial bytes to determine protocol.
                        //
                        // Bound this read: a connection that is accepted but
                        // never sends bytes (half-open keep-alive reuse, a
                        // dead pooled connection, a port scanner) would
                        // otherwise park this task forever holding the socket.
                        // That unbounded wait is a primary source of the
                        // intermittent "idle pending" stalls seen in prod.
                        let mut buf = vec![0u8; 14];
                        let n = match tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            stream.read(&mut buf),
                        )
                        .await
                        {
                            Ok(Ok(n)) => n,
                            Ok(Err(_)) => 0,
                            Err(_) => {
                                tracing::warn!(
                                    layer = "solidb_detect",
                                    peer = %addr,
                                    "protocol detection read timed out; dropping connection"
                                );
                                return;
                            }
                        };

                        let peeked_data = buf[..n].to_vec();

                        // Detection logic - check magic headers first.
                        // Dispatch via `dispatch_or_drop` (try_send) so a
                        // saturated protocol worker doesn't back-pressure the
                        // accept loop.
                        // Check for Sync Protocol: "solidb-sync-v1"
                        if &peeked_data == b"solidb-sync-v1" {
                            // For sync traffic, pass the raw stream - the magic header has been consumed
                            // and verified, so we don't need to put it back in a PeekedStream
                            let sync_stream: solidb::sync::transport::SyncStream = Box::new(stream);
                            dispatch_or_drop(&sync_tx, (sync_stream, addr.to_string()), "sync", &addr);
                        }
                        // Check for Native Driver Protocol: "solidb-drv-v1\0"
                        else if &peeked_data == b"solidb-drv-v1\0" {
                            // For driver traffic, pass the raw stream to the driver handler
                            dispatch_or_drop(&driver_tx, (stream, addr.to_string()), "driver", &addr);
                        }
                        // Check for Cluster JSON Messages
                        else if peeked_data.first() == Some(&b'{') {
                            // Cluster Message (JSON) - need peeked bytes for parsing
                            let peeked_stream = PeekedStream::new(stream, peeked_data.clone());
                            tokio::spawn(handle_cluster_connection(
                                peeked_stream,
                                connection_mgr.clone(),
                                cluster_secret.clone(),
                                addr,
                            ));
                        } else {
                            // HTTP traffic - need peeked bytes for HTTP parsing
                            let peeked_stream = PeekedStream::new(stream, peeked_data.clone());
                            dispatch_or_drop(&http_tx, (peeked_stream, addr), "HTTP", &addr);
                        }
                    });
                }
            }
        }
    } else {
        tracing::info!(
            "Starting in DUAL PORT mode (API: {}, Sync: {})",
            args.port,
            replication_port
        );

        // 1. Replication listener.
        //
        // Peers send two protocols to a node's replication address: sync
        // streams (`solidb-sync-v1`) and sealed cluster control messages
        // (JSON — join, heartbeats, membership). This port used to be owned by
        // the sync server alone, which rejected every control message with
        // "Invalid protocol header"; the seed never learnt of its peers. It
        // now sniffs the first bytes and routes both, like the multiplexed
        // port does.
        let repl_bind = format!("{}:{}", host, replication_port);
        let repl_listener = tokio::net::TcpListener::bind(&repl_bind).await?;
        tracing::info!("Replication listening on {}", repl_bind);
        let (sync_tx, sync_rx) = mpsc::channel(8192);
        let sync_worker = sync_worker.with_incoming_channel(sync_rx);
        tokio::spawn(async move {
            sync_worker.run_background().await;
        });
        let repl_mgr = cluster_manager.clone();
        let repl_secret = cluster_config.keyfile.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, addr) = match repl_listener.accept().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        tracing::error!("Replication accept error: {}", e);
                        // Avoid a hot loop on persistent accept errors (EMFILE).
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let sync_tx = sync_tx.clone();
                let mgr = repl_mgr.clone();
                let secret = repl_secret.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 14];
                    let n = match tokio::time::timeout(
                        Duration::from_secs(10),
                        read_prefix(&mut stream, &mut buf),
                    )
                    .await
                    {
                        Ok(Ok(n)) => n,
                        _ => {
                            tracing::debug!(peer = %addr, "replication protocol detection failed");
                            return;
                        }
                    };
                    let peeked = &buf[..n];
                    if peeked == b"solidb-sync-v1" {
                        let sync_stream: solidb::sync::transport::SyncStream = Box::new(stream);
                        dispatch_or_drop(&sync_tx, (sync_stream, addr.to_string()), "sync", &addr);
                    } else if peeked.first() == Some(&b'{') {
                        let peeked_stream = PeekedStream::new(stream, peeked.to_vec());
                        handle_cluster_connection(peeked_stream, mgr, secret, addr).await;
                    } else {
                        tracing::warn!(peer = %addr, "unknown protocol on the replication port; dropping connection");
                    }
                });
            }
        });

        // 2. Serve HTTP (standard mode)
        let addr = format!("{}:{}", host, args.port);
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        tracing::info!("Server listening on {}", addr);

        match tls_acceptor {
            Some(tls) => {
                // Native HTTPS: accept, TLS-handshake, then drive each
                // connection with the same hyper-util builder the multiplexed
                // mode uses (header-read timeout + graceful shutdown).
                use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
                use hyper_util::server::conn::auto::Builder as HttpConnBuilder;
                use hyper_util::server::graceful::GracefulShutdown;
                use hyper_util::service::TowerToHyperService;

                tracing::info!("HTTPS enabled on port {}", args.port);
                let shutdown = shutdown_signal(shutdown_storage);
                tokio::pin!(shutdown);
                let graceful = GracefulShutdown::new();
                let mut make_service =
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>();

                loop {
                    tokio::select! {
                        _ = &mut shutdown => {
                            tracing::info!("Shutdown signal received, draining connections");
                            break;
                        }
                        accepted = listener.accept() => {
                            let (tcp, peer) = match accepted {
                                Ok(conn) => conn,
                                Err(e) => {
                                    accept_failed(&e).await;
                                    continue;
                                }
                            };
                            let tls = tls.clone();
                            let service = {
                                use tower::Service;
                                match make_service.call(peer).await {
                                    Ok(svc) => TowerToHyperService::new(svc),
                                    Err(never) => match never {},
                                }
                            };
                            // Take the shutdown watcher here, on the accept
                            // loop, so the connection is registered before
                            // `shutdown()` can fire; without it `shutdown()`
                            // returns instantly and kills in-flight responses
                            // instead of draining them. The handshake itself
                            // stays in the spawned task so one stalling
                            // client cannot block the accept loop.
                            let watcher = graceful.watcher();
                            tokio::spawn(async move {
                                // Bound the handshake: a client that connects
                                // and then stalls (or sends a partial
                                // ClientHello) would otherwise hold this task
                                // and its fd open forever — the same
                                // slowloris the multiplexed path guards
                                // against.
                                let tls_stream = match tokio::time::timeout(
                                    Duration::from_secs(10),
                                    tls.accept(tcp),
                                )
                                .await
                                {
                                    Ok(Ok(tls_stream)) => tls_stream,
                                    Ok(Err(e)) => {
                                        tracing::debug!(peer = %peer, "TLS handshake failed: {}", e);
                                        return;
                                    }
                                    Err(_) => {
                                        tracing::warn!(peer = %peer, "TLS handshake timed out; dropping connection");
                                        return;
                                    }
                                };
                                let mut builder = HttpConnBuilder::new(TokioExecutor::new());
                                builder
                                    .http1()
                                    .timer(TokioTimer::new())
                                    .header_read_timeout(Duration::from_secs(30));
                                let conn = builder
                                    .serve_connection_with_upgrades(
                                        TokioIo::new(tls_stream),
                                        service,
                                    )
                                    .into_owned();
                                if let Err(e) = watcher.watch(conn).await {
                                    tracing::debug!("HTTPS connection error: {}", e);
                                }
                            });
                        }
                    }
                }
                graceful.shutdown().await;
            }
            None => {
                axum::serve(
                    listener,
                    // Provide `ConnectInfo<SocketAddr>` (login rate limiting keys on
                    // the real peer address).
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown_signal(shutdown_storage))
                .await?;
            }
        }
    }

    Ok(())
}

/// Read up to `buf.len()` bytes, stopping early only at EOF or when the
/// first byte is `{` (a cluster message, which may be shorter than a sync
/// magic header). A single `read` can return a partial magic header on a
/// slow link, which would misroute a sync connection.
async fn read_prefix(stream: &mut tokio::net::TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let got = stream.read(&mut buf[n..]).await?;
        if got == 0 {
            break;
        }
        n += got;
        if buf[0] == b'{' {
            break;
        }
    }
    Ok(n)
}

/// Read one sealed cluster control message from a connection whose first
/// bytes were already sniffed, and hand it to the cluster manager.
///
/// Shared by the multiplexed listener and the replication listener of the
/// dual-port mode: peers send these to a node's *replication* address, so
/// whichever listener owns that port has to recognise them.
async fn handle_cluster_connection(
    stream: PeekedStream,
    mgr: Arc<solidb::cluster::manager::ClusterManager>,
    cluster_secret: Option<String>,
    addr: std::net::SocketAddr,
) {
    use solidb::cluster::transport::{open_cluster_message, MAX_CLUSTER_MESSAGE_SIZE};
    // Bound both the size (cluster control messages are small; an unbounded
    // read_to_end lets anyone OOM the node by streaming data) and the time (a
    // held-open connection would park this task forever).
    let mut buf = Vec::new();
    let mut stream = stream.take((MAX_CLUSTER_MESSAGE_SIZE + 1) as u64);
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read_to_end(&mut buf),
    )
    .await;
    match read {
        Ok(Ok(_)) if buf.len() <= MAX_CLUSTER_MESSAGE_SIZE => {
            // When a keyfile is configured, only HMAC-signed messages are
            // accepted — membership changes and rebalances must not be
            // attacker-injectable.
            match open_cluster_message(&buf, cluster_secret.as_deref()) {
                Ok(msg) => mgr.handle_message(msg).await,
                Err(e) => tracing::warn!("Rejected cluster message from {}: {}", addr, e),
            }
        }
        Ok(Ok(_)) => tracing::warn!("Cluster message from {} exceeds size limit, dropped", addr),
        _ => tracing::warn!("Cluster message read from {} failed or timed out", addr),
    }
}

/// A connection on the multiplexed port after optional TLS termination,
/// boxed so HTTP, driver, sync, and cluster traffic share one dispatch path.
/// Same shape as the driver handler's `DriverConn`, so a sniffed driver
/// connection is forwarded without re-boxing.
type MuxConn = Box<dyn solidb::driver::handlers::DriverConnTrait>;

/// Hand a freshly accepted connection to a protocol worker without awaiting:
/// if the dispatch channel is full we drop the connection (the client will
/// see a closed connection and retry) rather than back-pressure the accept
/// loop behind an `await` on `send()`.
fn dispatch_or_drop<T>(tx: &mpsc::Sender<T>, item: T, what: &str, peer: &std::net::SocketAddr) {
    match tx.try_send(item) {
        Ok(()) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(peer = %peer, "{} dispatch channel full, dropping connection", what);
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            tracing::error!("{} dispatch channel closed", what);
        }
    }
}

/// How long a stop waits for the requests under way.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Until the process is asked to stop: Ctrl+C, or SIGTERM.
async fn stop_requested() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn shutdown_signal(storage: Arc<StorageEngine>) {
    stop_requested().await;
    tracing::info!("Shutdown signal received, flushing stats...");
    storage.flush_all_stats();
    tracing::info!("Shutdown complete");
}

/// Whether this node can be reached at what it is about to advertise.
///
/// The rule is about the *pair*, not the address alone. Advertising loopback to a
/// peer on another machine is meaningless — that peer reads it as itself, the
/// cluster comes up, and nothing replicates while nothing looks wrong; measured
/// on two Scaleway instances. But when every peer is *also* loopback, the whole
/// cluster is on one host, and `127.0.0.1:6746` and `127.0.0.1:6747` are two
/// genuinely different endpoints.
///
/// An earlier version refused loopback whenever `--peer` was set, which made a
/// single-host cluster unstartable — and single-host is how anyone first tries
/// this. It survived only because a related bug let the `host:port` form slip
/// past the check entirely.
fn check_advertise(advertise: &str, peers: &[String]) -> Result<(), String> {
    if peers.is_empty() {
        return Ok(());
    }
    if !is_unroutable_advertise(advertise) {
        return Ok(());
    }

    // The unspecified address is never advertisable, on one host or a hundred:
    // it is a bind address, and no peer can dial "every interface".
    let host = advertised_host(advertise);
    let unspecified = host.is_empty()
        || host == "0.0.0.0"
        || host == "::"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_unspecified())
            .unwrap_or(false);
    if unspecified {
        return Err(format!(
            "--peer is set but this node would advertise itself as {advertise:?}, which is a \
             bind address, not one a peer can dial"
        ));
    }

    // Loopback, then. Fine if and only if every peer is loopback too.
    let elsewhere: Vec<&String> = peers
        .iter()
        .filter(|peer| !is_unroutable_advertise(peer))
        .collect();
    if elsewhere.is_empty() {
        return Ok(());
    }
    Err(format!(
        "--peer is set but this node would advertise itself as {advertise:?}, which every peer \
         reads as its own loopback — and {} is not on this host",
        elsewhere[0]
    ))
}

/// Attaches a port to an advertised address, unless it already has one.
///
/// `--advertise` is written both ways in practice, and appending unconditionally
/// turned `10.0.0.1:6746` into `10.0.0.1:6746:6746`. That does not resolve, and
/// the one place it mattered swallowed the error: a joining node was admitted by
/// the seed and never received the answer naming its peers, so the seed's view
/// was complete and the joiner's was empty. Nothing logged, nothing failed.
///
/// "Already has one" is decided by parsing, not by counting colons. A bare IPv6
/// address is full of them (`::1`), and treating its last group as a port is the
/// same class of mistake in the other direction.
fn with_port(advertise: &str, port: u16) -> String {
    let host = advertise.trim();
    // `[::1]:6746` and `10.0.0.1:6746` both parse; `::1` and `10.0.0.1` do not.
    if host.parse::<std::net::SocketAddr>().is_ok() {
        return host.to_string();
    }
    // A bracketed IPv6 host with no port: `[::1]`.
    if host.starts_with('[') && host.ends_with(']') {
        return format!("{host}:{port}");
    }
    // A bare IPv6 address needs brackets before a port can be appended, or the
    // result is unparseable in a way that only shows up at connect time.
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("[{host}]:{port}");
    }
    // A hostname with a port, which no IP parser will accept: `db1.example.com:6746`.
    if let Some((name, tail)) = host.rsplit_once(':') {
        if !name.is_empty() && !name.contains(':') && tail.parse::<u16>().is_ok() {
            return host.to_string();
        }
    }
    format!("{host}:{port}")
}

/// Whether an advertised address is one a peer could never use.
///
/// Loopback tells a peer to talk to itself. The unspecified address is the one
/// that looks harmless in a systemd unit and means "every interface" — a fine
/// thing to *bind* and a meaningless thing to *advertise*.
///
/// Takes the value as written, so it has to cope with a port being present.
fn is_unroutable_advertise(address: &str) -> bool {
    // The port is stripped first. Without this, `--advertise 127.0.0.1:6746`
    // stopped parsing as an IP address and slipped straight through the guard —
    // the guard caught the bare form and missed the one an operator following the
    // error message would actually type.
    let host = advertised_host(address);
    if host.is_empty()
        || host == "0.0.0.0"
        || host == "::"
        || host.eq_ignore_ascii_case("localhost")
    {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback() || ip.is_unspecified())
        .unwrap_or(false)
}

/// The host part of an advertised address, with any port and brackets removed.
fn advertised_host(address: &str) -> String {
    let value = address.trim();
    if let Ok(socket) = value.parse::<std::net::SocketAddr>() {
        return socket.ip().to_string();
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        return inner.to_string();
    }
    // Bare IPv6 keeps all its colons; only split when the tail is a port and the
    // head holds none.
    if let Some((name, tail)) = value.rsplit_once(':') {
        if !name.is_empty() && !name.contains(':') && tail.parse::<u16>().is_ok() {
            return name.to_string();
        }
    }
    value.to_string()
}

#[cfg(test)]
mod storage_size_tests {
    use super::{human_size, parse_size};

    #[test]
    fn suffixes_are_binary_multiples() {
        // These values end up in RocksDB options that are written as powers
        // of two elsewhere in the engine, so `512MB` has to mean the same
        // thing on the command line as it does in `EngineProfile`.
        assert_eq!(parse_size("512MB"), Ok(512 * 1024 * 1024));
        assert_eq!(parse_size("2GB"), Ok(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("64KB"), Ok(64 * 1024));
        // The short forms and lowercase are the ones people actually type.
        assert_eq!(parse_size("2g"), parse_size("2GB"));
        assert_eq!(parse_size("512m"), parse_size("512MB"));
        assert_eq!(parse_size(" 128mb "), parse_size("128MB"));
    }

    #[test]
    fn a_bare_number_is_a_byte_count() {
        assert_eq!(parse_size("1048576"), Ok(1048576));
        // Zero is meaningful: it is how --memtable-budget asks for RocksDB's
        // unlimited default once a preset has already set a budget.
        assert_eq!(parse_size("0"), Ok(0));
    }

    #[test]
    fn nonsense_is_rejected_rather_than_silently_misread() {
        // A typo in a size must stop the node, not quietly configure a
        // different amount of memory than the operator wrote.
        assert!(parse_size("512QB").is_err());
        assert!(parse_size("MB").is_err());
        assert!(parse_size("-1").is_err());
        assert!(parse_size("1.5GB").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn the_startup_log_renders_what_the_flags_accept() {
        // The logged profile is the only place an operator can confirm what
        // the engine took, so it has to round-trip through the parser.
        for s in ["512MB", "2GB", "128KB", "8MB"] {
            assert_eq!(human_size(parse_size(s).unwrap()), s);
        }
        // Sizes that are not whole units fall back to bytes rather than
        // rounding to a number that was never configured.
        assert_eq!(human_size(1_500_000), "1500000B");
    }
}

#[cfg(test)]
mod advertise_tests {
    use super::{advertised_host, check_advertise, is_unroutable_advertise, with_port};

    #[test]
    fn loopback_cannot_be_advertised_to_a_peer() {
        // The value that shipped: every node told every peer to talk to
        // itself, and the cluster replicated nothing while logging nothing
        // unusual. Measured on two Scaleway instances.
        assert!(is_unroutable_advertise("127.0.0.1"));
        assert!(is_unroutable_advertise("::1"));
        // The written-out form too: it does not parse as an address, so the
        // IP check never sees it, and advertising it is the same mistake.
        assert!(is_unroutable_advertise("localhost"));
    }

    #[test]
    fn the_unspecified_address_cannot_be_advertised_either() {
        // Fine to bind, meaningless to advertise — and it is the value that
        // looks harmless in a systemd unit.
        assert!(is_unroutable_advertise("0.0.0.0"));
        assert!(is_unroutable_advertise("::"));
        assert!(is_unroutable_advertise("[::]"));
        assert!(is_unroutable_advertise(""));
        assert!(is_unroutable_advertise("   "));
    }

    #[test]
    fn a_routable_address_is_accepted() {
        assert!(!is_unroutable_advertise("51.15.248.118"));
        assert!(!is_unroutable_advertise("10.0.0.7"));
        assert!(!is_unroutable_advertise("2001:db8::1"));
    }

    #[test]
    fn a_hostname_is_accepted_rather_than_resolved() {
        // Resolving here would let a DNS answer decide whether a node may
        // start, and the answer can differ from the one a peer gets. An
        // operator who writes a name has said what they mean.
        assert!(!is_unroutable_advertise("db1.internal.example"));
    }

    #[test]
    fn an_advertise_that_already_has_a_port_does_not_get_a_second_one() {
        // The bug, exactly. `10.0.0.1:6746:6746` does not resolve, the failure
        // was on a discarded Result, and a joining node ended up admitted by the
        // seed while knowing nobody itself.
        assert_eq!(with_port("10.0.0.1:6746", 6746), "10.0.0.1:6746");
        assert_eq!(with_port("10.0.0.1:6746", 9999), "10.0.0.1:6746");
    }

    #[test]
    fn a_bare_host_still_gets_the_port_appended() {
        assert_eq!(with_port("10.0.0.1", 6746), "10.0.0.1:6746");
        assert_eq!(with_port("db1.example.com", 6746), "db1.example.com:6746");
    }

    #[test]
    fn a_hostname_carrying_a_port_is_recognised_even_though_no_ip_parser_accepts_it() {
        assert_eq!(
            with_port("db1.example.com:6746", 9999),
            "db1.example.com:6746"
        );
    }

    #[test]
    fn a_bare_ipv6_address_is_bracketed_before_a_port_is_added() {
        // Its own colons are not a port. Appending one without brackets gives
        // `::1:6746`, which parses as a different IPv6 address entirely — a
        // failure that only appears at connect time.
        assert_eq!(with_port("2001:db8::1", 6746), "[2001:db8::1]:6746");
        assert_eq!(with_port("::1", 6746), "[::1]:6746");
    }

    #[test]
    fn a_bracketed_ipv6_address_is_handled_both_ways() {
        assert_eq!(with_port("[2001:db8::1]", 6746), "[2001:db8::1]:6746");
        assert_eq!(with_port("[2001:db8::1]:6746", 9999), "[2001:db8::1]:6746");
    }

    #[test]
    fn a_port_does_not_let_loopback_past_the_guard() {
        // The hole the fix opened and closed in the same change: with a port
        // attached the value stopped parsing as an IP, so the guard caught the
        // bare form and missed the one an operator would type after reading its
        // own error message.
        assert!(is_unroutable_advertise("127.0.0.1:6746"));
        assert!(is_unroutable_advertise("[::1]:6746"));
        assert!(is_unroutable_advertise("localhost:6746"));
        assert!(is_unroutable_advertise("0.0.0.0:6746"));
    }

    #[test]
    fn a_routable_address_passes_in_either_form() {
        assert!(!is_unroutable_advertise("10.0.0.1"));
        assert!(!is_unroutable_advertise("10.0.0.1:6746"));
        assert!(!is_unroutable_advertise("db1.example.com:6746"));
        assert!(!is_unroutable_advertise("[2001:db8::1]:6746"));
    }

    #[test]
    fn the_host_is_extracted_without_brackets_or_port() {
        assert_eq!(advertised_host("10.0.0.1:6746"), "10.0.0.1");
        assert_eq!(advertised_host("[2001:db8::1]:6746"), "2001:db8::1");
        assert_eq!(advertised_host("2001:db8::1"), "2001:db8::1");
        assert_eq!(advertised_host("db1.example.com"), "db1.example.com");
    }

    fn peers(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_single_host_cluster_on_loopback_is_allowed() {
        // How anyone first tries this. Two ports on one machine are two real
        // endpoints, and an earlier version of the guard refused it — making the
        // first thing a person does impossible.
        assert!(check_advertise("127.0.0.1:6747", &peers(&["127.0.0.1:6746"])).is_ok());
        assert!(check_advertise("[::1]:6747", &peers(&["[::1]:6746"])).is_ok());
    }

    #[test]
    fn loopback_is_refused_the_moment_one_peer_is_elsewhere() {
        // The case the guard exists for: that peer reads 127.0.0.1 as itself.
        let error = check_advertise("127.0.0.1:6746", &peers(&["10.0.0.2:6746"])).unwrap_err();
        assert!(error.contains("its own loopback"), "{error}");
        assert!(error.contains("10.0.0.2:6746"), "{error}");
    }

    #[test]
    fn a_mixed_peer_list_is_refused_rather_than_averaged() {
        // One remote peer is enough. A guard that allowed this because *most*
        // peers were local would fail exactly where it matters.
        assert!(check_advertise(
            "127.0.0.1:6746",
            &peers(&["127.0.0.1:6747", "10.0.0.2:6746"])
        )
        .is_err());
    }

    #[test]
    fn the_unspecified_address_is_refused_even_on_one_host() {
        // Not a routing question: no peer can dial "every interface", however
        // close it is.
        let error = check_advertise("0.0.0.0:6746", &peers(&["127.0.0.1:6747"])).unwrap_err();
        assert!(error.contains("bind address"), "{error}");
        assert!(check_advertise("::", &peers(&["127.0.0.1:6747"])).is_err());
    }

    #[test]
    fn no_peers_means_nothing_to_check() {
        // A single node advertises to nobody, so any value is harmless.
        assert!(check_advertise("127.0.0.1", &[]).is_ok());
        assert!(check_advertise("0.0.0.0", &[]).is_ok());
    }

    #[test]
    fn a_routable_advertise_passes_whatever_the_peers_are() {
        assert!(check_advertise("10.0.0.1:6746", &peers(&["10.0.0.2:6746"])).is_ok());
        assert!(check_advertise("10.0.0.1:6746", &peers(&["127.0.0.1:6747"])).is_ok());
    }
}
