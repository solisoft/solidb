//! `faults corrupt`: damage the files a stopped server left, start it
//! again, and see what it serves (card #1179).
//!
//! For each kind of damage, on a fresh data directory, one client inserts
//! `--docs` documents one after the other, each acknowledged, into a
//! collection with an index. Then:
//!
//! - `torn-wal`: SIGKILL, and the last log file loses its last bytes, as a
//!   write cut by a crash leaves it;
//! - `flipped-wal`: SIGKILL, and one byte of the second half of the last log
//!   file is changed, as a bad sector does;
//! - `flipped-table`: a clean stop (the memory tables written out), and one
//!   byte in the middle of the largest table file is changed.
//!
//! The server must start again after a damaged log: a log is read up to
//! its first record that fails its checksum, so what was written before
//! the damage is served and what follows is lost, the whole of each
//! batch or none of it. The documents present must then be the first ones
//! inserted, each exactly as written, and the index checker must find the
//! index whole. A damaged table may stop the server from starting, saying
//! why; if it starts, a document it serves must be the one written (a read
//! that fails is fine, a wrong value is not). Under no damage may the
//! server panic.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use solidb_client::SoliDBClient;

use crate::server::{tail, Server, PASSWORD};
use crate::{Res, Rng};

const DB: &str = "corrupt";
const COLL: &str = "docs";
pub const KINDS: [&str; 3] = ["torn-wal", "flipped-wal", "flipped-table"];

pub struct Opts {
    pub docs: u32,
    pub kinds: Vec<String>,
    pub seed: u64,
}

fn key(i: u32) -> String {
    format!("k{i:06}")
}

/// A body long enough that the documents fill several table blocks, and
/// different for each document.
fn body(i: u32) -> String {
    let mut x = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..12)
        .map(|_| {
            x ^= x >> 29;
            x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            format!("{:08x}", x as u32)
        })
        .collect()
}

async fn connect(server: &Server) -> Res<SoliDBClient> {
    let mut c = SoliDBClient::connect_with_pool(&server.addr(), 1).await?;
    c.auth("_system", "admin", PASSWORD).await?;
    Ok(c)
}

/// The files of `dir` and below whose name ends in `suffix`.
fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files(&path, suffix));
        } else if path.to_string_lossy().ends_with(suffix) {
            found.push(path);
        }
    }
    found
}

/// The length of what was written into a log file: a log may be allocated
/// ahead with zeros.
fn written(bytes: &[u8]) -> usize {
    bytes.iter().rposition(|b| *b != 0).map_or(0, |at| at + 1)
}

/// The log file holding the most data: the documents' (a log written
/// after them may hold only a few bytes).
fn last_log(dir: &Path) -> Option<(PathBuf, Vec<u8>)> {
    files(dir, ".wal")
        .into_iter()
        .filter_map(|p| std::fs::read(&p).ok().map(|b| (p, b)))
        .max_by_key(|(_, b)| written(b))
        .filter(|(_, b)| written(b) > 0)
}

/// Each log file and how much it holds.
fn logs(dir: &Path) -> Value {
    let mut all: Vec<(String, usize)> = files(dir, ".wal")
        .into_iter()
        .filter_map(|p| {
            let held = written(&std::fs::read(&p).ok()?);
            Some((p.file_name()?.to_string_lossy().to_string(), held))
        })
        .collect();
    all.sort();
    json!(all)
}

/// Damage the files under `dir` as `kind` says; what was done.
fn damage(kind: &str, dir: &Path, rng: &mut Rng) -> Res<Value> {
    match kind {
        "torn-wal" => {
            let (path, bytes) = last_log(dir).ok_or("no log file holds data")?;
            let end = written(&bytes);
            let cut = 1 + rng.below((end as u64 / 2).clamp(1, 200)) as usize;
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            file.set_len((end - cut) as u64)?;
            Ok(
                json!({"file": path.file_name().map(|n| n.to_string_lossy().to_string()), "written": end, "cut": cut}),
            )
        }
        "flipped-wal" => {
            let (path, mut bytes) = last_log(dir).ok_or("no log file holds data")?;
            let end = written(&bytes);
            let at = end / 2 + rng.below((end - end / 2) as u64) as usize;
            bytes[at] ^= 0x20;
            std::fs::write(&path, &bytes)?;
            Ok(
                json!({"file": path.file_name().map(|n| n.to_string_lossy().to_string()), "written": end, "at": at}),
            )
        }
        "flipped-table" => {
            let mut tables: Vec<(u64, PathBuf)> = files(dir, ".sst")
                .into_iter()
                .filter_map(|p| std::fs::metadata(&p).ok().map(|m| (m.len(), p)))
                .collect();
            tables.sort();
            let (len, path) = tables.pop().ok_or("no table file after a clean stop")?;
            let mut bytes = std::fs::read(&path)?;
            let at = (len / 10 + rng.below(len * 8 / 10)) as usize;
            bytes[at] ^= 0x20;
            std::fs::write(&path, &bytes)?;
            Ok(
                json!({"file": path.file_name().map(|n| n.to_string_lossy().to_string()), "size": len, "at": at}),
            )
        }
        other => Err(format!("unknown damage '{other}'").into()),
    }
}

pub async fn run(server: &mut Server, opts: Opts, out: &mut dyn std::io::Write) -> Res<usize> {
    let http = reqwest::Client::new();
    let base = server.data.clone();
    let mut rng = Rng::new(opts.seed);
    let mut violations = 0;
    for kind in &opts.kinds {
        server.data = base.join(kind);
        std::fs::create_dir_all(&server.data)?;
        let found = one(server, &http, kind, opts.docs, &mut rng).await;
        let (mut stats, v) = match found {
            Ok(found) => found,
            Err(e) => (json!({}), vec![format!("the run failed: {e}")]),
        };
        if std::fs::read_to_string(&server.log)
            .unwrap_or_default()
            .contains("panicked")
        {
            let mut v = v.clone();
            v.push(format!("the server panicked:\n{}", tail(&server.log, 20)));
            stats["violations"] = json!(v);
            violations += v.len();
        } else {
            stats["violations"] = json!(v);
            violations += v.len();
        }
        stats["damage_kind"] = json!(kind);
        writeln!(out, "{stats}")?;
        let _ = server.kill().await;
        let _ = std::fs::remove_file(&server.log);
    }
    server.data = base;
    Ok(violations)
}

async fn one(
    server: &mut Server,
    http: &reqwest::Client,
    kind: &str,
    docs: u32,
    rng: &mut Rng,
) -> Res<(Value, Vec<String>)> {
    server.start(http).await?;
    let mut c = connect(server).await?;
    c.create_database(DB).await?;
    c.create_collection(DB, COLL, None).await?;
    c.create_index(DB, COLL, "idx_n", vec!["n".into()], false, false)
        .await?;
    for i in 0..docs {
        c.insert(DB, COLL, Some(&key(i)), json!({"n": i, "body": body(i)}))
            .await?;
    }
    drop(c);
    if kind == "flipped-table" {
        if !server.stop(Duration::from_secs(60)).await? {
            return Err("the server did not stop within 60 s".into());
        }
    } else {
        server.kill().await?;
    }
    let before = logs(&server.data);
    let mut stats =
        json!({"docs": docs, "logs": before, "damage": damage(kind, &server.data, rng)?});
    let mut v = Vec::new();

    match server.start(http).await {
        Ok(took) => stats["restart_ms"] = json!(took.as_millis()),
        Err(e) => {
            let refused = e.to_string();
            if kind == "flipped-table" && refused.to_lowercase().contains("corrupt") {
                stats["refused_to_start"] = json!(true);
                return Ok((stats, v));
            }
            v.push(format!("the server did not start after {kind}: {refused}"));
            return Ok((stats, v));
        }
    }
    let mut c = connect(server).await?;

    // Every document, one read each: absent, failing, or exactly as written.
    let mut present = Vec::new();
    let mut failed = 0u32;
    for i in 0..docs {
        match c.get(DB, COLL, &key(i)).await {
            Ok(doc) => {
                if doc["n"] != json!(i) || doc["body"] != json!(body(i)) {
                    v.push(format!(
                        "{} served a value never written: {}",
                        key(i),
                        serde_json::to_string(&doc).unwrap_or_default()
                    ));
                }
                present.push(i);
            }
            Err(e) => {
                let e = e.to_string();
                if !e.to_lowercase().contains("not found") {
                    failed += 1;
                    if kind != "flipped-table" {
                        v.push(format!("reading {} failed after {kind}: {e}", key(i)));
                    }
                }
            }
        }
    }
    stats["present"] = json!(present.len());
    stats["lost"] = json!(docs as usize - present.len());
    stats["reads_failed"] = json!(failed);

    if kind != "flipped-table" {
        // What a log keeps is what was written before its damage.
        if let Some(hole) = present.iter().enumerate().find(|(at, i)| *at as u32 != **i) {
            v.push(format!(
                "after {kind}, {} is present but {} is not: a log keeps the writes before its damage",
                key(*hole.1),
                key(hole.0 as u32)
            ));
        }
        let report = c.check_indexes(DB, COLL).await?;
        if report["consistent"] != json!(true) {
            v.push(format!("after {kind}, the index checker finds: {report}"));
        }
        // And it takes writes again.
        if let Err(e) = c
            .insert(DB, COLL, Some("after"), json!({"n": -1, "body": "after"}))
            .await
        {
            v.push(format!("no write taken after {kind}: {e}"));
        }
    }
    Ok((stats, v))
}
